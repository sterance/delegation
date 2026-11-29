//! Each user's Auto priority list: which models an Auto job may run on, most
//! capable first, and which of them are switched off.
//!
//! The list holds every catalog entry, plus `echo` while it's enabled, even
//! models none of the user's clients has right now, so the order survives a
//! client going offline. It's stored as `user_model_priority` rows; no rows
//! means the defaults ([`default_priority`]), and a model the user has never
//! ordered (a new catalog entry) is slotted in at its default position,
//! enabled.
//!
//! An Auto job takes a snapshot of the enabled models at submit, so editing
//! the list never changes a job that's already queued.

use super::catalog::Catalog;
use crate::auth::CurrentUser;
use crate::chat::{pool_availability, reachable};
use crate::http::{ApiError, ApiJson, ApiResult};
use crate::AppState;
use anyhow::Result;
use axum::{extract::State, Json};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::HashSet;

/// The built-in test model's id and name, as clients report it.
pub const ECHO_MODEL: &str = "echo";
pub const ECHO_NAME: &str = "Echo (test model)";

/// A parameter count such as "7B", "0.5B", "135M" or "8x7B", in parameters.
fn parameters(text: &str) -> Option<f64> {
    let text = text.trim().to_ascii_uppercase();
    let (experts, size) = match text.split_once('X') {
        Some((n, rest)) => (n.trim().parse::<f64>().ok()?, rest.trim().to_string()),
        None => (1.0, text),
    };
    let unit = size.chars().last()?;
    let scale = match unit {
        'K' => 1e3,
        'M' => 1e6,
        'B' => 1e9,
        'T' => 1e12,
        _ => return None,
    };
    let number: f64 = size[..size.len() - 1].trim().parse().ok()?;
    (number.is_finite() && number > 0.0).then_some(experts * number * scale)
}

/// Bits per weight from a quantization such as "Q8_0", "Q4_K_M", "IQ3_XS",
/// "F16" or "BF16".
fn quantization_bits(text: &str) -> Option<u32> {
    let text = text.trim().to_ascii_uppercase();
    let rest = ["IQ", "Q", "BF", "FP", "F"]
        .iter()
        .find_map(|prefix| text.strip_prefix(prefix))?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok().filter(|bits| *bits > 0)
}

