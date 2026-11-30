//! Each user's Auto priority list: which models an Auto job may run on, most
//! capable first, and which of them are switched off.
//!
//! The list is what's installed in the user's pool: every model with a
//! `client_models` row on a client they can Pool, offline clients included
//! (so the order survives a client going offline), plus `echo` while it's
//! enabled. It's stored as `user_model_priority` rows; no rows means the
//! defaults ([`default_priority`]: largest models first, by their real
//! parameter counts, then the most bits per weight), and a model the user
//! has never ordered (one just installed) is slotted in at its default
//! position, enabled. Rows for models no longer on any of their clients
//! are kept but hidden: if the model comes back, so does its place.
//!
//! An Auto job takes a snapshot of the enabled models at submit, so editing
//! the list never changes a job that's already queued.

use super::fit::FitLevel;
use super::installed::InstalledModel;
use crate::auth::{CurrentUser, User};
use crate::chat::{pool_availability, reachable};
use crate::http::{ApiError, ApiJson, ApiResult};
use crate::AppState;
use anyhow::Result;
use axum::{extract::State, Json};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

/// The built-in test model's id and name, as clients report it.
pub const ECHO_MODEL: &str = "echo";
pub const ECHO_NAME: &str = "Echo (test model)";

/// Known before unknown, then larger first.
fn descending<T: PartialOrd>(a: Option<T>, b: Option<T>) -> Ordering {
    match (a, b) {
        (Some(a), Some(b)) => b.partial_cmp(&a).unwrap_or(Ordering::Equal),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

/// One row per model id: where clients' rows disagree, the one with header
/// facts, then the newest.
fn by_model(models: &[InstalledModel]) -> Vec<&InstalledModel> {
    let mut best: HashMap<&str, &InstalledModel> = HashMap::new();
    for m in models.iter().filter(|m| m.row.model_id != ECHO_MODEL) {
        best.entry(m.row.model_id.as_str())
            .and_modify(|current| {
                let better =
                    (m.arch.is_some(), &m.row.installed_at) > (current.arch.is_some(), &current.row.installed_at);
                if better {
                    *current = m;
                }
            })
            .or_insert(m);
    }
    best.into_values().collect()
}

/// The default order: parameter count, largest first (unknown after
/// known); then bits per weight, most first (computed from the size, else
/// parsed from the quantization name); then model id. `echo` is always
/// last (callers drop it while it's off).
pub fn default_priority(models: &[InstalledModel]) -> Vec<String> {
    let mut entries: Vec<(String, Option<u64>, Option<f64>)> = by_model(models)
        .into_iter()
        .map(|m| (m.row.model_id.clone(), m.parameter_count(), m.bits_for_ordering()))
        .collect();
    entries.sort_by(|(a_id, a_params, a_bits), (b_id, b_params, b_bits)| {
        descending(*a_params, *b_params)
            .then(descending(*a_bits, *b_bits))
            .then(a_id.cmp(b_id))
    });
    entries
        .into_iter()
        .map(|(id, ..)| id)
        .chain(std::iter::once(ECHO_MODEL.to_string()))
        .collect()
}

/// The user's order (`stored`, already limited to models that exist) with
/// every model from `defaults` they haven't ordered slotted in at its
/// default position, enabled.
fn merge(defaults: &[String], stored: Vec<(String, bool)>) -> Vec<(String, bool)> {
    let mut list = stored;
    for (index, model) in defaults.iter().enumerate() {
        if !list.iter().any(|(m, _)| m == model) {
            let at = index.min(list.len());
            list.insert(at, (model.clone(), true));
        }
    }
    list
}

/// One model in a user's list.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PriorityItem {
    pub model: String,
    pub model_name: String,
    pub enabled: bool,
}

/// Every model the list may hold, in the default order, with its name: the
/// most recently installed row's.
pub fn known_models(models: &[InstalledModel], echo_enabled: bool) -> Vec<(String, String)> {
    let mut names: HashMap<&str, (&str, &str)> = HashMap::new();
    for m in models {
        let entry = names
            .entry(m.row.model_id.as_str())
            .or_insert((m.row.installed_at.as_str(), m.row.display_name.as_str()));
        if m.row.installed_at.as_str() > entry.0 {
            *entry = (m.row.installed_at.as_str(), m.row.display_name.as_str());
        }
    }
    default_priority(models)
        .into_iter()
        .filter(|id| echo_enabled || id != ECHO_MODEL)
        .map(|id| {
            let name = if id == ECHO_MODEL {
                ECHO_NAME.to_string()
            } else {
                names
                    .get(id.as_str())
                    .map_or_else(|| id.clone(), |(_, n)| n.to_string())
            };
            (id, name)
        })
        .collect()
}

/// `user_id`'s list over `known` (from [`known_models`]), in order,
/// disabled models included. Stored rows for other models stay hidden.
pub fn user_priority(conn: &Connection, user_id: &str, known: &[(String, String)]) -> Result<Vec<PriorityItem>> {
    let stored: Vec<(String, bool)> = stored_rows(conn, user_id)?
        .into_iter()
        .filter(|(model, _)| known.iter().any(|(id, _)| id == model))
        .collect();
    let defaults: Vec<String> = known.iter().map(|(id, _)| id.clone()).collect();
    Ok(merge(&defaults, stored)
        .into_iter()
        .map(|(model, enabled)| PriorityItem {
            model_name: known
                .iter()
                .find(|(id, _)| *id == model)
                .map(|(_, name)| name.clone())
                .unwrap_or_default(),
            model,
            enabled,
        })
        .collect())
}

/// Every stored row, in order.
fn stored_rows(conn: &Connection, user_id: &str) -> Result<Vec<(String, bool)>> {
    let mut stmt = conn
        .prepare_cached("SELECT model, enabled FROM user_model_priority WHERE user_id = ?1 ORDER BY position, model")?;
    let rows = stmt
        .query_map([user_id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<Vec<(String, bool)>>>()?;
    Ok(rows)
}

/// The models an Auto job of `user_id`'s may run on, best first: the
/// enabled part of their list.
pub fn enabled_models(list: &[PriorityItem]) -> Vec<String> {
    list.iter().filter(|i| i.enabled).map(|i| i.model.clone()).collect()
}

/// Replaces `user_id`'s rows with `list`, in one transaction. Rows for
/// models outside `known` (hidden: not on any of their clients now) are
/// kept, back at their old positions, so a model that returns keeps its place.
pub fn save_priority(
    conn: &mut Connection,
    user_id: &str,
    list: &[(String, bool)],
    known: &HashSet<String>,
) -> Result<()> {
    let tx = conn.transaction()?;
    let hidden: Vec<(usize, String, bool)> = stored_rows(&tx, user_id)?
        .into_iter()
        .enumerate()
        .filter(|(_, (model, _))| !known.contains(model) && !list.iter().any(|(m, _)| m == model))
        .map(|(position, (model, enabled))| (position, model, enabled))
        .collect();
    let mut all: Vec<(String, bool)> = list.to_vec();
    for (position, model, enabled) in hidden {
        all.insert(position.min(all.len()), (model, enabled));
    }
    tx.execute("DELETE FROM user_model_priority WHERE user_id = ?1", [user_id])?;
    for (position, (model, enabled)) in all.iter().enumerate() {
        tx.execute(
            "INSERT INTO user_model_priority (user_id, model, position, enabled) VALUES (?1, ?2, ?3, ?4)",
            (user_id, model, position as i64, enabled),
        )?;
    }
    tx.commit()?;
    Ok(())
}

/// Back to the defaults.
pub fn reset_priority(conn: &Connection, user_id: &str) -> Result<()> {
    conn.execute("DELETE FROM user_model_priority WHERE user_id = ?1", [user_id])?;
    Ok(())
}

// ---------------- the API ----------------

/// One model in the list, as the dashboard sees it.
#[derive(Debug, Clone, Serialize)]
pub struct PriorityView {
    pub model: String,
    pub model_name: String,
    pub enabled: bool,
    /// At least one connected client in the user's pool offers it.
    pub offered: bool,
    /// One of those clients could take it right now.
    pub free: bool,
    /// The best fit among connected pool clients that have it.
    pub best_fit: Option<FitLevel>,
}

/// What's installed on the clients `user` can Pool, offline ones included.
async fn pool_models(state: &AppState, user: &User) -> ApiResult<Vec<InstalledModel>> {
    let clients = reachable(state, user).await?;
    Ok(state
        .installed
        .on_clients(clients.iter().filter(|c| c.can_pool).map(|c| c.client_id.as_str())))
}

/// The user's list with what their pool offers right now.
pub async fn priority_view(state: &AppState, user: &User) -> ApiResult<Vec<PriorityView>> {
    let list = load(state, user).await?;
    let clients = reachable(state, user).await?;
    let availability = pool_availability(state, &clients);
    let connected: HashSet<&str> = clients
        .iter()
        .filter(|c| c.can_pool && c.connected)
        .map(|c| c.client_id.as_str())
        .collect();
    let installed = state.installed.on_clients(connected.iter().copied());
    let inference = &state.settings.client.inference;
    let mut best: HashMap<&str, FitLevel> = HashMap::new();
    for m in &installed {
        let Some(fit) = super::installed_fit(&state.live, inference, m) else {
            continue;
        };
        best.entry(m.row.model_id.as_str())
            .and_modify(|b| {
                if fit.level.rank() < b.rank() {
                    *b = fit.level;
                }
            })
            .or_insert(fit.level);
    }
    Ok(list
        .into_iter()
        .map(|item| {
            let here = availability.get(&item.model).copied().unwrap_or_default();
            PriorityView {
                offered: here.clients > 0,
                free: here.free_clients > 0,
                best_fit: best.get(item.model.as_str()).copied(),
                model: item.model,
                model_name: item.model_name,
                enabled: item.enabled,
            }
        })
        .collect())
}

/// `user`'s list, from what's installed in their pool and the database.
pub async fn load(state: &AppState, user: &User) -> ApiResult<Vec<PriorityItem>> {
    let models = pool_models(state, user).await?;
    let known = known_models(&models, state.settings.client.inference.echo_model_enabled);
    let user_id = user.id.clone();
    Ok(state.db.call(move |c| user_priority(c, &user_id, &known)).await?)
}

/// `GET /api/me/model-priority`: `[{ model, model_name, enabled, offered, free, best_fit }]`, in order.
pub async fn get_priority(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
) -> ApiResult<Json<Vec<PriorityView>>> {
    Ok(Json(priority_view(&state, &user).await?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PriorityEntry {
    model: String,
    enabled: bool,
}

/// `PUT /api/me/model-priority`: `[{ model, enabled }]`, in order. Replaces
/// the user's list; models left out keep their default position.
/// Answers with the list as `GET` does.
pub async fn put_priority(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    ApiJson(body): ApiJson<Vec<PriorityEntry>>,
) -> ApiResult<Json<Vec<PriorityView>>> {
    let models = pool_models(&state, &user).await?;
    let known = known_models(&models, state.settings.client.inference.echo_model_enabled);
    let mut seen = HashSet::new();
    for entry in &body {
        if !known.iter().any(|(id, _)| *id == entry.model) {
            return Err(ApiError::bad_request(format!("There's no model {:?}.", entry.model)));
        }
        if !seen.insert(entry.model.as_str()) {
            return Err(ApiError::bad_request(format!("{:?} is listed twice.", entry.model)));
        }
    }
    let list: Vec<(String, bool)> = body.into_iter().map(|e| (e.model, e.enabled)).collect();
    let user_id = user.id.clone();
    let known: HashSet<String> = known.into_iter().map(|(id, _)| id).collect();
    state
        .db
        .call(move |c| save_priority(c, &user_id, &list, &known))
        .await?;
    Ok(Json(priority_view(&state, &user).await?))
}

/// `DELETE /api/me/model-priority`: back to the defaults. Answers with the
/// list as `GET` does.
pub async fn delete_priority(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
) -> ApiResult<Json<Vec<PriorityView>>> {
    let user_id = user.id.clone();
    state.db.call(move |c| reset_priority(c, &user_id)).await?;
    Ok(Json(priority_view(&state, &user).await?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::installed::ClientModelRow;
    use crate::models::test_models;

    fn installed(id: &str, parameters: Option<&str>, quantization: Option<&str>, size: u64) -> InstalledModel {
        InstalledModel {
            row: ClientModelRow {
                client_id: "c".into(),
                model_id: id.into(),
                display_name: format!("{id} name"),
                repo: None,
                file: None,
                revision: None,
                sha256: None,
                size_bytes: size,
                parameters: parameters.map(Into::into),
                parameter_count: None,
                quantization: quantization.map(Into::into),
                context_length: None,
                installed_by: None,
                installed_at: "2026-01-01T00:00:00Z".into(),
                last_seen_at: None,
            },
            arch: None,
        }
    }

    #[test]
    fn the_defaults_go_by_size_then_bits_then_id() {
        let models = vec![
            installed("tiny-unknown", None, None, 1),
            installed("small-q4", Some("0.5B"), Some("Q4_K_M"), 300_000_000),
            installed("big-q4", Some("7B"), Some("Q4_K_M"), 4_000_000_000),
            installed("small-q8", Some("0.5B"), Some("Q8_0"), 530_000_000),
            installed("other-unknown", None, Some("Q8_0"), 1),
            installed("big-q4-again", Some("7B"), Some("Q4_0"), 4_000_000_000),
            installed("small-unsized", Some("0.5B"), None, 0),
        ];
        assert_eq!(
            default_priority(&models),
            vec![
                // Same size and bits: by id.
                "big-q4",
                "big-q4-again",
                "small-q8",
                "small-q4",
                "small-unsized",
                // No size: after every sized one, then by bits.
                "other-unknown",
                "tiny-unknown",
                "echo",
            ]
        );
    }

    #[test]
    fn computed_bits_order_two_7b_models() {
        // Both say "7B", but one file is bigger: more bits per weight.
        let mut q6 = installed("b-q6", Some("7B"), None, 6_000_000_000);
        let q4 = installed("a-q4", Some("7B"), None, 4_000_000_000);
        assert_eq!(default_priority(&[q4.clone(), q6.clone()]), ["b-q6", "a-q4", "echo"]);
        // Header facts beat the "7B" label.
        q6.arch = Some(crate::hub::gguf::tests::qwen7b_arch());
        assert!(q6.bits_per_weight().unwrap() > q4.bits_per_weight().unwrap());
    }

    #[test]
    fn the_test_models_put_the_7b_first_and_echo_last() {
        let models: Vec<InstalledModel> = test_models::all()
            .iter()
            .map(|t| InstalledModel {
                arch: Some(t.arch.clone()),
                ..installed(
                    &t.spec.id,
                    t.spec.meta.parameters.as_deref(),
                    None,
                    t.spec.source.size_bytes,
                )
            })
            .collect();
        assert_eq!(
            default_priority(&models),
            vec!["qwen2.5-7b-instruct-q4_k_m", "qwen2.5-0.5b-instruct-q4_k_m", "echo"]
        );
    }

    #[test]
    fn rows_that_disagree_use_the_one_with_facts_then_the_newest() {
        let old = installed("m", Some("1B"), None, 1);
        let mut new = installed("m", Some("2B"), None, 1);
        new.row.installed_at = "2026-02-01T00:00:00Z".into();
        new.row.display_name = "newer name".into();
        let known = known_models(&[old.clone(), new.clone()], false);
        assert_eq!(known, vec![("m".to_string(), "newer name".to_string())]);
        assert_eq!(
            by_model(&[old.clone(), new.clone()])[0].row.parameters.as_deref(),
            Some("2B")
        );
        let with_facts = InstalledModel {
            arch: Some(crate::hub::gguf::tests::qwen7b_arch()),
            ..old
        };
        assert!(by_model(&[with_facts, new])[0].arch.is_some());
    }

    #[test]
    fn models_the_user_never_ordered_take_their_default_place() {
        let defaults: Vec<String> = ["a", "b", "c", "echo"].map(String::from).to_vec();
        let owned =
            |list: &[(&str, bool)]| -> Vec<(String, bool)> { list.iter().map(|(m, e)| (m.to_string(), *e)).collect() };
        assert_eq!(
            merge(&defaults, vec![]),
            owned(&[("a", true), ("b", true), ("c", true), ("echo", true)])
        );
        // Reordered and one switched off; "b" is new to them.
        assert_eq!(
            merge(&defaults, owned(&[("echo", false), ("c", true), ("a", true)])),
            owned(&[("echo", false), ("b", true), ("c", true), ("a", true)])
        );
    }

    #[test]
    fn the_stored_list_round_trips_hides_and_resets() {
        let db = crate::db::tests::memory_db();
        let alice = crate::db::tests::add_user(&db, "alice", "user");
        let both = vec![
            installed("small", Some("0.5B"), None, 1),
            installed("big", Some("7B"), None, 1),
        ];
        db.blocking(|c| {
            let ids = |list: Vec<PriorityItem>| -> Vec<(String, bool)> {
                list.into_iter().map(|i| (i.model, i.enabled)).collect()
            };
            let pairs = |list: &[(&str, bool)]| -> Vec<(String, bool)> {
                list.iter().map(|(m, e)| (m.to_string(), *e)).collect()
            };
            let known = known_models(&both, true);
            let known_ids: HashSet<String> = known.iter().map(|(id, _)| id.clone()).collect();
            assert_eq!(
                ids(user_priority(c, &alice, &known)?),
                pairs(&[("big", true), ("small", true), ("echo", true)])
            );
            assert_eq!(
                ids(user_priority(c, &alice, &known_models(&both, false))?),
                pairs(&[("big", true), ("small", true)]),
                "echo only while it's on"
            );
            save_priority(c, &alice, &pairs(&[("echo", true), ("small", false)]), &known_ids)?;
            let list = user_priority(c, &alice, &known)?;
            // "big" was left out: it keeps its default place, first.
            assert_eq!(list[0].model_name, "big name");
            assert_eq!(list[1].model_name, ECHO_NAME);
            assert_eq!(
                ids(list.clone()),
                pairs(&[("big", true), ("echo", true), ("small", false)])
            );
            assert_eq!(enabled_models(&list), vec!["big", "echo"]);

            // "small" leaves every client: hidden, and a save keeps its row.
            let only_big = known_models(&both[1..], true);
            let only_big_ids: HashSet<String> = only_big.iter().map(|(id, _)| id.clone()).collect();
            assert_eq!(
                ids(user_priority(c, &alice, &only_big)?),
                pairs(&[("big", true), ("echo", true)])
            );
            save_priority(c, &alice, &pairs(&[("echo", true), ("big", true)]), &only_big_ids)?;
            // It comes back where it was, switched off as it was.
            assert_eq!(
                ids(user_priority(c, &alice, &known)?),
                pairs(&[("echo", true), ("small", false), ("big", true)])
            );

            reset_priority(c, &alice)?;
            assert_eq!(
                ids(user_priority(c, &alice, &known)?),
                pairs(&[("big", true), ("small", true), ("echo", true)])
            );
            Ok(())
        })
        .unwrap();
    }
}
