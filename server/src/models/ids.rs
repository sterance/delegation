//! Model ids for Hugging Face files.

use protocol::valid_model_id;
use sha2::{Digest, Sha256};

/// The most of a file's stem an id keeps; the hash suffix makes it unique.
const STEM_MAX: usize = 80;

/// The id a Hub file is installed under. Deterministic: the same (repo, file)
/// gets the same id on every client and every server, so Auto, the priority
/// list and job history can tell it's the same model.
///
/// A test model's (repo, file) gets the test model's id, whether or not
/// `INFERENCE_TEST_MODELS` is on. Anything else is the file's stem,
/// lowercased, with every byte outside `[a-z0-9._-]` turned into `-` (runs
/// collapsed), cut to 80 bytes, then `-` and the first 8 hex digits of
/// `SHA-256(lowercase("{repo}/{file}"))`. `repo` is the canonical name from
/// the Hub, but HF matches names case-insensitively, and so does this.
pub fn model_id_for(repo: &str, file: &str) -> Option<String> {
    if let Some(test) = super::test_models::by_repo_file(repo, file) {
        return Some(test.spec.id.clone());
    }
    let stem = strip_gguf(file)?;
    let mut id = String::with_capacity(stem.len() + 9);
    for b in stem.to_ascii_lowercase().bytes() {
        let c = if b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-') {
            b as char
        } else {
            '-'
        };
        if !(c == '-' && id.ends_with('-')) {
            id.push(c);
        }
    }
    // Every byte is ASCII by now, so any cut is on a char boundary.
    id.truncate(STEM_MAX);
    while id.ends_with('-') {
        id.pop();
    }
    let digest = Sha256::digest(format!("{repo}/{file}").to_lowercase().as_bytes());
    let hash: String = digest.iter().take(4).map(|b| format!("{b:02x}")).collect();
    if id.is_empty() {
        id = hash;
    } else {
        id.push('-');
        id.push_str(&hash);
    }
    valid_model_id(&id).then_some(id)
}

/// The file name without `.gguf` (any case), if it has that extension and
/// something before it.
pub fn strip_gguf(file: &str) -> Option<&str> {
    let cut = file.len().checked_sub(".gguf".len())?;
    let (stem, ext) = (file.get(..cut)?, file.get(cut..)?);
    (ext.eq_ignore_ascii_case(".gguf") && !stem.is_empty()).then_some(stem)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_stable_and_ignore_case() {
        let id = model_id_for(
            "bartowski/Llama-3.2-3B-Instruct-GGUF",
            "Llama-3.2-3B-Instruct-Q6_K.gguf",
        );
        assert_eq!(id.as_deref(), Some("llama-3.2-3b-instruct-q6_k-fbaa3892"));
        assert_eq!(
            model_id_for(
                "BARTOWSKI/llama-3.2-3b-instruct-gguf",
                "Llama-3.2-3B-Instruct-Q6_K.gguf"
            ),
            id
        );
        // A different repo with the same file name is a different model.
        assert_ne!(
            model_id_for("unsloth/Llama-3.2-3B-Instruct-GGUF", "Llama-3.2-3B-Instruct-Q6_K.gguf"),
            id
        );
    }

    #[test]
    fn odd_names_still_make_valid_ids() {
        let spaced = model_id_for("a/b", "My Model (v2) Q4.gguf").unwrap();
        assert!(spaced.starts_with("my-model-v2-q4-"), "{spaced}");
        let unicode = model_id_for("a/b", "Modèle-Ünï.gguf").unwrap();
        assert!(unicode.starts_with("mod-le-n-"), "{unicode}");
        let long = model_id_for("a/b", &format!("{}.gguf", "x".repeat(300))).unwrap();
        assert!(long.len() <= 100, "{}", long.len());
        assert_eq!(long.len(), 80 + 9);
        let symbols = model_id_for("a/b", "???.gguf").unwrap();
        assert_eq!(symbols.len(), 8, "only the hash: {symbols}");
        for id in [&spaced, &unicode, &long, &symbols] {
            assert!(valid_model_id(id), "{id}");
        }
        assert_eq!(model_id_for("a/b", "model.bin"), None);
        assert_eq!(model_id_for("a/b", ".gguf"), None);
        assert!(model_id_for("a/b", "UPPER.GGUF").is_some());
    }

    #[test]
    fn the_test_models_keep_their_ids() {
        for test in super::super::test_models::all() {
            assert_eq!(
                model_id_for(&test.repo, &test.file).as_deref(),
                Some(test.spec.id.as_str())
            );
            assert_eq!(
                model_id_for(&test.repo.to_uppercase(), &test.file).as_deref(),
                Some(test.spec.id.as_str()),
                "case-insensitively"
            );
        }
    }
}