/// Known before unknown, then larger first.
fn descending<T: PartialOrd>(a: Option<T>, b: Option<T>) -> Ordering {
    match (a, b) {
        (Some(a), Some(b)) => b.partial_cmp(&a).unwrap_or(Ordering::Equal),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

/// The default order, until the Hugging Face catalog replaces it: parameter
/// count, largest first; then quantization bits, most first (Q8 before Q4);
/// then catalog order. Models without a parameter count come after those
/// with one, and `echo` is always last (callers drop it while it's off).
pub fn default_priority(catalog: &Catalog) -> Vec<String> {
    let mut entries: Vec<_> = catalog
        .list()
        .into_iter()
        .filter(|e| e.id != ECHO_MODEL)
        .map(|e| {
            let params = e.meta.parameters.as_deref().and_then(parameters);
            let bits = e.meta.quantization.as_deref().and_then(quantization_bits);
            (e.id, params, bits)
        })
        .collect();
    // Stable, so ties keep catalog order.
    entries.sort_by(|(_, a_params, a_bits), (_, b_params, b_bits)| {
        descending(*a_params, *b_params).then(descending(*a_bits, *b_bits))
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

/// Every model the list may hold, in the default order, with its name.
fn known_models(catalog: &Catalog, echo_enabled: bool) -> Vec<(String, String)> {
    let names = catalog.list();
    default_priority(catalog)
        .into_iter()
        .filter(|id| echo_enabled || id != ECHO_MODEL)
        .map(|id| {
            let name = if id == ECHO_MODEL {
                ECHO_NAME.to_string()
            } else {
                names
                    .iter()
                    .find(|e| e.id == id)
                    .map_or_else(|| id.clone(), |e| e.display_name.clone())
            };
            (id, name)
        })
        .collect()
}

/// `user_id`'s list, in order, disabled models included.
pub fn user_priority(
    conn: &Connection,
    user_id: &str,
    catalog: &Catalog,
    echo_enabled: bool,
) -> Result<Vec<PriorityItem>> {
    let known = known_models(catalog, echo_enabled);
    let mut stmt = conn
        .prepare_cached("SELECT model, enabled FROM user_model_priority WHERE user_id = ?1 ORDER BY position, model")?;
    let stored: Vec<(String, bool)> = stmt
        .query_map([user_id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<Vec<(String, bool)>>>()?
        .into_iter()
        // A model that has left the catalog (or echo, while it's off).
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

/// The models an Auto job of `user_id`'s may run on, best first: the
/// enabled part of their list.
pub fn enabled_models(list: &[PriorityItem]) -> Vec<String> {
    list.iter().filter(|i| i.enabled).map(|i| i.model.clone()).collect()
}

/// Replaces `user_id`'s rows with `list`, in one transaction.
pub fn save_priority(conn: &mut Connection, user_id: &str, list: &[(String, bool)]) -> Result<()> {
    let tx = conn.transaction()?;
    tx.execute("DELETE FROM user_model_priority WHERE user_id = ?1", [user_id])?;
    for (position, (model, enabled)) in list.iter().enumerate() {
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
}

/// The user's list with what their pool offers right now.
pub async fn priority_view(state: &AppState, user: &crate::auth::User) -> ApiResult<Vec<PriorityView>> {
    let list = load(state, &user.id).await?;
    let clients = reachable(state, user).await?;
    let availability = pool_availability(state, &clients);
    Ok(list
        .into_iter()
        .map(|item| {
            let here = availability.get(&item.model).copied().unwrap_or_default();
            PriorityView {
                offered: here.clients > 0,
                free: here.free_clients > 0,
                model: item.model,
                model_name: item.model_name,
                enabled: item.enabled,
            }
        })
        .collect())
}

/// `user_id`'s list, from the database.
pub async fn load(state: &AppState, user_id: &str) -> ApiResult<Vec<PriorityItem>> {
    let (catalog, echo_enabled) = (
        state.catalog.clone(),
        state.settings.client.inference.echo_model_enabled,
    );
    let user_id = user_id.to_string();
    Ok(state
        .db
        .call(move |c| user_priority(c, &user_id, &catalog, echo_enabled))
        .await?)
}

/// `GET /api/me/model-priority`: `[{ model, model_name, enabled, offered, free }]`, in order.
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
/// the user's list; catalog models left out keep their default position.
/// Answers with the list as `GET` does.
pub async fn put_priority(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    ApiJson(body): ApiJson<Vec<PriorityEntry>>,
) -> ApiResult<Json<Vec<PriorityView>>> {
    let known = known_models(&state.catalog, state.settings.client.inference.echo_model_enabled);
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
    state.db.call(move |c| save_priority(c, &user_id, &list)).await?;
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
    use protocol::{Backend, ModelMeta, ModelSource, ModelSpec};

    fn spec(id: &str, parameters: Option<&str>, quantization: Option<&str>) -> ModelSpec {
        ModelSpec {
            id: id.into(),
            display_name: format!("{id} name"),
            backend: Backend::LlamaCpp,
            source: ModelSource {
                url: "https://example.invalid/m.gguf".into(),
                sha256: "0".repeat(64),
                size_bytes: 1,
            },
            context_length: None,
            meta: ModelMeta {
                family: None,
                parameters: parameters.map(Into::into),
                quantization: quantization.map(Into::into),
            },
            min_runtime_version: None,
        }
    }

    #[test]
    fn sizes_and_quantizations_parse() {
        assert_eq!(parameters("7B"), Some(7e9));
        assert_eq!(parameters("0.5b"), Some(0.5e9));
        assert_eq!(parameters("135M"), Some(135e6));
        assert_eq!(parameters("8x7B"), Some(56e9));
        for bad in ["", "B", "seven", "7", "-1B"] {
            assert_eq!(parameters(bad), None, "{bad:?}");
        }
        assert_eq!(quantization_bits("Q8_0"), Some(8));
        assert_eq!(quantization_bits("Q4_K_M"), Some(4));
        assert_eq!(quantization_bits("iq3_xs"), Some(3));
        assert_eq!(quantization_bits("F16"), Some(16));
        assert_eq!(quantization_bits("BF16"), Some(16));
        assert_eq!(quantization_bits("gptq"), None);
    }

    #[test]
    fn the_defaults_go_by_size_then_quantization_then_catalog_order() {
        let catalog = Catalog::from_entries(vec![
            spec("tiny-unknown", None, None),
            spec("small-q4", Some("0.5B"), Some("Q4_K_M")),
            spec("big-q4", Some("7B"), Some("Q4_K_M")),
            spec("small-q8", Some("0.5B"), Some("Q8_0")),
            spec("other-unknown", None, Some("Q8_0")),
            spec("big-q4-again", Some("7B"), Some("Q4_0")),
            spec("small-unquantized", Some("0.5B"), None),
        ]);
        assert_eq!(
            default_priority(&catalog),
            vec![
                "big-q4",
                "big-q4-again",
                "small-q8",
                "small-q4",
                "small-unquantized",
                // No size: after every sized one, then by bits.
                "other-unknown",
                "tiny-unknown",
                "echo",
            ]
        );
    }

    #[test]
    fn todays_catalog_puts_the_7b_model_first_and_echo_last() {
        let catalog = Catalog::from_entries(vec![
            // The test model has no meta.
            spec("qwen2.5-0.5b-instruct-q4_k_m", None, None),
            spec("qwen2.5-7b-instruct-q4_k_m", Some("7B"), Some("Q4_K_M")),
        ]);
        assert_eq!(
            default_priority(&catalog),
            vec!["qwen2.5-7b-instruct-q4_k_m", "qwen2.5-0.5b-instruct-q4_k_m", "echo"]
        );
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
    fn the_stored_list_round_trips_and_resets() {
        let db = crate::db::tests::memory_db();
        let alice = crate::db::tests::add_user(&db, "alice", "user");
        let catalog = Catalog::from_entries(vec![spec("small", Some("0.5B"), None), spec("big", Some("7B"), None)]);
        db.blocking(|c| {
            let ids = |list: Vec<PriorityItem>| -> Vec<(String, bool)> {
                list.into_iter().map(|i| (i.model, i.enabled)).collect()
            };
            let pairs = |list: &[(&str, bool)]| -> Vec<(String, bool)> {
                list.iter().map(|(m, e)| (m.to_string(), *e)).collect()
            };
            assert_eq!(
                ids(user_priority(c, &alice, &catalog, true)?),
                pairs(&[("big", true), ("small", true), ("echo", true)])
            );
            assert_eq!(
                ids(user_priority(c, &alice, &catalog, false)?),
                pairs(&[("big", true), ("small", true)]),
                "echo only while it's on"
            );
            save_priority(c, &alice, &pairs(&[("echo", true), ("small", false)]))?;
            let list = user_priority(c, &alice, &catalog, true)?;
            // "big" was left out: it keeps its default place, first.
            assert_eq!(list[0].model_name, "big name");
            assert_eq!(list[1].model_name, ECHO_NAME);
            assert_eq!(
                ids(list.clone()),
                pairs(&[("big", true), ("echo", true), ("small", false)])
            );
            assert_eq!(enabled_models(&list), vec!["big", "echo"]);
            save_priority(c, &alice, &pairs(&[("small", true), ("echo", false)]))?;
            assert_eq!(
                ids(user_priority(c, &alice, &catalog, true)?),
                pairs(&[("big", true), ("small", true), ("echo", false)])
            );
            reset_priority(c, &alice)?;
            assert_eq!(
                ids(user_priority(c, &alice, &catalog, true)?),
                pairs(&[("big", true), ("small", true), ("echo", true)])
            );
            Ok(())
        })
        .unwrap();
    }
}
