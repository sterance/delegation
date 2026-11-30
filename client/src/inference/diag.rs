//! Diagnostics for a llama.cpp build that won't run here. Nothing in this
//! module changes which build is used; it only finds out *why* one fails
//! and writes it to the log (target `runtime-diag`), with a one-line summary
//! for the error the inventory shows.
//!
//! When `llama-server --list-devices` crashes (a Windows NTSTATUS exit code
//! such as `0xC000001D`, or a signal on Linux) it usually prints nothing,
//! and anything it did print to a piped stdout is lost in the crash. So:
//!
//! - the exit code is decoded (`0xC000001D` is `STATUS_ILLEGAL_INSTRUCTION`);
//! - on Windows, the "Application Error" event Windows writes for the crash
//!   is read back: it names the **faulting module** (the DLL it died in);
//! - the build is run again with its ggml backend libraries one at a time
//!   (in a scratch directory of hard links), which shows which library
//!   brings the crash in;
//! - the CPU's instruction sets are logged twice: what CPUID reports, and
//!   what is actually usable (the OS has to enable AVX / AVX-512 state in
//!   XCR0). ggml picks its CPU backend from CPUID, so a mismatch there is a
//!   classic cause of an illegal-instruction crash;
//! - the files of the build, the processor environment variables and
//!   whether a hypervisor is present are logged.

use super::process;
use log::{debug, info, warn};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime};

const TARGET: &str = "runtime-diag";
/// How long one bisection run may take. Crashes are immediate.
const TRIAL_TIMEOUT: Duration = Duration::from_secs(15);
/// Most output logged from one run.
const MAX_LOGGED: usize = 16 * 1024;

// ---------------- running --list-devices ----------------

/// One run of `llama-server --list-devices`.
pub struct Run {
    /// None: it was killed after the timeout.
    pub status: Option<ExitStatus>,
    pub out: String,
    pub err: String,
    pub elapsed: Duration,
}

impl Run {
    /// The last non-empty lines of stderr then stdout.
    pub fn tail(&self, lines: usize) -> String {
        let all = format!("{}\n{}", self.err, self.out);
        let all: Vec<&str> = all.lines().filter(|l| !l.trim().is_empty()).collect();
        let tail = all[all.len().saturating_sub(lines)..].join("\n");
        if tail.is_empty() {
            "(it printed nothing)".to_string()
        } else {
            tail
        }
    }

    pub fn outcome(&self) -> String {
        match &self.status {
            Some(status) => describe_exit(status),
            None => "didn't finish (killed after the timeout)".to_string(),
        }
    }

    pub fn crashed(&self) -> bool {
        self.status.as_ref().is_some_and(is_crash)
    }
}

/// Runs `exe --list-devices` in the exe's directory.
pub fn run_list_devices(exe: &Path, timeout: Duration) -> Result<Run, String> {
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("--list-devices")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    if let Some(dir) = exe.parent() {
        cmd.current_dir(dir);
    }
    process::before_spawn(&mut cmd);
    let started = Instant::now();
    let mut child = cmd.spawn().map_err(|e| format!("couldn't start it: {e}"))?;
    process::after_spawn_std(&child);
    let read = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(pipe) = pipe {
                let _ = pipe.take(256 * 1024).read_to_end(&mut bytes);
            }
            // Lossy: a crash can cut a UTF-8 sequence, and Windows tools
            // may print in the console code page.
            String::from_utf8_lossy(&bytes).into_owned()
        })
    };
    let stdout = read(child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let stderr = read(child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if started.elapsed() >= timeout => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => return Err(format!("couldn't wait for it: {e}")),
        }
    };
    let elapsed = started.elapsed();
    Ok(Run {
        status,
        out: stdout.join().unwrap_or_default(),
        err: stderr.join().unwrap_or_default(),
        elapsed,
    })
}

