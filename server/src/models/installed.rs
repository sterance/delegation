//! What each client has installed, and where it came from: the
//! `client_models` table, and the in-memory copy everything reads.
//!
//! The client's inventory decides whether a model is there; a row adds what
//! the inventory doesn't say (the Hub repo, file, commit and SHA-256, the
//! parameter count, who installed it), so the server can size it for fit,
//! name it while the client is offline, and keep it in its owner's Auto
//! list. A row is written before a pull is sent, created from an inventory
//! for models that predate this table ("unknown origin"), and removed when
//! an inventory stops listing the model (unless a pull of it is still
//! running) or a delete succeeds.
//!
//! Reads never touch the database: the map is loaded at startup and changed
//! in step with the table, whose writes go through one ordered queue.
//!
//! GGUF header facts (`hf_repo_arch`, per repo commit) live here too. A
//! background task fetches them for rows that have a repo but no facts yet,
//! one at a time; the two test models never need fetching, their shape is
//! in `test-models.json`.

use super::test_models;
use crate::db::{self, Db};
use crate::hub::gguf::ArchInfo;
use crate::{debug, log, AppState};
use anyhow::Result;
use protocol::models::MIN_CONTEXT;
use protocol::{valid_model_id, Backend, Inventory, ModelSpec, ModelState};
use rusqlite::Connection;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::{mpsc, oneshot, Notify};

/// One `client_models` row.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ClientModelRow {
    pub client_id: String,
    pub model_id: String,
    pub display_name: String,
    /// None: unknown origin (installed before this table, or from a
    /// `MODEL_CATALOG_PATH` file).
    pub repo: Option<String>,
    pub file: Option<String>,
    /// The 40-hex commit it was pinned to. None for test-model installs
    /// (`resolve/main`) and unknown origins.
    pub revision: Option<String>,
    pub sha256: Option<String>,
    pub size_bytes: u64,
    /// e.g. "7.6B".
    pub parameters: Option<String>,
    pub parameter_count: Option<u64>,
    /// e.g. "Q4_K_M".
    pub quantization: Option<String>,
    /// What the pull asked for.
    pub context_length: Option<u32>,
    pub installed_by: Option<String>,
    pub installed_at: String,
    /// The last inventory that listed it.
    pub last_seen_at: Option<String>,
}

/// A row, with the model's shape when it's known.
#[derive(Debug, Clone, PartialEq)]
pub struct InstalledModel {
    pub row: ClientModelRow,
    pub arch: Option<ArchInfo>,
}

impl InstalledModel {
    /// From the header, else the row, else parsed from `parameters`.
    pub fn parameter_count(&self) -> Option<u64> {
        self.arch
            .as_ref()
            .and_then(|a| a.parameter_count)
            .or(self.row.parameter_count)
            .or_else(|| self.row.parameters.as_deref().and_then(parameters).map(|p| p as u64))
            .filter(|n| *n > 0)
    }

    /// `size × 8 / parameter_count`.
    pub fn bits_per_weight(&self) -> Option<f64> {
        let params = self.parameter_count()?;
        Some(self.row.size_bytes as f64 * 8.0 / params as f64)
    }

    /// Bits per weight, computed, else parsed from the quantization name.
    pub fn bits_for_ordering(&self) -> Option<f64> {
        self.bits_per_weight().or_else(|| {
            self.row
                .quantization
                .as_deref()
                .and_then(quantization_bits)
                .map(f64::from)
        })
    }
}

