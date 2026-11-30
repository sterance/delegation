//! Models on clients, from the dashboard's side: each client's inventory,
//! where its models came from, and the commands that change it.
//!
//! There's no server-wide list of models. Models are installed per client from the
//! Hugging Face Hub (`crate::hub`): the browser names a repo and a file, and
//! the server resolves the commit, SHA-256 and size and sends the client a
//! pull, which the client verifies. The two test models
//! (`test_models`) install the same way without a Hub lookup. A model exists
//! in Delegation only because it's on a client; `installed` records where
//! each one came from.
//!
//! Installing, deleting, configuring models and choosing the runtime
//! variant need **Manage** on the client; seeing what it has needs
//! **View** (so future borrowers will see models they can Use but not
//! manage them).

pub mod commands;
pub mod fit;
pub mod ids;
pub mod installed;
pub mod priority;
pub mod test_models;

use crate::access::{self, ClientAction};
use crate::auth::CurrentUser;
use crate::clients::require;
use crate::http::{ApiError, ApiJson, ApiResult};
use crate::hub::{self, describe};
use crate::{log, AppState};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use commands::{CancelError, CommandKind, NewCommand, TrackedCommand, TrackedState};
use installed::ClientModelRow;
use protocol::{
    valid_model_id, Backend, Inventory, LocalModel, ModelCommandKind, ModelMeta, ModelSettings, ModelSource, ModelSpec,
    ModelState, RuntimeInfo, Storage,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashSet;

/// Where an installed model came from, when the server knows.
#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct ModelOrigin {
    pub repo: String,
    pub file: Option<String>,
    pub revision: Option<String>,
}

/// A model on the card: the client's report, plus its origin.
#[derive(Serialize)]
pub struct CardModel {
    #[serde(flatten)]
    model: LocalModel,
    source: Option<ModelOrigin>,
}

#[derive(Serialize)]
pub struct ClientModels {
    client_id: String,
    connected: bool,
    can_manage: bool,
    /// Empty until the client has reported, and while it's disconnected.
    models: Vec<CardModel>,
    storage: Option<Storage>,
    runtimes: Vec<RuntimeInfo>,
    /// Recent and running commands, newest first.
    commands: Vec<TrackedCommand>,
}

/// The models a client offers, minus `echo` when the server has it off.
pub fn shown_models(state: &AppState, models: &[LocalModel]) -> Vec<LocalModel> {
    let echo_on = state.settings.client.inference.echo_model_enabled;
    models
        .iter()
        .filter(|m| echo_on || m.backend != Backend::Echo)
        .cloned()
        .collect()
}

/// A client's new inventory: stored, and `client_models` brought into line
/// with it (keeping rows of models still being pulled). Fit tiers for the
/// client are recomputed on the next placement.
pub fn on_inventory(state: &AppState, client_id: &str, conn_id: u64, inventory: Inventory) {
    let pulling: HashSet<String> = state
        .model_commands
        .active_pulls()
        .remove(client_id)
        .unwrap_or_default()
        .into_iter()
        .map(|c| c.model_id)
        .collect();
    state.installed.sync_inventory(client_id, &inventory, &pulling);
    state.replies.scheduler().forget_fit(client_id);
    state.live.set_inventory(client_id, conn_id, inventory);
}

/// A command reached a final state: a delete that worked removes its row.
pub fn on_command_finished(state: &AppState, command: &TrackedCommand) {
    if command.kind == CommandKind::Delete && command.state == TrackedState::Done {
        state.installed.remove(&command.client_id, &command.model_id);
    }
}

/// The fit of an installed model on its (connected) client. The context is
/// the model's setting, else what it was installed with, else
/// `INFERENCE_DEFAULT_CONTEXT`, as the client does it.
pub fn installed_fit(
    live: &crate::live::Live,
    inference: &protocol::InferenceSettings,
    model: &installed::InstalledModel,
) -> Option<fit::Fit> {
    let client_id = &model.row.client_id;
    let machine = live.machine(client_id, inference)?;
    let settings = live
        .sender(client_id)
        .and_then(|c| c.model(&model.row.model_id).map(|m| m.settings))
        .unwrap_or_default();
    let context = settings
        .context_length
        .or(model.row.context_length)
        .unwrap_or(inference.default_context);
    Some(fit::estimate(
        &fit::ModelFacts {
            size_bytes: model.row.size_bytes,
            context,
            arch: model.arch.as_ref(),
            gpu_layers: settings.gpu_layers,
        },
        &machine,
    ))
}

