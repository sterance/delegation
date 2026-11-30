//! The Install dialog's routes: the test models, Hub search, and one
//! repository's files, each for one client (View).

use super::describe::{self, SizeBucket};
use super::{valid_repo, RepoMeta, SortKey, UpstreamQuery};
use crate::access::ClientAction;
use crate::auth::CurrentUser;
use crate::clients::require;
use crate::http::{ApiError, ApiResult};
use crate::models::fit::{self, Fit, FitLevel, Machine, ModelFacts};
use crate::models::test_models;
use crate::AppState;
use axum::{
    extract::{Path, Query, State},
    Json,
};
use base64::Engine as _;
use protocol::GpuLayers;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;

/// Results a search page aims for before it stops fetching.
const PAGE_TARGET: usize = 20;
/// Upstream pages one request may read.
const UPSTREAM_PAGES: usize = 3;
const MAX_QUERY_CHARS: usize = 100;
const MAX_CURSOR_BYTES: usize = 1_024;

fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / (1u64 << 30) as f64)
}

/// The fit of `size` bytes on a client, if it's connected.
pub fn fit_on(
    machine: Option<&Machine>,
    size_bytes: u64,
    context: u32,
    arch: Option<&super::gguf::ArchInfo>,
    gpu_layers: GpuLayers,
) -> Option<Fit> {
    machine.map(|m| {
        fit::estimate(
            &ModelFacts {
                size_bytes,
                context,
                arch,
                gpu_layers,
            },
            m,
        )
    })
}

/// "Needs 6.1 GiB free; 3.2 GiB free" when the client's disk reserve would be broken.
fn blocked(fit: Option<&Fit>, machine: Option<&Machine>, size: u64) -> Option<String> {
    let (fit, machine) = (fit?, machine?);
    fit.disk_short_by_bytes?;
    Some(format!(
        "Needs {} free; {} free",
        gib(size + machine.disk_reserve_bytes),
        gib(machine.disk_free_bytes.unwrap_or(0))
    ))
}

#[derive(Deserialize)]
pub struct ClientQuery {
    client: Option<String>,
}

fn client_param(client: Option<String>) -> ApiResult<String> {
    client
        .filter(|c| !c.is_empty() && c.len() <= 64)
        .ok_or_else(|| ApiError::bad_request("Name the client: ?client=…"))
}

// ---------------- test models ----------------

#[derive(Serialize)]
pub struct TestModelView {
    model_id: String,
    display_name: String,
    repo: String,
    parameters: Option<String>,
    quantization: Option<String>,
    size_bytes: u64,
    fit: Option<Fit>,
    blocked: Option<String>,
}

/// `GET /api/test-models?client=…` (View): both test models, or `[]` while
/// `INFERENCE_TEST_MODELS` is off.
pub async fn test_models(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Query(q): Query<ClientQuery>,
) -> ApiResult<Json<Vec<TestModelView>>> {
    let client_id = client_param(q.client)?;
    require(&state, &user, &client_id, ClientAction::View).await?;
    if !state.settings.test_models_enabled {
        return Ok(Json(Vec::new()));
    }
    let inference = &state.settings.client.inference;
    let machine = state.live.machine(&client_id, inference);
    Ok(Json(
        test_models::all()
            .iter()
            .map(|t| {
                let size = t.spec.source.size_bytes;
                let context = t.spec.context_length.unwrap_or(inference.default_context);
                let fit = fit_on(machine.as_ref(), size, context, Some(&t.arch), GpuLayers::Auto);
                TestModelView {
                    model_id: t.spec.id.clone(),
                    display_name: t.spec.display_name.clone(),
                    repo: t.repo.clone(),
                    parameters: t.spec.meta.parameters.clone(),
                    quantization: t.spec.meta.quantization.clone(),
                    size_bytes: size,
                    blocked: blocked(fit.as_ref(), machine.as_ref(), size),
                    fit,
                }
            })
            .collect(),
    ))
}

// ---------------- search ----------------

