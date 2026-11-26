//! A prototype: the oscillator bank of [`SpectralVoice`](super::spectral::SpectralVoice)
//! hand-written in AArch64 assembly (`osc_a64.s`), bit-identical to the Rust code it replaces.
//! On with `SUPERSYNTH_ASM=1` in the environment (read by [`crate::dsp::simd::init`]), on
//! AArch64 only.

use std::sync::atomic::{AtomicBool, Ordering};

static ON: AtomicBool = AtomicBool::new(false);

/// Read `SUPERSYNTH_ASM` (allocates: call it off the audio thread).
pub fn init() {
    let on = std::env::var("SUPERSYNTH_ASM").is_ok_and(|v| v == "1");
    set_enabled(on);
}

/// Turn the assembly oscillator bank on or off (ignored off AArch64).
pub fn set_enabled(on: bool) {
    ON.store(cfg!(target_arch = "aarch64") && on, Ordering::Relaxed);
}

#[inline]
pub fn enabled() -> bool {
    cfg!(target_arch = "aarch64") && ON.load(Ordering::Relaxed)
}

/// What the assembly reads and writes (offsets in `osc_a64.s`).
#[repr(C)]
pub struct OscArgs {
    pub re: *mut f32,
    pub im: *mut f32,
    pub gl: *mut f32,
    pub gr: *mut f32,
    pub grs: *mut f32,
    pub gls: *mut f32,
    pub pend: *mut f32,
    pub base_w: *const f32,
    pub jstep: *const f32,
    pub tgt_l: *const f32,
    pub tgt_r: *const f32,
    pub tgt_s: *const f32,
    pub tgt_ls: *const f32,
    pub acc_l: *mut f32,
    pub acc_r: *mut f32,
    pub out_l: *mut f32,
    pub out_r: *mut f32,
    pub kp: usize,
    pub n: usize,
    pub k: usize,
    pub ratio: f32,
    pub inv_n: f32,
    /// 0: one phase per partial, 1: the right channel's own phase, 2: both channels'
    pub mode: u32,
    pub nf: f32,
    pub consts: *const [f32; 4],
}

const fn splat(x: f32) -> [f32; 4] {
    [x; 4]
}

/// The constants of the Rust code, computed by the same expressions (`C_*` in `osc_a64.s`).
pub static CONSTS: [[f32; 4]; 21] = [
    splat(0.0),
    splat(std::f32::consts::PI * 0.98),
    splat(std::f32::consts::FRAC_PI_2),
    splat(std::f32::consts::PI),
    splat(1.0),
    splat(-1.0),
    splat(6.0),
    splat(20.0),
    splat(42.0),
    splat(72.0),
    splat(110.0),
    splat(2.0),
    splat(12.0),
    splat(30.0),
    splat(56.0),
    splat(90.0),
    splat(132.0),
    splat(std::f32::consts::TAU),
    splat(1.0 / std::f32::consts::TAU),
    splat(1.5),
    splat(0.5),
];

#[cfg(target_arch = "aarch64")]
core::arch::global_asm!(include_str!("osc_a64.s"), options(raw));

#[cfg(target_arch = "aarch64")]
extern "C" {
    fn supersynth_osc_bank_a64(a: *const OscArgs);
}

/// # Safety
/// Every pointer valid for its array: `kp` partials (a multiple of 8), `n` ≤ 64 samples, `acc_*`
/// `n` rows of 8.
#[inline]
pub unsafe fn run(a: &OscArgs) {
    #[cfg(target_arch = "aarch64")]
    supersynth_osc_bank_a64(a);
    #[cfg(not(target_arch = "aarch64"))]
    {
        let _ = a;
        unreachable!("the assembly oscillator bank is AArch64 only")
    }
}
