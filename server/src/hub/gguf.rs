//! A streaming reader for the key–value header of a GGUF file: just enough
//! to know a model's shape (layers, heads, embedding width, native context)
//! for the fit estimate, without downloading the file.
//!
//! Memory is bounded for the Pi's 1 GB: everything it doesn't keep is
//! skipped through one fixed 64 KiB buffer, keys are at most 256 bytes and
//! kept strings at most 64. It reads at most `byte_cap` bytes in all.

use serde::{Deserialize, Serialize};
use std::io::Read;

/// A model's shape, from its GGUF header (or the Hub's `gguf` summary for
/// `parameter_count`). Server-side only: never sent to clients.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct ArchInfo {
    /// `general.architecture`, e.g. "qwen2".
    pub architecture: String,
    /// `general.parameter_count`, or the Hub's `gguf.total`.
    #[serde(default)]
    pub parameter_count: Option<u64>,
    /// `{arch}.block_count`.
    pub block_count: u32,
    /// `{arch}.attention.head_count`.
    pub head_count: u32,
    /// `{arch}.attention.head_count_kv` (`head_count` if absent).
    pub head_count_kv: u32,
    /// `{arch}.embedding_length`.
    pub embedding_length: u32,
    /// `{arch}.attention.key_length`.
    #[serde(default)]
    pub key_length: Option<u32>,
    /// `{arch}.attention.value_length`.
    #[serde(default)]
    pub value_length: Option<u32>,
    /// `{arch}.context_length`: the native maximum.
    #[serde(default)]
    pub context_length: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GgufError {
    BadMagic,
    UnsupportedVersion(u32),
    TooManyKeys(u64),
    KeyTooLong(u64),
    BadType(u32),
    /// `byte_cap` (or the end of the stream) came before the keys it needs.
    Truncated,
    /// The header ended without this key.
    Missing(&'static str),
    Io(String),
}

impl std::fmt::Display for GgufError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GgufError::BadMagic => write!(f, "not a GGUF file"),
            GgufError::UnsupportedVersion(v) => write!(f, "GGUF version {v} isn't supported"),
            GgufError::TooManyKeys(n) => write!(f, "{n} header keys is too many"),
            GgufError::KeyTooLong(n) => write!(f, "a {n}-byte header key is too long"),
            GgufError::BadType(t) => write!(f, "unknown GGUF value type {t}"),
            GgufError::Truncated => write!(f, "the header was cut off before the model's shape"),
            GgufError::Missing(key) => write!(f, "the header has no {key}"),
            GgufError::Io(e) => write!(f, "reading the header failed: {e}"),
        }
    }
}

impl std::error::Error for GgufError {}

const MAGIC: &[u8; 4] = b"GGUF";
const MAX_KV_COUNT: u64 = 65_536;
const MAX_KEY_LEN: u64 = 256;
const MAX_KEPT_STRING: u64 = 64;
const SKIP_BUFFER: usize = 64 * 1024;
/// Held `{arch}.*` keys seen before `general.architecture`.
const MAX_PENDING: usize = 64;
/// Arrays nested in arrays (no real header has them deeper than this).
const MAX_DEPTH: u32 = 4;

/// The `{arch}.` suffixes it keeps.
const SUFFIXES: [&str; 7] = [
    "block_count",
    "attention.head_count",
    "attention.head_count_kv",
    "embedding_length",
    "attention.key_length",
    "attention.value_length",
    "context_length",
];

/// Counts bytes and refuses to read past the cap.
struct Capped<R> {
    inner: R,
    read: u64,
    cap: u64,
    buf: Box<[u8]>,
}

impl<R: Read> Capped<R> {
    fn exact(&mut self, out: &mut [u8]) -> Result<(), GgufError> {
        if self.read + out.len() as u64 > self.cap {
            return Err(GgufError::Truncated);
        }
        self.inner.read_exact(out).map_err(|e| match e.kind() {
            std::io::ErrorKind::UnexpectedEof => GgufError::Truncated,
            _ => GgufError::Io(e.to_string()),
        })?;
        self.read += out.len() as u64;
        Ok(())
    }

