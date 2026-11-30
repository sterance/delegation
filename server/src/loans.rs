//! Lending a client to another user, from the dashboard: lend it, switch a
//! loan's pooling on or off, and end a loan (the owner or the admin revoking
//! it, or the borrower giving it back). The loans themselves come with the
//! client list (`GET /api/clients`). Who may do what is decided in
//! `access.rs`; what ending a loan does to replies in flight is described in
//! `server/JOBS.md` ("Lending and fairness").

use crate::access::{self, Check, ClientAction};
use crate::auth::{store, CurrentUser, User};
use crate::grants::{self, Lent};
use crate::http::{ApiError, ApiJson, ApiResult};
use crate::{db, log, AppState};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde::Deserialize;

/// 404 if the user can't see the client, 403 if they can but may not lend it
/// (the admin, and borrowers).
async fn require_lend(state: &AppState, user: &User, client_id: &str) -> ApiResult<db::ClientListRow> {
    let (viewer, id) = (user.clone(), client_id.to_string());
    match state
        .db
        .call(move |c| access::check(c, &viewer, &id, ClientAction::Lend))
        .await?
    {
        Check::Allowed(row) => Ok(*row),
        Check::Denied => Err(ApiError::forbidden("Only its owner can lend this client.")),
        Check::Hidden => Err(ApiError::not_found()),
    }
}

fn pool_by_default() -> bool {
    true
}

#[derive(Deserialize)]
pub struct LendRequest {
    username: String,
    /// It also takes their pooled and Auto replies.
    #[serde(default = "pool_by_default")]
    pool: bool,
}

/// `POST /api/clients/:id/loans` (Lend): lends the client to a user, named
/// exactly. 201 with the loan.
pub async fn lend(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path(client_id): Path<String>,
    ApiJson(req): ApiJson<LendRequest>,
) -> ApiResult<(StatusCode, Json<grants::Loan>)> {
    let client = require_lend(&state, &user, &client_id).await?;
    let username = req.username.trim().to_string();
    if username.is_empty() {
        return Err(ApiError::bad_request("Enter a username."));
    }
    let name = username.clone();
    // Disabled accounts look the same as unknown ones.
    let borrower = state
        .db
        .call(move |c| store::find_by_username(c, &name))
        .await?
        .filter(|row| !row.disabled)
        .map(|row| row.user)
        .ok_or_else(|| ApiError::bad_request(format!("There's no user called {username}.")))?;
    if borrower.id == client.owner_user_id {
        return Err(ApiError::bad_request("You already own this client."));
    }
    if borrower.is_admin() {
        return Err(ApiError::bad_request("The admin can already use every client."));
    }
    let (id, borrower_id, pool) = (client_id.clone(), borrower.id.clone(), req.pool);
    match state.db.call(move |c| grants::lend(c, &id, &borrower_id, pool)).await? {
        Lent::Created(loan) => {
            log(format!(
                "[clients] {} lent {client_id} to {} (pool: {pool})",
                user.username, borrower.username
            ));
            Ok((StatusCode::CREATED, Json(loan)))
        }
        Lent::AlreadyLent => Err(ApiError::conflict(format!(
            "{} is already lent to {}.",
            client.friendly_name, borrower.username
        ))),
    }
}

/// The loan, if it's a loan of `client_id`.
async fn loan_of(state: &AppState, client_id: &str, grant_id: &str) -> ApiResult<Option<grants::Loan>> {
    let id = grant_id.to_string();
    Ok(state
        .db
        .call(move |c| grants::get_grant(c, &id))
        .await?
        .filter(|loan| loan.client_id == client_id))
}

#[derive(Deserialize)]
pub struct SetPoolRequest {
    pool: bool,
}

/// `PATCH /api/clients/:id/loans/:grant_id` (Lend): whether the loan also
/// takes the borrower's pooled and Auto replies, from the next placement.
pub async fn set_pool(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path((client_id, grant_id)): Path<(String, String)>,
    ApiJson(req): ApiJson<SetPoolRequest>,
) -> ApiResult<StatusCode> {
    require_lend(&state, &user, &client_id).await?;
    let Some(loan) = loan_of(&state, &client_id, &grant_id).await? else {
        return Err(ApiError::not_found());
    };
    let (id, pool) = (grant_id.clone(), req.pool);
    if !state.db.call(move |c| grants::set_pool(c, &id, pool)).await? {
        return Err(ApiError::not_found());
    }
    log(format!(
        "[clients] {} set {}'s loan of {client_id} to pool: {pool}",
        user.username, loan.borrower.username
    ));
    Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /api/clients/:id/loans/:grant_id`: the owner or the admin
/// revokes a loan, or the borrower gives it back. New placements on the
/// client stop at once; the borrower's replies it's already working on
/// finish, and those still waiting for it fail. Their pooled replies stay
/// queued for the rest of their pool.
pub async fn end_loan(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path((client_id, grant_id)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    let (viewer, id) = (user.clone(), client_id.clone());
    let client = state.db.call(move |c| access::visible_client(c, &viewer, &id)).await?;
    let Some(loan) = loan_of(&state, &client_id, &grant_id).await? else {
        return Err(ApiError::not_found());
    };
    if !access::may_end_loan(&user, client.as_ref(), &loan) {
        return Err(ApiError::not_found());
    }
    // The borrower can always see it, so there's a row here.
    let Some(client) = client else {
        return Err(ApiError::not_found());
    };
    let id = grant_id.clone();
    if !state.db.call(move |c| grants::end_loan(c, &id)).await? {
        return Err(ApiError::not_found());
    }
    let error = if loan.borrower.user_id == user.id {
        format!("You gave back {}.", client.friendly_name)
    } else {
        format!(
            "{} stopped lending {} to you.",
            client.owner_username, client.friendly_name
        )
    };
    state
        .replies
        .fail_queued_pinned_to(&client_id, &loan.borrower.user_id, error)
        .await;
    log(format!(
        "[clients] {} ended {}'s loan of {client_id}",
        user.username, loan.borrower.username
    ));
    Ok(StatusCode::NO_CONTENT)
}