#[derive(Deserialize)]
pub struct SearchQuery {
    #[serde(default)]
    q: String,
    sort: Option<String>,
    size: Option<String>,
    publishers: Option<String>,
    fit: Option<String>,
    client: Option<String>,
    cursor: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FitFilter {
    Any,
    Gpu,
    Runs,
}

#[derive(Serialize)]
pub struct EstimatedFit {
    level: FitLevel,
    /// The quantisation the estimate assumes.
    assumes: &'static str,
    need_bytes: u64,
    rough: bool,
}

#[derive(Serialize)]
pub struct HubRepo {
    repo: String,
    author: String,
    parameter_count: Option<u64>,
    parameters: Option<String>,
    architecture: Option<String>,
    context_length: Option<u32>,
    downloads: u64,
    likes: u64,
    last_modified: Option<String>,
    created_at: Option<String>,
    license: Option<String>,
    trusted: bool,
    /// Ids from this repo the client has.
    installed_here: Vec<String>,
    estimated_fit: Option<EstimatedFit>,
}

#[derive(Serialize)]
pub struct SearchPage {
    results: Vec<HubRepo>,
    next_cursor: Option<String>,
    /// Upstream results looked at.
    scanned: usize,
    shown: usize,
}

#[derive(Serialize, Deserialize)]
struct Cursor {
    /// The first 16 hex digits of SHA-256(the normalised query).
    k: String,
    /// The Hub's cursor.
    c: String,
}

/// The parts of a query a cursor belongs to (not the client: a cursor
/// carries over when only the client changes).
fn query_key(q: &str, sort: SortKey, sizes: &[SizeBucket], trusted_only: bool, fit: FitFilter) -> String {
    let mut sizes: Vec<&str> = sizes.iter().map(|s| s.as_str()).collect();
    sizes.sort_unstable();
    let normalised = format!(
        "{}\n{}\n{}\n{}\n{:?}",
        q.trim().to_lowercase(),
        sort.as_str(),
        sizes.join(","),
        trusted_only,
        fit
    );
    Sha256::digest(normalised.as_bytes())
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn encode_cursor(k: &str, hf: &str) -> String {
    let json = serde_json::to_vec(&Cursor {
        k: k.to_string(),
        c: hf.to_string(),
    })
    .unwrap_or_default();
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json)
}

fn decode_cursor(raw: &str, k: &str) -> ApiResult<String> {
    let bad = || ApiError::bad_request("That cursor doesn't belong to this search.");
    if raw.len() > MAX_CURSOR_BYTES {
        return Err(bad());
    }
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(raw.trim_end_matches('='))
        .map_err(|_| bad())?;
    let cursor: Cursor = serde_json::from_slice(&bytes).map_err(|_| bad())?;
    if cursor.k != k || cursor.c.is_empty() {
        return Err(bad());
    }
    Ok(cursor.c)
}

/// The context a repo's files would be installed with.
fn repo_context(state: &AppState, meta: &RepoMeta) -> u32 {
    describe::install_context(meta.native_context(), state.settings.hub.default_context)
}

/// `GET /api/hub/models` (View on `client`): GGUF repos, filtered on the
/// server, at least 20 a page where three upstream pages allow.
pub async fn search(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Query(query): Query<SearchQuery>,
) -> ApiResult<Json<SearchPage>> {
    let q = query.q.trim().to_string();
    if q.chars().count() > MAX_QUERY_CHARS || q.chars().any(char::is_control) {
        return Err(ApiError::bad_request(format!(
            "Search for at most {MAX_QUERY_CHARS} characters."
        )));
    }
    let sort = match query.sort.as_deref() {
        None | Some("") => SortKey::Downloads,
        Some(s) => SortKey::parse(s).ok_or_else(|| ApiError::bad_request(format!("Unknown sort {s:?}.")))?,
    };
    let mut sizes = Vec::new();
    for part in query.size.as_deref().unwrap_or("").split(',').filter(|p| !p.is_empty()) {
        let bucket = SizeBucket::parse(part).ok_or_else(|| ApiError::bad_request(format!("Unknown size {part:?}.")))?;
        if !sizes.contains(&bucket) {
            sizes.push(bucket);
        }
    }
    let trusted_only = match query.publishers.as_deref() {
        None | Some("") | Some("trusted") => true,
        Some("all") => false,
        Some(other) => return Err(ApiError::bad_request(format!("Unknown publishers {other:?}."))),
    };
    let fit_filter = match query.fit.as_deref() {
        None | Some("") | Some("any") => FitFilter::Any,
        Some("gpu") => FitFilter::Gpu,
        Some("runs") => FitFilter::Runs,
        Some(other) => return Err(ApiError::bad_request(format!("Unknown fit {other:?}."))),
    };
    let client_id = client_param(query.client)?;
    let key = query_key(&q, sort, &sizes, trusted_only, fit_filter);
    let mut hf_cursor = match query.cursor.as_deref().filter(|c| !c.is_empty()) {
        Some(raw) => Some(decode_cursor(raw, &key)?),
        None => None,
    };
    state.hub.check_user(&user.id)?;
    require(&state, &user, &client_id, ClientAction::View).await?;

    let machine = state.live.machine(&client_id, &state.settings.client.inference);
    let here: Vec<(String, String)> = state
        .installed
        .for_client(&client_id)
        .into_iter()
        .filter_map(|m| Some((m.row.repo?.to_ascii_lowercase(), m.row.model_id)))
        .collect();
    let settings = &state.settings.hub;
    let mut results = Vec::new();
    let mut scanned = 0;
    let mut next = None;
    for _ in 0..UPSTREAM_PAGES {
        let page = state
            .hub
            .search(UpstreamQuery {
                search: q.clone(),
                sort,
                cursor: hf_cursor.clone(),
            })
            .await?;
        scanned += page.repos.len();
        for meta in &page.repos {
            if !meta.is_public() || !valid_repo(&meta.id) {
                continue;
            }
            let trusted = settings.trusted(meta.owner());
            if trusted_only && !trusted {
                continue;
            }
            let params = meta.parameter_count();
            if !sizes.is_empty() && !params.is_some_and(|p| sizes.iter().any(|b| b.contains(p))) {
                continue;
            }
            let context = repo_context(&state, meta);
            let estimated = params.and_then(|p| {
                let size = (p as f64 * describe::TYPICAL_BITS / 8.0) as u64;
                fit_on(machine.as_ref(), size, context, None, GpuLayers::Auto)
            });
            let level = estimated.as_ref().map(|f| f.level);
            let passes = match (fit_filter, level) {
                (FitFilter::Any, _) | (_, None) => true,
                (FitFilter::Gpu, Some(l)) => l == FitLevel::Gpu,
                (FitFilter::Runs, Some(l)) => l != FitLevel::TooBig,
            };
            if !passes {
                continue;
            }
            let lower = meta.id.to_ascii_lowercase();
            results.push(HubRepo {
                repo: meta.id.clone(),
                author: meta.owner().to_string(),
                parameter_count: params,
                parameters: params.map(describe::format_params),
                architecture: meta.architecture().map(str::to_string),
                context_length: meta.native_context(),
                downloads: meta.downloads,
                likes: meta.likes,
                last_modified: meta.last_modified.clone(),
                created_at: meta.created_at.clone(),
                license: meta.license().map(str::to_string),
                trusted,
                installed_here: here
                    .iter()
                    .filter(|(repo, _)| *repo == lower)
                    .map(|(_, id)| id.clone())
                    .collect(),
                estimated_fit: estimated.map(|f| EstimatedFit {
                    level: f.level,
                    assumes: "Q4_K_M",
                    need_bytes: f.need_bytes,
                    rough: f.rough,
                }),
            });
        }
        next = page.next_cursor.clone();
        if results.len() >= PAGE_TARGET || next.is_none() {
            break;
        }
        hf_cursor = next.clone();
    }
    let shown = results.len();
    Ok(Json(SearchPage {
        results,
        next_cursor: next.map(|c| encode_cursor(&key, &c)),
        scanned,
        shown,
    }))
}

// ---------------- one repository's files ----------------

#[derive(Serialize)]
pub struct HubFile {
    model_id: String,
    file: String,
    display_name: String,
    size_bytes: u64,
    quantization: Option<String>,
    bits_per_weight: Option<f64>,
    /// Other clients in the caller's pool that have this model.
    on_other_clients: usize,
    recommended: bool,
    fit: Option<Fit>,
    blocked: Option<String>,
}

#[derive(Serialize)]
pub struct Skipped {
    file: String,
    reason: &'static str,
}

#[derive(Serialize)]
pub struct RepoFiles {
    repo: String,
    revision: String,
    parameters: Option<String>,
    architecture: Option<String>,
    native_context: Option<u32>,
    context: u32,
    license: Option<String>,
    /// The GGUF header was read: KV cache sizes are exact.
    arch_known: bool,
    files: Vec<HubFile>,
    skipped: Vec<Skipped>,
}

/// The facts for a repo commit: cached, or read from its smallest file now.
async fn arch_for(
    state: &AppState,
    repo: &str,
    revision: &str,
    smallest: Option<&str>,
) -> Option<super::gguf::ArchInfo> {
    if let Some(arch) = state.installed.arch_for(repo, revision) {
        return Some(arch);
    }
    match state.hub.header(repo, revision, smallest?).await {
        Ok(arch) => {
            state.installed.set_arch(repo, revision, arch.clone());
            Some(arch)
        }
        Err(e) => {
            crate::log(format!("[hub] couldn't read {repo}'s header: {e}"));
            None
        }
    }
}

/// `GET /api/hub/models/{owner}/{name}/files?client=…` (View).
pub async fn repo_files(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path((owner, name)): Path<(String, String)>,
    Query(q): Query<ClientQuery>,
) -> ApiResult<Json<RepoFiles>> {
    let repo = format!("{owner}/{name}");
    if !valid_repo(&repo) {
        return Err(ApiError::bad_request("That isn't a repository name."));
    }
    let client_id = client_param(q.client)?;
    state.hub.check_user(&user.id)?;
    require(&state, &user, &client_id, ClientAction::View).await?;
    let info = state.hub.repo(&repo).await?;
    let meta = &info.meta;
    let canonical = meta.id.clone();
    let inference = &state.settings.client.inference;
    let max_tokens = inference.max_tokens;

    // Before the header is read, the repo's own context; after, the header's.
    let first_context = repo_context(&state, meta);
    let smallest = describe::gguf_files(&info.files)
        .filter(|f| describe::eligibility(&canonical, f, &state.settings.hub, first_context, max_tokens).is_ok())
        .min_by_key(|f| f.size)
        .map(|f| f.path.clone());
    let arch = arch_for(&state, &canonical, &info.revision, smallest.as_deref()).await;
    let native = arch.as_ref().and_then(|a| a.context_length).or(meta.native_context());
    let context = describe::install_context(native, state.settings.hub.default_context);
    let params = meta.parameter_count().or(arch.as_ref().and_then(|a| a.parameter_count));

    let machine = state.live.machine(&client_id, inference);
    let local = state.live.inventory(&client_id);
    // Other clients the caller can Pool, and what they have.
    let clients = crate::chat::reachable(&state, &user).await?;
    let others: Vec<&str> = clients
        .iter()
        .filter(|c| c.can_pool && c.client_id != client_id)
        .map(|c| c.client_id.as_str())
        .collect();
    let elsewhere = state.installed.on_clients(others.iter().copied());

    let mut files = Vec::new();
    let mut skipped = Vec::new();
    for f in describe::gguf_files(&info.files) {
        match describe::eligibility(&canonical, f, &state.settings.hub, context, max_tokens) {
            Err(reason) => skipped.push(Skipped {
                file: f.path.clone(),
                reason,
            }),
            Ok(e) => {
                let gpu_layers = local
                    .as_ref()
                    .and_then(|i| i.models.iter().find(|m| m.id == e.model_id))
                    .map_or(GpuLayers::Auto, |m| m.settings.gpu_layers);
                let fit = fit_on(machine.as_ref(), f.size, context, arch.as_ref(), gpu_layers);
                let mut on_other: HashSet<&str> = HashSet::new();
                for m in &elsewhere {
                    if m.row.model_id == e.model_id {
                        on_other.insert(m.row.client_id.as_str());
                    }
                }
                files.push(HubFile {
                    display_name: describe::display_name(meta, &f.path, e.quantization.as_deref()),
                    bits_per_weight: describe::bits_per_weight(f.size, params).map(|b| (b * 100.0).round() / 100.0),
                    blocked: blocked(fit.as_ref(), machine.as_ref(), f.size),
                    model_id: e.model_id,
                    file: f.path.clone(),
                    size_bytes: f.size,
                    quantization: e.quantization,
                    on_other_clients: on_other.len(),
                    recommended: false,
                    fit,
                });
            }
        }
    }
    if machine.is_some() {
        let levels: Vec<(Option<f64>, FitLevel)> = files
            .iter()
            .map(|f| (f.bits_per_weight, f.fit.as_ref().map_or(FitLevel::Unknown, |x| x.level)))
            .collect();
        if let Some(i) = describe::recommended(&levels) {
            files[i].recommended = true;
        }
    }
    Ok(Json(RepoFiles {
        repo: canonical,
        revision: info.revision.clone(),
        parameters: params.map(describe::format_params),
        architecture: arch
            .as_ref()
            .map(|a| a.architecture.clone())
            .or_else(|| meta.architecture().map(str::to_string)),
        native_context: native,
        context,
        license: meta.license().map(str::to_string),
        arch_known: arch.is_some(),
        files,
        skipped,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursors_belong_to_their_query() {
        let k = query_key("Qwen ", SortKey::Downloads, &[SizeBucket::Lt3], true, FitFilter::Any);
        assert_eq!(
            k,
            query_key(" qwen", SortKey::Downloads, &[SizeBucket::Lt3], true, FitFilter::Any)
        );
        let raw = encode_cursor(&k, "eyJhIjoxfQ");
        assert_eq!(decode_cursor(&raw, &k).unwrap(), "eyJhIjoxfQ");
        let other = query_key("llama", SortKey::Downloads, &[], true, FitFilter::Any);
        assert!(decode_cursor(&raw, &other).is_err());
        assert!(decode_cursor("not base64!", &k).is_err());
        assert!(decode_cursor(&"A".repeat(2_000), &k).is_err());
    }
}