    fn u32(&mut self) -> Result<u32, GgufError> {
        let mut b = [0u8; 4];
        self.exact(&mut b)?;
        Ok(u32::from_le_bytes(b))
    }

    fn u64(&mut self) -> Result<u64, GgufError> {
        let mut b = [0u8; 8];
        self.exact(&mut b)?;
        Ok(u64::from_le_bytes(b))
    }

    /// Skips `n` bytes through the fixed buffer.
    fn skip(&mut self, mut n: u64) -> Result<(), GgufError> {
        if self.read.saturating_add(n) > self.cap {
            return Err(GgufError::Truncated);
        }
        let mut buf = std::mem::take(&mut self.buf);
        let result = (|| {
            while n > 0 {
                let take = n.min(buf.len() as u64) as usize;
                self.exact(&mut buf[..take])?;
                n -= take as u64;
            }
            Ok(())
        })();
        self.buf = buf;
        result
    }
}

/// A value it may keep: an unsigned integer (an int array's largest
/// element), a short string, or something it skipped.
#[derive(Debug, Clone, PartialEq)]
enum Value {
    Int(u64),
    Str(String),
    Other,
}

fn scalar_size(t: u32) -> Option<u64> {
    match t {
        0 | 1 | 7 => Some(1),
        2 | 3 => Some(2),
        4..=6 => Some(4),
        10..=12 => Some(8),
        _ => None,
    }
}

/// Reads an integer scalar of type `t` as u64 (negative: None).
fn read_int<R: Read>(r: &mut Capped<R>, t: u32) -> Result<Option<u64>, GgufError> {
    let size = scalar_size(t).ok_or(GgufError::BadType(t))? as usize;
    let mut b = [0u8; 8];
    r.exact(&mut b[..size])?;
    Ok(match t {
        0 => Some(u64::from(b[0])),
        1 => u64::try_from(b[0] as i8).ok(),
        2 => Some(u64::from(u16::from_le_bytes([b[0], b[1]]))),
        3 => u64::try_from(i16::from_le_bytes([b[0], b[1]])).ok(),
        4 => Some(u64::from(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))),
        5 => u64::try_from(i32::from_le_bytes([b[0], b[1], b[2], b[3]])).ok(),
        10 => Some(u64::from_le_bytes(b)),
        11 => u64::try_from(i64::from_le_bytes(b)).ok(),
        // Floats and bools aren't counts.
        _ => None,
    })
}

/// Reads (keeping) or skips one value of type `t`.
fn read_value<R: Read>(r: &mut Capped<R>, t: u32, keep: bool, depth: u32) -> Result<Value, GgufError> {
    match t {
        8 => {
            let len = r.u64()?;
            if keep && len <= MAX_KEPT_STRING {
                let mut b = vec![0u8; len as usize];
                r.exact(&mut b)?;
                return Ok(String::from_utf8(b).map_or(Value::Other, Value::Str));
            }
            r.skip(len)?;
            Ok(Value::Other)
        }
        9 => {
            if depth >= MAX_DEPTH {
                return Err(GgufError::BadType(t));
            }
            let elem = r.u32()?;
            let count = r.u64()?;
            if let Some(size) = scalar_size(elem) {
                // Integer arrays of a kept key (per-layer head counts): the largest.
                if keep && !matches!(elem, 6 | 7 | 12) {
                    let mut max = None;
                    for _ in 0..count {
                        max = max.max(read_int(r, elem)?);
                    }
                    return Ok(max.map_or(Value::Other, Value::Int));
                }
                r.skip(count.checked_mul(size).ok_or(GgufError::Truncated)?)?;
                return Ok(Value::Other);
            }
            for _ in 0..count {
                read_value(r, elem, false, depth + 1)?;
            }
            Ok(Value::Other)
        }
        _ if keep => Ok(read_int(r, t)?.map_or(Value::Other, Value::Int)),
        _ => {
            r.skip(scalar_size(t).ok_or(GgufError::BadType(t))?)?;
            Ok(Value::Other)
        }
    }
}

