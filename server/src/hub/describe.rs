//! Which files in a repository are offered, and how they're described:
//! quantisation, parameters, bits per weight, display name, context, and
//! (with fit) the recommended one.

use super::{valid_file, HubSettings, RepoMeta, TreeFile};
use crate::models::fit::FitLevel;
use crate::models::ids::{model_id_for, strip_gguf};

pub const SPLIT: &str = "Split into parts: not supported yet";
pub const PROJECTOR: &str = "Vision projector or importance matrix";
pub const NOT_LFS: &str = "Not stored in LFS";
pub const TOO_LARGE: &str = "Larger than HF_MAX_FILE_GB";
pub const SHORT_CONTEXT: &str = "Context shorter than INFERENCE_MAX_TOKENS";
pub const BAD_NAME: &str = "Name can't be used as an id";

/// A file that may be installed.
#[derive(Debug, Clone, PartialEq)]
pub struct Eligible<'a> {
    pub file: &'a TreeFile,
    pub model_id: String,
    pub sha256: String,
    pub quantization: Option<String>,
}

/// `-00001-of-00002.gguf`, any case.
fn is_split(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let Some(stem) = lower.strip_suffix(".gguf") else {
        return false;
    };
    let b = stem.as_bytes();
    // "-ddddd-of-ddddd" is 15 bytes.
    if b.len() < 15 {
        return false;
    }
    let tail = &b[b.len() - 15..];
    let digits = |s: &[u8]| s.iter().all(u8::is_ascii_digit);
    tail[0] == b'-' && digits(&tail[1..6]) && &tail[6..10] == b"-of-" && digits(&tail[10..15])
}

fn is_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Whether a file is offered, and if not why. `context` is what it would
/// be installed with.
pub fn eligibility<'a>(
    repo: &str,
    file: &'a TreeFile,
    settings: &HubSettings,
    context: u32,
    max_tokens: u32,
) -> Result<Eligible<'a>, &'static str> {
    let name = file.path.as_str();
    if is_split(name) {
        return Err(SPLIT);
    }
    let lower = name.to_ascii_lowercase();
    if lower.contains("mmproj") || lower.contains("imatrix") {
        return Err(PROJECTOR);
    }
    let sha256 = file
        .lfs_oid
        .as_deref()
        .filter(|s| is_sha256(s))
        .ok_or(NOT_LFS)?
        .to_ascii_lowercase();
    if file.size > settings.max_file_bytes || file.size == 0 {
        return Err(TOO_LARGE);
    }
    if context <= max_tokens {
        return Err(SHORT_CONTEXT);
    }
    if !valid_file(name) {
        return Err(BAD_NAME);
    }
    let model_id = model_id_for(repo, name).ok_or(BAD_NAME)?;
    Ok(Eligible {
        file,
        model_id,
        sha256,
        quantization: quantization(name),
    })
}

/// The root `.gguf` files (others aren't models).
pub fn gguf_files(files: &[TreeFile]) -> impl Iterator<Item = &TreeFile> {
    files
        .iter()
        .filter(|f| strip_gguf(&f.path).is_some() && !f.path.contains('/'))
}

/// A pattern match at the start of `s` (uppercase bytes): its length.
fn match_at(s: &[u8]) -> Option<usize> {
    let digit = |i: usize| s.get(i).is_some_and(u8::is_ascii_digit);
    let is = |i: usize, c: u8| s.get(i) == Some(&c);
    let lit = |l: &[u8]| s.starts_with(l).then_some(l.len());
    // IQ\d_[A-Z]+
    if s.starts_with(b"IQ") && digit(2) && is(3, b'_') {
        let letters = s[4..].iter().take_while(|b| b.is_ascii_uppercase()).count();
        if letters > 0 {
            return Some(4 + letters);
        }
    }
    if is(0, b'Q') && digit(1) && is(2, b'_') {
        // Q\d_K_[SML], Q\d_K
        if is(3, b'K') {
            if is(4, b'_') && s.get(5).is_some_and(|b| matches!(b, b'S' | b'M' | b'L')) {
                return Some(6);
            }
            return Some(4);
        }
        // Q\d_\d
        if digit(3) {
            return Some(4);
        }
    }
    // TQ\d_\d
    if s.starts_with(b"TQ") && digit(2) && is(3, b'_') && digit(4) {
        return Some(5);
    }
    lit(b"MXFP4")
        .or_else(|| lit(b"BF16"))
        .or_else(|| lit(b"F16"))
        .or_else(|| lit(b"F32"))
}