/// A parameter count such as "7B", "0.5B", "135M" or "8x7B", in parameters.
pub fn parameters(text: &str) -> Option<f64> {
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
pub fn quantization_bits(text: &str) -> Option<u32> {
    let text = text.trim().to_ascii_uppercase();
    let rest = ["IQ", "TQ", "Q", "BF", "FP", "F"]
        .iter()
        .find_map(|prefix| text.strip_prefix(prefix))?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok().filter(|bits| *bits > 0)
}

/// What's wrong with a spec before it's sent to a client (the checks the
/// server's old model file had). `max_tokens` 0 skips the context-vs-reply check.
pub fn validate_spec(spec: &ModelSpec, max_tokens: u32) -> Vec<String> {
    let mut errors = Vec::new();
    if !valid_model_id(&spec.id) {
        errors.push("id must be lowercase letters, digits, '.', '_' and '-'".to_string());
    }
    if spec.display_name.is_empty() || spec.display_name.chars().count() > 200 {
        errors.push("name must be 1 to 200 characters".into());
    }
    let url = &spec.source.url;
    if !url.starts_with("https://") || url.len() <= "https://".len() || url.contains(char::is_whitespace) {
        errors.push("url must be an https:// URL".into());
    }
    let sha = &spec.source.sha256;
    if sha.len() != 64 || !sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        errors.push("sha256 must be 64 lowercase hex digits".into());
    }
    if spec.source.size_bytes == 0 {
        errors.push("size_bytes must be at least 1".into());
    }
    let context = spec.context_length.unwrap_or(4_096);
    if !(MIN_CONTEXT..=1 << 22).contains(&context) {
        errors.push(format!("context must be between {MIN_CONTEXT} and {}", 1 << 22));
    } else if max_tokens >= context {
        errors.push(format!(
            "context ({context}) must be more than INFERENCE_MAX_TOKENS ({max_tokens})"
        ));
    }
    if let Some(v) = &spec.min_runtime_version {
        if protocol::LlamaCppVersion::parse(v).is_none() {
            errors.push("min_runtime_version must look like \"b12110\"".into());
        }
    }
    errors
}

// ---------------- the database ----------------

const ROW_COLUMNS: &str = "client_id, model_id, display_name, repo, file, revision, sha256, size_bytes, \
     parameters, parameter_count, quantization, context_length, installed_by, installed_at, last_seen_at";

fn row_from(r: &rusqlite::Row<'_>) -> rusqlite::Result<ClientModelRow> {
    Ok(ClientModelRow {
        client_id: r.get(0)?,
        model_id: r.get(1)?,
        display_name: r.get(2)?,
        repo: r.get(3)?,
        file: r.get(4)?,
        revision: r.get(5)?,
        sha256: r.get(6)?,
        size_bytes: r.get::<_, i64>(7)?.max(0) as u64,
        parameters: r.get(8)?,
        parameter_count: r.get::<_, Option<i64>>(9)?.map(|n| n.max(0) as u64),
        quantization: r.get(10)?,
        context_length: r.get::<_, Option<i64>>(11)?.and_then(|n| u32::try_from(n).ok()),
        installed_by: r.get(12)?,
        installed_at: r.get(13)?,
        last_seen_at: r.get(14)?,
    })
}

