//! Whether this processor has the instructions that the build uses: x86-64-v3.

pub const TOO_OLD: &str = "this processor is too old: it lacks an instruction of x86-64-v3, such as AVX2, BMI2 or FMA";

/// `is_x86_feature_detected!` does not ask the processor for what the build uses already.
#[cfg(target_arch = "x86_64")]
pub fn is_new_enough() -> bool {
    use std::arch::x86_64::{__cpuid, __cpuid_count, _xgetbv};
    const FMA: u32 = 1 << 12;
    const MOVBE: u32 = 1 << 22;
    const SYSTEM_HAS_XSAVE: u32 = 1 << 27;
    const AVX: u32 = 1 << 28;
    const F16C: u32 = 1 << 29;
    const BMI1: u32 = 1 << 3;
    const AVX2: u32 = 1 << 5;
    const BMI2: u32 = 1 << 8;
    const MORE: u32 = 0x8000_0001;
    const LZCNT: u32 = 1 << 5;
    /// The system keeps the registers xmm and ymm.
    const REGISTERS: u64 = 0b110;
    let has = |word: u32, bits: u32| word & bits == bits;
    __cpuid(0).eax >= 7
        && has(__cpuid(1).ecx, FMA | MOVBE | SYSTEM_HAS_XSAVE | AVX | F16C)
        && has(__cpuid_count(7, 0).ebx, BMI1 | AVX2 | BMI2)
        && __cpuid(0x8000_0000).eax >= MORE
        && has(__cpuid(MORE).ecx, LZCNT)
        // SAFETY: the system has XSAVE.
        && unsafe { _xgetbv(0) } & REGISTERS == REGISTERS
}

/// The build uses only what each processor has.
#[cfg(not(target_arch = "x86_64"))]
pub fn is_new_enough() -> bool {
    true
}