/// One line per check, whatever the result; the full output at debug.
pub fn log_run(variant: &str, exe: &Path, run: &Run) {
    info!(
        target: TARGET,
        "llama.cpp {variant}: `{} --list-devices` -> {} after {} ms (stdout {} bytes, stderr {} bytes)",
        exe.display(),
        run.outcome(),
        run.elapsed.as_millis(),
        run.out.len(),
        run.err.len()
    );
    debug!(target: TARGET, "llama.cpp {variant} --list-devices stdout:\n{}", clip(&run.out));
    debug!(target: TARGET, "llama.cpp {variant} --list-devices stderr:\n{}", clip(&run.err));
}

fn clip(text: &str) -> &str {
    if text.len() <= MAX_LOGGED {
        return text;
    }
    let mut end = MAX_LOGGED;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

// ---------------- exit codes ----------------

/// The NTSTATUS codes a crashing llama-server is likely to exit with.
pub fn ntstatus(code: u32) -> Option<(&'static str, &'static str)> {
    Some(match code {
        0xC000_001D => (
            "STATUS_ILLEGAL_INSTRUCTION",
            "it ran a CPU instruction this processor (or OS) doesn't support",
        ),
        0xC000_0096 => ("STATUS_PRIVILEGED_INSTRUCTION", "it ran a privileged CPU instruction"),
        0xC000_0005 => ("STATUS_ACCESS_VIOLATION", "it read or wrote memory it doesn't own"),
        0xC000_0409 => (
            "STATUS_STACK_BUFFER_OVERRUN",
            "it aborted itself (fail-fast: abort(), a failed assert or a detected corruption)",
        ),
        0xC000_0135 => ("STATUS_DLL_NOT_FOUND", "a DLL it needs is missing"),
        0xC000_0139 => (
            "STATUS_ENTRYPOINT_NOT_FOUND",
            "a DLL it loaded lacks a function it needs (wrong version?)",
        ),
        0xC000_0142 => ("STATUS_DLL_INIT_FAILED", "a DLL's initialisation failed"),
        0xC000_007B => (
            "STATUS_INVALID_IMAGE_FORMAT",
            "an executable or DLL is for another architecture or damaged",
        ),
        0xC000_00FD => ("STATUS_STACK_OVERFLOW", "it overflowed its stack"),
        0xC000_0094 => ("STATUS_INTEGER_DIVIDE_BY_ZERO", "it divided by zero"),
        0xC000_0374 => ("STATUS_HEAP_CORRUPTION", "its heap was corrupted"),
        0xC000_0017 => ("STATUS_NO_MEMORY", "it ran out of memory"),
        0xC000_0022 => ("STATUS_ACCESS_DENIED", "it was denied access (antivirus, or a policy?)"),
        0xC000_013A => ("STATUS_CONTROL_C_EXIT", "it was interrupted"),
        _ => return None,
    })
}

pub fn describe_code(code: i32) -> String {
    let raw = code as u32;
    match ntstatus(raw) {
        Some((name, meaning)) => format!("exit code 0x{raw:08X} = {name}: {meaning}"),
        None if raw >= 0xC000_0000 => format!("exit code 0x{raw:08X}, a Windows NTSTATUS error: it crashed"),
        None => format!("exit code {code}"),
    }
}

pub fn describe_exit(status: &ExitStatus) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            let name = match signal {
                libc::SIGILL => "SIGILL: it ran a CPU instruction this processor doesn't support",
                libc::SIGSEGV => "SIGSEGV: it accessed memory it doesn't own",
                libc::SIGABRT => "SIGABRT: it aborted itself",
                libc::SIGBUS => "SIGBUS: a bad memory access",
                libc::SIGFPE => "SIGFPE: an arithmetic fault",
                libc::SIGKILL => "SIGKILL: killed (out of memory?)",
                _ => "a signal",
            };
            return format!("killed by signal {signal} = {name}");
        }
    }
    match status.code() {
        Some(code) => describe_code(code),
        None => status.to_string(),
    }
}

