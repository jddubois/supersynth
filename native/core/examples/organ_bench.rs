//! Whole-engine benchmark of one organ registration (Friesach plenum by default): the great
//! and pedal as two parts with one layer per stop, a chord progression on the great and a bass
//! line on the pedal, through the cathedral reverb, rendered on one thread.
//!
//!   cargo run --release --example organ_bench -- <friesach model dir> [out.raw] [seconds]
//!
//! Writes the interleaved f32 output to `out.raw` (to compare builds bit for bit) and prints the
//! real-time factor.

use std::sync::Arc;
use std::time::Instant;

use supersynth_core::engine::params::MasterParam;
use supersynth_core::engine::{Command, Engine, EngineConfig, InstLayer, Instrument};
use supersynth_core::fx::reverb::ReverbParams;
use supersynth_core::model::Model;

const GREAT: &[(&str, f32)] = &[
    ("great-praestant-16", -12.0),
    ("great-principal-8", 0.0),
    ("great-rohrflote-8", 0.0),
    ("great-octave-4", 12.0),
    ("great-quinte-2-2-3", 19.0),
    ("great-octave-2", 24.0),
    ("great-mixtur-major-4-5f-2-2-3", 0.0),
    ("great-mixtur-minor-4f-1-1-3", 0.0),
];
const PEDAL: &[(&str, f32)] = &[
    ("pedal-contrabass-16", -12.0),
    ("pedal-subbass-16", -12.0),
    ("pedal-octavbass-8", 0.0),
    ("pedal-choralbass-4", 12.0),
];

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let dir = &args[1];
    let out = args.get(2).cloned();
    let secs: f32 = args.get(3).map(|s| s.parse().unwrap()).unwrap_or(12.0);
    let stops = std::env::var("STOPS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(usize::MAX);
    let sr = 48000.0;
    let (mut eng, mut ctl) = Engine::new(EngineConfig {
        sample_rate: sr,
        max_voices: 512,
        reverb: ReverbParams::preset("cathedral").unwrap(),
        threads: 1,
    });
    let load = |name: &str| {
        Arc::new(
            Model::from_bytes(&std::fs::read(format!("{dir}/{name}.ssm")).expect("model"))
                .expect("parse"),
        )
    };
    for (part, stops_def) in [(0u16, GREAT), (1u16, PEDAL)] {
        let mut inst = Instrument::default();
        for (i, &(name, tr)) in stops_def.iter().enumerate().take(stops) {
            let mut l = InstLayer::new(load(name));
            l.transpose = tr;
            l.detune_cents = (i as f32 * 0.37).sin() * 1.5;
            l.speech_ms = 20.0;
            inst.layers.push(l);
        }
        ctl.send(0, Command::set_instrument(part, inst)).unwrap();
    }
    ctl.send(
        0,
        Command::SetMasterParam {
            param: MasterParam::Volume,
            value: 0.1,
        },
    )
    .unwrap();
    // a chord every 1.5 s (four notes, legato) and a pedal note under it
    let chords: [[u8; 4]; 4] = [
        [48, 55, 64, 72],
        [53, 57, 65, 72],
        [55, 59, 67, 74],
        [48, 55, 64, 72],
    ];
    let bass = [36u8, 41, 43, 36];
    let step = 1.5f32;
    let mut t = 0.1f32;
    let mut i = 0;
    while t + step < secs - 2.0 {
        let c = chords[i % 4];
        let (t0, t1) = ((t * sr) as u64, ((t + step) * sr) as u64 - 200);
        for &n in &c {
            ctl.send(
                t0,
                Command::NoteOn {
                    part: 0,
                    note: n,
                    velocity: 100,
                },
            )
            .unwrap();
            ctl.send(t1, Command::NoteOff { part: 0, note: n }).unwrap();
        }
        ctl.send(
            t0,
            Command::NoteOn {
                part: 1,
                note: bass[i % 4],
                velocity: 100,
            },
        )
        .unwrap();
        ctl.send(
            t1,
            Command::NoteOff {
                part: 1,
                note: bass[i % 4],
            },
        )
        .unwrap();
        t += step;
        i += 1;
    }
    let total = (secs * sr) as usize;
    let mut buf = vec![0.0f32; total * 2];
    let chunk = 256;
    let t0 = Instant::now();
    let mut peak = 0;
    let mut pos = 0;
    while pos < total {
        let n = chunk.min(total - pos);
        eng.process_interleaved(&mut buf[pos * 2..(pos + n) * 2], 2);
        peak = peak.max(eng.active_voices());
        pos += n;
    }
    let el = t0.elapsed().as_secs_f64();
    eprintln!("rendered {secs:.1} s in {el:.3} s: {:.1}x real time, {:.1}% of a core (peak voices {peak})", secs as f64 / el, 100.0 * el / secs as f64);
    if let Some(o) = out {
        let bytes: Vec<u8> = buf.iter().flat_map(|x| x.to_le_bytes()).collect();
        std::fs::write(o, bytes).unwrap();
    }
}