/// The quantisation in a file name: the last case-insensitive match in the
/// stem of `IQ\d_[A-Z]+ | Q\d_K_[SML] | Q\d_K | Q\d_\d | TQ\d_\d | MXFP4 |
/// BF16 | F16 | F32`, uppercased.
pub fn quantization(file: &str) -> Option<String> {
    let stem = strip_gguf(file).unwrap_or(file).to_ascii_uppercase();
    let b = stem.as_bytes();
    let mut last = None;
    let mut i = 0;
    while i < b.len() {
        match match_at(&b[i..]) {
            Some(len) => {
                last = Some(&stem[i..i + len]);
                i += len;
            }
            None => i += 1,
        }
    }
    last.map(str::to_string)
}

/// "7.6B", "0.5B", "135M", "32B": one decimal below 10B, none from 10B up.
pub fn format_params(n: u64) -> String {
    let b = n as f64 / 1e9;
    if b >= 10.0 {
        format!("{}B", b.floor() as u64)
    } else if (b * 10.0).round() >= 5.0 {
        let rounded = (b * 10.0).round() / 10.0;
        if rounded >= 10.0 {
            "10B".into()
        } else {
            format!("{rounded:.1}B")
        }
    } else {
        format!("{}M", (n as f64 / 1e6).round() as u64)
    }
}

pub fn bits_per_weight(size: u64, parameters: Option<u64>) -> Option<f64> {
    let p = parameters.filter(|p| *p > 0)?;
    Some(size as f64 * 8.0 / p as f64)
}

/// "Qwen2.5-7B-Instruct (Q4_K_M) · bartowski": the repo name without a
/// trailing `-GGUF`, the quantisation (or the file's stem), and the owner
/// unless they made the base model.
pub fn display_name(meta: &RepoMeta, file: &str, quantization: Option<&str>) -> String {
    let name = meta.name();
    let base = match name.len().checked_sub(5) {
        Some(cut) if name.get(cut..).is_some_and(|t| t.eq_ignore_ascii_case("-gguf")) => &name[..cut],
        _ => name,
    };
    let detail = quantization.map_or_else(|| strip_gguf(file).unwrap_or(file).to_string(), str::to_string);
    let mut out = format!("{base} ({detail})");
    let owner = meta.owner();
    if !meta.base_model_owner().is_some_and(|b| b.eq_ignore_ascii_case(owner)) && !owner.is_empty() {
        out.push_str(&format!(" · {owner}"));
    }
    out.chars().take(200).collect()
}

/// The context an install gets: `min(native, HF_DEFAULT_CONTEXT)`.
pub fn install_context(native: Option<u32>, default: u32) -> u32 {
    native.map_or(default, |n| n.min(default))
}

/// The size buckets of the search's size filter, in billions, half-open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SizeBucket {
    Lt3,
    B3to9,
    B9to20,
    B20to40,
    Gt40,
}

