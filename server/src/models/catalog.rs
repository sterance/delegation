//! The catalog: the models this server is willing to install on clients.
//!
//! It's the built-in entries (`server/catalog/builtin.json`, compiled in),
//! then any in the JSON file at `MODEL_CATALOG_PATH` (for trying a model
//! without a rebuild), until the Hugging Face catalog replaces them. Both go
//! through the same validator, `config::catalog_from_json`; an id in both is
//! a startup error, never an override. Browsers only ever name catalog
//! entries by id. They never send URLs or hashes, so whatever a client
//! downloads is something the server chose.
//!
//! Ids are permanent keys (client model stores, `user_model_priority`, Auto
//! job snapshots), so an entry's id must never be reassigned to a different
//! file.
//!
//! Everything outside this module goes through [`Catalog::get`] and
//! [`Catalog::list`], so the entries can later come from a refreshed table
//! (behind a lock) without touching the callers.

use crate::config::{catalog_from_json, Settings};
use protocol::{valid_model_id, Backend, ModelMeta, ModelSpec};
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;

/// The built-in entries, in the `MODEL_CATALOG_PATH` format.
pub const BUILTIN_JSON: &str = include_str!("../../catalog/builtin.json");

static BUILTIN: LazyLock<Vec<CatalogItem>> = LazyLock::new(|| {
    // INFERENCE_MAX_TOKENS is checked against each entry's context by
    // `Settings::parse`, as an operator error; here only the file itself.
    catalog_from_json(BUILTIN_JSON, 0, Origin::Builtin).unwrap_or_else(|errors| {
        panic!(
            "server/catalog/builtin.json is invalid (a bug in this build): {}",
            errors.join("; ")
        )
    })
});

/// The built-in entries. Panics if the compiled-in file is invalid, which a
/// unit test rules out.
pub fn builtin() -> &'static [CatalogItem] {
    &BUILTIN
}

/// Where a file lives on the Hugging Face Hub. Server-side only: neither
/// the client protocol nor the browser needs it to install anything, but it
/// lets a Hub result be matched to an existing entry (and so keep its id).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HfRef {
    /// `owner/name`.
    pub repo: String,
    /// The `.gguf` file at the repository's root.
    pub file: String,
    /// A commit SHA; without one, the entry's URL uses `main`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
}

impl HfRef {
    /// The download URL the entry must have.
    pub fn url(&self) -> String {
        format!(
            "https://huggingface.co/{}/resolve/{}/{}",
            self.repo,
            self.revision.as_deref().unwrap_or("main"),
            self.file
        )
    }

    /// Every problem with it, for the catalog validator.
    pub fn problems(&self) -> Vec<String> {
        let mut problems = Vec::new();
        let part_ok = |p: &str| {
            !p.is_empty()
                && p != "."
                && p != ".."
                && p.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        };
        match self.repo.split_once('/') {
            Some((owner, name)) if part_ok(owner) && part_ok(name) => {}
            _ => problems.push(format!("hf.repo must look like \"owner/name\", got {:?}", self.repo)),
        }
        if !self.file.ends_with(".gguf")
            || self.file.len() <= ".gguf".len()
            || self.file.contains(['/', '\\'])
            || self.file.contains("..")
            || self.file.contains(char::is_whitespace)
        {
            problems.push(format!(
                "hf.file must be a .gguf file name, with no '/' or '..', got {:?}",
                self.file
            ));
        }
        if let Some(rev) = &self.revision {
            if rev.len() != 40 || !rev.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
                problems.push(format!(
                    "hf.revision must be a 40-digit lowercase commit SHA, got {rev:?}"
                ));
            }
        }
        problems
    }
}

/// Where an entry came from. The Hugging Face catalog will add `Hub`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// `server/catalog/builtin.json`.
    Builtin,
    /// The `MODEL_CATALOG_PATH` file.
    File,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CatalogItem {
    /// What a pull sends the client.
    pub spec: ModelSpec,
    pub hf: Option<HfRef>,
    pub origin: Origin,
}

/// The catalog id for a Hub file name: the name without `.gguf`,
/// lowercased, if that's a valid model id.
///
/// The rule for Hub-derived entries: their id is `catalog_id_for(file)`. If
/// two repositories ship the same file name, the later one gets a
/// `--{owner}` suffix (the owner lowercased, the result still checked by
/// `valid_model_id`). A Hub result with the same `(repo, file)` as an
/// existing entry reuses that entry's id instead, whatever it is.
// Only the tests use it until the Hub catalog does.
#[cfg_attr(not(test), allow(dead_code))]
pub fn catalog_id_for(file: &str) -> Option<String> {
    let stem = file.strip_suffix(".gguf")?;
    let id = stem.to_lowercase();
    valid_model_id(&id).then_some(id)
}

