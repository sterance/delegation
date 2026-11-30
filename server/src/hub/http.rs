//! [`HubSource`] over HTTP, with `ureq` (blocking; [`super::Hub`] runs it
//! on the blocking pool).
//!
//! Field names and `sort` spellings were checked against the live API
//! (2026-11): search with `expand[]`, repo info with
//! `sha`/`gated`/`private`/`disabled`/`gguf`, and the tree with `lfs.oid`.
//! A repo that doesn't exist answers 401, not 404.

use super::gguf::{read_arch, ArchInfo, GgufError};
use super::{encode, HubError, HubSettings, HubSource, RepoInfo, RepoMeta, TreeFile, UpstreamPage, UpstreamQuery};
use serde::Deserialize;
use std::time::Duration;

/// How much of a file the header reader may read.
pub const HEADER_BYTES: u64 = 16 * 1024 * 1024;
/// Root entries read from a tree, at most.
const TREE_MAX: usize = 1_000;
const MAX_REDIRECTS: usize = 3;
const SEARCH_EXPAND: [&str; 9] = [
    "gguf",
    "downloads",
    "likes",
    "lastModified",
    "createdAt",
    "tags",
    "gated",
    "author",
    "trendingScore",
];
const REPO_EXPAND: [&str; 9] = [
    "sha",
    "gated",
    "private",
    "disabled",
    "gguf",
    "tags",
    "downloads",
    "likes",
    "lastModified",
];

