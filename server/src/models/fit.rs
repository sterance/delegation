//! Will a model fit on a client? A rough estimate, from the file size, the
//! model's shape and the client's memory. Pure: no I/O, no locks.
//!
//! The need is the weights (the file size), the KV cache for the context
//! every slot gets, and a working-memory allowance. It's compared with
//! **total** VRAM and RAM, less margins, not with what's free right now:
//! free memory changes with every tick, so labels would flicker; the client
//! unloads its own model before loading another, so "free now" undercounts
//! what a load will have; and llama.cpp's `--fit` already adapts to live
//! usage at load time. The heuristic only ranks and labels: nothing is
//! refused because of it, the client is the one that refuses.

use crate::hub::gguf::ArchInfo;
use protocol::GpuLayers;
use serde::Serialize;

/// Working memory llama.cpp needs besides weights and KV cache (compute
/// buffers, CUDA context): a fixed part…
pub const COMPUTE_OVERHEAD_BASE: u64 = 384 * MIB;
/// …plus this fraction of the weights.
pub const COMPUTE_OVERHEAD_FRACTION: f64 = 0.03;
/// Without the model's shape, the KV cache per token of context is guessed
/// as `size_bytes / this` (about right for dense models with GQA).
pub const ROUGH_KV_DIVISOR: u64 = 24_000;
/// RAM left to the OS and everything else: at least this much…
pub const RAM_RESERVE_MIN: u64 = 2 * GIB;
/// …or this fraction of the total, whichever is more.
pub const RAM_RESERVE_FRACTION: f64 = 0.20;
/// The KV cache is f16: the client doesn't set `--cache-type-k/v`.
const KV_BYTES_PER_VALUE: u64 = 2;

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;

#[derive(Serialize, Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "snake_case")]
pub enum FitLevel {
    Gpu,
    Partial,
    Cpu,
    TooBig,
    Unknown,
}

impl FitLevel {
    /// Placement's preference (lower is better). Unknown counts as a GPU
    /// fit: no evidence it won't, and the client refuses if it can't.
    pub fn tier(self) -> u8 {
        match self {
            FitLevel::Gpu | FitLevel::Unknown => 0,
            FitLevel::Partial => 1,
            FitLevel::Cpu | FitLevel::TooBig => 2,
        }
    }

    /// For "best across clients": GPU, then partial, CPU, unknown, too big.
    pub fn rank(self) -> u8 {
        match self {
            FitLevel::Gpu => 0,
            FitLevel::Partial => 1,
            FitLevel::Cpu => 2,
            FitLevel::Unknown => 3,
            FitLevel::TooBig => 4,
        }
    }
}

pub struct ModelFacts<'a> {
    pub size_bytes: u64,
    /// Per slot.
    pub context: u32,
    pub arch: Option<&'a ArchInfo>,
    /// The installed model's setting; Auto otherwise.
    pub gpu_layers: GpuLayers,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Machine {
    /// Usable dedicated VRAM per GPU, already filtered for the runtime.
    pub gpu_vram_bytes: Vec<u64>,
    pub ram_total_bytes: Option<u64>,
    pub disk_free_bytes: Option<u64>,
    /// `INFERENCE_MAX_CONCURRENT`.
    pub parallel: u32,
    /// `INFERENCE_GPU_FIT_MARGIN_MB`.
    pub gpu_margin_bytes: u64,
    /// `INFERENCE_DISK_RESERVE_MB`.
    pub disk_reserve_bytes: u64,
    /// For macOS (#9); always false for now.
    pub unified_memory: bool,
}

#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct Fit {
    pub level: FitLevel,
    pub need_bytes: u64,
    pub weights_bytes: u64,
    pub kv_bytes: u64,
    pub overhead_bytes: u64,
    /// Per slot.
    pub context: u32,
    pub slots: u32,
    pub gpu_total_bytes: u64,
    pub gpu_margin_bytes: u64,
    pub gpu_budget_bytes: u64,
    pub ram_budget_bytes: Option<u64>,
    /// Partial: roughly how much goes on the GPU.
    pub gpu_share: Option<f32>,
    /// The KV cache was estimated without the model's shape.
    pub rough: bool,
    pub disk_short_by_bytes: Option<u64>,
}

