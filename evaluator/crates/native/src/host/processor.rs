//! Whether this processor has the instructions that the build uses: x86-64-v3, or x86-64-v2 for a build without AVX2.

const IS_NEW: bool = cfg!(target_feature = "avx2");

pub const TOO_OLD: &str = if IS_NEW {
    "this processor is too old: it lacks an instruction of x86-64-v3, such as AVX2, BMI2 or FMA"
} else {
    "this processor is too old: it lacks an instruction of x86-64-v2, such as SSSE3 or SSE4.2"
};

/// `is_x86_feature_detected!` does not ask the processor for what the build uses already.
#[cfg(target_arch = "x86_64")]
pub fn is_new_enough() -> bool {
    use std::arch::x86_64::{__cpuid, __cpuid_count, _xgetbv};
    const _: () = assert!(cfg!(target_feature = "sse4.2"), "build for x86-64-v2 or a newer one");
    /// SSE3, SSSE3, CMPXCHG16B, SSE4.1, SSE4.2, POPCNT
    const OLD: u32 = 1 | 1 << 9 | 1 << 13 | 1 << 19 | 1 << 20 | 1 << 23;
    /// FMA, MOVBE, XSAVE that the system uses, AVX, F16C
    const NEW: u32 = 1 << 12 | 1 << 22 | 1 << 27 | 1 << 28 | 1 << 29;
    /// BMI1, AVX2, BMI2
    const NEWER: u32 = 1 << 3 | 1 << 5 | 1 << 8;
    const LAHF: u32 = 1;
    const LZCNT: u32 = 1 << 5;
    /// The system keeps the registers xmm and ymm.
    const REGISTERS: u64 = 0b110;
    let has = |word: u32, bits: u32| word & bits == bits;
    let (first, last) = (__cpuid(1).ecx, __cpuid(0x8000_0001).ecx);
    let is_new = || {
        has(first, NEW)
            && has(last, LZCNT)
            && __cpuid(0).eax >= 7
            && has(__cpuid_count(7, 0).ebx, NEWER)
            // SAFETY: the system has XSAVE.
            && unsafe { _xgetbv(0) } & REGISTERS == REGISTERS
    };
    has(first, OLD) && has(last, LAHF) && (!IS_NEW || is_new())
}

/// The build uses only what each processor has.
#[cfg(not(target_arch = "x86_64"))]
pub fn is_new_enough() -> bool {
    true
}