pub fn load_rows(conn: &Connection) -> Result<Vec<ClientModelRow>> {
    let mut stmt = conn.prepare(&format!("SELECT {ROW_COLUMNS} FROM client_models"))?;
    let rows = stmt.query_map([], row_from)?.collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

pub fn load_arch(conn: &Connection) -> Result<Vec<(String, String, ArchInfo)>> {
    let mut stmt = conn.prepare(
        "SELECT repo, revision, architecture, parameter_count, block_count, head_count, head_count_kv,
                embedding_length, key_length, value_length, context_length FROM hf_repo_arch",
    )?;
    let u32_of = |v: Option<i64>| v.and_then(|n| u32::try_from(n).ok());
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                ArchInfo {
                    architecture: r.get(2)?,
                    parameter_count: r.get::<_, Option<i64>>(3)?.map(|n| n.max(0) as u64),
                    block_count: u32_of(r.get(4)?).unwrap_or(0),
                    head_count: u32_of(r.get(5)?).unwrap_or(0),
                    head_count_kv: u32_of(r.get(6)?).unwrap_or(0),
                    embedding_length: u32_of(r.get(7)?).unwrap_or(0),
                    key_length: u32_of(r.get(8)?),
                    value_length: u32_of(r.get(9)?),
                    context_length: u32_of(r.get(10)?),
                },
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

fn upsert(conn: &Connection, row: &ClientModelRow) -> Result<()> {
    conn.execute(
        &format!(
            "INSERT OR REPLACE INTO client_models ({ROW_COLUMNS})
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)"
        ),
        rusqlite::params![
            row.client_id,
            row.model_id,
            row.display_name,
            row.repo,
            row.file,
            row.revision,
            row.sha256,
            row.size_bytes as i64,
            row.parameters,
            row.parameter_count.map(|n| n as i64),
            row.quantization,
            row.context_length,
            row.installed_by,
            row.installed_at,
            row.last_seen_at,
        ],
    )?;
    Ok(())
}

/// Header facts nothing refers to any more, older than 30 days.
pub fn delete_stale_arch(conn: &Connection, older_than: &str) -> Result<usize> {
    Ok(conn.execute(
        "DELETE FROM hf_repo_arch
         WHERE fetched_at < ?1
           AND NOT EXISTS (SELECT 1 FROM client_models m
                           WHERE m.repo = hf_repo_arch.repo COLLATE NOCASE AND m.revision = hf_repo_arch.revision)",
        [older_than],
    )?)
}

enum Write {
    Upsert(Box<ClientModelRow>),
    Delete {
        client_id: String,
        model_id: String,
    },
    Seen {
        client_id: String,
        model_ids: Vec<String>,
        at: String,
    },
    Arch {
        repo: String,
        revision: String,
        arch: Box<ArchInfo>,
    },
    Flush(oneshot::Sender<()>),
}

fn apply(conn: &mut Connection, write: &Write) -> Result<()> {
    match write {
        Write::Upsert(row) => upsert(conn, row),
        Write::Delete { client_id, model_id } => {
            conn.execute(
                "DELETE FROM client_models WHERE client_id = ?1 AND model_id = ?2",
                [client_id, model_id],
            )?;
            Ok(())
        }
        Write::Seen {
            client_id,
            model_ids,
            at,
        } => {
            let tx = conn.transaction()?;
            for model_id in model_ids {
                tx.execute(
                    "UPDATE client_models SET last_seen_at = ?3 WHERE client_id = ?1 AND model_id = ?2",
                    [client_id, model_id, at],
                )?;
            }
            tx.commit()?;
            Ok(())
        }
        Write::Arch { repo, revision, arch } => {
            conn.execute(
                "INSERT OR REPLACE INTO hf_repo_arch (repo, revision, architecture, parameter_count, block_count,
                   head_count, head_count_kv, embedding_length, key_length, value_length, context_length, fetched_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                rusqlite::params![
                    repo,
                    revision,
                    arch.architecture,
                    arch.parameter_count.map(|n| n as i64),
                    arch.block_count,
                    arch.head_count,
                    arch.head_count_kv,
                    arch.embedding_length,
                    arch.key_length,
                    arch.value_length,
                    arch.context_length,
                    db::now_ts(),
                ],
            )?;
            Ok(())
        }
        Write::Flush(_) => Ok(()),
    }
}

// ---------------- the in-memory copy ----------------

type ArchKey = (String, String);

fn arch_key(repo: &str, revision: &str) -> ArchKey {
    (repo.to_ascii_lowercase(), revision.to_string())
}

/// Backoff for header fetches that failed: an hour, then daily.
const FIRST_RETRY: Duration = Duration::from_secs(3_600);
const LATER_RETRY: Duration = Duration::from_secs(86_400);

pub struct Installed {
    /// client_id → model_id → model.
    models: RwLock<HashMap<String, HashMap<String, InstalledModel>>>,
    /// `hf_repo_arch`, by (lowercased repo, revision).
    arch: RwLock<HashMap<ArchKey, ArchInfo>>,
    writes: mpsc::UnboundedSender<Write>,
    /// Wakes the header backfill.
    pub backfill: Notify,
    /// Header fetches that failed: when to try again, and how often they have.
    failures: Mutex<HashMap<ArchKey, (Instant, u32)>>,
}

impl Installed {
    /// Loads both tables and starts the writer. Needs a tokio runtime.
    pub fn load(db: &Db) -> Result<Arc<Installed>> {
        let (rows, arch) = db.blocking(|c| Ok((load_rows(c)?, load_arch(c)?)))?;
        let (tx, mut rx) = mpsc::unbounded_channel::<Write>();
        let writer_db = db.clone();
        tokio::spawn(async move {
            while let Some(first) = rx.recv().await {
                let mut batch = vec![first];
                while let Ok(more) = rx.try_recv() {
                    batch.push(more);
                }
                let (flushes, writes): (Vec<Write>, Vec<Write>) =
                    batch.into_iter().partition(|w| matches!(w, Write::Flush(_)));
                if !writes.is_empty() {
                    let result = writer_db
                        .call(move |c| {
                            for w in &writes {
                                if let Err(e) = apply(c, w) {
                                    log(format!("[models] couldn't save an installed model: {e:#}"));
                                }
                            }
                            Ok(())
                        })
                        .await;
                    if let Err(e) = result {
                        log(format!("[models] couldn't save installed models: {e:#}"));
                    }
                }
                for flush in flushes {
                    if let Write::Flush(done) = flush {
                        let _ = done.send(());
                    }
                }
            }
        });
        let installed = Installed {
            models: RwLock::new(HashMap::new()),
            arch: RwLock::new(
                arch.into_iter()
                    .map(|(repo, rev, info)| (arch_key(&repo, &rev), info))
                    .collect(),
            ),
            writes: tx,
            backfill: Notify::new(),
            failures: Mutex::new(HashMap::new()),
        };
        {
            let mut models = installed.models.write().unwrap_or_else(|e| e.into_inner());
            for row in rows {
                let model = installed.with_arch(row);
                models
                    .entry(model.row.client_id.clone())
                    .or_default()
                    .insert(model.row.model_id.clone(), model);
            }
        }
        Ok(Arc::new(installed))
    }

    fn send(&self, write: Write) {
        // Only fails once the writer has stopped, i.e. at shutdown.
        let _ = self.writes.send(write);
    }

    /// Waits until every write queued so far is in the database.
    pub async fn flush(&self) {
        let (tx, rx) = oneshot::channel();
        self.send(Write::Flush(tx));
        let _ = rx.await;
    }

    /// The facts for a row: a test model's from the file, else the Hub's.
    fn with_arch(&self, row: ClientModelRow) -> InstalledModel {
        let arch = test_models::by_id(&row.model_id).map(|t| t.arch.clone()).or_else(|| {
            let (repo, rev) = (row.repo.as_deref()?, row.revision.as_deref()?);
            self.arch_for(repo, rev)
        });
        InstalledModel { row, arch }
    }

    fn write_models(&self) -> std::sync::RwLockWriteGuard<'_, HashMap<String, HashMap<String, InstalledModel>>> {
        self.models.write().unwrap_or_else(|e| e.into_inner())
    }

    fn read_models(&self) -> std::sync::RwLockReadGuard<'_, HashMap<String, HashMap<String, InstalledModel>>> {
        self.models.read().unwrap_or_else(|e| e.into_inner())
    }

    pub fn get(&self, client_id: &str, model_id: &str) -> Option<InstalledModel> {
        self.read_models().get(client_id)?.get(model_id).cloned()
    }

    /// Every model on one client.
    pub fn for_client(&self, client_id: &str) -> Vec<InstalledModel> {
        self.read_models()
            .get(client_id)
            .map(|m| m.values().cloned().collect())
            .unwrap_or_default()
    }

    /// Every model on any of these clients.
    pub fn on_clients<'a>(&self, client_ids: impl IntoIterator<Item = &'a str>) -> Vec<InstalledModel> {
        let models = self.read_models();
        client_ids
            .into_iter()
            .filter_map(|id| models.get(id))
            .flat_map(|m| m.values().cloned())
            .collect()
    }

    /// An install: written before the pull is sent.
    pub fn record_install(&self, row: ClientModelRow) {
        let model = self.with_arch(row);
        self.send(Write::Upsert(Box::new(model.row.clone())));
        let has_repo_without_arch = model.arch.is_none() && model.row.repo.is_some();
        self.write_models()
            .entry(model.row.client_id.clone())
            .or_default()
            .insert(model.row.model_id.clone(), model);
        if has_repo_without_arch {
            self.backfill.notify_one();
        }
    }

    /// A delete command succeeded.
    pub fn remove(&self, client_id: &str, model_id: &str) {
        let removed = self
            .write_models()
            .get_mut(client_id)
            .and_then(|m| m.remove(model_id))
            .is_some();
        if removed {
            self.send(Write::Delete {
                client_id: client_id.into(),
                model_id: model_id.into(),
            });
        }
    }

    /// A `model_inventory`: the rows follow it. Every model listed (other
    /// than echo, and failed ones, whose pull didn't work) gets a row if it
    /// has none, and is marked seen; rows it doesn't list go, unless a pull
    /// of that model is still running (`pulling`), so a failed or cancelled
    /// download clears up and a reinstall in progress doesn't.
    pub fn sync_inventory(&self, client_id: &str, inventory: &Inventory, pulling: &HashSet<String>) {
        let now = db::now_ts();
        let listed: Vec<&protocol::LocalModel> = inventory
            .models
            .iter()
            .filter(|m| m.backend != Backend::Echo && m.state != ModelState::Failed)
            .collect();
        let mut new_rows = Vec::new();
        let mut gone = Vec::new();
        {
            let mut all = self.write_models();
            let mine = all.entry(client_id.to_string()).or_default();
            for m in &listed {
                match mine.get_mut(&m.id) {
                    Some(existing) => existing.row.last_seen_at = Some(now.clone()),
                    None => {
                        let test = test_models::by_id(&m.id);
                        let row = ClientModelRow {
                            client_id: client_id.to_string(),
                            model_id: m.id.clone(),
                            display_name: m.display_name.clone(),
                            repo: test.map(|t| t.repo.clone()),
                            file: test.map(|t| t.file.clone()),
                            revision: None,
                            sha256: test.map(|t| t.spec.source.sha256.clone()),
                            size_bytes: m.size_bytes,
                            parameters: m.meta.parameters.clone(),
                            parameter_count: test.and_then(|t| t.arch.parameter_count),
                            quantization: m.meta.quantization.clone(),
                            context_length: m.context_length.or(test.and_then(|t| t.spec.context_length)),
                            installed_by: None,
                            installed_at: now.clone(),
                            last_seen_at: Some(now.clone()),
                        };
                        let model = self.with_arch(row);
                        new_rows.push(model.row.clone());
                        mine.insert(m.id.clone(), model);
                    }
                }
            }
            mine.retain(|id, _| {
                let keep = listed.iter().any(|m| m.id == *id) || pulling.contains(id);
                if !keep {
                    gone.push(id.clone());
                }
                keep
            });
        }
        for row in new_rows {
            debug(|| format!("[models] {client_id} has {}; recorded it", row.model_id));
            self.send(Write::Upsert(Box::new(row)));
        }
        for model_id in gone {
            debug(|| format!("[models] {client_id} no longer has {model_id}"));
            self.send(Write::Delete {
                client_id: client_id.to_string(),
                model_id,
            });
        }
        self.send(Write::Seen {
            client_id: client_id.to_string(),
            model_ids: listed.iter().map(|m| m.id.clone()).collect(),
            at: now,
        });
        self.backfill.notify_one();
    }

    /// The header facts for a repo commit, if they've been fetched.
    pub fn arch_for(&self, repo: &str, revision: &str) -> Option<ArchInfo> {
        self.arch
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&arch_key(repo, revision))
            .cloned()
    }

    /// New header facts: stored, and given to every row of that commit.
    pub fn set_arch(&self, repo: &str, revision: &str, arch: ArchInfo) {
        let key = arch_key(repo, revision);
        self.arch
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.clone(), arch.clone());
        self.failures.lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
        for model in self.write_models().values_mut().flat_map(|m| m.values_mut()) {
            let row = &model.row;
            if model.arch.is_none()
                && row.revision.as_deref() == Some(revision)
                && row.repo.as_deref().is_some_and(|r| r.eq_ignore_ascii_case(repo))
            {
                model.arch = Some(arch.clone());
            }
        }
        self.send(Write::Arch {
            repo: repo.to_string(),
            revision: revision.to_string(),
            arch: Box::new(arch),
        });
    }

    /// Rows whose header should be fetched now: a repo and revision, no
    /// facts, not a test model, and not backing off. One (repo, revision,
    /// file) per commit.
    pub fn pending_arch(&self, now: Instant) -> Vec<(String, String, String)> {
        let failures = self.failures.lock().unwrap_or_else(|e| e.into_inner());
        let mut seen = HashSet::new();
        let mut pending = Vec::new();
        for model in self.read_models().values().flat_map(|m| m.values()) {
            let row = &model.row;
            let (Some(repo), Some(rev), Some(file)) = (&row.repo, &row.revision, &row.file) else {
                continue;
            };
            if model.arch.is_some() || test_models::by_id(&row.model_id).is_some() {
                continue;
            }
            let key = arch_key(repo, rev);
            if failures.get(&key).is_some_and(|(next, _)| *next > now) || !seen.insert(key) {
                continue;
            }
            pending.push((repo.clone(), rev.clone(), file.clone()));
        }
        pending
    }

    /// A header fetch failed: try again in an hour, then daily.
    pub fn arch_failed(&self, repo: &str, revision: &str, now: Instant) {
        let mut failures = self.failures.lock().unwrap_or_else(|e| e.into_inner());
        let entry = failures.entry(arch_key(repo, revision)).or_insert((now, 0));
        entry.1 += 1;
        entry.0 = now + if entry.1 == 1 { FIRST_RETRY } else { LATER_RETRY };
    }
}