/// It crashed rather than exiting with an error of its own.
pub fn is_crash(status: &ExitStatus) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if status.signal().is_some() {
            return true;
        }
    }
    status.code().is_some_and(|c| (c as u32) >= 0xC000_0000)
}

// ---------------- the crash investigation ----------------

/// Everything there is to find out about a crashed check. Logs the details
/// and returns a short summary for the inventory's error.
pub fn investigate_crash(variant: &str, exe: &Path, run: &Run, started: SystemTime) -> String {
    warn!(target: TARGET, "==== llama.cpp {variant} crashed: investigating ====");
    warn!(target: TARGET, "{variant}: {}", run.outcome());
    warn!(
        target: TARGET,
        "{variant}: it printed {} bytes to stdout and {} to stderr before dying (output still buffered in a \
         crashing process is lost, so 'nothing' doesn't prove it crashed before printing)",
        run.out.len(),
        run.err.len()
    );
    if !run.err.is_empty() {
        warn!(target: TARGET, "{variant} stderr:\n{}", clip(&run.err));
    }
    if !run.out.is_empty() {
        warn!(target: TARGET, "{variant} stdout:\n{}", clip(&run.out));
    }
    let mut summary = vec![];

    if let Some(dir) = exe.parent() {
        warn!(target: TARGET, "{variant}: files in {}:\n{}", dir.display(), listing(dir));
    }

    let cpu = cpu_report();
    warn!(target: TARGET, "cpu: {}", cpu.text);
    if let Some(mismatch) = &cpu.mismatch {
        summary.push(mismatch.clone());
    }
    warn!(target: TARGET, "environment: {}", environment());

    if cfg!(windows) {
        match crash_event(exe, started) {
            Some(event) => {
                warn!(target: TARGET, "{variant}: the Windows Application Error event for it:\n{}", event.text);
                if let Some(module) = event.module {
                    summary.insert(
                        0,
                        format!(
                            "Windows says it crashed in {module}{}",
                            event.offset.map(|o| format!(" at offset {o}")).unwrap_or_default()
                        ),
                    );
                }
            }
            None => warn!(
                target: TARGET,
                "{variant}: found no Windows Application Error event for it (Event Viewer > Windows Logs > \
                 Application, source 'Application Error', may still have it)"
            ),
        }
    }

    if let Some(found) = bisect(variant, exe) {
        summary.push(found);
    }
    warn!(target: TARGET, "==== end of the investigation of llama.cpp {variant} ====");

    if summary.is_empty() {
        "nothing conclusive; see the client log (runtime-diag)".to_string()
    } else {
        format!("{}. Details in the client log (runtime-diag)", summary.join(". "))
    }
}