pub struct HttpHub {
    agent: ureq::Agent,
    base: String,
    token: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct TreeEntry {
    #[serde(rename = "type")]
    kind: String,
    path: String,
    size: u64,
    lfs: Option<Lfs>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Lfs {
    oid: Option<String>,
}

/// `Retry-After` in seconds (default 10), for 429 and 503.
fn retry_after(response: &ureq::Response) -> Duration {
    let secs = response
        .header("retry-after")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(10);
    Duration::from_secs(secs).min(super::MAX_RETRY_AFTER)
}

fn map_error(e: ureq::Error) -> HubError {
    match e {
        ureq::Error::Status(429 | 503, response) => HubError::RateLimited(retry_after(&response)),
        // HF answers 401 for repos that don't exist (or that it won't show).
        ureq::Error::Status(401 | 404, _) => HubError::NotFound,
        ureq::Error::Status(403, _) => HubError::NotPublic,
        ureq::Error::Status(code, _) => HubError::Upstream(format!("HTTP {code}")),
        ureq::Error::Transport(t) => {
            crate::debug(|| format!("[hub] transport error: {t}"));
            HubError::Unreachable(super::UNREACHABLE_BACKOFF)
        }
    }
}

/// The `cursor` value of a `Link: <…>; rel="next"` header, decoded.
pub fn next_cursor(link: Option<&str>) -> Option<String> {
    let link = link?;
    let next = link.split(',').find(|part| part.contains("rel=\"next\""))?;
    let url = next.split_once('<')?.1.split_once('>')?.0;
    let query = url.split_once('?')?.1;
    let raw = query.split('&').find_map(|kv| kv.strip_prefix("cursor="))?;
    let cursor = percent_decode(raw)?;
    (!cursor.is_empty() && cursor.len() <= 768).then_some(cursor)
}

fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn read_json<T: serde::de::DeserializeOwned>(response: ureq::Response, what: &str) -> Result<T, HubError> {
    response
        .into_json()
        .map_err(|e| HubError::Upstream(format!("an unexpected {what}: {e}")))
}

impl HttpHub {
    pub fn new(settings: &HubSettings) -> HttpHub {
        let agent = ureq::AgentBuilder::new()
            .timeout(settings.request_timeout)
            .redirects(0)
            .user_agent(concat!("delegation-server/", env!("CARGO_PKG_VERSION")))
            .build();
        HttpHub {
            agent,
            base: settings.api_base.trim_end_matches('/').to_string(),
            token: settings.token.clone(),
        }
    }

    /// An API call: the token, if there is one, goes with it.
    fn api(&self, url: &str) -> Result<ureq::Response, HubError> {
        let mut request = self.agent.get(url);
        if let Some(token) = &self.token {
            request = request.set("Authorization", &format!("Bearer {token}"));
        }
        request.call().map_err(map_error)
    }

    fn expand(keys: &[&str]) -> String {
        keys.iter().map(|k| format!("&expand[]={k}")).collect()
    }

    /// May the header fetch follow a redirect here? HTTPS, or the mock's own origin.
    fn redirect_ok(&self, location: &str) -> bool {
        location.starts_with("https://") || (self.base.starts_with("http://") && location.starts_with(&self.base))
    }
}

impl HubSource for HttpHub {
    fn search(&self, q: &UpstreamQuery) -> Result<UpstreamPage, HubError> {
        let mut url = format!(
            "{}/api/models?filter=gguf&pipeline_tag=text-generation&gated=false",
            self.base
        );
        if !q.search.is_empty() {
            url.push_str(&format!("&search={}", encode(&q.search)));
        }
        url.push_str(&format!("&sort={}&direction=-1&limit=100", q.sort.upstream()));
        url.push_str(&Self::expand(&SEARCH_EXPAND));
        if let Some(cursor) = &q.cursor {
            url.push_str(&format!("&cursor={}", encode(cursor)));
        }
        let response = self.api(&url)?;
        let next = next_cursor(response.header("link"));
        let repos: Vec<RepoMeta> = read_json(response, "search result")?;
        Ok(UpstreamPage {
            repos,
            next_cursor: next,
        })
    }

    fn repo(&self, repo: &str) -> Result<RepoInfo, HubError> {
        if !super::valid_repo(repo) {
            return Err(HubError::NotFound);
        }
        let url = format!("{}/api/models/{repo}?{}", self.base, &Self::expand(&REPO_EXPAND)[1..]);
        let meta: RepoMeta = read_json(self.api(&url)?, "repository")?;
        let revision = meta
            .sha
            .clone()
            .filter(|s| super::valid_revision(s))
            .ok_or_else(|| HubError::Upstream("a repository without a commit".into()))?;
        if !super::valid_repo(&meta.id) || !meta.id.eq_ignore_ascii_case(repo) {
            return Err(HubError::Upstream(format!("a different repository ({:?})", meta.id)));
        }
        if !meta.is_public() {
            return Err(HubError::NotPublic);
        }
        let files = self.tree(&meta.id, &revision)?;
        Ok(RepoInfo { meta, revision, files })
    }

    fn tree(&self, repo: &str, revision: &str) -> Result<Vec<TreeFile>, HubError> {
        if !super::valid_repo(repo) || !super::valid_revision(revision) {
            return Err(HubError::NotFound);
        }
        let mut files = Vec::new();
        let mut cursor: Option<String> = None;
        let mut entries = 0;
        loop {
            let mut url = format!("{}/api/models/{repo}/tree/{revision}", self.base);
            if let Some(c) = &cursor {
                url.push_str(&format!("?cursor={}", encode(c)));
            }
            let response = self.api(&url)?;
            let next = next_cursor(response.header("link"));
            let page: Vec<TreeEntry> = read_json(response, "file list")?;
            entries += page.len();
            files.extend(page.into_iter().filter(|e| e.kind == "file").map(|e| TreeFile {
                path: e.path,
                size: e.size,
                lfs_oid: e.lfs.and_then(|l| l.oid),
            }));
            match next {
                Some(c) if entries < TREE_MAX => cursor = Some(c),
                _ => break,
            }
        }
        Ok(files)
    }

    fn header(&self, repo: &str, revision: &str, file: &str) -> Result<ArchInfo, HubError> {
        if !super::valid_repo(repo) || !super::valid_revision(revision) || !super::valid_file(file) {
            return Err(HubError::NotFound);
        }
        // Never the token: this goes to the CDN.
        let mut url = format!("{}/{repo}/resolve/{revision}/{}", self.base, encode(file));
        for _ in 0..=MAX_REDIRECTS {
            let response = self
                .agent
                .get(&url)
                .set("Range", &format!("bytes=0-{}", HEADER_BYTES - 1))
                .call()
                .map_err(map_error)?;
            if (300..400).contains(&response.status()) {
                let location = response
                    .header("location")
                    .ok_or_else(|| HubError::Upstream("a redirect without a Location".into()))?;
                // Relative redirects stay on the same origin.
                let next = if location.starts_with('/') {
                    format!("{}{location}", self.base)
                } else {
                    location.to_string()
                };
                if !self.redirect_ok(&next) {
                    return Err(HubError::Upstream("a redirect to a non-HTTPS address".into()));
                }
                url = next;
                continue;
            }
            // A 200 without range support is fine: the reader stops early,
            // and the response is dropped as soon as it does.
            return read_arch(response.into_reader(), HEADER_BYTES).map_err(|e| match e {
                GgufError::Io(_) => HubError::Unreachable(super::UNREACHABLE_BACKOFF),
                e => HubError::Upstream(format!("a file whose header couldn't be read ({e})")),
            });
        }
        Err(HubError::Upstream("too many redirects".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::SortKey;
    use axum::{http::StatusCode, routing::get, Router};
    use std::sync::Arc;

    /// A Hub that answers every search with a 429 and `Retry-After: 7`.
    async fn rate_limiting_mock() -> String {
        let app = Router::new().route(
            "/api/models",
            get(|| async { (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "7")], "") }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }

    fn hub(base: &str) -> Arc<HttpHub> {
        Arc::new(HttpHub::new(&HubSettings {
            api_base: base.into(),
            token: Some("hf_secret".into()),
            cache_ttl: Duration::from_secs(600),
            default_context: 8_192,
            max_file_bytes: 64 << 30,
            trusted_authors: vec![],
            request_timeout: Duration::from_secs(5),
        }))
    }

    async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        tokio::task::spawn_blocking(f).await.unwrap()
    }

    #[tokio::test]
    async fn retry_after_is_honoured() {
        let h = hub(&rate_limiting_mock().await);
        let q = UpstreamQuery {
            search: "slow".into(),
            sort: SortKey::Downloads,
            cursor: None,
        };
        let result = blocking(move || h.search(&q)).await;
        assert_eq!(result, Err(HubError::RateLimited(Duration::from_secs(7))));
    }

    #[test]
    fn link_cursors() {
        assert_eq!(next_cursor(Some("<https://x/api?a=1>; rel=\"prev\"")), None);
        assert_eq!(
            next_cursor(Some("<https://x/api?a=1&cursor=ab%3D%3D>; rel=\"next\"")).as_deref(),
            Some("ab==")
        );
        assert_eq!(next_cursor(None), None);
    }

    /// The real files: `cargo test -p delegation-server -- --ignored`.
    #[test]
    #[ignore = "needs the network"]
    fn the_test_models_headers_match_test_models_json() {
        let h = hub("https://huggingface.co");
        for test in crate::models::test_models::all() {
            let info = h.repo(&test.repo).unwrap();
            let arch = h.header(&test.repo, &info.revision, &test.file).unwrap();
            let expected = ArchInfo {
                parameter_count: arch.parameter_count,
                ..test.arch.clone()
            };
            assert_eq!(arch, expected, "{}", test.spec.id);
            if let Some(n) = arch.parameter_count {
                assert_eq!(Some(n), test.arch.parameter_count, "{}", test.spec.id);
            }
        }
    }
}