#[derive(Default)]
struct Found {
    architecture: Option<String>,
    parameter_count: Option<u64>,
    /// By suffix index in [`SUFFIXES`].
    values: [Option<u64>; 7],
    seen: [bool; 7],
    /// `(prefix, suffix index, value)` for `{x}.*` keys before the architecture was known.
    pending: Vec<(String, usize, u64)>,
}

impl Found {
    fn complete(&self) -> bool {
        self.architecture.is_some() && self.parameter_count.is_some() && self.seen.iter().all(|s| *s)
    }

    fn info(&self) -> Result<ArchInfo, GgufError> {
        let architecture = self
            .architecture
            .clone()
            .ok_or(GgufError::Missing("general.architecture"))?;
        let get = |i: usize| self.values[i].and_then(|v| u32::try_from(v).ok());
        let need = |i: usize, key: &'static str| get(i).filter(|v| *v > 0).ok_or(GgufError::Missing(key));
        let head_count = need(1, "{arch}.attention.head_count")?;
        Ok(ArchInfo {
            parameter_count: self.parameter_count,
            block_count: need(0, "{arch}.block_count")?,
            head_count,
            head_count_kv: get(2).filter(|v| *v > 0).unwrap_or(head_count),
            embedding_length: need(3, "{arch}.embedding_length")?,
            key_length: get(4).filter(|v| *v > 0),
            value_length: get(5).filter(|v| *v > 0),
            context_length: get(6).filter(|v| *v > 0),
            architecture,
        })
    }

    fn set(&mut self, index: usize, value: u64) {
        self.values[index] = Some(value);
        self.seen[index] = true;
    }
}

/// The suffix index of `key` if it's `{prefix}.{suffix}` for a kept suffix.
fn split_arch_key(key: &str) -> Option<(&str, usize)> {
    SUFFIXES.iter().enumerate().find_map(|(i, suffix)| {
        let prefix = key.strip_suffix(suffix)?.strip_suffix('.')?;
        (!prefix.is_empty() && !prefix.starts_with("general")).then_some((prefix, i))
    })
}