/// `name  size` per file, sorted.
fn listing(dir: &Path) -> String {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return "(can't read the directory)".to_string();
    };
    let mut files: Vec<(String, u64)> = entries
        .flatten()
        .map(|e| {
            let size = e.metadata().map(|m| m.len()).unwrap_or(0);
            (e.file_name().to_string_lossy().into_owned(), size)
        })
        .collect();
    files.sort();
    files
        .iter()
        .map(|(name, size)| format!("  {name}  {size}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn environment() -> String {
    let vars = [
        "PROCESSOR_ARCHITECTURE",
        "PROCESSOR_ARCHITEW6432",
        "PROCESSOR_IDENTIFIER",
        "NUMBER_OF_PROCESSORS",
        "GGML_BACKEND_PATH",
        "CUDA_VISIBLE_DEVICES",
        "CUDA_PATH",
    ];
    let mut parts: Vec<String> = vars
        .iter()
        .filter_map(|v| std::env::var(v).ok().map(|val| format!("{v}={val}")))
        .collect();
    parts.push(format!("built for {} {}", std::env::consts::OS, std::env::consts::ARCH));
    parts.join("; ")
}

// ---------------- the Windows crash event ----------------

pub struct CrashEvent {
    pub text: String,
    pub module: Option<String>,
    pub offset: Option<String>,
}

/// The "Application Error" event (ID 1000) Windows Error Reporting wrote
/// for this crash: it has the faulting module and offset. Written a moment
/// after the process dies, so this polls for a few seconds.
fn crash_event(exe: &Path, since: SystemTime) -> Option<CrashEvent> {
    let window_ms = since.elapsed().unwrap_or_default().as_millis() + 60_000;
    let query = format!(
        "*[System[Provider[@Name='Application Error'] and (EventID=1000) and \
         TimeCreated[timediff(@SystemTime) <= {window_ms}]]]"
    );
    let exe_text = exe.to_string_lossy().to_lowercase();
    for attempt in 0..6 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_secs(1));
        }
        let mut cmd = std::process::Command::new("wevtutil");
        cmd.args([
            "qe",
            "Application",
            &format!("/q:{query}"),
            "/rd:true",
            "/c:20",
            "/f:text",
        ])
        .stdin(std::process::Stdio::null());
        process::before_spawn(&mut cmd);
        let output = match cmd.output() {
            Ok(o) => o,
            Err(e) => {
                warn!(target: TARGET, "couldn't run wevtutil to read the crash event: {e}");
                return None;
            }
        };
        if !output.status.success() {
            warn!(
                target: TARGET,
                "wevtutil failed ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            );
            return None;
        }
        let text = String::from_utf8_lossy(&output.stdout);
        // Newest first; "Event[n]:" starts each one.
        let event = text
            .split("Event[")
            .skip(1)
            .find(|e| e.to_lowercase().contains(&exe_text));
        if let Some(event) = event {
            return Some(parse_event(event));
        }
    }
    None
}

fn parse_event(event: &str) -> CrashEvent {
    let field = |label: &str| {
        event.lines().find_map(|l| {
            let rest = l.trim().strip_prefix(label)?;
            Some(rest.trim().split(',').next().unwrap_or("").trim().to_string()).filter(|s| !s.is_empty())
        })
    };
    let module = field("Faulting module path:").or_else(|| field("Faulting module name:"));
    CrashEvent {
        text: event
            .lines()
            .map(|l| format!("  {}", l.trim_end()))
            .collect::<Vec<_>>()
            .join("\n"),
        // The file name of a Windows path, wherever this runs.
        module: module.map(|m| m.rsplit(['\\', '/']).next().unwrap_or(&m).to_string()),
        offset: field("Fault offset:"),
    }
}

// ---------------- bisecting the ggml backends ----------------

/// A ggml backend library: loaded by llama.cpp at start-up from the exe's
/// directory, one per CPU feature level (`ggml-cpu-haswell.dll`, ...) plus
/// the GPU ones. `ggml-base` and `ggml` itself are not backends.
fn backend_library(name: &str) -> bool {
    let library = name.ends_with(".dll") || name.ends_with(".so") || name.contains(".so.");
    let stem = name.strip_prefix("lib").unwrap_or(name);
    let stem = stem.split('.').next().unwrap_or(stem);
    library && stem.starts_with("ggml-") && stem != "ggml-base"
}

