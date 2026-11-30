//! The two test models: Qwen2.5 0.5B and 7B Instruct (Q4_K_M), from
//! `server/test-models.json` (compiled in).
//!
//! They're fixed, known-good files for testing installs, inference, fit and
//! Auto, and the 0.5B is the one the CI smoke test downloads
//! (`.github/workflows/runtime-smoke.yml`). **They're test fixtures, not a
//! list of models to offer**: models come from the Hugging Face Hub, and
//! nothing is to be added here.
//!
//! The file is parsed whatever `INFERENCE_TEST_MODELS` says, because three
//! things never depend on it: a test model's (repo, file) always gets its
//! id (`ids::model_id_for`), an inventory that reports one gets its
//! provenance back, and its `arch` gives fit its shape with no header fetch.
//! The setting only decides whether the Install dialog offers them and
//! whether `{ "test_model": … }` installs are accepted.

use crate::hub::{self, gguf::ArchInfo};
use protocol::{Backend, ModelMeta, ModelSource, ModelSpec};
use serde::Deserialize;
use std::sync::LazyLock;

pub const JSON: &str = include_str!("../../test-models.json");

#[derive(Debug, Clone, PartialEq)]
pub struct TestModel {
    /// What a pull sends: the file's URL (at `resolve/main`), SHA-256 and size.
    pub spec: ModelSpec,
    /// The canonical `owner/name`.
    pub repo: String,
    pub file: String,
    pub arch: ArchInfo,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    id: String,
    name: String,
    repo: String,
    file: String,
    url: String,
    sha256: String,
    size_bytes: u64,
    context: u32,
    family: Option<String>,
    parameters: Option<String>,
    quantization: Option<String>,
    arch: ArchInfo,
}

/// Every problem with the file, or the models.
pub fn parse(text: &str) -> Result<Vec<TestModel>, Vec<String>> {
    let entries: Vec<Entry> = serde_json::from_str(text).map_err(|e| vec![format!("invalid JSON: {e}")])?;
    let mut errors = Vec::new();
    let mut models: Vec<TestModel> = Vec::new();
    for e in entries {
        let at = format!("{:?}", e.id);
        if !hub::valid_repo(&e.repo) {
            errors.push(format!("{at}: repo must look like \"owner/name\""));
        }
        if !hub::valid_file(&e.file) {
            errors.push(format!("{at}: file must be a .gguf file name"));
        }
        let url = format!("https://huggingface.co/{}/resolve/main/{}", e.repo, e.file);
        if e.url != url {
            errors.push(format!("{at}: url must be {url}"));
        }
        if models.iter().any(|m| m.spec.id == e.id) {
            errors.push(format!("{at}: the id is used twice"));
        }
        let spec = ModelSpec {
            id: e.id,
            display_name: e.name,
            backend: Backend::LlamaCpp,
            source: ModelSource {
                url: e.url,
                sha256: e.sha256,
                size_bytes: e.size_bytes,
            },
            context_length: Some(e.context),
            meta: ModelMeta {
                family: e.family,
                parameters: e.parameters,
                quantization: e.quantization,
            },
            min_runtime_version: None,
        };
        // INFERENCE_MAX_TOKENS is checked against the contexts by
        // `Settings::parse`, as an operator error; here only the file.
        errors.extend(
            super::installed::validate_spec(&spec, 0)
                .into_iter()
                .map(|p| format!("{at}: {p}")),
        );
        models.push(TestModel {
            spec,
            repo: e.repo,
            file: e.file,
            arch: e.arch,
        });
    }
    if errors.is_empty() {
        Ok(models)
    } else {
        Err(errors)
    }
}

static ALL: LazyLock<Vec<TestModel>> = LazyLock::new(|| {
    parse(JSON).unwrap_or_else(|errors| {
        panic!(
            "server/test-models.json is invalid (a bug in this build): {}",
            errors.join("; ")
        )
    })
});

/// Both test models, in file order. Panics if the compiled-in file is
/// invalid, which a unit test rules out (and `main` checks at startup).
pub fn all() -> &'static [TestModel] {
    &ALL
}

pub fn by_id(id: &str) -> Option<&'static TestModel> {
    all().iter().find(|m| m.spec.id == id)
}

/// The test model with this (repo, file), the repo matched case-insensitively.
pub fn by_repo_file(repo: &str, file: &str) -> Option<&'static TestModel> {
    all()
        .iter()
        .find(|m| m.repo.eq_ignore_ascii_case(repo) && m.file == file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn there_are_exactly_the_two_test_models_and_they_are_valid() {
        let models = parse(JSON).expect("test-models.json is valid");
        let ids: Vec<&str> = models.iter().map(|m| m.spec.id.as_str()).collect();
        // Clients and priority rows already use these ids: they must not change.
        assert_eq!(ids, ["qwen2.5-0.5b-instruct-q4_k_m", "qwen2.5-7b-instruct-q4_k_m"]);
        for m in &models {
            assert!(super::super::installed::validate_spec(&m.spec, 2_048).is_empty());
            assert_eq!(m.arch.architecture, "qwen2");
            assert_eq!(m.arch.context_length, Some(32_768));
            assert!(m.spec.meta.parameters.is_some() && m.spec.meta.quantization.is_some());
        }
        assert_eq!(models[1].arch.block_count, 28);
        assert_eq!(models[1].arch.head_count_kv, 4);
        assert_eq!(all(), &models[..]);
    }

    #[test]
    fn bad_files_are_refused() {
        let good: serde_json::Value = serde_json::from_str(JSON).unwrap();
        let with = |f: &dyn Fn(&mut serde_json::Value)| {
            let mut v = good.clone();
            f(&mut v[0]);
            parse(&v.to_string()).unwrap_err()
        };
        assert!(with(&|e| e["url"] = "https://huggingface.co/x/y/resolve/main/z.gguf".into())[0].contains("url"));
        assert!(with(&|e| e["repo"] = "noslash".into())
            .iter()
            .any(|e| e.contains("repo")));
        assert!(with(&|e| e["sha256"] = "abc".into())
            .iter()
            .any(|e| e.contains("sha256")));
        assert!(with(&|e| e["surprise"] = 1.into())[0].contains("unknown field"));
        assert!(with(&|e| {
            e.as_object_mut().unwrap().remove("arch");
        })[0]
            .contains("arch"));
    }
}
