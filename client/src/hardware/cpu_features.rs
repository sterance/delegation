//! Which x86 instruction sets programs can actually use here. A CPU can
//! report AVX or AVX-512 in CPUID while the OS hasn't enabled the register
//! state for it (XCR0); code that uses it then dies with an illegal
//! instruction. Rust's `is_x86_feature_detected!` checks both.

use protocol::hardware::Avx512;

/// None on CPUs that aren't x86_64.
pub fn avx512() -> Option<Avx512> {
    #[cfg(target_arch = "x86_64")]
    {
        let cpuid =
            std::arch::x86_64::__cpuid(0).eax >= 7 && std::arch::x86_64::__cpuid_count(7, 0).ebx & (1 << 16) != 0;
        Some(if !cpuid {
            Avx512::Unsupported
        } else if std::arch::is_x86_feature_detected!("avx512f") {
            Avx512::Enabled
        } else {
            Avx512::DisabledByOs
        })
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        None
    }
}

/// AVX is usable (CPU and OS). True on CPUs that aren't x86_64, where the
/// question doesn't arise.
pub fn avx_usable() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        std::arch::is_x86_feature_detected!("avx")
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        true
    }
}