/// Reads the model's shape from the start of a GGUF file.
///
/// Stops once every key it wants has been seen, at the end of the
/// key–value pairs, or at `byte_cap`. At the cap it still answers if the
/// keys the fit estimate needs (architecture, layers, heads, embedding) are
/// in; otherwise it's [`GgufError::Truncated`].
pub fn read_arch(r: impl Read, byte_cap: u64) -> Result<ArchInfo, GgufError> {
    let mut r = Capped {
        inner: r,
        read: 0,
        cap: byte_cap,
        buf: vec![0u8; SKIP_BUFFER].into_boxed_slice(),
    };
    let mut magic = [0u8; 4];
    r.exact(&mut magic).map_err(|e| match e {
        GgufError::Truncated => GgufError::BadMagic,
        e => e,
    })?;
    if &magic != MAGIC {
        return Err(GgufError::BadMagic);
    }
    let version = r.u32()?;
    if !(2..=3).contains(&version) {
        return Err(GgufError::UnsupportedVersion(version));
    }
    let _tensor_count = r.u64()?;
    let kv_count = r.u64()?;
    if kv_count > MAX_KV_COUNT {
        return Err(GgufError::TooManyKeys(kv_count));
    }
    let mut found = Found::default();
    let mut key = Vec::with_capacity(MAX_KEY_LEN as usize);
    for _ in 0..kv_count {
        let step = (|| -> Result<(), GgufError> {
            let len = r.u64()?;
            if len > MAX_KEY_LEN {
                return Err(GgufError::KeyTooLong(len));
            }
            key.resize(len as usize, 0);
            r.exact(&mut key)?;
            let key = String::from_utf8_lossy(&key).into_owned();
            let t = r.u32()?;
            let arch_key = split_arch_key(&key);
            let wanted = key == "general.architecture"
                || key == "general.parameter_count"
                || arch_key.is_some_and(|(prefix, _)| found.architecture.as_deref().is_none_or(|arch| arch == prefix));
            let value = read_value(&mut r, t, wanted, 0)?;
            match (key.as_str(), value) {
                ("general.architecture", Value::Str(arch)) => {
                    for (prefix, i, v) in std::mem::take(&mut found.pending) {
                        if prefix == arch {
                            found.set(i, v);
                        }
                    }
                    found.architecture = Some(arch);
                }
                ("general.parameter_count", Value::Int(n)) => found.parameter_count = Some(n),
                (_, Value::Int(v)) => {
                    if let Some((prefix, i)) = arch_key {
                        match &found.architecture {
                            Some(arch) if arch == prefix => found.set(i, v),
                            Some(_) => {}
                            None if found.pending.len() < MAX_PENDING => found.pending.push((prefix.to_string(), i, v)),
                            None => {}
                        }
                    }
                }
                _ => {}
            }
            Ok(())
        })();
        match step {
            Ok(()) => {}
            // The cap: fine if the shape is in.
            Err(GgufError::Truncated) => return found.info().map_err(|_| GgufError::Truncated),
            Err(e) => return Err(e),
        }
        if found.complete() {
            break;
        }
    }
    found.info()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Builds GGUF headers for tests.
    pub struct Writer(pub Vec<u8>);

    impl Writer {
        pub fn new(version: u32, kv_count: u64) -> Writer {
            let mut w = Writer(Vec::new());
            w.0.extend_from_slice(MAGIC);
            w.0.extend_from_slice(&version.to_le_bytes());
            w.0.extend_from_slice(&0u64.to_le_bytes());
            w.0.extend_from_slice(&kv_count.to_le_bytes());
            w
        }

        fn string(&mut self, s: &str) {
            self.0.extend_from_slice(&(s.len() as u64).to_le_bytes());
            self.0.extend_from_slice(s.as_bytes());
        }

        pub fn str(mut self, key: &str, value: &str) -> Self {
            self.string(key);
            self.0.extend_from_slice(&8u32.to_le_bytes());
            self.string(value);
            self
        }

        pub fn u32(mut self, key: &str, value: u32) -> Self {
            self.string(key);
            self.0.extend_from_slice(&4u32.to_le_bytes());
            self.0.extend_from_slice(&value.to_le_bytes());
            self
        }

        pub fn u64(mut self, key: &str, value: u64) -> Self {
            self.string(key);
            self.0.extend_from_slice(&10u32.to_le_bytes());
            self.0.extend_from_slice(&value.to_le_bytes());
            self
        }

        pub fn f32(mut self, key: &str, value: f32) -> Self {
            self.string(key);
            self.0.extend_from_slice(&6u32.to_le_bytes());
            self.0.extend_from_slice(&value.to_le_bytes());
            self
        }

        pub fn strings(mut self, key: &str, values: &[&str]) -> Self {
            self.string(key);
            self.0.extend_from_slice(&9u32.to_le_bytes());
            self.0.extend_from_slice(&8u32.to_le_bytes());
            self.0.extend_from_slice(&(values.len() as u64).to_le_bytes());
            for v in values {
                self.string(v);
            }
            self
        }

        pub fn i32s(mut self, key: &str, values: &[i32]) -> Self {
            self.string(key);
            self.0.extend_from_slice(&9u32.to_le_bytes());
            self.0.extend_from_slice(&5u32.to_le_bytes());
            self.0.extend_from_slice(&(values.len() as u64).to_le_bytes());
            for v in values {
                self.0.extend_from_slice(&v.to_le_bytes());
            }
            self
        }
    }

    /// The 7B test model's header keys, as llama.cpp writes them.
    pub fn qwen7b() -> Writer {
        Writer::new(3, 9)
            .str("general.architecture", "qwen2")
            .str("general.name", "Qwen2.5 7B Instruct")
            .u64("general.parameter_count", 7_615_616_512)
            .u32("qwen2.block_count", 28)
            .u32("qwen2.context_length", 32_768)
            .u32("qwen2.embedding_length", 3_584)
            .u32("qwen2.attention.head_count", 28)
            .u32("qwen2.attention.head_count_kv", 4)
            .f32("qwen2.rope.freq_base", 1e6)
    }

    pub fn qwen7b_arch() -> ArchInfo {
        ArchInfo {
            architecture: "qwen2".into(),
            parameter_count: Some(7_615_616_512),
            block_count: 28,
            head_count: 28,
            head_count_kv: 4,
            embedding_length: 3_584,
            key_length: None,
            value_length: None,
            context_length: Some(32_768),
        }
    }

    #[test]
    fn a_header_parses() {
        assert_eq!(read_arch(&qwen7b().0[..], 1 << 24).unwrap(), qwen7b_arch());
    }

    #[test]
    fn a_big_string_array_before_the_arch_keys_is_skipped() {
        let token = "x".repeat(1_000);
        let tokens: Vec<&str> = std::iter::repeat_n(token.as_str(), 3_000).collect();
        let w = Writer::new(3, 6)
            .strings("tokenizer.ggml.tokens", &tokens)
            .u32("llama.block_count", 32)
            .str("general.architecture", "llama")
            .u32("llama.attention.head_count", 32)
            .i32s("llama.attention.head_count_kv", &[8, 8, 4])
            .u32("llama.embedding_length", 4_096);
        assert!(w.0.len() > 2 << 20);
        let info = read_arch(&w.0[..], 1 << 24).unwrap();
        assert_eq!(
            (
                info.block_count,
                info.head_count,
                info.head_count_kv,
                info.embedding_length
            ),
            (32, 32, 8, 4_096),
            "the block count came before the architecture, and per-layer KV heads give the largest"
        );
        assert_eq!((info.parameter_count, info.context_length), (None, None));
    }

    #[test]
    fn truncation_bad_magic_and_versions() {
        let full = qwen7b().0;
        // Cut off before the shape: truncated, whether by the cap or the stream.
        assert_eq!(read_arch(&full[..], 60), Err(GgufError::Truncated));
        assert_eq!(read_arch(&full[..60], 1 << 24), Err(GgufError::Truncated));
        // Cut off after it (the parameter count and the rest missing): still fine.
        let shape_end = full.len() - 30;
        let partial = read_arch(&full[..shape_end], 1 << 24).unwrap();
        assert_eq!(partial.block_count, 28);

        let mut bad = full.clone();
        bad[0] = b'X';
        assert_eq!(read_arch(&bad[..], 1 << 24), Err(GgufError::BadMagic));
        assert_eq!(read_arch(&b"GG"[..], 1 << 24), Err(GgufError::BadMagic));
        let mut v1 = full.clone();
        v1[4..8].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(read_arch(&v1[..], 1 << 24), Err(GgufError::UnsupportedVersion(1)));
        let v2 = Writer::new(2, 0);
        assert_eq!(
            read_arch(&v2.0[..], 1 << 24),
            Err(GgufError::Missing("general.architecture"))
        );
    }

    #[test]
    fn oversized_keys_and_counts_are_refused() {
        let long = "k".repeat(257);
        let w = Writer::new(3, 1).u32(&long, 1);
        assert_eq!(read_arch(&w.0[..], 1 << 24), Err(GgufError::KeyTooLong(257)));
        let w = Writer::new(3, 65_537);
        assert_eq!(read_arch(&w.0[..], 1 << 24), Err(GgufError::TooManyKeys(65_537)));
    }
}