/// Runs the build again in scratch directories: once with no ggml backend
/// libraries, then once with each one on its own. Returns which libraries
/// bring the crash in, if that's clear.
fn bisect(variant: &str, exe: &Path) -> Option<String> {
    let dir = exe.parent()?;
    let exe_name = exe.file_name()?;
    let scratch = dir.parent()?.join(format!("diag-{variant}"));
    let _ = std::fs::remove_dir_all(&scratch);

    let mut core = vec![];
    let mut backends = vec![];
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        if !entry.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || name.ends_with(super::cpu_backends::DISABLED) {
            continue;
        }
        if backend_library(&name) {
            backends.push(name);
        } else {
            core.push(name);
        }
    }
    backends.sort();
    warn!(
        target: TARGET,
        "{variant}: bisecting: {} backend libraries ({}) over the core files ({})",
        backends.len(),
        backends.join(", "),
        core.join(", ")
    );

    let trials: Vec<Option<&String>> = std::iter::once(None).chain(backends.iter().map(Some)).collect();
    let mut crashing = vec![];
    let mut working = vec![];
    let mut core_crashes = false;
    for (i, backend) in trials.into_iter().enumerate() {
        let label = backend.map_or("no backends".to_string(), |b| format!("only {b}"));
        let trial_dir = scratch.join(i.to_string());
        let files = core.iter().chain(backend);
        if let Err(e) = link_all(dir, &trial_dir, files) {
            warn!(target: TARGET, "{variant}: bisect {label}: couldn't set it up: {e}");
            continue;
        }
        let started = Instant::now();
        match run_list_devices(&trial_dir.join(exe_name), TRIAL_TIMEOUT) {
            Ok(run) => {
                let devices: Vec<&str> = run
                    .out
                    .lines()
                    .map(str::trim)
                    .filter(|l| l.contains(": ") && !l.starts_with("Available"))
                    .collect();
                warn!(
                    target: TARGET,
                    "{variant}: bisect {label}: {} after {} ms; devices: [{}]; output: {}",
                    run.outcome(),
                    started.elapsed().as_millis(),
                    devices.join(" | "),
                    run.tail(3).replace('\n', " / ")
                );
                match (backend, run.crashed()) {
                    (None, true) => core_crashes = true,
                    (Some(b), true) => crashing.push(b.clone()),
                    (Some(b), false) => working.push(b.clone()),
                    (None, false) => {}
                }
            }
            Err(e) => warn!(target: TARGET, "{variant}: bisect {label}: {e}"),
        }
        let _ = std::fs::remove_dir_all(&trial_dir);
    }
    let _ = std::fs::remove_dir_all(&scratch);

    if core_crashes {
        return Some(
            "it crashes even with no ggml backend libraries, so the crash is in llama-server itself or \
             its core libraries (llama, ggml, ggml-base)"
                .to_string(),
        );
    }
    if crashing.is_empty() {
        return Some(format!(
            "no single backend library crashes on its own ({} tried): the crash needs a combination",
            working.len()
        ));
    }
    Some(format!(
        "it crashes when {} {} loaded on its own (fine with: {})",
        crashing.join(", "),
        if crashing.len() == 1 { "is" } else { "are each" },
        if working.is_empty() {
            "none".to_string()
        } else {
            working.join(", ")
        }
    ))
}

/// Hard links (copies if that fails) of `files` from `from` into `to`.
fn link_all<'a>(from: &Path, to: &Path, files: impl Iterator<Item = &'a String>) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for name in files {
        let (src, dst): (PathBuf, PathBuf) = (from.join(name), to.join(name));
        if std::fs::hard_link(&src, &dst).is_err() {
            std::fs::copy(&src, &dst)?;
        }
    }
    Ok(())
}

// ---------------- the CPU ----------------

pub struct CpuReport {
    pub text: String,
    /// Instruction sets CPUID reports that the OS hasn't enabled.
    pub mismatch: Option<String>,
}

/// Computed once.
pub fn cpu_report() -> &'static CpuReport {
    static REPORT: OnceLock<CpuReport> = OnceLock::new();
    REPORT.get_or_init(build_cpu_report)
}