pub struct Catalog {
    items: Vec<CatalogItem>,
}

/// What the dashboard sees of an entry: no URL or hash, it doesn't need them.
#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct CatalogEntry {
    pub id: String,
    pub display_name: String,
    pub backend: Backend,
    pub size_bytes: u64,
    pub context_length: Option<u32>,
    pub meta: ModelMeta,
    /// Clients with an older llama.cpp can't install it.
    pub min_runtime_version: Option<String>,
    /// Public anyway (it's the repository and file name).
    pub hf: Option<HfRef>,
}

impl Catalog {
    /// The built-in entries, then the `MODEL_CATALOG_PATH` ones.
    /// `Settings::parse` has already rejected an id in both.
    pub fn from_settings(settings: &Settings) -> Catalog {
        Catalog {
            items: builtin()
                .iter()
                .cloned()
                .chain(settings.catalog_file.iter().cloned())
                .collect(),
        }
    }

    #[cfg(test)]
    pub fn from_entries(entries: Vec<ModelSpec>) -> Catalog {
        Catalog {
            items: entries
                .into_iter()
                .map(|spec| CatalogItem {
                    spec,
                    hf: None,
                    origin: Origin::File,
                })
                .collect(),
        }
    }

    #[cfg(test)]
    pub fn builtin_only() -> Catalog {
        Catalog {
            items: builtin().to_vec(),
        }
    }

    pub fn get(&self, id: &str) -> Option<&ModelSpec> {
        self.items.iter().find(|i| i.spec.id == id).map(|i| &i.spec)
    }

    pub fn list(&self) -> Vec<CatalogEntry> {
        self.items
            .iter()
            .map(|CatalogItem { spec: e, hf, .. }| CatalogEntry {
                id: e.id.clone(),
                display_name: e.display_name.clone(),
                backend: e.backend,
                size_bytes: e.source.size_bytes,
                context_length: e.context_length,
                meta: e.meta.clone(),
                min_runtime_version: e.min_runtime_version.clone(),
                hf: hf.clone(),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::InferenceSettings;

    #[test]
    fn the_builtin_file_parses_with_the_default_settings() {
        let items = catalog_from_json(BUILTIN_JSON, InferenceSettings::default().max_tokens, Origin::Builtin)
            .expect("builtin.json is valid");
        assert_eq!(items.len(), 2);
        assert_eq!(items, builtin());
        for item in &items {
            assert_eq!(item.origin, Origin::Builtin);
            let hf = item.hf.as_ref().expect("every built-in entry has hf");
            assert_eq!(item.spec.source.url, hf.url(), "{}", item.spec.id);
            assert!(item.spec.meta.parameters.is_some() && item.spec.meta.quantization.is_some());
        }
        // Clients and priority rows already use this id: it must not change.
        assert_eq!(items[0].spec.id, "qwen2.5-0.5b-instruct-q4_k_m");
    }

    #[test]
    fn builtin_ids_follow_the_hub_rule() {
        for item in builtin() {
            let hf = item.hf.as_ref().unwrap();
            assert_eq!(catalog_id_for(&hf.file).as_deref(), Some(item.spec.id.as_str()));
        }
    }

    #[test]
    fn catalog_ids_come_from_file_names() {
        assert_eq!(
            catalog_id_for("Qwen2.5-7B-Instruct-Q4_K_M.gguf").as_deref(),
            Some("qwen2.5-7b-instruct-q4_k_m")
        );
        assert_eq!(catalog_id_for("model.bin"), None);
        assert_eq!(catalog_id_for(".gguf"), None);
        assert_eq!(catalog_id_for("has space.gguf"), None);
    }

    #[test]
    fn hf_refs_are_validated() {
        let hf = |repo: &str, file: &str| HfRef {
            repo: repo.into(),
            file: file.into(),
            revision: None,
        };
        assert!(hf("bartowski/Qwen2.5-7B-Instruct-GGUF", "a.gguf").problems().is_empty());
        for repo in ["noslash", "a/b/c", "/b", "a/", "../b", "a/..", "a b/c"] {
            assert_eq!(hf(repo, "a.gguf").problems().len(), 1, "{repo:?}");
        }
        for file in ["a.bin", ".gguf", "dir/a.gguf", "..a.gguf", "a\\b.gguf"] {
            assert_eq!(hf("a/b", file).problems().len(), 1, "{file:?}");
        }
        let mut pinned = hf("a/b", "c.gguf");
        pinned.revision = Some("0123456789abcdef0123456789abcdef01234567".into());
        assert!(pinned.problems().is_empty());
        assert_eq!(
            pinned.url(),
            "https://huggingface.co/a/b/resolve/0123456789abcdef0123456789abcdef01234567/c.gguf"
        );
        pinned.revision = Some("main".into());
        assert_eq!(pinned.problems().len(), 1);
    }
}