/// `GET /api/clients/:id/models` (View).
pub async fn client_models(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path(client_id): Path<String>,
) -> ApiResult<Json<ClientModels>> {
    let row = require(&state, &user, &client_id, ClientAction::View).await?;
    let can_manage = access::client_access(&user, &row).is_some_and(|a| access::allows(a, ClientAction::Manage));
    let connected = state.live.sender(&client_id).is_some();
    let inventory = state.live.inventory(&client_id);
    let models = inventory
        .as_ref()
        .map(|i| shown_models(&state, &i.models))
        .unwrap_or_default()
        .into_iter()
        .map(|model| {
            let source = state.installed.get(&client_id, &model.id).and_then(|m| {
                Some(ModelOrigin {
                    repo: m.row.repo?,
                    file: m.row.file,
                    revision: m.row.revision,
                })
            });
            CardModel { model, source }
        })
        .collect();
    Ok(Json(ClientModels {
        connected,
        can_manage,
        models,
        storage: inventory.as_ref().map(|i| i.storage),
        runtimes: inventory.as_ref().map(|i| i.runtimes.clone()).unwrap_or_default(),
        commands: state.model_commands.for_client(&client_id),
        client_id,
    }))
}

/// `{ repo, file, revision? }` or `{ test_model }`. `catalog_id` is only
/// accepted to say it's gone.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstallBody {
    repo: Option<String>,
    file: Option<String>,
    revision: Option<String>,
    test_model: Option<String>,
    catalog_id: Option<serde_json::Value>,
}

/// 202 with the command, or 409 with it if it failed at once (offline).
fn sent(command: TrackedCommand) -> Response {
    if command.state == TrackedState::Failed {
        let error = command.error.clone().unwrap_or_else(|| "The command failed.".into());
        return (
            StatusCode::CONFLICT,
            Json(json!({ "error": error, "command": command })),
        )
            .into_response();
    }
    (StatusCode::ACCEPTED, Json(command)).into_response()
}

/// A spec ready to send, and where it came from.
struct Resolved {
    spec: ModelSpec,
    repo: String,
    file: String,
    revision: Option<String>,
    parameter_count: Option<u64>,
}

/// A test model, straight from `test-models.json`: no Hub call.
fn resolve_test_model(state: &AppState, id: &str) -> ApiResult<Resolved> {
    if !state.settings.test_models_enabled {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "Test models are turned off on this server.",
        ));
    }
    let test = test_models::by_id(id)
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, format!("There's no test model {id:?}.")))?;
    Ok(Resolved {
        spec: test.spec.clone(),
        repo: test.repo.clone(),
        file: test.file.clone(),
        revision: None,
        parameter_count: test.arch.parameter_count,
    })
}

/// A Hub file, pinned to a commit, with its SHA-256 and size from the Hub.
async fn resolve_hub_file(state: &AppState, repo: &str, file: &str, revision: Option<&str>) -> ApiResult<Resolved> {
    let info = state.hub.repo(repo).await?;
    let canonical = info.meta.id.clone();
    let revision = revision.unwrap_or(&info.revision).to_string();
    let files = if revision == info.revision {
        std::sync::Arc::new(info.files.clone())
    } else {
        state.hub.tree(&canonical, &revision).await.map_err(|e| match e {
            hub::HubError::NotFound => ApiError::bad_request(format!("{canonical} has no commit {revision}.")),
            e => ApiError::from(e),
        })?
    };
    let entry = files
        .iter()
        .find(|f| f.path == file)
        .ok_or_else(|| ApiError::bad_request(format!("{canonical} has no file {file:?} at that commit.")))?;
    let meta = &info.meta;
    let arch = state.installed.arch_for(&canonical, &revision);
    let native = arch.as_ref().and_then(|a| a.context_length).or(meta.native_context());
    let context = describe::install_context(native, state.settings.hub.default_context);
    let eligible = describe::eligibility(
        &canonical,
        entry,
        &state.settings.hub,
        context,
        state.settings.client.inference.max_tokens,
    )
    .map_err(ApiError::bad_request)?;
    let parameter_count = meta.parameter_count().or(arch.as_ref().and_then(|a| a.parameter_count));
    let spec = ModelSpec {
        id: eligible.model_id,
        display_name: describe::display_name(meta, file, eligible.quantization.as_deref()),
        backend: Backend::LlamaCpp,
        source: ModelSource {
            url: format!("https://huggingface.co/{canonical}/resolve/{revision}/{file}"),
            sha256: eligible.sha256,
            size_bytes: entry.size,
        },
        context_length: Some(context),
        meta: ModelMeta {
            family: arch
                .as_ref()
                .map(|a| a.architecture.clone())
                .or_else(|| meta.architecture().map(str::to_string)),
            parameters: parameter_count.map(describe::format_params),
            quantization: eligible.quantization,
        },
        min_runtime_version: None,
    };
    Ok(Resolved {
        spec,
        repo: canonical,
        file: file.to_string(),
        revision: Some(revision),
        parameter_count,
    })
}

