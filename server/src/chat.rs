//! Chat over HTTP: conversations, sending, and streaming replies.
//!
//! The server builds each request's history and owns each reply's
//! lifecycle (`replies.rs`). A reply is a job in the queue (`jobs/`): a send
//! names a target: one client (`{ kind: "client", client_id, model }`), the
//! user's pool (`{ kind: "pool", model }`, "any client"), or Auto
//! (`{ kind: "auto" }`, the best model in the user's priority list that a
//! client in their pool can run now), and the scheduler places it. Replies stream to the dashboard as server-sent
//! events, from the reply's hub, so a stream can close and reconnect
//! without affecting generation:
//!
//! - `created` (send and retry only): the messages the request created,
//!   `{ conversation?, user_message?, reply }`
//! - `snapshot`: the full text so far and the current status, with who's
//!   answering, `attempt` (attempts made so far, the current one included)
//!   and `max_attempts`. While the reply is queued it also has
//!   `queue: { position, waiting_for, client_label }`: `position` is
//!   1-based among the queued jobs it could share a client with (an
//!   approximation), `waiting_for` is `a_free_client` (clients that could
//!   run it are connected but busy) or `a_client` (none is connected), and
//!   `client_label` names the client a directed reply is waiting for.
//!   `queue` is null until the scheduler has looked at the job, and once
//!   it's assigned.
//! - `status`: a status change, or a change in `queue`; the same fields as
//!   `snapshot` without the text
//! - `requeued`: `{ attempt, max_attempts, reason, previous_client_label }`.
//!   The attempt was lost and the reply went back to the queue; its text so
//!   far is discarded. `reason` is `lost` (the client disconnected),
//!   `timed_out` (it went quiet), `refused` (it was busy) or `interrupted`
//!   (reserved: a server restart re-queues with no stream attached), and
//!   `attempt` is the attempt that comes next. A `status` (queued) follows.
//! - `progress`: `{ stage }`, before text: `loading_model`, then `generating`
//! - `chunk`: `{ delta }`
//! - `end`: the final status and error, last
//!
//! Errors found before a stream starts are plain JSON `{ error }`.

use crate::access::{self, Check, ClientAction};
use crate::auth::{CurrentUser, User};
use crate::conversations::{self, Busy, Message, MessageRole, SetLeaf, TurnOutcome, RENAME_MAX_CHARS};
use crate::http::{ApiError, ApiJson, ApiResult};
use crate::jobs::store::{self as job_store, OriginalTarget};
use crate::live::usable;
use crate::models::priority::{self, PriorityView};
use crate::replies::{ReplyEvent, RetryError, Snapshot, Target};
use crate::{log, AppState};
use axum::{
    body::Bytes,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Response,
    },
    Json,
};
use futures_util::stream;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::convert::Infallible;
use std::time::Duration;
use tokio::sync::{broadcast::error::RecvError, mpsc};
use uuid::Uuid;

/// A client the user can see, with what they may do with it and what it
/// can run right now.
pub(crate) struct Reachable {
    pub client_id: String,
    /// Its friendly name (or hostname).
    pub name: String,
    pub owner_user_id: String,
    pub owner_username: String,
    pub can_use: bool,
    pub can_pool: bool,
    pub connected: bool,
    /// The models it could answer with now (`available`, `loading` or
    /// `loaded`), `echo` only while it's enabled. Empty while it's
    /// disconnected: inventories only exist while connected.
    pub models: Vec<protocol::LocalModel>,
}