#[cfg(target_arch = "x86_64")]
fn build_cpu_report() -> CpuReport {
    use std::arch::x86_64::{__cpuid, __cpuid_count};

    let leaf0 = __cpuid(0);
    let max_leaf = leaf0.eax;
    let mut vendor = Vec::new();
    for r in [leaf0.ebx, leaf0.edx, leaf0.ecx] {
        vendor.extend_from_slice(&r.to_le_bytes());
    }
    let vendor = String::from_utf8_lossy(&vendor).into_owned();
    let max_ext = __cpuid(0x8000_0000).eax;
    let brand = if max_ext >= 0x8000_0004 {
        let mut b = Vec::new();
        for leaf in 0x8000_0002..=0x8000_0004u32 {
            let r = __cpuid(leaf);
            for x in [r.eax, r.ebx, r.ecx, r.edx] {
                b.extend_from_slice(&x.to_le_bytes());
            }
        }
        String::from_utf8_lossy(&b)
            .trim_matches(char::from(0))
            .trim()
            .to_string()
    } else {
        "?".to_string()
    };
    let l1 = __cpuid(1);
    let (l7, l7_1) = if max_leaf >= 7 {
        (__cpuid_count(7, 0), __cpuid_count(7, 1))
    } else {
        (__cpuid_count(0, 0), __cpuid_count(0, 0))
    };
    let bit = |reg: u32, n: u32| reg & (1 << n) != 0;
    let osxsave = bit(l1.ecx, 27);
    let hypervisor = bit(l1.ecx, 31);
    let hypervisor_vendor = if hypervisor {
        let r = __cpuid(0x4000_0000);
        let mut v = Vec::new();
        for x in [r.ebx, r.ecx, r.edx] {
            v.extend_from_slice(&x.to_le_bytes());
        }
        String::from_utf8_lossy(&v)
            .trim_matches(char::from(0))
            .trim()
            .to_string()
    } else {
        String::new()
    };

    #[target_feature(enable = "xsave")]
    unsafe fn xcr0() -> u64 {
        // SAFETY: only called when CPUID says OSXSAVE is set.
        unsafe { std::arch::x86_64::_xgetbv(0) }
    }
    // SAFETY: OSXSAVE means XGETBV is available and enabled.
    let xcr0 = if osxsave { Some(unsafe { xcr0() }) } else { None };

    // (name, CPUID says so, usable as Rust's runtime detection sees it,
    // which also checks the OS enabled the registers).
    macro_rules! feat {
        ($name:tt, $cpuid:expr) => {
            ($name, $cpuid, std::arch::is_x86_feature_detected!($name))
        };
    }
    let feats = [
        feat!("sse4.2", bit(l1.ecx, 20)),
        feat!("avx", bit(l1.ecx, 28)),
        feat!("f16c", bit(l1.ecx, 29)),
        feat!("fma", bit(l1.ecx, 12)),
        feat!("avx2", bit(l7.ebx, 5)),
        feat!("bmi2", bit(l7.ebx, 8)),
        feat!("avx512f", bit(l7.ebx, 16)),
        feat!("avx512dq", bit(l7.ebx, 17)),
        feat!("avx512bw", bit(l7.ebx, 30)),
        feat!("avx512vl", bit(l7.ebx, 31)),
        feat!("avx512vbmi", bit(l7.ecx, 1)),
        feat!("avx512vnni", bit(l7.ecx, 11)),
        feat!("avx512bf16", bit(l7_1.eax, 5)),
        feat!("avxvnni", bit(l7_1.eax, 4)),
    ];
    let names = |pick: &dyn Fn(&(&str, bool, bool)) -> bool| {
        feats
            .iter()
            .filter(|f| pick(f))
            .map(|f| f.0)
            .collect::<Vec<_>>()
            .join(" ")
    };
    let cpuid = names(&|f| f.1);
    let usable = names(&|f| f.2);
    let unusable = names(&|f| f.1 && !f.2);
    let text = format!(
        "{brand} ({vendor}, family/model/stepping signature 0x{:08X}); hypervisor: {}; OSXSAVE: {osxsave}; \
         XCR0: {}; CPUID reports: [{cpuid}]; usable (OS-enabled): [{usable}]; reported but NOT usable: [{unusable}]",
        l1.eax,
        if hypervisor {
            format!("yes ({hypervisor_vendor})")
        } else {
            "no".to_string()
        },
        xcr0.map_or("unreadable".to_string(), |x| format!(
            "0x{x:X} (AVX state {}, AVX-512 state {})",
            if x & 0b110 == 0b110 { "on" } else { "OFF" },
            if x & 0b1110_0000 == 0b1110_0000 { "on" } else { "OFF" }
        )),
    );
    let mismatch = (!unusable.is_empty()).then(|| {
        format!(
            "the CPU reports {unusable} but the OS hasn't enabled them; a library that picks code from CPUID \
             alone would crash with an illegal instruction"
        )
    });
    CpuReport { text, mismatch }
}

