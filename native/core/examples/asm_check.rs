//! Checks the assembly oscillator bank (AArch64) against the Rust one, bit for bit: every
//! `.ssm` model in the directories, five notes each, held then released, rendered by two
//! voices side by side (blocks of varying length, so the tails are exercised too).
//!
//!   cargo run --release --example asm_check -- <model dir>...

use std::path::PathBuf;
use std::sync::Arc;

use supersynth_core::dsp::denormal::FlushDenormals;
use supersynth_core::dsp::noise::Rng;
use supersynth_core::model::Model;
use supersynth_core::voice::osc_a64;
use supersynth_core::voice::spectral::{
    BlockMod, NoteOn, SpectralParams, SpectralVoice, VoiceScratch,
};

fn main() {
    let _ftz = FlushDenormals::new();
    supersynth_core::dsp::simd::init();
    let mut files: Vec<PathBuf> = Vec::new();
    for dir in std::env::args().skip(1) {
        for e in std::fs::read_dir(&dir).expect("a directory of models") {
            let p = e.expect("entry").path();
            if p.extension().is_some_and(|x| x == "ssm") {
                files.push(p);
            }
        }
    }
    files.sort();
    let p = SpectralParams::default();
    let md = BlockMod::default();
    let lens = [64usize, 64, 37, 64, 1, 63, 64, 5, 64, 64, 64, 16, 3];
    let (mut bad, mut samples) = (0usize, 0usize);
    for f in &files {
        let m = Arc::new(Model::from_bytes(&std::fs::read(f).expect("model")).expect("parse"));
        let mut worst = 0.0f32;
        let mut diff = 0usize;
        for &note in &[36u8, 48, 60, 72, 84] {
            let mut v = [SpectralVoice::default(), SpectralVoice::default()];
            let mut sc = [VoiceScratch::boxed(), VoiceScratch::boxed()];
            for (i, v) in v.iter_mut().enumerate() {
                let mut rng = Rng::new(7);
                let _ = i;
                v.start(NoteOn {
                    model: &m,
                    note,
                    velocity: 100,
                    pitch: note as f32 + 0.13,
                    pan: 0.2,
                    params: &p,
                    sample_rate: 48000.0,
                    rng: &mut rng,
                });
            }
            let mut blk = 0;
            while (v[0].is_active() || v[1].is_active()) && blk < 3000 {
                if blk == 700 {
                    v[0].release();
                    v[1].release();
                }
                let n = lens[blk % lens.len()];
                let mut out = [[[0.0f32; 64]; 2]; 2];
                for i in 0..2 {
                    osc_a64::set_enabled(i == 1);
                    // something already in the buffer, as when voices are mixed
                    for s in 0..n {
                        out[i][0][s] = 0.25 * s as f32;
                        out[i][1][s] = -0.5 * s as f32;
                    }
                    let [l, r] = &mut out[i];
                    v[i].render_with(&mut sc[i], &mut l[..n], &mut r[..n], &p, &md);
                }
                for c in 0..2 {
                    for s in 0..n {
                        let (a, b) = (out[0][c][s], out[1][c][s]);
                        if a.to_bits() != b.to_bits() {
                            diff += 1;
                            worst = worst.max((a - b).abs());
                        }
                    }
                }
                samples += 2 * n;
                blk += 1;
            }
        }
        if diff > 0 {
            bad += 1;
        }
        println!(
            "{:<40} {}",
            f.file_stem().unwrap().to_string_lossy(),
            if diff == 0 {
                "identical".to_string()
            } else {
                format!("{diff} samples differ (worst {worst:e})")
            }
        );
    }
    osc_a64::set_enabled(false);
    println!(
        "{} models, {} samples compared: {}",
        files.len(),
        samples,
        if bad == 0 {
            "all bit-identical".to_string()
        } else {
            format!("{bad} models differ")
        }
    );
    std::process::exit(if bad == 0 { 0 } else { 1 });
}