/// The header backfill: at startup, after each inventory and install, and
/// hourly, fetches facts for rows that lack them, one at a time.
pub async fn backfill_loop(state: AppState) {
    let mut hourly = tokio::time::interval(Duration::from_secs(3_600));
    hourly.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        for (repo, revision, file) in state.installed.pending_arch(Instant::now()) {
            match state.hub.header(&repo, &revision, &file).await {
                Ok(arch) => {
                    log(format!(
                        "[models] read {repo}@{} ({}, {} layers)",
                        &revision[..revision.len().min(7)],
                        arch.architecture,
                        arch.block_count
                    ));
                    state.installed.set_arch(&repo, &revision, arch);
                }
                Err(e) => {
                    log(format!(
                        "[models] couldn't read {repo}/{file}'s header, will retry: {e}"
                    ));
                    state.installed.arch_failed(&repo, &revision, Instant::now());
                }
            }
        }
        tokio::select! {
            _ = state.installed.backfill.notified() => {}
            _ = hourly.tick() => {}
        }
    }
}

/// How long unreferenced header facts are kept.
pub const ARCH_KEEP: Duration = Duration::from_secs(30 * 86_400);

/// Deletes header facts nothing refers to and older than [`ARCH_KEEP`].
pub async fn prune_arch(state: &AppState) {
    let cutoff = db::ts(SystemTime::now() - ARCH_KEEP);
    match state.db.call(move |c| delete_stale_arch(c, &cutoff)).await {
        Ok(0) => {}
        Ok(n) => log(format!("[models] removed {n} unused header record(s)")),
        Err(e) => log(format!("[models] couldn't prune header records: {e:#}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(quantization_bits("TQ1_0"), Some(1));
        assert_eq!(quantization_bits("gptq"), None);
    }

    #[test]
    fn specs_are_validated() {
        let mut spec = test_models::all()[0].spec.clone();
        assert!(validate_spec(&spec, 2_048).is_empty());
        assert_eq!(validate_spec(&spec, 4_096).len(), 1, "no room for a prompt");
        spec.source.sha256 = spec.source.sha256.to_uppercase();
        spec.source.url = "http://x/y.gguf".into();
        spec.id = "../x".into();
        spec.source.size_bytes = 0;
        spec.min_runtime_version = Some("12110".into());
        assert_eq!(validate_spec(&spec, 0).len(), 5, "{:?}", validate_spec(&spec, 0));
    }

    fn row(client: &str, model: &str) -> ClientModelRow {
        ClientModelRow {
            client_id: client.into(),
            model_id: model.into(),
            display_name: format!("{model} name"),
            repo: Some("a/b".into()),
            file: Some(format!("{model}.gguf")),
            revision: Some("0".repeat(40)),
            sha256: Some("ab".repeat(32)),
            size_bytes: 4_000_000_000,
            parameters: Some("8B".into()),
            parameter_count: Some(8_000_000_000),
            quantization: Some("Q4_K_M".into()),
            context_length: Some(8_192),
            installed_by: None,
            installed_at: db::now_ts(),
            last_seen_at: None,
        }
    }

    #[tokio::test]
    async fn rows_survive_a_restart_and_follow_inventories() {
        let db = crate::db::tests::memory_db();
        let owner = crate::db::tests::add_user(&db, "alice", "user");
        crate::db::tests::add_client(&db, "c1", &owner);
        let installed = Installed::load(&db).unwrap();
        installed.record_install(row("c1", "hub-model"));
        let pending = installed.pending_arch(Instant::now());
        assert_eq!(pending, vec![("a/b".into(), "0".repeat(40), "hub-model.gguf".into())]);
        installed.arch_failed("a/b", &"0".repeat(40), Instant::now());
        assert!(installed.pending_arch(Instant::now()).is_empty(), "backing off");
        assert_eq!(
            installed
                .pending_arch(Instant::now() + FIRST_RETRY + Duration::from_secs(1))
                .len(),
            1
        );

        // An inventory listing it plus a test model and a model of unknown origin.
        let local = |id: &str, state: ModelState| protocol::LocalModel {
            id: id.into(),
            display_name: format!("{id} model"),
            backend: Backend::LlamaCpp,
            state,
            size_bytes: 10,
            context_length: None,
            meta: Default::default(),
            error: None,
            settings: Default::default(),
            run: None,
        };
        let test_id = test_models::all()[0].spec.id.clone();
        let inventory = Inventory {
            models: vec![
                local("hub-model", ModelState::Available),
                local(&test_id, ModelState::Loaded),
                local("mystery", ModelState::Available),
                local("broken", ModelState::Failed),
            ],
            ..Default::default()
        };
        installed.sync_inventory("c1", &inventory, &HashSet::new());
        let test = installed.get("c1", &test_id).unwrap();
        assert_eq!(test.row.repo.as_deref(), Some("Qwen/Qwen2.5-0.5B-Instruct-GGUF"));
        assert_eq!(test.arch.as_ref().unwrap().block_count, 24, "from test-models.json");
        let mystery = installed.get("c1", "mystery").unwrap();
        assert_eq!((mystery.row.repo.as_ref(), mystery.arch.as_ref()), (None, None));
        assert!(installed.get("c1", "broken").is_none());
        assert_eq!(installed.pending_arch(Instant::now()).len(), 0, "still backing off");

        installed.set_arch("A/B", &"0".repeat(40), crate::hub::gguf::tests::qwen7b_arch());
        assert_eq!(installed.get("c1", "hub-model").unwrap().arch.unwrap().block_count, 28);

        // A restart reads it all back.
        installed.flush().await;
        let again = Installed::load(&db).unwrap();
        let mut ids: Vec<String> = again.for_client("c1").into_iter().map(|m| m.row.model_id).collect();
        ids.sort();
        assert_eq!(ids, vec!["hub-model", "mystery", test_id.as_str()]);
        assert_eq!(again.get("c1", "hub-model").unwrap().arch.unwrap().block_count, 28);
        assert!(again.get("c1", "hub-model").unwrap().row.last_seen_at.is_some());

        // A model the inventory drops goes, unless it's being pulled.
        let fewer = Inventory {
            models: vec![local(&test_id, ModelState::Loaded)],
            ..Default::default()
        };
        again.sync_inventory("c1", &fewer, &HashSet::from(["hub-model".to_string()]));
        assert!(again.get("c1", "hub-model").is_some());
        assert!(again.get("c1", "mystery").is_none());
        again.sync_inventory("c1", &fewer, &HashSet::new());
        assert!(again.get("c1", "hub-model").is_none());
        again.remove("c1", &test_id);
        again.flush().await;
        assert!(Installed::load(&db).unwrap().for_client("c1").is_empty());

        // Unreferenced header facts go after 30 days.
        let future = db::ts(SystemTime::now() + Duration::from_secs(60));
        assert_eq!(db.blocking(|c| delete_stale_arch(c, &future)).unwrap(), 1);
    }

    #[test]
    fn parameter_counts_and_bits_come_from_the_best_source() {
        let mut m = InstalledModel {
            row: row("c", "m"),
            arch: None,
        };
        assert_eq!(m.parameter_count(), Some(8_000_000_000));
        assert_eq!(m.bits_per_weight(), Some(4.0));
        m.row.parameter_count = None;
        m.row.parameters = Some("4B".into());
        assert_eq!(m.bits_per_weight(), Some(8.0));
        m.row.parameters = None;
        assert_eq!(m.bits_per_weight(), None);
        assert_eq!(m.bits_for_ordering(), Some(4.0), "from Q4_K_M");
        m.arch = Some(crate::hub::gguf::tests::qwen7b_arch());
        assert_eq!(m.parameter_count(), Some(7_615_616_512));
    }
}
