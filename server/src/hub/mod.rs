//! The Hugging Face Hub: where models come from.
//!
//! Browsers name a repo and a file; the server looks the rest up here: the
//! commit to pin, each file's SHA-256 and size (the client checks both when
//! it downloads), and the model's shape from the GGUF header. Nothing a
//! browser sends ever becomes a URL by itself: URLs are built only from
//! validated parts ([`valid_repo`], [`valid_file`], [`valid_revision`]).
//!
//! [`HubSource`] is the upstream: [`http::HttpHub`] for real, a fake in
//! tests. [`Hub`] wraps it with what the Pi needs: bounded caches, at most
//! four upstream requests at once with one in flight per key, a pause
//! whenever Hugging Face says to slow down, and a per-user request limit.

pub mod api;
pub mod describe;
pub mod gguf;
pub mod http;

use crate::http::ApiError;
use crate::ratelimit::RateLimiter;
use axum::http::StatusCode;
use gguf::ArchInfo;
use serde::Deserialize;
use std::collections::{HashMap, VecDeque};
use std::hash::Hash;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// ---------------- validation ----------------

fn part_ok(p: &str) -> bool {
    !p.is_empty()
        && p.len() <= 96
        && p != "."
        && p != ".."
        && p.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// `owner/name`: letters, digits, `-`, `_` and `.`, never `.` or `..`.
pub fn valid_repo(repo: &str) -> bool {
    matches!(repo.split_once('/'), Some((owner, name)) if part_ok(owner) && part_ok(name))
}

/// A `.gguf` file at a repository's root: no `/`, `\`, `..`, whitespace or
/// control characters, at most 255 bytes.
pub fn valid_file(file: &str) -> bool {
    crate::models::ids::strip_gguf(file).is_some()
        && file.len() <= 255
        && !file.contains(['/', '\\', '%', '?', '#'])
        && !file.contains("..")
        && !file.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// A 40-digit lowercase commit SHA.
pub fn valid_revision(rev: &str) -> bool {
    rev.len() == 40 && rev.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Percent-encodes everything but unreserved characters.
pub fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

// ---------------- what the Hub answers ----------------

/// How search results are ordered (always descending).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SortKey {
    Downloads,
    Trending,
    Likes,
    Updated,
    Created,
}

impl SortKey {
    pub fn parse(s: &str) -> Option<SortKey> {
        Some(match s {
            "downloads" => SortKey::Downloads,
            "trending" => SortKey::Trending,
            "likes" => SortKey::Likes,
            "updated" => SortKey::Updated,
            "created" => SortKey::Created,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            SortKey::Downloads => "downloads",
            SortKey::Trending => "trending",
            SortKey::Likes => "likes",
            SortKey::Updated => "updated",
            SortKey::Created => "created",
        }
    }

    /// The Hub's `sort=` value.
    pub fn upstream(self) -> &'static str {
        match self {
            SortKey::Downloads => "downloads",
            SortKey::Trending => "trendingScore",
            SortKey::Likes => "likes",
            SortKey::Updated => "lastModified",
            SortKey::Created => "createdAt",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct UpstreamQuery {
    pub search: String,
    pub sort: SortKey,
    /// The Hub's own cursor, from a `Link: rel="next"`.
    pub cursor: Option<String>,
}

/// A repo's `gguf` summary.
#[derive(Deserialize, Debug, Clone, Default, PartialEq)]
#[serde(default)]
pub struct GgufSummary {
    /// Parameters.
    pub total: Option<u64>,
    pub architecture: Option<String>,
    pub context_length: Option<u64>,
}

/// A repository, from search or from its own info. Unversioned upstream:
/// everything defaults, and unknown fields are ignored.
#[derive(Deserialize, Debug, Clone, Default, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct RepoMeta {
    /// The canonical `owner/name`.
    pub id: String,
    pub author: Option<String>,
    /// The commit (repo info only).
    pub sha: Option<String>,
    /// `false`, or "auto" / "manual".
    pub gated: serde_json::Value,
    pub private: bool,
    pub disabled: bool,
    pub downloads: u64,
    pub likes: u64,
    pub last_modified: Option<String>,
    pub created_at: Option<String>,
    pub tags: Vec<String>,
    pub gguf: Option<GgufSummary>,
}

impl RepoMeta {
    /// Not gated, private or disabled.
    pub fn is_public(&self) -> bool {
        matches!(self.gated, serde_json::Value::Bool(false) | serde_json::Value::Null)
            && !self.private
            && !self.disabled
    }

    pub fn owner(&self) -> &str {
        self.author
            .as_deref()
            .unwrap_or_else(|| self.id.split_once('/').map_or("", |(o, _)| o))
    }

    pub fn name(&self) -> &str {
        self.id.split_once('/').map_or(&self.id, |(_, n)| n)
    }

    pub fn license(&self) -> Option<&str> {
        self.tags.iter().find_map(|t| t.strip_prefix("license:"))
    }

    /// The owner of the model this one was made from (`base_model:owner/name`).
    pub fn base_model_owner(&self) -> Option<&str> {
        self.tags
            .iter()
            .filter_map(|t| t.strip_prefix("base_model:"))
            .find(|rest| !rest.contains(':'))
            .and_then(|repo| repo.split_once('/'))
            .map(|(owner, _)| owner)
    }

    pub fn parameter_count(&self) -> Option<u64> {
        self.gguf.as_ref()?.total.filter(|n| *n > 0)
    }

    pub fn architecture(&self) -> Option<&str> {
        self.gguf.as_ref()?.architecture.as_deref()
    }

    pub fn native_context(&self) -> Option<u32> {
        self.gguf
            .as_ref()?
            .context_length
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| *n > 0)
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct UpstreamPage {
    pub repos: Vec<RepoMeta>,
    pub next_cursor: Option<String>,
}

/// One file at a repository's root.
#[derive(Debug, Clone, PartialEq)]
pub struct TreeFile {
    pub path: String,
    pub size: u64,
    /// The LFS object id: the file's SHA-256.
    pub lfs_oid: Option<String>,
}

/// A repository's info and its root files at `meta.sha`.
#[derive(Debug, Clone, PartialEq)]
pub struct RepoInfo {
    pub meta: RepoMeta,
    pub revision: String,
    pub files: Vec<TreeFile>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HubError {
    /// No such repository (or file).
    NotFound,
    /// Gated, private or disabled.
    NotPublic,
    /// 429/503 upstream, or still pausing after one.
    RateLimited(Duration),
    /// Couldn't connect, or timed out.
    Unreachable(Duration),
    /// An answer this build doesn't understand (the Hub's API changed).
    Upstream(String),
}

impl std::fmt::Display for HubError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HubError::NotFound => write!(f, "not found"),
            HubError::NotPublic => write!(f, "not publicly downloadable"),
            HubError::RateLimited(d) => write!(f, "rate-limited for {} s", d.as_secs()),
            HubError::Unreachable(_) => write!(f, "unreachable"),
            HubError::Upstream(e) => write!(f, "{e}"),
        }
    }
}

impl From<HubError> for ApiError {
    fn from(e: HubError) -> ApiError {
        match e {
            HubError::NotFound | HubError::NotPublic => {
                ApiError::new(StatusCode::NOT_FOUND, "This repository isn't publicly downloadable.")
            }
            HubError::RateLimited(d) => ApiError::unavailable(
                d,
                format!(
                    "Hugging Face is rate-limiting this server. Try again in {} s.",
                    d.as_secs().max(1)
                ),
            ),
            HubError::Unreachable(d) => ApiError::unavailable(
                d,
                format!("Couldn't reach Hugging Face. Try again in {} s.", d.as_secs().max(1)),
            ),
            HubError::Upstream(e) => ApiError::new(StatusCode::BAD_GATEWAY, format!("Hugging Face answered {e}")),
        }
    }
}

/// The upstream. Blocking: [`Hub`] runs it on the blocking pool.
pub trait HubSource: Send + Sync {
    fn search(&self, q: &UpstreamQuery) -> Result<UpstreamPage, HubError>;
    /// Info, plus the tree at its `sha`.
    fn repo(&self, repo: &str) -> Result<RepoInfo, HubError>;
    fn tree(&self, repo: &str, revision: &str) -> Result<Vec<TreeFile>, HubError>;
    fn header(&self, repo: &str, revision: &str, file: &str) -> Result<ArchInfo, HubError>;
}

// ---------------- settings ----------------

/// `HF_*`.
#[derive(Debug, Clone, PartialEq)]
pub struct HubSettings {
    /// `https://huggingface.co`, or a mock in tests. Download URLs are
    /// always on huggingface.co.
    pub api_base: String,
    /// Sent only on API calls to `api_base`.
    pub token: Option<String>,
    pub cache_ttl: Duration,
    pub default_context: u32,
    pub max_file_bytes: u64,
    /// Matched case-insensitively.
    pub trusted_authors: Vec<String>,
    pub request_timeout: Duration,
}

impl HubSettings {
    pub fn trusted(&self, author: &str) -> bool {
        self.trusted_authors.iter().any(|a| a.eq_ignore_ascii_case(author))
    }
}

pub const DEFAULT_TRUSTED_AUTHORS: &str = "bartowski,unsloth,lmstudio-community,ggml-org,Qwen,google,microsoft,\
mistralai,ibm-granite,HuggingFaceTB,NousResearch,allenai";

// ---------------- the wrapper ----------------

/// A small LRU map with a TTL.
struct Lru<K, V> {
    cap: usize,
    ttl: Duration,
    map: HashMap<K, (Instant, V)>,
    order: VecDeque<K>,
}

impl<K: Clone + Eq + Hash, V: Clone> Lru<K, V> {
    fn new(cap: usize, ttl: Duration) -> Self {
        Lru {
            cap,
            ttl,
            map: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn get(&mut self, key: &K, now: Instant) -> Option<V> {
        let (at, value) = self.map.get(key)?;
        if now.saturating_duration_since(*at) >= self.ttl {
            self.map.remove(key);
            self.order.retain(|k| k != key);
            return None;
        }
        let value = value.clone();
        self.order.retain(|k| k != key);
        self.order.push_back(key.clone());
        Some(value)
    }

    fn put(&mut self, key: K, value: V, now: Instant) {
        self.order.retain(|k| *k != key);
        self.order.push_back(key.clone());
        self.map.insert(key, (now, value));
        while self.map.len() > self.cap {
            match self.order.pop_front() {
                Some(old) => {
                    self.map.remove(&old);
                }
                None => break,
            }
        }
    }
}

/// How long a "no such repo" or "not public" answer is remembered.
const NEGATIVE_TTL: Duration = Duration::from_secs(600);
/// The longest `Retry-After` honoured.
pub const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);
/// The pause after a connection error.
pub const UNREACHABLE_BACKOFF: Duration = Duration::from_secs(10);
/// Hub requests each user may make a minute.
const USER_LIMIT: usize = 60;
const UPSTREAM_AT_ONCE: usize = 4;

#[derive(Clone, Copy)]
enum Pause {
    RateLimited(Instant),
    Unreachable(Instant),
}

pub struct Hub {
    source: Arc<dyn HubSource>,
    pub settings: HubSettings,
    permits: tokio::sync::Semaphore,
    pause: Mutex<Option<Pause>>,
    pages: Mutex<Lru<UpstreamQuery, Arc<UpstreamPage>>>,
    /// By lowercased repo name; `repo@rev` for trees at a revision.
    repos: Mutex<Lru<String, Arc<RepoInfo>>>,
    trees: Mutex<Lru<String, Arc<Vec<TreeFile>>>>,
    negative: Mutex<HashMap<String, (Instant, HubError)>>,
    /// One upstream request per key at a time; the others wait and find it cached.
    flights: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    users: RateLimiter,
}

impl Hub {
    pub fn new(source: Arc<dyn HubSource>, settings: HubSettings) -> Hub {
        let ttl = settings.cache_ttl;
        Hub {
            source,
            settings,
            permits: tokio::sync::Semaphore::new(UPSTREAM_AT_ONCE),
            pause: Mutex::new(None),
            pages: Mutex::new(Lru::new(100, ttl)),
            repos: Mutex::new(Lru::new(200, ttl)),
            trees: Mutex::new(Lru::new(200, ttl)),
            negative: Mutex::new(HashMap::new()),
            flights: Mutex::new(HashMap::new()),
            users: RateLimiter::new(Duration::from_secs(60)),
        }
    }

    /// The per-user limit: 60 Hub requests a minute.
    pub fn check_user(&self, user_id: &str) -> Result<(), ApiError> {
        self.users
            .attempt(user_id, USER_LIMIT)
            .map_err(|after| ApiError::too_many(after, "Too many requests. Wait a moment."))
    }

    pub fn prune(&self) {
        self.users.prune();
        let now = Instant::now();
        lock(&self.negative).retain(|_, (at, _)| now.saturating_duration_since(*at) < NEGATIVE_TTL);
    }

    /// The error to answer with while paused, if it is.
    pub fn paused(&self) -> Option<HubError> {
        let now = Instant::now();
        match *lock(&self.pause) {
            Some(Pause::RateLimited(until)) if until > now => Some(HubError::RateLimited(until - now)),
            Some(Pause::Unreachable(until)) if until > now => Some(HubError::Unreachable(until - now)),
            _ => None,
        }
    }

    /// Runs one upstream call: paused → error at once; otherwise single-flight
    /// on `key`, at most four at once, on the blocking pool.
    async fn upstream<T: Send + 'static>(
        &self,
        key: &str,
        cached: impl Fn() -> Option<T>,
        call: impl FnOnce(Arc<dyn HubSource>) -> Result<T, HubError> + Send + 'static,
    ) -> Result<T, HubError> {
        if let Some(hit) = cached() {
            return Ok(hit);
        }
        if let Some(e) = self.paused() {
            return Err(e);
        }
        if let Some((at, e)) = lock(&self.negative).get(key) {
            if at.elapsed() < NEGATIVE_TTL {
                return Err(e.clone());
            }
        }
        let flight = lock(&self.flights).entry(key.to_string()).or_default().clone();
        let _one = flight.lock().await;
        let result = async {
            if let Some(hit) = cached() {
                return Ok(hit);
            }
            if let Some(e) = self.paused() {
                return Err(e);
            }
            let _permit = self
                .permits
                .acquire()
                .await
                .map_err(|_| HubError::Unreachable(UNREACHABLE_BACKOFF))?;
            let source = self.source.clone();
            let result = tokio::task::spawn_blocking(move || call(source))
                .await
                .unwrap_or_else(|e| Err(HubError::Upstream(format!("a request crashed: {e}"))));
            match &result {
                Err(HubError::RateLimited(d)) => {
                    let d = (*d).clamp(Duration::from_secs(1), MAX_RETRY_AFTER);
                    crate::log(format!("[hub] rate-limited by Hugging Face for {} s", d.as_secs()));
                    *lock(&self.pause) = Some(Pause::RateLimited(Instant::now() + d));
                    return Err(HubError::RateLimited(d));
                }
                Err(HubError::Unreachable(_)) => {
                    *lock(&self.pause) = Some(Pause::Unreachable(Instant::now() + UNREACHABLE_BACKOFF));
                    return Err(HubError::Unreachable(UNREACHABLE_BACKOFF));
                }
                Err(e @ (HubError::NotFound | HubError::NotPublic)) => {
                    lock(&self.negative).insert(key.to_string(), (Instant::now(), e.clone()));
                }
                _ => {}
            }
            result
        }
        .await;
        drop(_one);
        // Forget the flight once nobody else holds it.
        let mut flights = lock(&self.flights);
        if flights.get(key).is_some_and(|f| Arc::strong_count(f) <= 2) {
            flights.remove(key);
        }
        result
    }

    pub async fn search(&self, q: UpstreamQuery) -> Result<Arc<UpstreamPage>, HubError> {
        let key = format!(
            "search:{}:{}:{}",
            q.sort.as_str(),
            q.search,
            q.cursor.as_deref().unwrap_or("")
        );
        let cached = || lock(&self.pages).get(&q, Instant::now());
        let call_q = q.clone();
        let page = self
            .upstream(&key, cached, move |s| s.search(&call_q).map(Arc::new))
            .await?;
        lock(&self.pages).put(q, page.clone(), Instant::now());
        Ok(page)
    }

    /// A repo's info and files at its current commit. Gated, private and
    /// disabled repos are `NotPublic`.
    pub async fn repo(&self, repo: &str) -> Result<Arc<RepoInfo>, HubError> {
        let lower = repo.to_ascii_lowercase();
        let key = format!("repo:{lower}");
        let cached = || lock(&self.repos).get(&lower, Instant::now());
        let name = repo.to_string();
        let info = self
            .upstream(&key, cached, move |s| s.repo(&name).map(Arc::new))
            .await?;
        if !info.meta.is_public() {
            lock(&self.negative).insert(key, (Instant::now(), HubError::NotPublic));
            return Err(HubError::NotPublic);
        }
        lock(&self.repos).put(lower, info.clone(), Instant::now());
        lock(&self.trees).put(
            format!("{}@{}", info.meta.id.to_ascii_lowercase(), info.revision),
            Arc::new(info.files.clone()),
            Instant::now(),
        );
        Ok(info)
    }

    /// A repo's root files at a commit.
    pub async fn tree(&self, repo: &str, revision: &str) -> Result<Arc<Vec<TreeFile>>, HubError> {
        let cache_key = format!("{}@{revision}", repo.to_ascii_lowercase());
        let key = format!("tree:{cache_key}");
        let cached = || lock(&self.trees).get(&cache_key, Instant::now());
        let (name, rev) = (repo.to_string(), revision.to_string());
        let files = self
            .upstream(&key, cached, move |s| s.tree(&name, &rev).map(Arc::new))
            .await?;
        lock(&self.trees).put(cache_key, files.clone(), Instant::now());
        Ok(files)
    }

    /// A file's GGUF header facts. Not cached here: `hf_repo_arch` is.
    pub async fn header(&self, repo: &str, revision: &str, file: &str) -> Result<ArchInfo, HubError> {
        let key = format!("header:{}@{revision}", repo.to_ascii_lowercase());
        let (name, rev, file) = (repo.to_string(), revision.to_string(), file.to_string());
        self.upstream(&key, || None, move |s| s.header(&name, &rev, &file))
            .await
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repos_files_and_revisions_are_validated() {
        assert!(valid_repo("bartowski/Qwen2.5-7B-Instruct-GGUF"));
        for repo in [
            "noslash", "a/b/c", "/b", "a/", "../b", "a/..", "a b/c", "a/%2F", "a/b%2Fc",
        ] {
            assert!(!valid_repo(repo), "{repo:?}");
        }
        assert!(valid_file("Qwen2.5-7B-Instruct-Q4_K_M.gguf"));
        for file in [
            "a.bin",
            ".gguf",
            "dir/a.gguf",
            "..a.gguf",
            "a\\b.gguf",
            "a b.gguf",
            "a%2F.gguf",
        ] {
            assert!(!valid_file(file), "{file:?}");
        }
        assert!(valid_revision("0123456789abcdef0123456789abcdef01234567"));
        assert!(!valid_revision("main"));
        assert!(!valid_revision("0123456789ABCDEF0123456789abcdef01234567"));
    }

    #[test]
    fn the_lru_expires_and_evicts() {
        let now = Instant::now();
        let mut lru = Lru::new(2, Duration::from_secs(10));
        lru.put("a", 1, now);
        lru.put("b", 2, now);
        assert_eq!(lru.get(&"a", now), Some(1));
        lru.put("c", 3, now);
        assert_eq!(lru.get(&"b", now), None, "least recently used");
        assert_eq!(lru.get(&"a", now + Duration::from_secs(11)), None, "expired");
        assert_eq!(lru.get(&"c", now), Some(3));
    }

    #[test]
    fn encoding() {
        assert_eq!(encode("qwen 2.5/x&y"), "qwen%202.5%2Fx%26y");
    }
}