/// Every client `user` can see, with its usable models.
pub(crate) async fn reachable(state: &AppState, user: &User) -> ApiResult<Vec<Reachable>> {
    let echo_on = state.settings.client.inference.echo_model_enabled;
    let viewer = user.clone();
    let rows = state.db.call(move |c| access::visible_clients(c, &viewer)).await?;
    Ok(rows
        .into_iter()
        .filter_map(|r| {
            let access = access::client_access(user, &r)?;
            let connection = state.live.sender(&r.client_id);
            let models = connection
                .as_ref()
                .and_then(|conn| conn.inventory.as_ref())
                .map(|inventory| {
                    inventory
                        .models
                        .iter()
                        .filter(|m| usable(m.state) && (echo_on || m.backend != protocol::Backend::Echo))
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            Some(Reachable {
                can_use: access::allows(access, ClientAction::Use),
                can_pool: access::allows(access, ClientAction::Pool),
                connected: connection.is_some(),
                models,
                client_id: r.client_id,
                name: r.friendly_name,
                owner_user_id: r.owner_user_id,
                owner_username: r.owner_username,
            })
        })
        .collect())
}

/// One model across the clients in a user's pool.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Availability {
    /// Connected clients in the pool that offer it.
    pub clients: usize,
    /// How many of them could take it right now.
    pub free_clients: usize,
    /// How many of them have it loaded already.
    pub loaded_on: usize,
}

/// What the pool among `clients` offers, by model id.
pub(crate) fn pool_availability(state: &AppState, clients: &[Reachable]) -> HashMap<String, Availability> {
    let load = state.replies.scheduler().load();
    let mut by_model: HashMap<String, Availability> = HashMap::new();
    for client in clients.iter().filter(|c| c.can_pool) {
        for model in &client.models {
            let here = by_model.entry(model.id.clone()).or_default();
            here.clients += 1;
            here.free_clients += usize::from(load.free_for(&client.client_id, &model.id));
            here.loaded_on += usize::from(model.state == protocol::ModelState::Loaded);
        }
    }
    by_model
}

#[derive(Serialize)]
struct AutoSection {
    /// The user's priority list, as `GET /api/me/model-priority` has it.
    priority: Vec<PriorityView>,
}

/// "Any client" for one model.
#[derive(Serialize, Debug, PartialEq)]
struct PoolModel {
    /// The id to send in a pool target.
    model: String,
    model_name: String,
    /// Connected clients in the user's pool that offer it, busy or not.
    clients: usize,
    /// How many of them could take it right now.
    free_clients: usize,
    /// How many of them have it loaded already.
    loaded_on: usize,
    /// Queued jobs (anyone's) that name it.
    queued: usize,
}

#[derive(Serialize)]
struct Owner {
    user_id: String,
    username: String,
}

#[derive(Serialize)]
struct ClientModel {
    /// The id to send in a client target.
    model: String,
    model_name: String,
    backend: protocol::Backend,
    state: protocol::ModelState,
}

/// One client the user can Use.
#[derive(Serialize)]
struct PickerClient {
    client_id: String,
    /// Its friendly name (or hostname).
    client_name: String,
    owner: Owner,
    connected: bool,
    /// No slot is free: a reply sent to it waits in the queue.
    busy: bool,
    /// Queued jobs pinned to it.
    queued_for: usize,
    /// Its usable models; none while it's disconnected.
    models: Vec<ClientModel>,
}

#[derive(Serialize)]
struct ChatModels {
    auto: AutoSection,
    /// One entry per model offered by at least one connected client in the
    /// user's pool.
    models: Vec<PoolModel>,
    /// Every client the user can Use.
    clients: Vec<PickerClient>,
}

/// `GET /api/chat/models`: the picker's three sections, `{ auto, models,
/// clients }`. Everything the user can send to is listed, busy or not,
/// because sending to something busy simply queues.
pub async fn list_models(State(state): State<AppState>, CurrentUser(user): CurrentUser) -> ApiResult<Response> {
    let priority = priority::priority_view(&state, &user).await?;
    let clients = reachable(&state, &user).await?;
    let availability = pool_availability(&state, &clients);
    let scheduler = state.replies.scheduler();
    let (load, queued_for, queued_for_model) = (scheduler.load(), scheduler.queued_for(), scheduler.queued_for_model());

    let mut names: HashMap<&str, &str> = HashMap::new();
    for client in &clients {
        for model in &client.models {
            names.entry(&model.id).or_insert(&model.display_name);
        }
    }
    let mut models: Vec<PoolModel> = availability
        .iter()
        .map(|(id, here)| PoolModel {
            model: id.clone(),
            model_name: names.get(id.as_str()).map_or_else(|| id.clone(), |n| n.to_string()),
            clients: here.clients,
            free_clients: here.free_clients,
            loaded_on: here.loaded_on,
            queued: queued_for_model.get(id).copied().unwrap_or(0),
        })
        .collect();
    models.sort_by(|a, b| (&a.model_name, &a.model).cmp(&(&b.model_name, &b.model)));

    let mut picker_clients: Vec<PickerClient> = clients
        .iter()
        .filter(|c| c.can_use)
        .map(|c| {
            let mut models: Vec<ClientModel> = c
                .models
                .iter()
                .map(|m| ClientModel {
                    model: m.id.clone(),
                    model_name: m.display_name.clone(),
                    backend: m.backend,
                    state: m.state,
                })
                .collect();
            models.sort_by(|a, b| (&a.model_name, &a.model).cmp(&(&b.model_name, &b.model)));
            PickerClient {
                client_id: c.client_id.clone(),
                client_name: c.name.clone(),
                owner: Owner {
                    user_id: c.owner_user_id.clone(),
                    username: c.owner_username.clone(),
                },
                connected: c.connected,
                busy: c.connected && load.busy(&c.client_id),
                queued_for: queued_for.get(&c.client_id).copied().unwrap_or(0),
                models,
            }
        })
        .collect();
    // The user's own first, then by owner and name.
    picker_clients.sort_by(|a, b| {
        let others = |c: &PickerClient| c.owner.user_id != user.id;
        (others(a), &a.owner.username, &a.client_name, &a.client_id).cmp(&(
            others(b),
            &b.owner.username,
            &b.client_name,
            &b.client_id,
        ))
    });
    Ok(Json(ChatModels {
        auto: AutoSection { priority },
        models,
        clients: picker_clients,
    })
    .into_response())
}

/// Checked before anything is created. A client target: the user may Use
/// the client, it's connected and offers the model (it may be busy: the job
/// waits in the queue for it). A pool target: at least one connected client
/// in the user's pool offers the model, so a job is never queued with
/// nowhere to go. An Auto target: at least one enabled model in the user's
/// priority list is offered by a connected client in their pool. Either
/// way, the queue has room.
///
/// Returns an Auto target's candidates: the enabled part of the user's
/// list, best first, to snapshot into the job. Empty for the others.
async fn check_target(state: &AppState, user: &User, target: &Target) -> ApiResult<Vec<String>> {
    let echo_off = !state.settings.client.inference.echo_model_enabled;
    match target {
        Target::Client { client_id, model } => {
            let (viewer, id) = (user.clone(), client_id.clone());
            let row = match state
                .db
                .call(move |c| access::check(c, &viewer, &id, ClientAction::Use))
                .await?
            {
                Check::Allowed(row) => row,
                Check::Denied => return Err(ApiError::forbidden("You can't chat with that client.")),
                Check::Hidden => {
                    return Err(ApiError::new(
                        StatusCode::NOT_FOUND,
                        "That client doesn't exist, or isn't lent to you any more.",
                    ))
                }
            };
            let Some(conn) = state.live.sender(client_id) else {
                return Err(ApiError::conflict(format!("{} isn't connected.", row.friendly_name)));
            };
            match conn.model(model) {
                Some(m) if echo_off && m.backend == protocol::Backend::Echo => {}
                Some(m) if usable(m.state) => return check_queue(state).map(|()| Vec::new()),
                Some(m) if m.state == protocol::ModelState::Downloading => {
                    return Err(ApiError::conflict(format!(
                        "{} is still downloading {}.",
                        row.friendly_name, m.display_name
                    )))
                }
                _ => {}
            }
            Err(ApiError::bad_request(format!(
                "{} doesn't offer the model {model:?}.",
                row.friendly_name
            )))
        }
        Target::Pool { model } => {
            let clients = reachable(state, user).await?;
            if !pool_availability(state, &clients).contains_key(model) {
                return Err(ApiError::conflict(format!(
                    "None of your clients offer {model} right now."
                )));
            }
            check_queue(state).map(|()| Vec::new())
        }
        Target::Auto => {
            let candidates = priority::enabled_models(&priority::load(state, user).await?);
            let clients = reachable(state, user).await?;
            let offered = pool_availability(state, &clients);
            if !candidates.iter().any(|m| offered.contains_key(m)) {
                return Err(ApiError::conflict(
                    "None of the models in your Auto list are on your clients right now.",
                ));
            }
            check_queue(state)?;
            Ok(candidates)
        }
    }
}

/// `JOB_QUEUE_MAX`: 429 while that many jobs are waiting.
fn check_queue(state: &AppState) -> ApiResult<()> {
    if state.replies.scheduler().queued_len() >= state.settings.jobs.queue_max {
        return Err(ApiError::too_many(
            Duration::from_secs(5),
            "The job queue is full. Try again in a moment.",
        ));
    }
    Ok(())
}

fn busy_error(busy: Busy) -> ApiError {
    match busy {
        Busy::Conversation => {
            ApiError::conflict("A reply is still being generated in this conversation. Stop it or wait for it.")
        }
        Busy::User => ApiError::too_many(
            Duration::from_secs(5),
            "You have too many replies being generated at once. Wait for one to finish.",
        ),
    }
}

// ---------------- conversations ----------------

#[derive(Deserialize)]
pub struct ListQuery {
    /// `updated_at` of the last conversation already shown.
    before: Option<String>,
    limit: Option<usize>,
}

#[derive(Serialize)]
pub struct ConversationPage {
    conversations: Vec<conversations::ConversationSummary>,
    /// Pass as `before` for the next page; null on the last one.
    next_before: Option<String>,
}

/// `GET /api/conversations?before=&limit=`: newest first.
pub async fn list_conversations(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Query(query): Query<ListQuery>,
) -> ApiResult<Json<ConversationPage>> {
    let limit = query.limit.unwrap_or(50).clamp(1, 200);
    let before = query.before.filter(|b| !b.is_empty());
    let list = state
        .db
        .call(move |c| conversations::list_conversations(c, &user.id, before.as_deref(), limit))
        .await?;
    let next_before = (list.len() == limit)
        .then(|| list.last().map(|c| c.updated_at.clone()))
        .flatten();
    Ok(Json(ConversationPage {
        conversations: list,
        next_before,
    }))
}

/// `GET /api/conversations/:id`: with every message.
pub async fn get_conversation(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let mut conversation = state
        .db
        .call(move |c| conversations::get_conversation(c, &user.id, &id))
        .await?
        .ok_or_else(ApiError::not_found)?;
    state.replies.overlay(&mut conversation.messages);
    Ok(Json(conversation).into_response())
}

#[derive(Deserialize)]
pub struct PatchConversation {
    title: Option<String>,
    /// Switching branch.
    active_leaf_id: Option<String>,
}

/// `PATCH /api/conversations/:id`: rename, or switch branch.
pub async fn patch_conversation(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path(id): Path<String>,
    ApiJson(body): ApiJson<PatchConversation>,
) -> ApiResult<StatusCode> {
    if let Some(title) = &body.title {
        let title = title.trim().to_string();
        if title.is_empty() || title.chars().count() > RENAME_MAX_CHARS {
            return Err(ApiError::bad_request(format!(
                "Titles are 1 to {RENAME_MAX_CHARS} characters long."
            )));
        }
        let (owner, cid) = (user.id.clone(), id.clone());
        if !state
            .db
            .call(move |c| conversations::rename_conversation(c, &owner, &cid, &title))
            .await?
        {
            return Err(ApiError::not_found());
        }
    }
    if let Some(leaf) = body.active_leaf_id {
        let (owner, cid) = (user.id.clone(), id.clone());
        match state
            .db
            .call(move |c| conversations::set_active_leaf(c, &owner, &cid, &leaf))
            .await?
        {
            SetLeaf::Done => {}
            SetLeaf::NoConversation => return Err(ApiError::not_found()),
            SetLeaf::BadLeaf => return Err(ApiError::bad_request("active_leaf_id isn't in this conversation.")),
        }
    }
    Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /api/conversations/:id`: with all its messages. Replies still
/// being generated are stopped first.
pub async fn delete_conversation(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let (owner, cid) = (user.id.clone(), id.clone());
    let exists = state
        .db
        .call(move |c| Ok(conversations::get_conversation(c, &owner, &cid)?.is_some()))
        .await?;
    if !exists {
        return Err(ApiError::not_found());
    }
    state.replies.cancel_conversation(&id).await;
    let owner = user.id.clone();
    if !state
        .db
        .call(move |c| conversations::delete_conversation(c, &owner, &id))
        .await?
    {
        return Err(ApiError::not_found());
    }
    Ok(StatusCode::NO_CONTENT)
}

// ---------------- sending and streaming ----------------

#[derive(Deserialize)]
pub struct SendBody {
    /// The new user message. Leave it out to regenerate: a new reply to
    /// `parent_id`, which must then be a user message.
    content: Option<String>,
    /// What this answers: normally the current leaf (a reply), an earlier
    /// reply when editing, or null to start a new first message.
    parent_id: Option<String>,
    target: Target,
}

/// `POST /api/conversations/:id/messages`. A new conversation id (a UUID
/// made by the browser) creates the conversation. Streams the reply; closing
/// the stream doesn't stop it.
pub async fn send_message(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path(conversation_id): Path<String>,
    ApiJson(body): ApiJson<SendBody>,
) -> ApiResult<Response> {
    if Uuid::parse_str(&conversation_id).is_err() {
        return Err(ApiError::bad_request("Conversation ids are UUIDs."));
    }
    if let Some(content) = &body.content {
        if content.trim().is_empty() {
            return Err(ApiError::bad_request("The message is empty."));
        }
        let max = state.settings.chat.max_message_chars;
        if content.chars().count() > max {
            return Err(ApiError::bad_request(format!(
                "Messages can be at most {max} characters long."
            )));
        }
    }
    let candidates = check_target(&state, &user, &body.target).await?;

    let max_active = state.settings.chat.max_active_replies_per_user;
    let jobs = state.settings.jobs;
    let (owner, cid) = (user.id.clone(), conversation_id.clone());
    let (content, parent_id, target) = (body.content, body.parent_id, body.target);
    let outcome = state
        .db
        .call(move |c| {
            conversations::create_turn(
                c,
                conversations::NewTurn {
                    owner: &owner,
                    conversation_id: &cid,
                    content: content.as_deref(),
                    parent_id: parent_id.as_deref(),
                    max_active_per_user: max_active,
                    target: &target,
                    candidates: &candidates,
                    max_attempts: jobs.max_attempts,
                    queue_timeout: jobs.queue_timeout,
                },
            )
        })
        .await?;
    let (new_conversation, user_message, reply) = match outcome {
        TurnOutcome::Created(turn) => {
            // Into the queue: the hub exists from here on, so the stream
            // below attaches at once and sees `queued`.
            state.replies.submit(turn.job);
            (turn.new_conversation, turn.user_message, turn.reply)
        }
        TurnOutcome::NotFound => return Err(ApiError::not_found()),
        TurnOutcome::BadParent(why) => return Err(ApiError::bad_request(why)),
        TurnOutcome::Busy(busy) => return Err(busy_error(busy)),
    };
    let created = event(
        "created",
        json!({ "conversation": new_conversation, "user_message": user_message, "reply": reply }),
    );
    Ok(reply_stream(state, user.id, reply.id, Some(created)))
}

/// `GET /api/messages/:id/stream`: reconnect to a reply. A finished one gets
/// its snapshot and `end` straight away.
pub async fn stream_message(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path(message_id): Path<String>,
) -> ApiResult<Response> {
    let message = load_message(&state, &user, &message_id).await?;
    if message.role != MessageRole::Assistant {
        return Err(ApiError::bad_request("Only replies stream."));
    }
    Ok(reply_stream(state, user.id, message_id, None))
}

/// `POST /api/messages/:id/cancel`: the Stop button. Keeps the text so far.
pub async fn cancel_message(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path(message_id): Path<String>,
) -> ApiResult<Json<Message>> {
    let message = load_message(&state, &user, &message_id).await?;
    if message.role != MessageRole::Assistant {
        return Err(ApiError::bad_request("Only replies can be stopped."));
    }
    state.replies.cancel(&message_id).await;
    Ok(Json(load_message(&state, &user, &message_id).await?))
}

#[derive(Deserialize, Default)]
pub struct RetryBody {
    /// Default: what the reply's job was aimed at (so a pooled reply
    /// retries pooled); for a reply from before the job queue, the client
    /// and model that answered last time.
    target: Option<Target>,
}

/// `POST /api/messages/:id/retry`: a new attempt at a `failed` or `orphaned`
/// reply, in place. The body (`{ target }`) is optional. Streams like a send.
pub async fn retry_message(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path(message_id): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    let body: RetryBody = if body.iter().all(u8::is_ascii_whitespace) {
        RetryBody::default()
    } else {
        serde_json::from_slice(&body).map_err(|e| ApiError::bad_request(format!("Invalid request body: {e}")))?
    };
    let message = load_message(&state, &user, &message_id).await?;
    if message.role != MessageRole::Assistant {
        return Err(ApiError::bad_request("Only replies can be retried."));
    }
    let target = match body.target {
        Some(target) => target,
        None => {
            let gone = || ApiError::bad_request("The client that answered no longer exists. Choose another one.");
            let id = message_id.clone();
            match state.db.call(move |c| job_store::original_target(c, &id)).await? {
                OriginalTarget::Target(target) => target,
                OriginalTarget::ClientDeleted => return Err(gone()),
                OriginalTarget::NoJob => match (&message.client_id, &message.model) {
                    (Some(client_id), Some(model)) => Target::Client {
                        client_id: client_id.clone(),
                        model: model.clone(),
                    },
                    _ => return Err(gone()),
                },
            }
        }
    };
    let candidates = check_target(&state, &user, &target).await?;
    match state.replies.retry(&user.id, &message_id, &target, &candidates).await {
        Ok(()) => {}
        Err(RetryError::NotFound) => return Err(ApiError::not_found()),
        Err(RetryError::NotRetryable(_)) => {
            return Err(ApiError::conflict("Only failed or interrupted replies can be retried."))
        }
        Err(RetryError::Busy(busy)) => return Err(busy_error(busy)),
        Err(RetryError::Internal(e)) => return Err(e.into()),
    }
    let reply = load_message(&state, &user, &message_id).await?;
    let created = event("created", json!({ "reply": reply }));
    Ok(reply_stream(state, user.id, message_id, Some(created)))
}

/// 404 unless `user` owns the message's conversation.
async fn load_message(state: &AppState, user: &User, message_id: &str) -> ApiResult<Message> {
    let (owner, id) = (user.id.clone(), message_id.to_string());
    let mut message = state
        .db
        .call(move |c| conversations::get_message(c, &owner, &id))
        .await?
        .ok_or_else(ApiError::not_found)?;
    state.replies.overlay(std::slice::from_mut(&mut message));
    Ok(message)
}

fn event(name: &str, data: serde_json::Value) -> Event {
    Event::default().event(name).data(data.to_string())
}

/// An SSE response fed by a task that follows the reply's hub. Dropping the
/// response (the browser went away) only stops the task.
fn reply_stream(state: AppState, owner: String, message_id: String, first: Option<Event>) -> Response {
    let (tx, rx) = mpsc::channel::<Event>(64);
    tokio::spawn(pump(state, owner, message_id, first, tx));
    let events = stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|e| (Ok::<_, Infallible>(e), rx))
    });
    // Keep-alive comments stop proxies (Cloudflare drops idle responses
    // after 100 s) from cutting off a slow first token.
    Sse::new(events).keep_alive(KeepAlive::default()).into_response()
}

async fn pump(state: AppState, owner: String, message_id: String, first: Option<Event>, tx: mpsc::Sender<Event>) {
    if let Some(first) = first {
        if tx.send(first).await.is_err() {
            return;
        }
    }
    let mut misses = 0;
    loop {
        let Some((snapshot, mut rx)) = state.replies.attach(&message_id) else {
            // Finished: everything is in the database.
            let (o, id) = (owner.clone(), message_id.clone());
            let message = match state.db.call(move |c| conversations::get_message(c, &o, &id)).await {
                Ok(Some(m)) => m,
                Ok(None) => return,
                Err(e) => {
                    log(format!("[chat] stream for {message_id}: {e:#}"));
                    return;
                }
            };
            // Active with no hub only for a reply between being created and
            // submitted; give it a moment.
            if message.status.is_active() && misses < 10 {
                misses += 1;
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
            let _ = tx.send(event("snapshot", snapshot_json(&message))).await;
            let _ = tx
                .send(event(
                    "end",
                    json!({ "status": message.status, "error": message.error }),
                ))
                .await;
            return;
        };
        if tx
            .send(event("snapshot", serde_json::to_value(&snapshot).unwrap_or_default()))
            .await
            .is_err()
        {
            return;
        }
        loop {
            let next = tokio::select! {
                _ = tx.closed() => return,
                next = rx.recv() => next,
            };
            let out = match next {
                Ok(ReplyEvent::Chunk(delta)) => event("chunk", json!({ "delta": delta })),
                Ok(ReplyEvent::Progress(stage)) => event("progress", json!({ "stage": stage })),
                Ok(ReplyEvent::Status(s)) => event("status", status_json(&s)),
                Ok(ReplyEvent::Requeued {
                    attempt,
                    max_attempts,
                    reason,
                    previous_client_label,
                }) => event(
                    "requeued",
                    json!({
                        "attempt": attempt,
                        "max_attempts": max_attempts,
                        "reason": reason,
                        "previous_client_label": previous_client_label,
                    }),
                ),
                Ok(ReplyEvent::End { status, error, meta }) => {
                    let _ = tx
                        .send(event("end", json!({ "status": status, "error": error, "meta": meta })))
                        .await;
                    return;
                }
                // Too slow to keep up, or the hub went: start over from a
                // fresh snapshot.
                Err(RecvError::Lagged(_)) | Err(RecvError::Closed) => break,
            };
            if tx.send(out).await.is_err() {
                return;
            }
        }
    }
}

/// A `status` event: the snapshot without the text.
fn status_json(s: &Snapshot) -> serde_json::Value {
    json!({
        "status": s.status,
        "client_id": s.client_id,
        "client_label": s.client_label,
        "model": s.model,
        "queue": s.queue,
        "attempt": s.attempt,
        "max_attempts": s.max_attempts,
    })
}

/// The snapshot of a reply that has ended, from the database.
fn snapshot_json(m: &Message) -> serde_json::Value {
    json!({
        "message_id": m.id,
        "status": m.status,
        "content": m.content,
        "error": m.error,
        "client_id": m.client_id,
        "client_label": m.client_label,
        "model": m.model,
        "stage": null,
        "queue": null,
        "attempt": m.attempts,
        "max_attempts": null,
    })
}
