//! Whether this processor has the instructions that the build uses.

/// `is_x86_feature_detected!` does not ask the processor for what the build uses already.
#[cfg(target_arch = "x86_64")]
pub fn is_new_enough() -> bool {
    use std::arch::x86_64::{__cpuid, __cpuid_count, _xgetbv};
    const FMA: u32 = 1 << 12;
    const SYSTEM_HAS_XSAVE: u32 = 1 << 27;
    const AVX2: u32 = 1 << 5;
    const BMI2: u32 = 1 << 8;
    /// The system keeps the registers xmm and ymm.
    const REGISTERS: u64 = 0b110;
    let has = |word: u32, bits: u32| word & bits == bits;
    __cpuid(0).eax >= 7
        && has(__cpuid(1).ecx, FMA | SYSTEM_HAS_XSAVE)
        && has(__cpuid_count(7, 0).ebx, AVX2 | BMI2)
        // SAFETY: the system has XSAVE.
        && unsafe { _xgetbv(0) } & REGISTERS == REGISTERS
}

/// The build uses only what each processor has.
#[cfg(not(target_arch = "x86_64"))]
pub fn is_new_enough() -> bool {
    true
}