/// The KV cache for `tokens` tokens of context across all slots.
pub fn kv_bytes(size_bytes: u64, tokens: u64, arch: Option<&ArchInfo>) -> (u64, bool) {
    match arch.filter(|a| a.head_count > 0) {
        Some(a) => {
            let head_dim = u64::from(a.embedding_length) / u64::from(a.head_count);
            let k = a.key_length.map_or(head_dim, u64::from);
            let v = a.value_length.map_or(head_dim, u64::from);
            let kv = u64::from(a.block_count)
                .saturating_mul(tokens)
                .saturating_mul(u64::from(a.head_count_kv))
                .saturating_mul(k + v)
                .saturating_mul(KV_BYTES_PER_VALUE);
            (kv, false)
        }
        None => (tokens.saturating_mul(size_bytes) / ROUGH_KV_DIVISOR, true),
    }
}

pub fn estimate(model: &ModelFacts, machine: &Machine) -> Fit {
    let weights = model.size_bytes;
    let slots = machine.parallel.max(1);
    let (kv, rough) = kv_bytes(weights, u64::from(model.context) * u64::from(slots), model.arch);
    let overhead = COMPUTE_OVERHEAD_BASE + (weights as f64 * COMPUTE_OVERHEAD_FRACTION) as u64;
    let need = weights.saturating_add(kv).saturating_add(overhead);
    let gpu_total: u64 = machine.gpu_vram_bytes.iter().sum();
    let gpu_budget: u64 = machine
        .gpu_vram_bytes
        .iter()
        .map(|v| v.saturating_sub(machine.gpu_margin_bytes))
        .sum();
    let ram_budget = machine.ram_total_bytes.map(|total| {
        let reserve = RAM_RESERVE_MIN.max((total as f64 * RAM_RESERVE_FRACTION) as u64);
        total.saturating_sub(reserve)
    });
    let mut gpu_share = None;
    let level = if machine.ram_total_bytes.is_none() && machine.gpu_vram_bytes.is_empty() {
        FitLevel::Unknown
    } else if model.gpu_layers == GpuLayers::Off || gpu_budget == 0 {
        match ram_budget {
            Some(ram) if need <= ram => FitLevel::Cpu,
            Some(_) => FitLevel::TooBig,
            None => FitLevel::Unknown,
        }
    } else if need <= gpu_budget {
        FitLevel::Gpu
    } else if need <= gpu_budget.saturating_add(ram_budget.unwrap_or(0)) {
        gpu_share = Some((gpu_budget as f64 / need as f64) as f32);
        FitLevel::Partial
    } else {
        FitLevel::TooBig
    };
    let disk_short_by_bytes = machine.disk_free_bytes.and_then(|free| {
        let short = weights.saturating_add(machine.disk_reserve_bytes).saturating_sub(free);
        (short > 0).then_some(short)
    });
    Fit {
        level,
        need_bytes: need,
        weights_bytes: weights,
        kv_bytes: kv,
        overhead_bytes: overhead,
        context: model.context,
        slots,
        gpu_total_bytes: gpu_total,
        gpu_margin_bytes: machine.gpu_margin_bytes,
        gpu_budget_bytes: gpu_budget,
        ram_budget_bytes: ram_budget,
        gpu_share,
        rough,
        disk_short_by_bytes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEVEN_B: u64 = 4_683_074_240;

    fn qwen7b() -> ArchInfo {
        crate::hub::gguf::tests::qwen7b_arch()
    }

    fn qwen05b() -> ArchInfo {
        ArchInfo {
            architecture: "qwen2".into(),
            parameter_count: Some(494_032_768),
            block_count: 24,
            head_count: 14,
            head_count_kv: 2,
            embedding_length: 896,
            key_length: None,
            value_length: None,
            context_length: Some(32_768),
        }
    }

    fn machine(gpu_gib: &[u64], ram_gib: Option<u64>) -> Machine {
        Machine {
            gpu_vram_bytes: gpu_gib.iter().map(|g| g * GIB).collect(),
            ram_total_bytes: ram_gib.map(|r| r * GIB),
            disk_free_bytes: None,
            parallel: 1,
            gpu_margin_bytes: GIB,
            disk_reserve_bytes: 2 * GIB,
            unified_memory: false,
        }
    }

    fn facts(arch: Option<&ArchInfo>) -> ModelFacts<'_> {
        ModelFacts {
            size_bytes: SEVEN_B,
            context: 8_192,
            arch,
            gpu_layers: GpuLayers::Auto,
        }
    }

    #[test]
    fn the_7b_model_on_various_machines() {
        let arch = qwen7b();
        let fit = estimate(&facts(Some(&arch)), &machine(&[8], Some(32)));
        assert_eq!(fit.kv_bytes, 469_762_048);
        assert_eq!(fit.level, FitLevel::Gpu);
        assert!(!fit.rough);
        assert_eq!(fit.gpu_budget_bytes, 7 * GIB);
        // ~5.3 GiB in all.
        assert!(
            (5.2..5.4).contains(&(fit.need_bytes as f64 / GIB as f64)),
            "{}",
            fit.need_bytes
        );

        let partial = estimate(&facts(Some(&arch)), &machine(&[4], Some(16)));
        assert_eq!(partial.level, FitLevel::Partial);
        let share = partial.gpu_share.unwrap();
        assert!((0.55..0.58).contains(&share), "{share}");

        assert_eq!(
            estimate(&facts(Some(&arch)), &machine(&[], Some(8))).level,
            FitLevel::Cpu
        );
        assert_eq!(
            estimate(&facts(Some(&arch)), &machine(&[], Some(4))).level,
            FitLevel::TooBig
        );
    }

    #[test]
    fn the_0_5b_kv_cache_and_parallel_slots() {
        let arch = qwen05b();
        let small = ModelFacts {
            size_bytes: 491_400_032,
            context: 4_096,
            arch: Some(&arch),
            gpu_layers: GpuLayers::Auto,
        };
        assert_eq!(estimate(&small, &machine(&[8], Some(32))).kv_bytes, 50_331_648);
        assert_eq!(
            estimate(&small, &machine(&[], None)).kv_bytes,
            50_331_648,
            "any machine"
        );

        let big = qwen7b();
        let four = Machine {
            parallel: 4,
            ..machine(&[8], Some(32))
        };
        let fit = estimate(&facts(Some(&big)), &four);
        assert_eq!(fit.kv_bytes, 4 * 469_762_048);
        assert_eq!(fit.slots, 4);
    }

    #[test]
    fn rough_off_unknown_and_disk() {
        let rough = estimate(&facts(None), &machine(&[8], Some(32)));
        assert!(rough.rough);
        assert_eq!(rough.kv_bytes, 8_192 * SEVEN_B / ROUGH_KV_DIVISOR);

        let arch = qwen7b();
        let off = ModelFacts {
            gpu_layers: GpuLayers::Off,
            ..facts(Some(&arch))
        };
        assert_eq!(estimate(&off, &machine(&[8], Some(32))).level, FitLevel::Cpu);
        assert_eq!(
            estimate(&facts(Some(&arch)), &machine(&[], None)).level,
            FitLevel::Unknown
        );

        let full_disk = Machine {
            disk_free_bytes: Some(1_000_000_000),
            ..machine(&[8], Some(32))
        };
        let fit = estimate(&facts(Some(&arch)), &full_disk);
        assert_eq!(fit.disk_short_by_bytes, Some(SEVEN_B + 2 * GIB - 1_000_000_000));
        let roomy = Machine {
            disk_free_bytes: Some(400 * GIB),
            ..machine(&[8], Some(32))
        };
        assert_eq!(estimate(&facts(Some(&arch)), &roomy).disk_short_by_bytes, None);
    }

    #[test]
    fn tiers_and_ranks() {
        assert_eq!(
            [
                FitLevel::Gpu,
                FitLevel::Unknown,
                FitLevel::Partial,
                FitLevel::Cpu,
                FitLevel::TooBig
            ]
            .map(FitLevel::tier),
            [0, 0, 1, 2, 2]
        );
        assert!(FitLevel::Gpu.rank() < FitLevel::Partial.rank());
        assert!(FitLevel::Unknown.rank() < FitLevel::TooBig.rank());
    }
}