/// `POST /api/clients/:id/models` (Manage): `{ "repo", "file", "revision"? }`
/// installs a Hugging Face file; `{ "test_model": id }` a test model. Sends
/// a pull.
pub async fn install(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path(client_id): Path<String>,
    ApiJson(body): ApiJson<InstallBody>,
) -> ApiResult<Response> {
    if body.catalog_id.is_some() {
        return Err(ApiError::bad_request(
            "Models are installed from Hugging Face: send repo and file.",
        ));
    }
    // Everything checked before any upstream call.
    let hub_file = match (&body.test_model, &body.repo, &body.file) {
        (Some(_), None, None) if body.revision.is_none() => None,
        (Some(_), ..) => return Err(ApiError::bad_request("Send a test model or a repo and file, not both.")),
        (None, Some(repo), Some(file)) => {
            if !hub::valid_repo(repo) {
                return Err(ApiError::bad_request("That isn't a repository name."));
            }
            if !hub::valid_file(file) {
                return Err(ApiError::bad_request("That isn't a .gguf file name."));
            }
            if body.revision.as_deref().is_some_and(|r| !hub::valid_revision(r)) {
                return Err(ApiError::bad_request("A revision is a 40-digit commit SHA."));
            }
            Some((repo.clone(), file.clone()))
        }
        _ => return Err(ApiError::bad_request("Send repo and file.")),
    };
    require(&state, &user, &client_id, ClientAction::Manage).await?;
    let resolved = match (&hub_file, &body.test_model) {
        (None, Some(id)) => resolve_test_model(&state, id)?,
        (Some((repo, file)), _) => {
            state.hub.check_user(&user.id)?;
            resolve_hub_file(&state, repo, file, body.revision.as_deref()).await?
        }
        (None, None) => unreachable!("checked above"),
    };
    let spec = resolved.spec;
    let problems = installed::validate_spec(&spec, state.settings.client.inference.max_tokens);
    if !problems.is_empty() {
        return Err(ApiError::bad_request(format!(
            "{} can't be installed: {}",
            spec.display_name,
            problems.join("; ")
        )));
    }
    let present = state
        .live
        .inventory(&client_id)
        .and_then(|i| i.models.iter().find(|m| m.id == spec.id).map(|m| m.state));
    if present.is_some_and(|s| s != ModelState::Failed) {
        return Err(ApiError::conflict("Already on this client."));
    }
    let row = ClientModelRow {
        client_id: client_id.clone(),
        model_id: spec.id.clone(),
        display_name: spec.display_name.clone(),
        repo: Some(resolved.repo.clone()),
        file: Some(resolved.file.clone()),
        revision: resolved.revision.clone(),
        sha256: Some(spec.source.sha256.clone()),
        size_bytes: spec.source.size_bytes,
        parameters: spec.meta.parameters.clone(),
        parameter_count: resolved.parameter_count,
        quantization: spec.meta.quantization.clone(),
        context_length: spec.context_length,
        installed_by: Some(user.id.clone()),
        installed_at: crate::db::now_ts(),
        last_seen_at: None,
    };
    // Before the pull goes out, so its first inventory finds the row.
    state.installed.record_install(row);
    state.replies.scheduler().forget_fit(&client_id);
    let command = state.model_commands.send(
        &state.live,
        NewCommand {
            client_id: &client_id,
            kind: CommandKind::Pull,
            model_id: &spec.id,
            model_name: &spec.display_name,
            requested_by: &user.username,
            command: ModelCommandKind::Pull { model: spec.clone() },
        },
    );
    if command.state == TrackedState::Failed {
        // It couldn't even be sent (offline): nothing is coming.
        state.installed.remove(&client_id, &spec.id);
    } else {
        let pinned = match &resolved.revision {
            Some(rev) => format!("@{}", &rev[..7]),
            None => " (test model)".into(),
        };
        log(format!(
            "[models] {} installing {}/{}{pinned} on {client_id} as {}",
            user.username, resolved.repo, resolved.file, spec.id
        ));
    }
    Ok(sent(command))
}