#[cfg(not(target_arch = "x86_64"))]
fn build_cpu_report() -> CpuReport {
    CpuReport {
        text: format!("not an x86_64 build ({})", std::env::consts::ARCH),
        mismatch: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_codes_are_named() {
        assert!(describe_code(0xC000_001Du32 as i32).contains("STATUS_ILLEGAL_INSTRUCTION"));
        assert!(describe_code(0xC000_0135u32 as i32).contains("STATUS_DLL_NOT_FOUND"));
        assert!(describe_code(0xC0DE_0001u32 as i32).contains("NTSTATUS"));
        assert_eq!(describe_code(1), "exit code 1");
    }

    #[test]
    fn backend_libraries_are_told_apart() {
        for yes in [
            "ggml-cpu-zen4.dll",
            "ggml-cuda.dll",
            "ggml-vulkan.dll",
            "libggml-cpu-haswell.so",
            "ggml-rpc.dll",
        ] {
            assert!(backend_library(yes), "{yes}");
        }
        for no in [
            "ggml.dll",
            "ggml-base.dll",
            "libggml-base.so",
            "llama.dll",
            "cudart64_12.dll",
            "llama-server.exe",
        ] {
            assert!(!backend_library(no), "{no}");
        }
    }

    #[test]
    fn the_crash_event_is_read() {
        let event = "1]:\n  Log Name: Application\n  Source: Application Error\n  Event ID: 1000\n  Description:\n\
            Faulting application name: llama-server.exe, version: 0.0.0.0, time stamp: 0x6740a1b2\n\
            Faulting module name: ggml-cpu-zen4.dll, version: 0.0.0.0, time stamp: 0x6740a1a0\n\
            Exception code: 0xc000001d\n\
            Fault offset: 0x000000000004f3a1\n\
            Faulting application path: C:\\x\\cuda-12-b12843\\llama-server.exe\n\
            Faulting module path: C:\\x\\cuda-12-b12843\\ggml-cpu-zen4.dll\n";
        let e = parse_event(event);
        assert_eq!(e.module.as_deref(), Some("ggml-cpu-zen4.dll"));
        assert_eq!(e.offset.as_deref(), Some("0x000000000004f3a1"));
    }

    #[test]
    fn the_cpu_report_builds() {
        assert!(!cpu_report().text.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_crash_is_bisected_to_its_library() {
        use std::os::unix::fs::PermissionsExt;
        let dir = crate::inference::store::tests::TempDir::new("diag-bisect");
        let build = dir.0.join("cuda-12-b1");
        std::fs::create_dir_all(&build).unwrap();
        // Crashes (SIGILL) only when libggml-cpu-bad.so sits beside it.
        let exe = build.join("llama-server");
        std::fs::write(
            &exe,
            "#!/bin/sh\ncd \"$(dirname \"$0\")\"\nif [ -e libggml-cpu-bad.so ]; then kill -ILL $$; fi\necho 'Available devices:'\n",
        )
        .unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        for lib in [
            "libggml-base.so",
            "libggml-cpu-good.so",
            "libggml-cpu-bad.so",
            "libllama.so",
        ] {
            std::fs::write(build.join(lib), b"x").unwrap();
        }
        let found = bisect("cuda-12", &exe).unwrap();
        assert!(found.contains("libggml-cpu-bad.so is loaded"), "{found}");
        assert!(found.contains("fine with: libggml-cpu-good.so"), "{found}");
        assert!(!dir.0.join("diag-cuda-12").exists());

        let run = run_list_devices(&exe, TRIAL_TIMEOUT).unwrap();
        assert!(run.crashed());
        assert!(run.outcome().contains("SIGILL"), "{}", run.outcome());
    }
}
