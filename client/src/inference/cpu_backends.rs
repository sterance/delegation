//! Keeps llama.cpp off CPU code this machine can't run.
//!
//! A llama.cpp build ships one CPU backend library per instruction-set level
//! (`ggml-cpu-haswell.dll`, `ggml-cpu-zen4.dll`, ...) and, at start-up, loads
//! the best one *according to CPUID*. It doesn't check that the OS has
//! enabled the register state (XCR0), so on a machine whose CPU reports
//! AVX-512 but whose OS has it switched off it picks an AVX-512 library and
//! dies with an illegal instruction (`0xC000001D`), in every variant, CPU
//! and GPU alike.
//!
//! So before a build is used, the libraries needing what the OS hasn't
//! enabled are renamed to `<name>.disabled` (llama.cpp only loads files
//! with the library extension) and llama.cpp picks the best of the rest.
//! When the OS has it enabled again, they're renamed back. Libraries this
//! doesn't know are left alone.

use crate::hardware::cpu_features;
use log::{info, warn};
use protocol::hardware::Avx512;
use std::path::Path;

pub const DISABLED: &str = ".disabled";

/// The CPU backends built with AVX-512 (ggml's `GGML_CPU_ALL_VARIANTS`).
const NEED_AVX512: &[&str] = &[
    "skylakex",
    "cannonlake",
    "cascadelake",
    "icelake",
    "cooperlake",
    "zen4",
    "sapphirerapids",
];
/// The ones built with AVX but not AVX-512.
const NEED_AVX: &[&str] = &["sandybridge", "ivybridge", "piledriver", "haswell", "alderlake"];

/// What the OS lets programs use.
#[derive(Debug, Clone, Copy)]
pub struct Usable {
    pub avx: bool,
    pub avx512: bool,
}

impl Usable {
    pub fn here() -> Usable {
        Usable {
            avx: cpu_features::avx_usable(),
            // Unsupported: ggml won't pick those libraries anyway, so
            // there's no need to touch them.
            avx512: cpu_features::avx512() != Some(Avx512::DisabledByOs),
        }
    }
}

/// The level of a CPU backend library, e.g. "zen4" for `ggml-cpu-zen4.dll`
/// or `libggml-cpu-zen4.so`; None for any other file.
fn level(name: &str) -> Option<&str> {
    let name = name.strip_suffix(DISABLED).unwrap_or(name);
    let library = name.ends_with(".dll") || name.ends_with(".so") || name.contains(".so.");
    let rest = name.strip_prefix("lib").unwrap_or(name).strip_prefix("ggml-cpu-")?;
    library.then(|| rest.split('.').next().unwrap_or(rest))
}

/// Whether llama.cpp may load the library of `level`.
fn allowed(level: &str, usable: Usable) -> bool {
    if NEED_AVX512.contains(&level) {
        usable.avx && usable.avx512
    } else if NEED_AVX.contains(&level) {
        usable.avx
    } else {
        true
    }
}

/// Renames the CPU backend libraries in `dir` so llama.cpp only sees the
/// ones it can run here. Returns the levels now disabled. Cheap; call it
/// before every use of a build.
pub fn guard(dir: &Path, usable: Usable) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return vec![];
    };
    let mut disabled = vec![];
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(level) = level(&name) else { continue };
        let is_disabled = name.ends_with(DISABLED);
        let allow = allowed(level, usable);
        let path = entry.path();
        match (allow, is_disabled) {
            (false, false) => {
                let to = dir.join(format!("{name}{DISABLED}"));
                match std::fs::rename(&path, &to) {
                    Ok(()) => {
                        info!(target: "runtime", "disabled {name}: it needs instructions the OS hasn't enabled");
                        disabled.push(level.to_string());
                    }
                    Err(e) => warn!(target: "runtime", "couldn't disable {name}: {e}"),
                }
            }
            (false, true) => disabled.push(level.to_string()),
            (true, true) => {
                let to = dir.join(name.strip_suffix(DISABLED).unwrap_or(&name));
                match std::fs::rename(&path, &to) {
                    Ok(()) => info!(target: "runtime", "re-enabled {}: the OS supports it now", to.display()),
                    Err(e) => {
                        warn!(target: "runtime", "couldn't re-enable {name}: {e}");
                        disabled.push(level.to_string());
                    }
                }
            }
            (true, false) => {}
        }
    }
    disabled.sort();
    disabled
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inference::store::tests::TempDir;

    const OFF: Usable = Usable {
        avx: true,
        avx512: false,
    };
    const ON: Usable = Usable {
        avx: true,
        avx512: true,
    };

    fn names(dir: &Path) -> Vec<String> {
        let mut n: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        n.sort();
        n
    }

    #[test]
    fn levels_are_read_from_file_names() {
        assert_eq!(level("ggml-cpu-zen4.dll"), Some("zen4"));
        assert_eq!(level("ggml-cpu-zen4.dll.disabled"), Some("zen4"));
        assert_eq!(level("libggml-cpu-haswell.so"), Some("haswell"));
        assert_eq!(level("ggml-cpu.dll"), None);
        assert_eq!(level("ggml-cuda.dll"), None);
        assert_eq!(level("LICENSE-ggml-cpu-x"), None);
    }

    #[test]
    fn avx512_libraries_are_disabled_and_restored() {
        let dir = TempDir::new("cpu-backends");
        for f in [
            "ggml-cpu-zen4.dll",
            "ggml-cpu-skylakex.dll",
            "ggml-cpu-haswell.dll",
            "ggml-cpu-x64.dll",
            "ggml-cuda.dll",
        ] {
            std::fs::write(dir.0.join(f), b"x").unwrap();
        }
        assert_eq!(guard(&dir.0, OFF), ["skylakex", "zen4"]);
        assert_eq!(
            names(&dir.0),
            [
                "ggml-cpu-haswell.dll",
                "ggml-cpu-skylakex.dll.disabled",
                "ggml-cpu-x64.dll",
                "ggml-cpu-zen4.dll.disabled",
                "ggml-cuda.dll"
            ]
        );
        // Again: nothing changes, still reported.
        assert_eq!(guard(&dir.0, OFF), ["skylakex", "zen4"]);

        assert!(guard(&dir.0, ON).is_empty());
        assert!(names(&dir.0).iter().all(|n| !n.ends_with(DISABLED)));
    }

    #[test]
    fn without_avx_only_the_plain_ones_stay() {
        let dir = TempDir::new("cpu-backends-noavx");
        for f in ["libggml-cpu-haswell.so", "libggml-cpu-sse42.so", "libggml-cpu-x64.so"] {
            std::fs::write(dir.0.join(f), b"x").unwrap();
        }
        let none = Usable {
            avx: false,
            avx512: true,
        };
        assert_eq!(guard(&dir.0, none), ["haswell"]);
    }
}