/// `DELETE /api/clients/:id/models/:model_id` (Manage).
pub async fn delete_model(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path((client_id, model_id)): Path<(String, String)>,
) -> ApiResult<Response> {
    require(&state, &user, &client_id, ClientAction::Manage).await?;
    if !valid_model_id(&model_id) {
        return Err(ApiError::bad_request("That isn't a valid model id."));
    }
    let known = state
        .live
        .inventory(&client_id)
        .and_then(|i| i.models.iter().find(|m| m.id == model_id).cloned());
    if known.as_ref().is_some_and(|m| m.backend == Backend::Echo) {
        return Err(ApiError::bad_request(
            "The echo model is built in and can't be deleted.",
        ));
    }
    let name = known.map_or_else(|| model_id.clone(), |m| m.display_name);
    let command = state.model_commands.send(
        &state.live,
        NewCommand {
            client_id: &client_id,
            kind: CommandKind::Delete,
            model_id: &model_id,
            model_name: &name,
            requested_by: &user.username,
            command: ModelCommandKind::Delete {
                model_id: model_id.clone(),
            },
        },
    );
    Ok(sent(command))
}

/// `POST /api/clients/:id/model-commands/:command_id/cancel` (Manage): stops a pull.
pub async fn cancel_command(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path((client_id, command_id)): Path<(String, String)>,
) -> ApiResult<Response> {
    require(&state, &user, &client_id, ClientAction::Manage).await?;
    match state.model_commands.cancel(&state.live, &client_id, &command_id) {
        Ok(command) => {
            crate::log(format!(
                "[models] {} cancelled {command_id} on {client_id}",
                user.username
            ));
            Ok((StatusCode::ACCEPTED, Json(command)).into_response())
        }
        Err(CancelError::NotFound) => Err(ApiError::not_found()),
        Err(CancelError::NotCancellable) => Err(ApiError::conflict("Only downloads in progress can be cancelled.")),
        Err(CancelError::Offline) => Err(ApiError::conflict("The client is offline.")),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeBody {
    variant: String,
}

/// A variant name as the protocol uses them ("auto", "cpu", "cuda-12", …).
fn plausible_variant(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 32
        && v.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// `POST /api/clients/:id/runtime` (Manage): `{ "variant": "auto" | "cpu" | … }`
/// sends `select_runtime`. The client checks it's a variant it has pinned.
pub async fn select_runtime(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path(client_id): Path<String>,
    ApiJson(body): ApiJson<RuntimeBody>,
) -> ApiResult<Response> {
    require(&state, &user, &client_id, ClientAction::Manage).await?;
    if !plausible_variant(&body.variant) {
        return Err(ApiError::bad_request("That isn't a runtime variant."));
    }
    let name = if body.variant == "auto" {
        "llama.cpp: automatic".to_string()
    } else {
        format!("llama.cpp: {}", body.variant)
    };
    let command = state.model_commands.send(
        &state.live,
        NewCommand {
            client_id: &client_id,
            kind: CommandKind::SelectRuntime,
            model_id: "",
            model_name: &name,
            requested_by: &user.username,
            command: ModelCommandKind::SelectRuntime { variant: body.variant },
        },
    );
    Ok(sent(command))
}

/// The settings body: like `ModelSettings`, but nothing else is accepted.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingsBody {
    #[serde(default)]
    gpu_layers: protocol::GpuLayers,
    #[serde(default)]
    context_length: Option<u32>,
}

/// `PUT /api/clients/:id/models/:model_id/settings` (Manage): the model's
/// settings, `{ "gpu_layers": "auto" | "off" | "all" | n, "context_length": n | null }`,
/// sent as `configure`. The client stores them and applies them on the next load.
pub async fn configure_model(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path((client_id, model_id)): Path<(String, String)>,
    ApiJson(body): ApiJson<SettingsBody>,
) -> ApiResult<Response> {
    let settings = ModelSettings {
        gpu_layers: body.gpu_layers,
        context_length: body.context_length,
    };
    require(&state, &user, &client_id, ClientAction::Manage).await?;
    if !valid_model_id(&model_id) {
        return Err(ApiError::bad_request("That isn't a valid model id."));
    }
    if let Some(why) = settings.problem() {
        return Err(ApiError::bad_request(why));
    }
    let known = state
        .live
        .inventory(&client_id)
        .and_then(|i| i.models.iter().find(|m| m.id == model_id).cloned());
    if known.as_ref().is_some_and(|m| m.backend == Backend::Echo) {
        return Err(ApiError::bad_request("The echo model has no settings."));
    }
    let name = known.map_or_else(|| model_id.clone(), |m| m.display_name);
    let command = state.model_commands.send(
        &state.live,
        NewCommand {
            client_id: &client_id,
            kind: CommandKind::Configure,
            model_id: &model_id,
            model_name: &name,
            requested_by: &user.username,
            command: ModelCommandKind::Configure {
                model_id: model_id.clone(),
                settings,
            },
        },
    );
    Ok(sent(command))
}