impl SizeBucket {
    pub fn parse(s: &str) -> Option<SizeBucket> {
        Some(match s {
            "lt3" => SizeBucket::Lt3,
            "3-9" => SizeBucket::B3to9,
            "9-20" => SizeBucket::B9to20,
            "20-40" => SizeBucket::B20to40,
            "gt40" => SizeBucket::Gt40,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            SizeBucket::Lt3 => "lt3",
            SizeBucket::B3to9 => "3-9",
            SizeBucket::B9to20 => "9-20",
            SizeBucket::B20to40 => "20-40",
            SizeBucket::Gt40 => "gt40",
        }
    }

    pub fn contains(self, parameters: u64) -> bool {
        let b = parameters as f64 / 1e9;
        match self {
            SizeBucket::Lt3 => b < 3.0,
            SizeBucket::B3to9 => (3.0..9.0).contains(&b),
            SizeBucket::B9to20 => (9.0..20.0).contains(&b),
            SizeBucket::B20to40 => (20.0..40.0).contains(&b),
            SizeBucket::Gt40 => b >= 40.0,
        }
    }
}

/// The bits per weight a "~Q4" estimate assumes.
pub const TYPICAL_BITS: f64 = 4.85;
/// Recommended files go up to this many bits per weight (Q8_0).
pub const MAX_RECOMMENDED_BITS: f64 = 8.5;

/// The recommended file for a client, by index: the most bits per weight
/// (up to 8.5) that fits on the GPU; else the partial or CPU fit closest to
/// 4.85; else none.
pub fn recommended(files: &[(Option<f64>, FitLevel)]) -> Option<usize> {
    let gpu = files
        .iter()
        .enumerate()
        .filter_map(|(i, (bits, level))| Some((i, (*bits)?, *level)))
        .filter(|(_, bits, level)| *level == FitLevel::Gpu && *bits <= MAX_RECOMMENDED_BITS)
        .max_by(|a, b| a.1.total_cmp(&b.1));
    if let Some((i, ..)) = gpu {
        return Some(i);
    }
    files
        .iter()
        .enumerate()
        .filter_map(|(i, (bits, level))| Some((i, (*bits)?, *level)))
        .filter(|(_, _, level)| matches!(level, FitLevel::Partial | FitLevel::Cpu))
        .min_by(|a, b| (a.1 - TYPICAL_BITS).abs().total_cmp(&(b.1 - TYPICAL_BITS).abs()))
        .map(|(i, ..)| i)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn quantizations_from_real_names() {
        for (name, q) in [
            ("Qwen2.5-7B-Instruct-Q4_K_M.gguf", Some("Q4_K_M")),
            ("Qwen2.5-7B-Instruct-IQ3_XS.gguf", Some("IQ3_XS")),
            ("Qwen2.5-7B-Instruct-Q8_0.gguf", Some("Q8_0")),
            ("Qwen2.5-7B-Instruct-bf16.gguf", Some("BF16")),
            ("Qwen2.5-7B-Instruct-f16.gguf", Some("F16")),
            ("Llama-3.1-8B-Instruct-UD-Q4_K_XL.gguf", Some("Q4_K")),
            ("Qwen2.5-7B-Instruct-Q4_0_4_4.gguf", Some("Q4_0")),
            ("qwen2.5-0.5b-instruct-q4_k_m.gguf", Some("Q4_K_M")),
            ("gpt-oss-20b-MXFP4.gguf", Some("MXFP4")),
            ("model-TQ1_0.gguf", Some("TQ1_0")),
            ("model.gguf", None),
        ] {
            assert_eq!(quantization(name).as_deref(), q, "{name}");
        }
    }

    #[test]
    fn parameters_are_formatted() {
        assert_eq!(format_params(7_615_616_512), "7.6B");
        assert_eq!(format_params(494_032_768), "0.5B");
        assert_eq!(format_params(135_000_000), "135M");
        assert_eq!(format_params(32_763_876_352), "32B");
        assert_eq!(format_params(9_990_000_000), "10B");
        assert_eq!(format_params(1_543_714_304), "1.5B");
    }

    fn settings() -> HubSettings {
        HubSettings {
            api_base: "https://huggingface.co".into(),
            token: None,
            cache_ttl: Duration::from_secs(600),
            default_context: 8_192,
            max_file_bytes: 64 << 30,
            trusted_authors: vec![],
            request_timeout: Duration::from_secs(15),
        }
    }

    fn file(path: &str, size: u64, lfs: bool) -> TreeFile {
        TreeFile {
            path: path.into(),
            size,
            lfs_oid: lfs.then(|| "ab".repeat(32)),
        }
    }

    #[test]
    fn files_are_offered_or_skipped_with_a_reason() {
        let s = settings();
        let check = |f: &TreeFile, context: u32| eligibility("a/b", f, &s, context, 2_048).map(|e| e.model_id);
        assert!(check(&file("m-Q4_K_M.gguf", 10, true), 8_192).is_ok());
        assert_eq!(
            check(&file("m-Q4_K_M-00001-of-00002.gguf", 10, true), 8_192),
            Err(SPLIT)
        );
        assert_eq!(check(&file("M-00001-OF-00003.GGUF", 10, true), 8_192), Err(SPLIT));
        assert_eq!(check(&file("mmproj-m-f16.gguf", 10, true), 8_192), Err(PROJECTOR));
        assert_eq!(check(&file("m.imatrix.gguf", 10, true), 8_192), Err(PROJECTOR));
        assert_eq!(check(&file("m.gguf", 10, false), 8_192), Err(NOT_LFS));
        assert_eq!(check(&file("m.gguf", 65 << 30, true), 8_192), Err(TOO_LARGE));
        assert_eq!(check(&file("m.gguf", 10, true), 2_048), Err(SHORT_CONTEXT));
        assert_eq!(check(&file("m b.gguf", 10, true), 8_192), Err(BAD_NAME));
    }

    #[test]
    fn buckets_contexts_and_recommendations() {
        assert!(SizeBucket::Lt3.contains(2_999_999_999));
        assert!(SizeBucket::B3to9.contains(3_000_000_000));
        assert!(SizeBucket::Gt40.contains(70_000_000_000));
        assert_eq!(install_context(Some(32_768), 8_192), 8_192);
        assert_eq!(install_context(Some(4_096), 8_192), 4_096);
        assert_eq!(install_context(None, 8_192), 8_192);

        use FitLevel::*;
        let files = [(Some(16.0), Gpu), (Some(8.5), Gpu), (Some(6.6), Gpu), (Some(4.9), Gpu)];
        assert_eq!(recommended(&files), Some(1), "the most bits up to 8.5");
        let files = [
            (Some(8.5), Partial),
            (Some(4.9), Cpu),
            (Some(3.0), Partial),
            (Some(2.0), TooBig),
        ];
        assert_eq!(recommended(&files), Some(1), "closest to 4.85");
        assert_eq!(recommended(&[(Some(4.0), TooBig), (None, Gpu)]), None);
    }
}
