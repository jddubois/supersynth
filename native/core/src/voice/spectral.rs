//! Spectral-model voice: additive resynthesis of an analysed instrument.
//!
//! At note-on the voice picks up to four zones (two neighbouring pitches × two
//! neighbouring dynamic layers) and morphs between them every block. Partial
//! amplitudes are interpolated in dB, converted once per block and ramped
//! linearly across the block; oscillators are complex rotators (exact sines,
//! one complex multiply per partial per sample) processed eight at a time so
//! the inner loop vectorises.

use std::sync::Arc;

use crate::dsp::{db_to_amp, noise::Rng, pan_gains, BLOCK};
use crate::model::{a16_to_db, Kind, Model, ReleaseMode, MAX_PARTIALS, PULSE_BINS};

pub const MAX_ZONES: usize = 4;
pub const MAX_BANDS: usize = crate::model::MAX_NOISE_BANDS;
const LANES: usize = 8;
const SILENT_DB: f32 = -110.0;
/// Partials fade out between these angular frequencies (rad/sample; π = Nyquist).
const NYQ_FADE_LO: f32 = 0.92 * std::f32::consts::PI;
const NYQ_FADE_HI: f32 = 0.95 * std::f32::consts::PI;
/// Fade of a voice shed by the overload guard: −12 dB every 2 ms, ended at −60 dB (10 ms; a
/// stolen voice fades half as fast, to −80 dB).
const SHED_FADE_S: f32 = 0.002;
/// Time a piano damper takes to settle fully onto the strings after key-up.
const DAMPER_ENGAGE_S: f32 = 0.012;
/// Octave bands (from 31.25 Hz) of the equaliser that matches a recorded attack to the
/// morphed tone it hands over to.
const TR_EQ_BANDS: usize = 10;

/// Live, part-level parameters shared by all voices of a part (cheap to copy).
#[derive(Clone, Copy, Debug)]
pub struct SpectralParams {
    /// Spectral tilt in dB per octave above the fundamental.
    pub brightness: f32,
    /// Extra gain on even-numbered partials (dB) — hollow (−) vs full (+).
    pub even_db: f32,
    /// Residual noise level offset (dB): breath, bow, hammer, wind.
    pub noise_db: f32,
    /// Attack speed: >1 slower (stretches the onset), <1 snappier.
    pub attack_scale: f32,
    /// Decay/sustain evolution speed for free-decaying instruments: >1 longer.
    pub decay_scale: f32,
    /// Release time scale (>1 longer release).
    pub release_scale: f32,
    /// Extra vibrato (cents) and its rate/delay.
    pub vibrato_cents: f32,
    pub vibrato_rate: f32,
    pub vibrato_delay: f32,
    /// How much of the recorded pitch movement (vibrato, glides) to keep, 0..1.
    pub expression: f32,
    /// Formant preservation 0..1 (None → model default).
    pub formant: f32,
    /// Inharmonicity scale (1 = as recorded).
    pub inharmonicity: f32,
    /// Stereo spread of partials 0..1.
    pub spread: f32,
    /// Random per-note detune (cents, ±).
    pub humanize_cents: f32,
    /// Velocity sensitivity 0..1 (0 = always plays the loudest layer at full level).
    pub velocity_sens: f32,
    /// Maximum number of partials to synthesise (quality/CPU trade-off).
    pub max_partials: usize,
    /// Gain applied to the whole voice (dB).
    pub gain_db: f32,
    /// Scale of the recorded independent partial jitter (0 = partials move in lockstep).
    pub jitter: f32,
    /// Scale of the recorded fast per-partial fluctuation (0 = smooth partials).
    pub shimmer: f32,
}

impl Default for SpectralParams {
    fn default() -> Self {
        Self {
            brightness: 0.0,
            even_db: 0.0,
            noise_db: 0.0,
            attack_scale: 1.0,
            decay_scale: 1.0,
            release_scale: 1.0,
            vibrato_cents: 0.0,
            vibrato_rate: 5.5,
            vibrato_delay: 0.3,
            expression: 1.0,
            formant: -1.0,
            inharmonicity: 1.0,
            spread: -1.0,
            humanize_cents: 0.0,
            velocity_sens: 1.0,
            max_partials: MAX_PARTIALS,
            gain_db: 0.0,
            jitter: 1.0,
            shimmer: 1.0,
        }
    }
}

/// Per-block modulation from the part (pitch bend, modulation wheel, etc.).
#[derive(Clone, Copy, Debug)]
pub struct BlockMod {
    /// Pitch offset in cents (bend + tuning).
    pub cents: f32,
    /// Additional vibrato depth (cents) from the mod wheel.
    pub mod_vibrato: f32,
    /// Expression/volume gain (linear) — e.g. CC11 for winds/strings swells.
    pub expression_gain: f32,
}

impl Default for BlockMod {
    fn default() -> Self {
        Self { cents: 0.0, mod_vibrato: 0.0, expression_gain: 1.0 }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    Playing,
    Released,
    Killing,
    Done,
}

pub struct SpectralVoice {
    model: Option<Arc<Model>>,
    /// a start waiting for the first block
    pending: Option<Deferred>,
    pub note: u8,
    pub velocity: u8,
    pub part: usize,
    pub layer_id: u32,
    pub age: u64,
    state: State,
    sr: f32,
    t: f32,
    t_rel: f32,

    nz: usize,
    zone: [usize; MAX_ZONES],
    w: [f32; MAX_ZONES],
    pos: [f32; MAX_ZONES],
    /// last frame of the segment each zone plays (the main recording, or the alternative
    /// release chosen at note-off)
    last: [usize; MAX_ZONES],
    first: [usize; MAX_ZONES],
    dir: [f32; MAX_ZONES],
    /// current ping-pong turning points (frames) per zone: re-drawn at every turn, so long
    /// notes never repeat the loop with a fixed period
    turn_lo: [f32; MAX_ZONES],
    turn_hi: [f32; MAX_ZONES],
    dominant: usize,

    k: usize,
    /// number of morphed harmonic slots; slots k_h..k are free partials of one zone
    k_h: usize,
    slot_zone: [u8; MAX_PARTIALS],
    slot_idx: [u16; MAX_PARTIALS],
    slot_wdb: [f32; MAX_PARTIALS],
    // fractional partial lookup per zone: index and fraction
    look_i: [[u16; MAX_PARTIALS]; MAX_ZONES],
    look_f: [[f32; MAX_PARTIALS]; MAX_ZONES],
    look_db: [[f32; MAX_PARTIALS]; MAX_ZONES],
    /// per zone: every lookup is the slot's own partial (no formant shift), and whether any
    /// lookup interpolates between two partials
    look_ident: [bool; MAX_ZONES],
    any_fr: [bool; MAX_ZONES],
    /// harmonic slots without a morph offset (enveloped from every zone)
    n_nomorph: usize,
    /// tilt + even/odd offset per partial, recomputed when those parameters change
    stat_db: [f32; MAX_PARTIALS],
    stat_key: (f32, f32),
    /// morphing between zones: the dominant zone's envelope (its own attack, beating and
    /// release in time) shifted by the weighted timbre difference at the zones' steady state
    morph_off: [f32; MAX_PARTIALS],
    morph_ok: [bool; MAX_PARTIALS],
    /// free-decay continuation after the analysed frames end (dB/s per partial)
    tail_rate: [f32; MAX_PARTIALS],
    tail_set: bool,
    /// playing the recording's own release after note-off (instead of a synthetic decay)
    in_rel_tail: bool,
    /// per-partial phase jitter (Ornstein-Uhlenbeck), its std (rad) and smoothing
    /// pitch-synchronous noise envelope (mixed over zones), its phase (cycles) and rate
    pulse_tab: [f32; PULSE_BINS],
    pulse_ph: f32,
    pulse_inc: f32,
    /// per-sample noise envelope of the last rendered block (when `pulse_on`)
    pub pulse_buf: [f32; BLOCK],
    /// samples of `pulse_buf` filled by the last block
    pulse_len: usize,
    pub pulse_on: bool,
    /// recorded stereo: right channel = Re(e^{iφ}·rotator): cos φ / sin φ per partial, and the
    /// quadrature gain ramp of the right channel
    st_c: [f32; MAX_PARTIALS],
    st_s: [f32; MAX_PARTIALS],
    grs: [f32; MAX_PARTIALS],
    /// left channel's own phase offset (recorded phase wander): cos / sin, and the quadrature
    /// gain ramp of the left channel
    st_lc: [f32; MAX_PARTIALS],
    st_ls: [f32; MAX_PARTIALS],
    gls: [f32; MAX_PARTIALS],
    has_lph: bool,
    has_st: bool,
    /// some zone carries a time-varying stereo image: pan_l/pan_r/st_c/st_s follow it per block
    has_img: bool,
    shim_sigma: [f32; MAX_PARTIALS],
    shim_drive: [[f32; 2]; MAX_PARTIALS],
    shim_u: [[f32; 2]; MAX_PARTIALS],
    shim_theta: [f32; MAX_PARTIALS],
    shim_tau: f32,
    jit_phase: [f32; MAX_PARTIALS],
    jit_drive: [f32; MAX_PARTIALS],
    jit_sigma: [f32; MAX_PARTIALS],
    jit_tau: f32,
    rng: Rng,
    /// sounding pitch (MIDI) and legato glide offset (cents, decaying)
    cur_pitch: f32,
    glide_cents: f32,
    glide_tau: f32,
    pub one_shot: bool,
    /// Una corda (soft pedal) when the note was struck: spectral tilt (dB per octave above
    /// the fundamental) of a hammer hitting fewer strings with softer felt.
    pub soft_tilt: f32,
    /// How firmly the damper rests on the strings once the voice is released, 0..1 (pedal:
    /// 0 when lifted, between for half-pedalling), and its rate per partial.
    damp: f32,
    damp_w: [f32; MAX_PARTIALS],

    base_w: [f32; MAX_PARTIALS],
    re: [f32; MAX_PARTIALS],
    /// rotation (rad) owed to a partial while its group of lanes was silent: applied when the
    /// group sounds again (phases keep running without a sin/cos per silent partial per block)
    pend: [f32; MAX_PARTIALS],
    im: [f32; MAX_PARTIALS],
    gl: [f32; MAX_PARTIALS],
    gr: [f32; MAX_PARTIALS],
    pan_l: [f32; MAX_PARTIALS],
    pan_r: [f32; MAX_PARTIALS],
    harm: [f32; MAX_PARTIALS],
    rel_rate: [f32; MAX_PARTIALS],
    rel_db: [f32; MAX_PARTIALS],

    nb: usize,
    pub noise_pow: [f32; MAX_BANDS],
    noise_rel_rate: f32,
    voice_pan: (f32, f32),

    gain_db: f32,
    kill_gain: f32,
    vib_phase: f32,
    detune_cents: f32,
    damper_rate: f32,
    first_block: bool,
    peak_db: f32,
    noise_peak_db: f32,
    // attack transient playback (per zone): source position and step in source samples
    tr_pos: [f64; MAX_ZONES],
    tr_step: [f64; MAX_ZONES],
    has_tr: bool,
    tr_fade: (f32, f32),
    /// Attack equaliser (left, right): the dominant zone's recorded onset reshaped to the
    /// spectrum of the zones' blend (between dynamic layers and pitches), so the attack
    /// changes with velocity as smoothly as the tone does. A broadband gain, then one shelf
    /// per octave-band boundary; `tr_eq_n` stages are active.
    tr_eq: [[crate::dsp::biquad::Biquad; TR_EQ_BANDS]; 2],
    tr_eq_n: usize,
    tr_eq_gain: f32,
    /// fading out faster than a steal (shed by the overload guard)
    shed_fade: bool,
    /// Overload guard's partial cap: partials from `cap` up fade out (soft edge, see
    /// `apply_cap`); `cap` moves smoothly towards `cap_target`. Infinite: no cap (the normal
    /// case, which leaves the output untouched).
    cap: f32,
    cap_target: f32,
}

impl Default for SpectralVoice {
    fn default() -> Self {
        Self {
            model: None,
            pending: None,
            note: 0,
            velocity: 0,
            part: 0,
            layer_id: 0,
            age: 0,
            state: State::Done,
            sr: 48000.0,
            t: 0.0,
            t_rel: 0.0,
            nz: 0,
            zone: [0; MAX_ZONES],
            w: [0.0; MAX_ZONES],
            pos: [0.0; MAX_ZONES],
            last: [0; MAX_ZONES],
            first: [0; MAX_ZONES],
            dir: [1.0; MAX_ZONES],
            turn_lo: [0.0; MAX_ZONES],
            turn_hi: [f32::MAX; MAX_ZONES],
            dominant: 0,
            k: 0,
            k_h: 0,
            slot_zone: [0; MAX_PARTIALS],
            slot_idx: [0; MAX_PARTIALS],
            slot_wdb: [0.0; MAX_PARTIALS],
            look_i: [[0; MAX_PARTIALS]; MAX_ZONES],
            look_f: [[0.0; MAX_PARTIALS]; MAX_ZONES],
            look_db: [[0.0; MAX_PARTIALS]; MAX_ZONES],
            look_ident: [false; MAX_ZONES],
            any_fr: [false; MAX_ZONES],
            n_nomorph: 0,
            stat_db: [0.0; MAX_PARTIALS],
            stat_key: (f32::NAN, f32::NAN),
            morph_off: [0.0; MAX_PARTIALS],
            morph_ok: [false; MAX_PARTIALS],
            tail_rate: [60.0; MAX_PARTIALS],
            tail_set: false,
            in_rel_tail: false,
            pulse_tab: [1.0; PULSE_BINS],
            pulse_ph: 0.0,
            pulse_inc: 0.0,
            pulse_buf: [1.0; BLOCK],
            pulse_len: BLOCK,
            pulse_on: false,
            st_c: [1.0; MAX_PARTIALS],
            st_s: [0.0; MAX_PARTIALS],
            grs: [0.0; MAX_PARTIALS],
            st_lc: [1.0; MAX_PARTIALS],
            st_ls: [0.0; MAX_PARTIALS],
            gls: [0.0; MAX_PARTIALS],
            has_lph: false,
            has_st: false,
            has_img: false,
            shim_sigma: [0.0; MAX_PARTIALS],
            shim_drive: [[0.0; 2]; MAX_PARTIALS],
            shim_u: [[0.0; 2]; MAX_PARTIALS],
            shim_theta: [0.0; MAX_PARTIALS],
            shim_tau: 0.01,
            jit_phase: [0.0; MAX_PARTIALS],
            jit_drive: [0.0; MAX_PARTIALS],
            jit_sigma: [0.0; MAX_PARTIALS],
            jit_tau: 0.025,
            rng: Rng::new(1),
            cur_pitch: 60.0,
            glide_cents: 0.0,
            glide_tau: 0.05,
            one_shot: false,
            base_w: [0.0; MAX_PARTIALS],
            re: [0.0; MAX_PARTIALS],
            pend: [0.0; MAX_PARTIALS],
            im: [0.0; MAX_PARTIALS],
            gl: [0.0; MAX_PARTIALS],
            gr: [0.0; MAX_PARTIALS],
            pan_l: [0.0; MAX_PARTIALS],
            pan_r: [0.0; MAX_PARTIALS],
            harm: [0.0; MAX_PARTIALS],
            rel_rate: [0.0; MAX_PARTIALS],
            rel_db: [0.0; MAX_PARTIALS],
            nb: 0,
            noise_pow: [0.0; MAX_BANDS],
            noise_rel_rate: 0.0,
            voice_pan: (0.707, 0.707),
            gain_db: 0.0,
            kill_gain: 1.0,
            vib_phase: 0.0,
            detune_cents: 0.0,
            damper_rate: 0.0,
            soft_tilt: 0.0,
            damp: 1.0,
            damp_w: [1.0; MAX_PARTIALS],
            first_block: true,
            peak_db: -200.0,
            noise_peak_db: -200.0,
            tr_pos: [0.0; MAX_ZONES],
            tr_step: [0.0; MAX_ZONES],
            has_tr: false,
            tr_fade: (0.0, 0.0),
            tr_eq: [[crate::dsp::biquad::Biquad::default(); TR_EQ_BANDS]; 2],
            tr_eq_n: 0,
            tr_eq_gain: 1.0,
            shed_fade: false,
            cap: f32::INFINITY,
            cap_target: f32::INFINITY,
        }
    }
}

/// The zones a note plays (up to four: two neighbouring pitches × two dynamic layers), their
/// weights and the voice's level from its velocity.
#[derive(Clone, Copy)]
struct Zones {
    nz: usize,
    zone: [usize; MAX_ZONES],
    w: [f32; MAX_ZONES],
    dominant: usize,
    gain: f32,
}

impl Zones {
    fn select(m: &Model, p: &SpectralParams, pitch: f32, velocity: u8) -> Zones {
        let vel = velocity as f32;
        let nl = m.layers.len();
        // velocity sensitivity: compress towards the loudest layer
        let top_v = m.layers.last().map(|l| l.velocity).unwrap_or(127.0);
        let v_eff = top_v + (vel - top_v) * p.velocity_sens;
        let (la, lb, lw) = bracket(nl, |i| m.layers[i].velocity, v_eff);
        let mut gain = m.params.gain_db + p.gain_db;
        // Loudness follows a fixed velocity curve anchored at the loudest layer; the
        // layers' own recorded level differences are compensated so they only carry timbre.
        if let (Some(top), Some(a), Some(b)) = (m.layers.last(), m.layers.get(la), m.layers.get(lb)) {
            let top_level = top.level_db;
            let rec = a.level_db * (1.0 - lw) + b.level_db * lw;
            let v_rel = v_eff.clamp(1.0, 127.0) / top_v.max(1.0);
            gain += m.params.velocity_db * 40.0 * v_rel.log10() - (rec - top_level);
        }
        let mut z = Zones { nz: 0, zone: [0; MAX_ZONES], w: [0.0; MAX_ZONES], dominant: 0, gain };
        let add = |zi: usize, w: f32, this: &mut Zones| {
            if w <= 1e-4 {
                return;
            }
            for j in 0..this.nz {
                if this.zone[j] == zi {
                    this.w[j] += w;
                    return;
                }
            }
            if this.nz < MAX_ZONES {
                this.zone[this.nz] = zi;
                this.w[this.nz] = w;
                this.nz += 1;
            }
        };
        for (layer, lwt) in [(la, 1.0 - lw), (lb, lw)] {
            if lwt <= 1e-4 {
                continue;
            }
            let Some(zs) = m.by_layer.get(layer).or(m.by_layer.last()) else { continue };
            if zs.is_empty() {
                continue;
            }
            let (za, zb, mut zw) = bracket(zs.len(), |i| m.zones[zs[i]].note, pitch);
            if !m.params.pitch_morph {
                zw = if zw < 0.5 { 0.0 } else { 1.0 };
            }
            add(zs[za], lwt * (1.0 - zw), &mut z);
            add(zs[zb], lwt * zw, &mut z);
        }
        if z.nz == 0 {
            // layer without zones: fall back to nearest zone in the model
            let zi = (0..m.zones.len())
                .min_by(|&a, &b| (m.zones[a].note - pitch).abs().total_cmp(&(m.zones[b].note - pitch).abs()))
                .unwrap_or(0);
            z.zone[0] = zi;
            z.w[0] = 1.0;
            z.nz = 1;
        }
        let wsum: f32 = z.w[..z.nz].iter().sum();
        for w in &mut z.w[..z.nz] {
            *w /= wsum;
        }
        z.dominant = (0..z.nz).max_by(|&a, &b| z.w[a].total_cmp(&z.w[b])).unwrap_or(0);
        z
    }

    /// Fundamental (Hz) of a note at `pitch`; with recorded tuning, the zones' deviation from
    /// their nominal note is kept.
    fn target_hz(&self, m: &Model, pitch: f32) -> f32 {
        let tuning_dev = if m.params.recorded_tuning {
            (0..self.nz)
                .map(|j| {
                    let zn = m.zones[self.zone[j]].note;
                    self.w[j] * (zn - zn.round())
                })
                .sum::<f32>()
        } else {
            0.0
        };
        crate::dsp::midi_to_hz(pitch + tuning_dev)
    }

    /// Most harmonic slots.
    fn kmax(&self, m: &Model, p: &SpectralParams) -> usize {
        let kmax = (0..self.nz).map(|j| m.zones[self.zone[j]].harmonic).max().unwrap_or(0);
        kmax.min(p.max_partials.max(1)).min(MAX_PARTIALS)
    }

    /// Frequency ratio of harmonic slot `i`: weighted over zones, extrapolated with each zone's
    /// stretch.
    fn ratio(&self, m: &Model, p: &SpectralParams, i: usize) -> f32 {
        let h = (i + 1) as f32;
        let mut ratio = 0.0;
        for j in 0..self.nz {
            let z = &m.zones[self.zone[j]];
            let r = if i < z.harmonic {
                z.ratios[i]
            } else if z.harmonic > 0 {
                let last = z.harmonic - 1;
                h * z.ratios[last] / (last + 1) as f32
            } else {
                h
            };
            ratio += self.w[j] * r;
        }
        h + (ratio - h) * p.inharmonicity
    }
}

/// Random numbers [`SpectralVoice::start`] draws from the caller's generator for this note.
fn start_draws(m: &Model, p: &SpectralParams, pitch: f32, velocity: u8, sr: f32) -> usize {
    if m.zones.is_empty() || m.layers.is_empty() {
        return 0;
    }
    let zs = Zones::select(m, p, pitch, velocity);
    // vibrato phase, detunes
    let mut draws = 1 + (p.humanize_cents > 0.0) as usize + (m.params.pitch_jitter_cents > 0.0) as usize;
    let f_target = zs.target_hz(m, pitch);
    let nyq = 0.47 * sr;
    let dz = &m.zones[zs.zone[zs.dominant]];
    let mut k = 0;
    for i in 0..zs.kmax(m, p) {
        if f_target * zs.ratio(m, p, i) >= nyq {
            break;
        }
        // a random phase for harmonics the dominant zone does not have
        draws += (i >= dz.harmonic) as usize;
        k = i + 1;
    }
    for j in 0..zs.nz {
        let z = &m.zones[zs.zone[j]];
        if zs.w[j] < 0.02 || z.harmonic >= z.partials {
            continue;
        }
        for &ratio in &z.ratios[z.harmonic..z.partials] {
            if k >= MAX_PARTIALS {
                break;
            }
            let f = f_target * ratio;
            if f >= nyq || f <= 0.0 {
                continue;
            }
            k += 1;
        }
    }
    // the voice's own generator's seed, and a pan per partial
    draws + 2 + k
}

/// A note-on whose set-up waits for the voice's first block (see
/// [`SpectralVoice::start_deferred`]).
#[derive(Clone)]
struct Deferred {
    note: u8,
    velocity: u8,
    pitch: f32,
    pan: f32,
    params: SpectralParams,
    sample_rate: f32,
    /// the caller's generator as it was at the note-on
    rng: Rng,
}

/// Note-on description passed from the part.
pub struct NoteOn<'a> {
    pub model: &'a Arc<Model>,
    pub note: u8,
    pub velocity: u8,
    /// Sounding pitch as a (fractional) MIDI note, e.g. note + transposition.
    pub pitch: f32,
    pub pan: f32,
    pub params: &'a SpectralParams,
    pub sample_rate: f32,
    pub rng: &'a mut Rng,
}

impl SpectralVoice {
    pub fn is_active(&self) -> bool {
        self.state != State::Done
    }

    pub fn is_released(&self) -> bool {
        matches!(self.state, State::Released | State::Killing)
    }

    /// Current loudness estimate (dB) for voice stealing.
    pub fn level_db(&self) -> f32 {
        self.peak_db.max(self.noise_peak_db)
    }

    /// Start a note now, up to its first block: the set-up (zones, partials, stereo image: tens
    /// of microseconds) is done by [`render_with`](Self::render_with) on whichever thread
    /// renders the voice first, so that the many notes of a big chord are set up in parallel.
    /// The caller's generator is advanced exactly as [`start`](Self::start) would advance it.
    /// The voice counts as playing at once.
    pub fn start_deferred(&mut self, on: NoteOn) {
        let m: &Model = on.model;
        if m.zones.is_empty() || m.layers.is_empty() {
            self.start(on);
            return;
        }
        if !self.model.as_ref().is_some_and(|old| Arc::ptr_eq(old, on.model)) {
            self.model = Some(Arc::clone(on.model));
        }
        let draws = start_draws(m, on.params, on.pitch, on.velocity, on.sample_rate);
        self.pending = Some(Deferred {
            note: on.note,
            velocity: on.velocity,
            pitch: on.pitch,
            pan: on.pan,
            params: *on.params,
            sample_rate: on.sample_rate,
            rng: on.rng.clone(),
        });
        for _ in 0..draws {
            on.rng.next_u32();
        }
        // what the engine reads before the first block
        self.note = on.note;
        self.velocity = on.velocity;
        self.state = State::Playing;
        self.kill_gain = 1.0;
        self.shed_fade = false;
        self.cap = f32::INFINITY;
        self.cap_target = f32::INFINITY;
        self.peak_db = 0.0;
    }

    /// Complete a deferred start (before the voice is rendered, released or stolen).
    fn finish_start(&mut self) {
        let Some(mut d) = self.pending.take() else { return };
        let Some(model) = self.model.clone() else {
            self.state = State::Done;
            return;
        };
        self.start(NoteOn { model: &model, note: d.note, velocity: d.velocity, pitch: d.pitch, pan: d.pan, params: &d.params, sample_rate: d.sample_rate, rng: &mut d.rng });
    }

    pub fn start(&mut self, on: NoteOn) {
        self.pending = None;
        let m: &Model = on.model;
        let p = on.params;
        if m.zones.is_empty() || m.layers.is_empty() {
            // nothing to play (`Model::from_bytes` rejects such models; hand-built ones may not)
            self.state = State::Done;
            return;
        }
        if !self.model.as_ref().is_some_and(|old| Arc::ptr_eq(old, on.model)) {
            // the engine takes the previous model first (`take_model`) so that its last
            // reference is never dropped here, on the audio thread
            self.model = Some(Arc::clone(on.model));
        }
        self.note = on.note;
        self.velocity = on.velocity;
        self.sr = on.sample_rate;
        self.t = 0.0;
        self.t_rel = 0.0;
        self.state = State::Playing;
        self.kill_gain = 1.0;
        self.shed_fade = false;
        self.cap = f32::INFINITY;
        self.cap_target = f32::INFINITY;
        self.first_block = true;
        self.vib_phase = on.rng.uniform();
        self.peak_db = 0.0;
        self.stat_key = (f32::NAN, f32::NAN);
        self.tail_set = false;
        self.in_rel_tail = false;
        self.cur_pitch = on.pitch;
        self.glide_cents = 0.0;

        // ── zone selection: pitch × velocity ──────────────────────────────
        let pitch = on.pitch;
        let zs = Zones::select(m, p, pitch, on.velocity);
        let gain = zs.gain;
        (self.nz, self.zone, self.w, self.dominant) = (zs.nz, zs.zone, zs.w, zs.dominant);
        for j in 0..self.nz {
            self.pos[j] = 0.0;
            self.last[j] = m.zones[self.zone[j]].main_end - 1;
            self.first[j] = 0;
            self.dir[j] = 1.0;
            let (a, b) = m.zones[self.zone[j]].loop_range.map(|(a, b)| (a as f32, b as f32)).unwrap_or((0.0, f32::MAX));
            self.turn_lo[j] = a;
            self.turn_hi[j] = b;
        }

        // ── partials ───────────────────────────────────────────────────────
        self.detune_cents = if p.humanize_cents > 0.0 { on.rng.bipolar() * p.humanize_cents } else { 0.0 }
            + if m.params.pitch_jitter_cents > 0.0 { on.rng.bipolar() * m.params.pitch_jitter_cents } else { 0.0 };
        let f_target = zs.target_hz(m, pitch);
        let nyq = 0.47 * self.sr;
        let formant = if p.formant >= 0.0 { p.formant } else { m.params.formant };
        let kmax = zs.kmax(m, p);
        let dz = &m.zones[self.zone[self.dominant]];
        let mut k = 0;
        for i in 0..kmax {
            let h = (i + 1) as f32;
            let f = f_target * zs.ratio(m, p, i);
            if f >= nyq {
                break;
            }
            self.harm[i] = h;
            self.slot_zone[i] = u8::MAX;
            self.base_w[i] = std::f32::consts::TAU * f / self.sr;
            let ph = if i < dz.harmonic { dz.phases[i] } else { on.rng.uniform() * std::f32::consts::TAU };
            self.re[i] = ph.cos();
            self.im[i] = ph.sin();
            self.pend[i] = 0.0;
            self.gl[i] = 0.0;
            self.gr[i] = 0.0;
            self.rel_db[i] = 0.0;
            let r = if i < dz.harmonic { dz.release[i] } else { 0.0 };
            self.rel_rate[i] = r.max(m.params.min_release_db_s);
            // fractional lookups (formant mode transposes the spectral envelope)
            for j in 0..self.nz {
                let z = &m.zones[self.zone[j]];
                let jf = h * (f_target / z.f0).powf(formant) - 1.0;
                let (ii, fr, extra) = if jf <= 0.0 {
                    (0usize, 0.0, if jf < 0.0 { 12.0 * (1.0 / (jf + 1.0).max(0.25)).log2() } else { 0.0 })
                } else if formant > 0.0 && (jf - i as f32).abs() > 0.02 {
                    // Interpolate between partials of the same parity as this one, so
                    // odd/even structure (clarinet, stopped pipes) survives the formant shift.
                    let par = i & 1;
                    let mut lo = jf.floor() as usize;
                    if lo & 1 != par {
                        lo = lo.saturating_sub(1);
                    }
                    let fr = ((jf - lo as f32) / 2.0).clamp(0.0, 1.0);
                    (lo, fr, 0.0)
                } else {
                    let ii = jf.round() as usize;
                    (ii, 0.0, 0.0)
                };
                self.look_i[j][i] = ii.min(u16::MAX as usize) as u16;
                self.look_f[j][i] = fr;
                self.look_db[j][i] = -extra;
            }
            k = i + 1;
        }
        self.k_h = k;
        // morph offsets: each zone's level at its steady reference frame (loop start, or 0.5 s)
        let dzi = self.dominant;
        for i in 0..k {
            self.morph_ok[i] = false;
            if self.nz < 2 {
                continue;
            }
            let mut sum = 0.0f32;
            let mut dom = 0.0f32;
            let mut ok = true;
            for j in 0..self.nz {
                let z = &m.zones[self.zone[j]];
                let rf = z.loop_range.map(|(a, _)| a).unwrap_or_else(|| z.grid.iter().position(|&g| g >= 0.5).unwrap_or(0)).min(z.frames - 1);
                let ii = self.look_i[j][i] as usize;
                let fr = self.look_f[j][i];
                let q = |idx: usize| if z.morph_ref.is_empty() { z.harm_db(rf, idx) } else { z.morph_ref.get(idx).copied().unwrap_or(-200.0) };
                let mut v = q(ii);
                if fr > 0.0 {
                    v = lerp(v, q(ii + 2), fr);
                }
                if v < -150.0 {
                    ok = false;
                    break;
                }
                v += self.look_db[j][i] + z.gain_db;
                sum += self.w[j] * v;
                if j == dzi {
                    dom = v;
                }
            }
            if ok {
                self.morph_off[i] = sum - dom;
                self.morph_ok[i] = true;
            }
        }
        self.n_nomorph = self.morph_ok[..k].iter().filter(|&&ok| !ok).count();
        for j in 0..self.nz {
            self.look_ident[j] = (0..k).all(|i| self.look_i[j][i] as usize == i && self.look_f[j][i] == 0.0);
            self.any_fr[j] = self.look_f[j][..k].iter().any(|&f| f > 0.0);
        }
        // free (inharmonic) partials: each zone contributes its own, crossfaded in power
        for j in 0..self.nz {
            let z = &m.zones[self.zone[j]];
            if self.w[j] < 0.02 || z.harmonic >= z.partials {
                continue;
            }
            let wdb = 10.0 * self.w[j].log10();
            for i in z.harmonic..z.partials {
                if k >= MAX_PARTIALS {
                    break;
                }
                let ratio = z.ratios[i];
                let f = f_target * ratio;
                if f >= nyq || f <= 0.0 {
                    continue;
                }
                self.harm[k] = ratio.max(0.1);
                self.slot_zone[k] = j as u8;
                self.slot_idx[k] = i as u16;
                self.slot_wdb[k] = wdb;
                self.base_w[k] = std::f32::consts::TAU * f / self.sr;
                let ph = z.phases[i];
                self.re[k] = ph.cos();
                self.im[k] = ph.sin();
                self.pend[k] = 0.0;
                self.gl[k] = 0.0;
                self.gr[k] = 0.0;
                self.rel_db[k] = 0.0;
                self.rel_rate[k] = z.release[i].max(m.params.min_release_db_s);
                k += 1;
            }
        }
        self.k = k;

        // ── independent partial jitter: phase std = 2π · σ_f · τ ─────────────────
        self.rng = Rng::new(on.rng.next_u32() as u64 | ((on.rng.next_u32() as u64) << 32));
        self.jit_tau = dz.jitter_tau;
        for i in 0..k {
            let cents = if i < self.k_h {
                let mut c = 0.0;
                for j in 0..self.nz {
                    let z = &m.zones[self.zone[j]];
                    let ii = (self.look_i[j][i] as usize).min(z.harmonic.saturating_sub(1));
                    c += self.w[j] * z.jitter.get(ii).copied().unwrap_or(0.0);
                }
                c
            } else {
                let z = &m.zones[self.zone[self.slot_zone[i] as usize]];
                z.jitter.get(self.slot_idx[i] as usize).copied().unwrap_or(0.0)
            };
            let f = self.base_w[i] * self.sr / std::f32::consts::TAU;
            let sigma_f = cents / 1200.0 * std::f32::consts::LN_2 * f;
            // phase std 2π·σ_f·τ (capped: beyond ~0.6 rad a partial stops sounding like part of
            // one tone); the OU driver carries √2 of it because the smoothing stage halves the variance
            self.jit_sigma[i] = (std::f32::consts::TAU * sigma_f * self.jit_tau).min(0.6) * std::f32::consts::SQRT_2;
            self.jit_phase[i] = 0.0;
            self.jit_drive[i] = 0.0;
        }

        // ── pitch-synchronous noise: zones without a stored envelope count as flat ──
        let mut tab = [0.0f32; PULSE_BINS];
        let mut any_pulse = false;
        for j in 0..self.nz {
            let z = &m.zones[self.zone[j]];
            if z.pulse.len() == PULSE_BINS {
                any_pulse = true;
                for (t, &g) in tab.iter_mut().zip(z.pulse.iter()) {
                    *t += self.w[j] * g;
                }
            } else {
                for t in tab.iter_mut() {
                    *t += self.w[j];
                }
            }
        }
        let ms = tab.iter().map(|g| g * g).sum::<f32>() / PULSE_BINS as f32;
        if any_pulse && ms > 1e-6 {
            let norm = 1.0 / ms.sqrt();
            for t in tab.iter_mut() {
                *t *= norm;
            }
        }
        self.pulse_tab = tab;
        self.pulse_on = any_pulse;
        self.pulse_ph = 0.0;
        self.pulse_inc = f_target / self.sr;

        // ── shimmer: per-partial σ weighted over zones like the jitter ────────────
        self.shim_tau = dz.shimmer_tau;
        for i in 0..k {
            let sig = if i < self.k_h {
                let mut c = 0.0;
                for j in 0..self.nz {
                    let z = &m.zones[self.zone[j]];
                    let ii = (self.look_i[j][i] as usize).min(z.harmonic.saturating_sub(1));
                    c += self.w[j] * z.shimmer.get(ii).copied().unwrap_or(0.0);
                }
                c
            } else {
                let z = &m.zones[self.zone[self.slot_zone[i] as usize]];
                z.shimmer.get(self.slot_idx[i] as usize).copied().unwrap_or(0.0)
            };
            self.shim_sigma[i] = sig.min(1.5);
            self.shim_drive[i] = [0.0; 2];
            self.shim_u[i] = [0.0; 2];
            self.shim_theta[i] = 0.0;
        }

        // ── attack transients ──────────────────────────────────────────────
        self.has_tr = false;
        let mut fade = (0.0f32, 0.0f32);
        let mut fw = 0.0f32;
        for j in 0..self.nz {
            let z = &m.zones[self.zone[j]];
            self.tr_pos[j] = 0.0;
            self.tr_step[j] = 0.0;
            if let Some(tr) = &z.transient {
                // the recorded onset of the dominant zone only: two onsets played at different
                // speeds and mixed would smear (and comb-filter) the attack
                if j == self.dominant {
                    self.has_tr = true;
                    self.tr_step[j] = (f_target / z.f0) as f64 * (tr.rate / self.sr) as f64;
                    fade.0 += self.w[j] * tr.fade.0;
                    fade.1 += self.w[j] * tr.fade.1;
                    fw += self.w[j];
                }
            }
        }
        if fw > 0.0 {
            // A transient played faster than recorded (note above its zone) lasts less
            // time: shrink the crossfade so it completes before the recorded attack ends.
            let mut max_step = 1.0f64;
            let mut min_len_s = f32::INFINITY;
            for j in 0..self.nz {
                if let Some(tr) = &m.zones[self.zone[j]].transient {
                    if self.tr_step[j] > 0.0 {
                        max_step = max_step.max(self.tr_step[j] * self.sr as f64 / tr.rate as f64);
                        min_len_s = min_len_s.min(((tr.len() - 1) as f64 / self.tr_step[j] / self.sr as f64) as f32);
                    }
                }
            }
            let k = (1.0 / max_step) as f32;
            let (mut a, mut b) = (fade.0 / fw * k, fade.1 / fw * k);
            if b > min_len_s * 0.98 {
                let r = min_len_s * 0.98 / b;
                a *= r;
                b *= r;
            }
            self.tr_fade = (a, b);
        }
        self.transient_eq(m, f_target);
        // pad to a multiple of LANES with silent partials
        let kp = k.div_ceil(LANES) * LANES;
        for i in k..kp.min(MAX_PARTIALS) {
            self.base_w[i] = 0.0;
            self.re[i] = 0.0;
            self.im[i] = 0.0;
            self.pend[i] = 0.0;
            self.gl[i] = 0.0;
            self.gr[i] = 0.0;
        }

        // ── stereo placement ───────────────────────────────────────────────
        let key_pan = m.params.key_pan * ((pitch - 64.0) / 40.0).clamp(-1.0, 1.0);
        let vpan = (on.pan + key_pan).clamp(-1.0, 1.0);
        self.voice_pan = pan_gains(vpan);
        let spread = if p.spread >= 0.0 { p.spread } else { m.params.spread };
        for i in 0..k {
            // fundamental stays near the voice position; higher partials spread out more
            let s = spread * (1.0 - 1.0 / (1.0 + i as f32 * 0.5));
            let (l, r) = pan_gains(vpan + s * on.rng.bipolar());
            self.pan_l[i] = l;
            self.pan_r[i] = r;
        }
        // recorded stereo image (organ pipes in their case, room microphones): per-partial
        // left/right gains and inter-channel phase replace the synthetic spread
        self.has_st = (0..self.nz).any(|j| m.zones[self.zone[j]].stereo.is_some());
        for i in 0..MAX_PARTIALS {
            self.st_c[i] = 1.0;
            self.st_s[i] = 0.0;
            self.grs[i] = 0.0;
            self.st_lc[i] = 1.0;
            self.st_ls[i] = 0.0;
            self.gls[i] = 0.0;
        }
        if self.has_st {
            let pg = pan_gains(on.pan.clamp(-1.0, 1.0));
            self.voice_pan = pg;
            for i in 0..k.min(self.k_h) {
                let (mut gl, mut gr, mut vc, mut vs) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
                for j in 0..self.nz {
                    let z = &m.zones[self.zone[j]];
                    let w = self.w[j];
                    let ii = self.look_i[j][i] as usize;
                    match &z.stereo {
                        Some(st) if ii < st.l.len() => {
                            gl += w * st.l[ii];
                            gr += w * st.r[ii];
                            vc += w * st.cos[ii];
                            vs += w * st.sin[ii];
                        }
                        _ => {
                            gl += w;
                            gr += w;
                            vc += w;
                        }
                    }
                }
                let norm = ((gl * gl + gr * gr) * 0.5).sqrt().max(1e-6);
                self.pan_l[i] = gl / norm * pg.0;
                self.pan_r[i] = gr / norm * pg.1;
                let vm = (vc * vc + vs * vs).sqrt().max(1e-6);
                self.st_c[i] = vc / vm;
                self.st_s[i] = vs / vm;
            }
        }

        self.has_img = self.has_st && (0..self.nz).any(|j| m.zones[self.zone[j]].image.is_some());
        self.has_lph = self.has_img
            && (0..self.nz).any(|j| m.zones[self.zone[j]].image.as_ref().map(|im| !im.lph.is_empty()).unwrap_or(false));
        if self.has_lph {
            // the recorded phase wander replaces the synthetic per-partial jitter
            for i in 0..k.min(self.k_h) {
                let covered = (0..self.nz).all(|j| {
                    m.zones[self.zone[j]]
                        .image
                        .as_ref()
                        .map(|im| !im.lph.is_empty() && im.row.get(self.look_i[j][i] as usize).map(|&r| r != u16::MAX).unwrap_or(false))
                        .unwrap_or(false)
                });
                if covered {
                    self.jit_sigma[i] = 0.0;
                }
            }
        }
        if self.has_img {
            self.update_image(m, None, &mut ImageScratch::default());
        }
        self.gain_db = gain;
        self.nb = m.noise_bands().min(MAX_BANDS);
        self.noise_rel_rate = dz.release_noise.max(m.params.min_release_db_s);
        self.damper_rate = match m.params.release_mode {
            ReleaseMode::Damper => m.damper_rate(pitch),
            _ => 0.0,
        };
        self.damp = 1.0;
        for i in 0..k {
            // felt stops the upper partials faster: the rate doubles by the 31st harmonic
            self.damp_w[i] = 0.75 + 0.25 * (1.0 + self.harm[i]).log2().min(6.0);
        }
        self.noise_pow[..MAX_BANDS].fill(0.0);
    }

    /// Legato: move this sounding voice to a new note without a new attack. Oscillator
    /// phases and current amplitudes carry over (no click, no re-articulation), the new
    /// note's zones start in their sustain, and the pitch glides over `glide_s`.
    pub fn legato(&mut self, on: NoteOn, glide_s: f32) {
        self.finish_start();
        if self.state != State::Playing {
            self.start(on);
            return;
        }
        let old_pitch = self.cur_pitch + self.glide_cents / 100.0;
        let old_kh = self.k_h;
        self.apply_pending(0, MAX_PARTIALS);
        let (re, im, gl, gr) = (self.re, self.im, self.gl, self.gr);
        let t = self.t;
        let vib = self.vib_phase;
        let pph = self.pulse_ph;
        self.start(on);
        self.pulse_ph = pph;
        let n = old_kh.min(self.k_h);
        self.re[..n].copy_from_slice(&re[..n]);
        self.im[..n].copy_from_slice(&im[..n]);
        self.gl[..n].copy_from_slice(&gl[..n]);
        self.gr[..n].copy_from_slice(&gr[..n]);
        let Some(m) = self.model.clone() else { return };
        if self.state != State::Playing {
            return;
        }
        for j in 0..self.nz {
            let z = &m.zones[self.zone[j]];
            self.pos[j] = match z.loop_range {
                Some((a, _)) => a as f32,
                None => z.grid.iter().position(|&g| g >= 0.3).unwrap_or(0).min(z.frames - 1) as f32,
            };
        }
        self.has_tr = false;
        self.first_block = false;
        self.t = t.max(0.3);
        self.vib_phase = vib;
        self.glide_cents = (old_pitch - self.cur_pitch) * 100.0;
        self.glide_tau = glide_s.max(0.001);
    }

    /// Per-partial stereo gains and inter-channel phase from the zones' time-varying images at
    /// the current playheads (zones without one contribute their static image).
    ///
    /// The partials to update are listed first; each zone's values for them are gathered,
    /// then combined in loops over the list that vectorise (the arithmetic and its order per
    /// partial are those of a partial-by-partial formulation).
    #[allow(clippy::needless_range_loop)]
    #[inline(always)]
    fn update_image(&mut self, m: &Model, live: Option<&[f32]>, sc: &mut ImageScratch) {
        let lut = phase_lut();
        let pg = self.voice_pan;
        // a partial that is silent now and was silent at the last block needs no image
        let mut cnt = 0;
        for i in 0..self.k.min(self.k_h) {
            let skip = match live {
                Some(a) => ((a[i].to_bits() | self.gl[i].to_bits() | self.gr[i].to_bits() | self.grs[i].to_bits() | self.gls[i].to_bits()) << 1) == 0,
                None => false,
            };
            sc.idx[cnt] = i as u16;
            cnt += !skip as usize;
        }
        if cnt == 0 {
            return;
        }
        for v in [&mut sc.gl, &mut sc.gr, &mut sc.vc, &mut sc.vs, &mut sc.lc, &mut sc.ls] {
            v[..cnt].fill(0.0);
        }
        for j in 0..self.nz {
            let z = &m.zones[self.zone[j]];
            let w = self.w[j];
            // Phases come from the dominant zone: two recordings' phase wander is unrelated,
            // and averaging unit vectors of unrelated phases makes them jump.
            let pw = if j == self.dominant { 1.0 } else { 1e-3 * w };
            let look = &self.look_i[j];
            let f0 = (self.pos[j].floor() as usize).min(self.last[j]);
            let f1 = (f0 + 1).min(self.last[j]);
            let ft = self.pos[j] - f0 as f32;
            let fm = f0.saturating_sub(1).max(self.first[j]);
            let f2 = (f1 + 1).min(self.last[j]);
            // per partial: 0 none, 1 time-varying image, 2 static stereo
            for t in 0..cnt {
                let i = sc.idx[t] as usize;
                let ii = look[i] as usize;
                let row = z.image.as_ref().and_then(|im| im.row.get(ii).copied()).filter(|&r| r != u16::MAX);
                sc.case[t] = match (row, &z.stereo) {
                    (Some(ri), _) => {
                        let im = z.image.as_ref().unwrap();
                        let (am, a0, a1, a2) = (fm * im.k + ri as usize, f0 * im.k + ri as usize, f1 * im.k + ri as usize, f2 * im.k + ri as usize);
                        for (q, a) in [am, a0, a1, a2].into_iter().enumerate() {
                            let (c, sn) = lut[im.iph[a] as usize];
                            sc.ic[q][t] = c;
                            sc.is[q][t] = sn;
                            sc.ild[q][t] = im.ild[a] as f32;
                            if !im.lph.is_empty() {
                                let (c, sn) = lut[im.lph[a] as usize];
                                sc.lcq[q][t] = c;
                                sc.lsq[q][t] = sn;
                            }
                        }
                        sc.has_lph[t] = !im.lph.is_empty();
                        1
                    }
                    (None, Some(st)) if ii < st.l.len() => {
                        sc.stl[t] = st.l[ii];
                        sc.str_[t] = st.r[ii];
                        sc.stc[t] = st.cos[ii];
                        sc.sts[t] = st.sin[ii];
                        2
                    }
                    _ => 0,
                };
            }
            for t in 0..cnt {
                let case = sc.case[t];
                // time-varying image: phases as unit vectors, cubic between frames (a phase
                // interpolated linearly has a stepped frequency: FM at the frame rate)
                let ic = cubic_free(sc.ic[0][t], sc.ic[1][t], sc.ic[2][t], sc.ic[3][t], ft);
                let is = cubic_free(sc.is[0][t], sc.is[1][t], sc.is[2][t], sc.is[3][t], ft);
                let lpc = cubic_free(sc.lcq[0][t], sc.lcq[1][t], sc.lcq[2][t], sc.lcq[3][t], ft);
                let lps = cubic_free(sc.lsq[0][t], sc.lsq[1][t], sc.lsq[2][t], sc.lsq[3][t], ft);
                let ild = cubic_sel(sc.ild[0][t], sc.ild[1][t], sc.ild[2][t], sc.ild[3][t], ft) * 0.25 - 32.0;
                // R/L amplitude ratio; gains normalised so gL² + gR² = 2
                let r = fast_db_to_amp(-ild);
                let l_g = (2.0 / (1.0 + r * r)).sqrt();
                let lph = sc.has_lph[t];
                let (dgl, dgr, dvc, dvs, dlc, dls) = match case {
                    1 => (w * l_g, w * l_g * r, pw * ic, pw * is, if lph { pw * lpc } else { pw }, if lph { pw * lps } else { 0.0 }),
                    2 => (w * sc.stl[t], w * sc.str_[t], pw * sc.stc[t], pw * sc.sts[t], pw, 0.0),
                    _ => (w, w, pw, 0.0, pw, 0.0),
                };
                // (adding +0 leaves these sums unchanged: they start at +0 and never become −0)
                sc.gl[t] += dgl;
                sc.gr[t] += dgr;
                sc.vc[t] += dvc;
                sc.vs[t] += dvs;
                sc.lc[t] += dlc;
                sc.ls[t] += dls;
            }
        }
        for t in 0..cnt {
            let (gl, gr, vc, vs, lc, ls) = (sc.gl[t], sc.gr[t], sc.vc[t], sc.vs[t], sc.lc[t], sc.ls[t]);
            let norm = ((gl * gl + gr * gr) * 0.5).sqrt().max(1e-6);
            sc.gl[t] = gl / norm * pg.0;
            sc.gr[t] = gr / norm * pg.1;
            let vm = (vc * vc + vs * vs).sqrt().max(1e-6);
            let (ic, is) = (vc / vm, vs / vm);
            let lm = (lc * lc + ls * ls).sqrt().max(1e-6);
            let (lc, ls) = (lc / lm, ls / lm);
            sc.lc[t] = lc;
            sc.ls[t] = ls;
            // right = left phase + inter-channel phase
            sc.vc[t] = lc * ic - ls * is;
            sc.vs[t] = ls * ic + lc * is;
        }
        for t in 0..cnt {
            let i = sc.idx[t] as usize;
            self.pan_l[i] = sc.gl[t];
            self.pan_r[i] = sc.gr[t];
            self.st_lc[i] = sc.lc[t];
            self.st_ls[i] = sc.ls[t];
            self.st_c[i] = sc.vc[t];
            self.st_s[i] = sc.vs[t];
        }
    }

    /// Zone `j`'s own envelope (dB, cubic between frames) for harmonic slots 0..kh.
    #[allow(clippy::needless_range_loop)]
    #[inline(always)]
    fn zone_envelope(&self, j: usize, r: &ZoneRows, out: &mut [f32; MAX_PARTIALS], g: &mut Gather, kh: usize) {
        let (khj, t, look) = (r.kh[j], r.ft[j], &self.look_i[j]);
        let ident = self.look_ident[j];
        gather_db(&mut g.a, r.rowm[j], look, 0, khj, kh, ident);
        gather_db(&mut g.b, r.row0[j], look, 0, khj, kh, ident);
        gather_db(&mut g.c, r.row1[j], look, 0, khj, kh, ident);
        gather_db(&mut g.d, r.row2[j], look, 0, khj, kh, ident);
        for i in 0..kh {
            out[i] = cubic_sel(g.a[i], g.b[i], g.c[i], g.d[i], t);
        }
        if self.any_fr[j] {
            // between two partials of the same parity (formant shift)
            gather_db(&mut g.a, r.rowm[j], look, 2, khj, kh, false);
            gather_db(&mut g.b, r.row0[j], look, 2, khj, kh, false);
            gather_db(&mut g.c, r.row1[j], look, 2, khj, kh, false);
            gather_db(&mut g.d, r.row2[j], look, 2, khj, kh, false);
            let fr = &self.look_f[j];
            for i in 0..kh {
                let c2 = cubic_sel(g.a[i], g.b[i], g.c[i], g.d[i], t);
                out[i] = if fr[i] > 0.0 { lerp(out[i], c2, fr[i]) } else { out[i] };
            }
        }
    }

    /// Zone `j`'s smoothed envelope (dB, linear between frames) for harmonic slots 0..kh.
    #[allow(clippy::too_many_arguments, clippy::needless_range_loop)]
    #[inline(always)]
    fn zone_smooth(&self, j: usize, s0: &[u16], s1: &[u16], khj: usize, ft: f32, out: &mut [f32; MAX_PARTIALS], g: &mut Gather, kh: usize) {
        let (look, ident) = (&self.look_i[j], self.look_ident[j]);
        gather_db(&mut g.a, s0, look, 0, khj, kh, ident);
        gather_db(&mut g.b, s1, look, 0, khj, kh, ident);
        for i in 0..kh {
            out[i] = lerp(g.a[i], g.b[i], ft);
        }
        if self.any_fr[j] {
            gather_db(&mut g.a, s0, look, 2, khj, kh, false);
            gather_db(&mut g.b, s1, look, 2, khj, kh, false);
            let fr = &self.look_f[j];
            for i in 0..kh {
                let c2 = lerp(g.a[i], g.b[i], ft);
                out[i] = if fr[i] > 0.0 { lerp(out[i], c2, fr[i]) } else { out[i] };
            }
        }
    }

    /// Apply the rotation owed to partials [a, b) while they were silent.
    fn apply_pending(&mut self, a: usize, b: usize) {
        for i in a..b.min(MAX_PARTIALS) {
            let p = self.pend[i];
            if p != 0.0 {
                let (sn, cs) = p.sin_cos();
                let (r0, i0) = (self.re[i], self.im[i]);
                self.re[i] = r0 * cs - i0 * sn;
                self.im[i] = r0 * sn + i0 * cs;
                self.pend[i] = 0.0;
            }
        }
    }

    /// Next ping-pong turning point inside the loop [a, b]: at least 75 % of the loop (and
    /// 0.4 s) away from the current turn `from`, at a random place beyond that.
    fn draw_turn(&mut self, grid: &[f32], a: usize, b: usize, from: f32, upward: bool) -> f32 {
        let g = |f: usize| grid.get(f).copied().unwrap_or(0.0);
        let (ta, tb) = (g(a), g(b));
        let span = tb - ta;
        let min_len = (0.75 * span).max(0.4).min(span);
        let tf = {
            let f = from.clamp(a as f32, b as f32);
            let i = f.floor() as usize;
            let fr = f - i as f32;
            g(i) + (g((i + 1).min(b)) - g(i)) * fr
        };
        let t = if upward {
            let lo = (tf + min_len).min(tb);
            lo + (tb - lo) * self.rng.uniform()
        } else {
            let hi = (tf - min_len).max(ta);
            hi - (hi - ta) * self.rng.uniform()
        };
        // time → fractional frame
        let mut i = a;
        while i < b && g(i + 1) < t {
            i += 1;
        }
        let seg = (g(i + 1) - g(i)).max(1e-6);
        (i as f32 + ((t - g(i)) / seg).clamp(0.0, 1.0)).clamp(a as f32, b as f32)
    }

    fn compute_tail_rates(&mut self, m: &Model) {
        self.tail_set = true;
        let dj = self.dominant;
        let z = &m.zones[self.zone[dj]];
        // Measure the decay over [end − 1.0 s, end − 0.25 s]: the last moments of a
        // recording are often an edit fade-out, not the instrument's own decay.
        let end = self.last[dj];
        let g = &z.grid;
        let t_end = g[end.min(g.len() - 1)];
        let mut last = end;
        while last > 0 && t_end - g[last] < 0.25 {
            last -= 1;
        }
        let t_last = g[last];
        let mut first = last;
        while first > 0 && t_last - g[first] < 0.75 {
            first -= 1;
        }
        let span = (t_last - g[first]).max(1e-3);
        for i in 0..self.k {
            let idx = if i < self.k_h { self.look_i[dj][i] as usize } else if self.slot_zone[i] as usize == dj { self.slot_idx[i] as usize } else { usize::MAX };
            let rate = if idx < z.partials {
                let a = z.amp_db(first, idx);
                let b = z.amp_db(last, idx);
                if a > -150.0 && b > -150.0 { (a - b) / span } else { 60.0 }
            } else {
                60.0
            };
            self.tail_rate[i] = rate.clamp(3.0, 90.0);
        }
    }

    fn update_static_db(&mut self, p: &SpectralParams) {
        for i in 0..self.k {
            let even = if i < self.k_h && (i & 1) == 1 { p.even_db } else { 0.0 };
            self.stat_db[i] = (p.brightness + self.soft_tilt) * self.harm[i].log2() + even;
        }
        self.stat_key = (p.brightness, p.even_db);
    }

    /// Whether a damper stops this voice on release (piano-like instruments).
    pub fn has_damper(&self) -> bool {
        self.model.as_ref().is_some_and(|m| m.params.release_mode == ReleaseMode::Damper)
    }

    /// Damper contact once released: 1 = resting on the strings, 0 = lifted (sustain pedal),
    /// between = half-pedal. A lifted damper lets a released note ring on as if held.
    pub fn set_damp(&mut self, d: f32) {
        self.finish_start();
        self.damp = d.clamp(0.0, 1.0);
    }

    /// Release-triggered one-shots (damper noises) are not released by their own key.
    pub fn layer_released_by_key(&self) -> bool {
        !self.one_shot
    }

    pub fn release(&mut self) {
        self.finish_start();
        if self.state == State::Playing {
            let ring = self
                .model
                .as_ref()
                .map(|m| m.params.release_mode == ReleaseMode::RingOut)
                .unwrap_or(false);
            if ring {
                // ring-out instruments ignore note-off but are still marked released
                // so voice stealing prefers them.
                self.state = State::Released;
                self.t_rel = -1.0;
                return;
            }
            self.state = State::Released;
            self.t_rel = 0.0;
            // sustained recordings that keep their own release: jump there and play it
            if let Some(m) = self.model.as_ref() {
                let m = Arc::clone(m);
                let natural = m.kind == Kind::Sustained && m.params.release_mode == ReleaseMode::Natural;
                if natural && self.nz > 0 && (0..self.nz).all(|j| m.zones[self.zone[j]].rel_frame.is_some()) {
                    for j in 0..self.nz {
                        let z = &m.zones[self.zone[j]];
                        // a short key press has its own release recording (the pipe had not
                        // reached full speech, and the room had not filled)
                        match z.alt_rel.iter().find(|&&(hold, _)| self.t <= hold) {
                            Some(&(_, start)) => {
                                self.pos[j] = start as f32;
                                self.first[j] = start;
                                self.last[j] = z.segment_end(start) - 1;
                            }
                            None => {
                                let rf = z.rel_frame.unwrap() as f32;
                                if self.pos[j] < rf {
                                    self.pos[j] = rf;
                                }
                            }
                        }
                        self.dir[j] = 1.0;
                    }
                    self.in_rel_tail = true;
                }
            }
        }
    }

    /// Fast fade-out (voice stealing / all-sound-off).
    pub fn kill(&mut self) {
        self.finish_start();
        if self.state != State::Done {
            self.state = State::Killing;
        }
    }

    /// End the voice with a short fade (−60 dB in 10 ms, twice as fast as [`kill`](Self::kill)):
    /// the overload guard sheds released voices this way.
    pub fn shed(&mut self) {
        self.finish_start();
        if self.state != State::Done {
            self.state = State::Killing;
            self.shed_fade = true;
        }
    }

    /// Seconds the note has played (0 before its first block).
    pub fn time_s(&self) -> f32 {
        if self.pending.is_some() {
            0.0
        } else {
            self.t
        }
    }

    /// The overload guard's partial cap the voice is moving to (infinite: none).
    pub fn partial_cap(&self) -> f32 {
        self.cap_target
    }

    /// Fade out the partials from `cap` up (smoothly, over a few blocks); `f32::INFINITY` fades
    /// them back in. A new note starts without a cap.
    pub fn set_partial_cap(&mut self, cap: f32) {
        self.cap_target = if cap.is_nan() { f32::INFINITY } else { cap.max(0.0) };
    }

    /// Fading out after `kill` (stolen or all-sound-off).
    pub fn is_killing(&self) -> bool {
        self.state == State::Killing
    }

    /// Remaining gain of the kill fade (1 unless killing).
    pub fn kill_gain(&self) -> f32 {
        self.kill_gain
    }

    /// Hand over the voice's model reference, so the caller decides where it is dropped (the
    /// last reference to a replaced model frees megabytes: never on the audio thread). The
    /// voice must be restarted before it renders again.
    pub fn take_model(&mut self) -> Option<Arc<Model>> {
        self.model.take()
    }

    pub fn has_model(&self) -> bool {
        self.model.is_some()
    }

    /// Stop at once and clear the oscillator state (recovery after a non-finite output).
    pub fn reset(&mut self) {
        self.pending = None;
        self.state = State::Done;
        self.shed_fade = false;
        self.cap = f32::INFINITY;
        self.cap_target = f32::INFINITY;
        self.re = [0.0; MAX_PARTIALS];
        self.im = [0.0; MAX_PARTIALS];
        self.pend = [0.0; MAX_PARTIALS];
        self.gl = [0.0; MAX_PARTIALS];
        self.gr = [0.0; MAX_PARTIALS];
        self.grs = [0.0; MAX_PARTIALS];
        self.gls = [0.0; MAX_PARTIALS];
        self.noise_pow = [0.0; MAX_BANDS];
        self.peak_db = -200.0;
        self.noise_peak_db = -200.0;
        self.glide_cents = 0.0;
    }

    /// Render one block (n ≤ BLOCK) adding into `out_l`/`out_r`.
    pub fn render(&mut self, out_l: &mut [f32], out_r: &mut [f32], p: &SpectralParams, md: &BlockMod) {
        let mut scratch = VoiceScratch::default();
        self.render_with(&mut scratch, out_l, out_r, p, md);
    }

    /// [`render`](Self::render) with caller-provided scratch memory (one per rendering thread).
    pub fn render_with(&mut self, scratch: &mut VoiceScratch, out_l: &mut [f32], out_r: &mut [f32], p: &SpectralParams, md: &BlockMod) {
        self.render_split(scratch, out_l, out_r, None, p, md);
    }

    /// Whether the next block plays part of the recorded attack transient (which
    /// [`render_split`](Self::render_split) can write to its own buffers).
    pub fn plays_transient(&self) -> bool {
        match &self.pending {
            // (a fresh start: whether its zones have a transient)
            Some(_) => self.state != State::Done && self.model.as_ref().is_some_and(|m| m.zones.iter().any(|z| z.transient.is_some())),
            None => self.state != State::Done && self.has_tr && self.t < self.tr_fade.1,
        }
    }

    /// [`render_with`](Self::render_with), adding the recorded attack transient (if it plays)
    /// to `tr` (left, right) instead of `out`: summing a voice's transient and its partials
    /// into a mix one after the other (as `render_with` does) then gives exactly the same sum.
    /// Returns whether the transient played.
    pub fn render_split(&mut self, scratch: &mut VoiceScratch, out_l: &mut [f32], out_r: &mut [f32], tr: Option<(&mut [f32], &mut [f32])>, p: &SpectralParams, md: &BlockMod) -> bool {
        if self.state == State::Done || out_l.is_empty() {
            return false;
        }
        self.finish_start();
        // (moved out and back: cloning the Arc would bump a reference count shared with every
        // other voice of the model, on every rendering thread, every block)
        let Some(model) = self.model.take() else {
            self.state = State::Done;
            return false;
        };
        use crate::dsp::simd::{level, Level};
        let played = match level() {
            // SAFETY: the CPU supports these instruction sets (checked at run time)
            Level::Avx2 => unsafe { self.render_wide(&model, scratch, out_l, out_r, tr, p, md) },
            Level::Sse41 => unsafe { self.render_sse41(&model, scratch, out_l, out_r, tr, p, md) },
            Level::Baseline => self.render_model(&model, scratch, out_l, out_r, tr, p, md),
        };
        self.model = Some(model);
        played
    }

    /// The same code compiled for AVX2 (x86-64 CPUs that have it). Only the instruction
    /// selection differs: every operation, and its order, is the same, so the output is
    /// bit-identical to the baseline build.
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    #[allow(clippy::too_many_arguments)]
    unsafe fn render_wide(&mut self, m: &Model, scratch: &mut VoiceScratch, out_l: &mut [f32], out_r: &mut [f32], tr: Option<(&mut [f32], &mut [f32])>, p: &SpectralParams, md: &BlockMod) -> bool {
        self.render_model(m, scratch, out_l, out_r, tr, p, md)
    }

    /// The same code compiled for SSE4.1 (4 lanes, single-instruction rounding).
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "sse4.1")]
    #[allow(clippy::too_many_arguments)]
    unsafe fn render_sse41(&mut self, m: &Model, scratch: &mut VoiceScratch, out_l: &mut [f32], out_r: &mut [f32], tr: Option<(&mut [f32], &mut [f32])>, p: &SpectralParams, md: &BlockMod) -> bool {
        self.render_model(m, scratch, out_l, out_r, tr, p, md)
    }

    #[cfg(not(target_arch = "x86_64"))]
    #[allow(clippy::too_many_arguments)]
    unsafe fn render_sse41(&mut self, m: &Model, scratch: &mut VoiceScratch, out_l: &mut [f32], out_r: &mut [f32], tr: Option<(&mut [f32], &mut [f32])>, p: &SpectralParams, md: &BlockMod) -> bool {
        self.render_model(m, scratch, out_l, out_r, tr, p, md)
    }

    #[cfg(not(target_arch = "x86_64"))]
    #[allow(clippy::too_many_arguments)]
    unsafe fn render_wide(&mut self, m: &Model, scratch: &mut VoiceScratch, out_l: &mut [f32], out_r: &mut [f32], tr: Option<(&mut [f32], &mut [f32])>, p: &SpectralParams, md: &BlockMod) -> bool {
        self.render_model(m, scratch, out_l, out_r, tr, p, md)
    }

    // the per-partial state lives in parallel arrays indexed by partial: index loops are clearer
    #[allow(clippy::needless_range_loop)]
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    fn render_model(&mut self, m: &Model, sc: &mut VoiceScratch, out_l: &mut [f32], out_r: &mut [f32], tr: Option<(&mut [f32], &mut [f32])>, p: &SpectralParams, md: &BlockMod) -> bool {
        let n = out_l.len().min(BLOCK);
        let dt = n as f32 / self.sr;
        let k = self.k;
        let kp = k.div_ceil(LANES) * LANES;

        // ── advance playheads ──────────────────────────────────────────────
        let mut ended = false;
        for j in 0..self.nz {
            let z = &m.zones[self.zone[j]];
            let fi = self.pos[j].floor() as usize;
            let fi = fi.min(self.last[j]);
            let seg = if fi + 1 < z.grid.len() { (z.grid[fi + 1] - z.grid[fi]).max(1e-4) } else { 0.05 };
            let in_attack = z.loop_range.map(|(a, _)| fi < a).unwrap_or(self.t < 0.25);
            let rate = if self.in_rel_tail {
                1.0 / p.release_scale.max(0.05)
            } else if in_attack {
                1.0 / p.attack_scale.max(0.05)
            } else if m.kind == Kind::Decaying {
                1.0 / p.decay_scale.max(0.05)
            } else {
                1.0
            };
            let mut np = self.pos[j] + self.dir[j] * dt * rate / seg;
            if let Some((a, b)) = z.loop_range {
                if m.kind == Kind::Sustained && !self.in_rel_tail {
                    let (lo, hi) = (self.turn_lo[j], self.turn_hi[j]);
                    if np >= hi {
                        np = hi - (np - hi);
                        self.dir[j] = -1.0;
                        self.turn_lo[j] = self.draw_turn(&z.grid, a, b, hi, false);
                    } else if self.dir[j] < 0.0 && np <= lo {
                        np = lo + (lo - np);
                        self.dir[j] = 1.0;
                        self.turn_hi[j] = self.draw_turn(&z.grid, a, b, lo, true);
                    }
                }
            }
            let last = self.last[j] as f32;
            if np >= last {
                np = last;
                if (m.kind == Kind::Decaying
                    || self.in_rel_tail
                    || z.loop_range.is_none() && m.kind == Kind::Sustained && self.state != State::Playing)
                    && j == self.dominant
                {
                    ended = true;
                }
            }
            self.pos[j] = np.max(0.0);
        }
        self.t += dt;

        // ── release bookkeeping ────────────────────────────────────────────
        let mut release_extra = 0.0;
        if self.state == State::Released && self.t_rel >= 0.0 {
            self.t_rel += dt;
            let rs = 1.0 / p.release_scale.max(0.01);
            match m.params.release_mode {
                ReleaseMode::Natural if !self.in_rel_tail => {
                    for i in 0..k {
                        self.rel_db[i] += self.rel_rate[i] * rs * dt;
                    }
                }
                ReleaseMode::Natural => {}
                ReleaseMode::Damper => {
                    // the felt settles onto the strings over the first ~12 ms
                    let engage = (self.t_rel / DAMPER_ENGAGE_S).min(1.0);
                    release_extra = self.damper_rate * self.damp * engage * rs * dt;
                }
                ReleaseMode::RingOut => {}
            }
            if release_extra > 0.0 {
                for i in 0..k {
                    self.rel_db[i] += release_extra * self.damp_w[i];
                }
            }
        }
        if self.state == State::Killing {
            if self.shed_fade {
                self.kill_gain *= 0.25f32.powf(n as f32 / (SHED_FADE_S * self.sr));
            } else {
                self.kill_gain *= 0.25f32.powf(n as f32 / (0.004 * self.sr));
            }
            // (a shed voice was quiet to begin with: 60 dB under it is the end)
            if self.kill_gain < if self.shed_fade { 1e-3 } else { 1e-4 } {
                self.state = State::Done;
                return false;
            }
        }
        if ended {
            // The analysed recording is exhausted (decaying instruments): continue the free
            // decay of every partial at the rate it had over the last ~0.3 s of analysis.
            if !self.tail_set {
                self.compute_tail_rates(m);
            }
            for i in 0..k {
                self.rel_db[i] += self.tail_rate[i] * dt;
            }
        }

        // ── target amplitudes ──────────────────────────────────────────────
        let common = self.gain_db + 20.0 * (md.expression_gain.max(1e-6)).log10() + 20.0 * self.kill_gain.max(1e-9).log10();
        let inv_n = 1.0 / n as f32;
        if p.brightness != self.stat_key.0 || p.even_db != self.stat_key.1 {
            self.update_static_db(p);
        }
        // per-zone frame rows and interpolation weights (hoisted out of the partial loop)
        let mut rowm: [&[u16]; MAX_ZONES] = [&[]; MAX_ZONES];
        let mut row0: [&[u16]; MAX_ZONES] = [&[]; MAX_ZONES];
        let mut row1: [&[u16]; MAX_ZONES] = [&[]; MAX_ZONES];
        let mut row2: [&[u16]; MAX_ZONES] = [&[]; MAX_ZONES];
        let mut srow0: [&[u16]; MAX_ZONES] = [&[]; MAX_ZONES];
        let mut srow1: [&[u16]; MAX_ZONES] = [&[]; MAX_ZONES];
        let mut ftj = [0.0f32; MAX_ZONES];
        let mut kh_z = [0usize; MAX_ZONES];
        let mut zgain = [0.0f32; MAX_ZONES];
        for j in 0..self.nz {
            let z = &m.zones[self.zone[j]];
            let f0 = (self.pos[j].floor() as usize).min(self.last[j]);
            let f1 = (f0 + 1).min(self.last[j]);
            let fm = f0.saturating_sub(1).max(self.first[j]);
            let f2 = (f1 + 1).min(self.last[j]);
            rowm[j] = &z.amps[fm * z.partials..(fm + 1) * z.partials];
            row0[j] = &z.amps[f0 * z.partials..(f0 + 1) * z.partials];
            row1[j] = &z.amps[f1 * z.partials..(f1 + 1) * z.partials];
            row2[j] = &z.amps[f2 * z.partials..(f2 + 1) * z.partials];
            if self.nz > 1 && !z.amps_smooth.is_empty() {
                srow0[j] = &z.amps_smooth[f0 * z.partials..(f0 + 1) * z.partials];
                srow1[j] = &z.amps_smooth[f1 * z.partials..(f1 + 1) * z.partials];
            }
            ftj[j] = self.pos[j] - f0 as f32;
            kh_z[j] = z.harmonic;
            zgain[j] = z.gain_db;
        }
        // partials more than 96 dB below the loudest are inaudible: skip them
        let cull = (self.peak_db - 96.0).max(SILENT_DB);
        let kh = self.k_h;
        let dz = self.dominant;
        let rows = ZoneRows { rowm: &rowm, row0: &row0, row1: &row1, row2: &row2, kh: &kh_z, ft: &ftj };
        // The dominant zone's own envelope (cubic between frames: linear interpolation's
        // corners at the frame rate are audible as a fast flutter on steady tones). Each
        // stage below runs over all partials at once, branch-free, so that it vectorises; the
        // arithmetic and its order per partial are those of the scalar formulation.
        self.zone_envelope(dz, &rows, &mut sc.env, &mut sc.tmp, kh);
        if self.n_nomorph > 0 {
            // partials without a morph offset: every zone's envelope, weighted
            let detail = self.nz > 1 && !srow0[dz].is_empty();
            sc.acc[..kh].fill(0.0);
            for j in 0..self.nz {
                let (w, zg) = (self.w[j], zgain[j]);
                if detail {
                    // smooth envelope from every zone; the dominant zone adds its own detail
                    self.zone_smooth(j, srow0[j], srow1[j], kh_z[j], ftj[j], &mut sc.zv, &mut sc.tmp, kh);
                    if j == dz {
                        for i in 0..kh {
                            let sm = sc.zv[i];
                            sc.zv[i] = sm + clamp(sc.env[i] - sm, -30.0, 30.0) / w;
                        }
                    }
                } else if j == dz {
                    sc.zv[..kh].copy_from_slice(&sc.env[..kh]);
                } else {
                    self.zone_envelope(j, &rows, &mut sc.zv, &mut sc.tmp, kh);
                }
                let ld = &self.look_db[j][..kh];
                for ((a, &v), &l) in sc.acc[..kh].iter_mut().zip(&sc.zv[..kh]).zip(ld) {
                    *a += w * (v + l + zg);
                }
            }
        }
        {
            let (zg, ld) = (zgain[dz], &self.look_db[dz][..kh]);
            for i in 0..kh {
                let a = sc.env[i] + ld[i] + zg + self.morph_off[i];
                sc.db[i] = if self.morph_ok[i] { a } else { sc.acc[i] };
            }
        }
        // free (inharmonic) partials: their own zone's envelope
        for i in kh..k {
            let j = self.slot_zone[i] as usize;
            let ii = self.slot_idx[i] as usize;
            sc.db[i] = cubic(a16_to_db(rowm[j][ii]), a16_to_db(row0[j][ii]), a16_to_db(row1[j][ii]), a16_to_db(row2[j][ii]), ftj[j])
                + zgain[j]
                + self.slot_wdb[i];
        }
        let mut peak = -200.0f32;
        for i in 0..k {
            let db = sc.db[i] + (self.stat_db[i] - self.rel_db[i] + common);
            peak = peak.max(db);
            sc.tgt_l[i] = if db < cull { 0.0 } else { fast_db_to_amp(db) };
        }
        self.peak_db = peak;
        if self.cap != f32::INFINITY || self.cap_target != f32::INFINITY {
            self.apply_cap(&mut sc.tgt_l[..k], n);
        }
        // padding lanes up to a multiple of LANES stay silent
        for t in [&mut sc.tgt_l, &mut sc.tgt_r, &mut sc.tgt_s, &mut sc.tgt_ls, &mut sc.jstep] {
            t[k..kp].fill(0.0);
        }
        let tgt_l = &mut sc.tgt_l;
        let tgt_r = &mut sc.tgt_r;
        // stereo image (time-varying) of the partials that sound
        if self.has_img {
            self.update_image(m, Some(&tgt_l[..k]), &mut sc.img);
        }
        for i in 0..k {
            let amp = tgt_l[i];
            tgt_l[i] = amp * self.pan_l[i];
            tgt_r[i] = amp * self.pan_r[i];
        }
        let mut played = false;
        // crossfade from the recorded transient into the model
        let ga = if self.has_tr { smoothstep(self.tr_fade.0, self.tr_fade.1, self.t) } else { 1.0 };
        if ga < 1.0 {
            for i in 0..k {
                tgt_l[i] *= ga;
                tgt_r[i] *= ga;
            }
        }
        // the transient must be rendered for every block that *starts* inside the crossfade,
        // even when the model's gain has already reached 1 by the end of the block
        if self.has_tr && self.t - dt < self.tr_fade.1 {
            match tr {
                Some((tl, tr)) => self.render_transient(m, tl, tr, n, common),
                None => self.render_transient(m, out_l, out_r, n, common),
            }
            played = true;
        }
        if self.first_block {
            // start partials from silence: the analysed attack provides the rise
            self.first_block = false;
        }

        // ── pitch ──────────────────────────────────────────────────────────
        let dzone = &m.zones[self.zone[self.dominant]];
        let pos = self.pos[self.dominant];
        let dl = self.last[self.dominant];
        let f0i = (pos.floor() as usize).min(dl);
        let f1i = (f0i + 1).min(dl);
        let rec_cents = cubic(
            dzone.pitch[f0i.saturating_sub(1).max(self.first[self.dominant])],
            dzone.pitch[f0i],
            dzone.pitch[f1i],
            dzone.pitch[(f1i + 1).min(dl)],
            pos - f0i as f32,
        ) * p.expression;
        let vib_depth = p.vibrato_cents * ((self.t - p.vibrato_delay) / 0.4).clamp(0.0, 1.0) + md.mod_vibrato;
        self.vib_phase = (self.vib_phase + p.vibrato_rate * dt).fract();
        let vib = if vib_depth > 0.0 { vib_depth * (std::f32::consts::TAU * self.vib_phase).sin() } else { 0.0 };
        if self.glide_cents != 0.0 {
            self.glide_cents *= (-dt / self.glide_tau).exp();
            if self.glide_cents.abs() < 0.05 {
                self.glide_cents = 0.0;
            }
        }
        let ratio = ((rec_cents + vib + md.cents + self.detune_cents + self.glide_cents) / 1200.0).exp2();
        if self.pulse_on {
            let inc = self.pulse_inc * ratio;
            let mut ph = self.pulse_ph;
            for g in self.pulse_buf[..n].iter_mut() {
                let x = ph * PULSE_BINS as f32;
                // (x ≥ 0: the same index as `x as usize % PULSE_BINS`, without a saturating cast)
                let i0 = (x as i32 as usize) & (PULSE_BINS - 1);
                let fr = x - x.floor();
                *g = lerp(self.pulse_tab[i0], self.pulse_tab[(i0 + 1) % PULSE_BINS], fr);
                ph += inc;
                if ph >= 1.0 {
                    ph -= 1.0;
                }
            }
            self.pulse_ph = ph;
            self.pulse_len = n;
        }

        // partials pushed up to Nyquist by bends, vibrato or glides fade out (smoothly with
        // their frequency) instead of piling up just below it, and fade back in when they return
        for i in 0..k {
            let w = self.base_w[i] * ratio;
            let g = 1.0 - smoothstep_sel(NYQ_FADE_LO, NYQ_FADE_HI, w);
            let fade = w > NYQ_FADE_LO;
            tgt_l[i] = if fade { tgt_l[i] * g } else { tgt_l[i] };
            tgt_r[i] = if fade { tgt_r[i] * g } else { tgt_r[i] };
        }

        // ── oscillator bank ────────────────────────────────────────────────
        // jitter: each partial's phase offset is a smoothed Ornstein-Uhlenbeck process (OU driver
        // → one-pole with the same τ), so the frequency deviation is continuous with std 2π·σ_f
        // instead of the white, block-stepped FM a raw OU phase would produce.
        let jstep = &mut sc.jstep;
        jstep[..k].fill(0.0);
        let jit_on = p.jitter > 0.0;
        let ja = (-dt / self.jit_tau).exp();
        let jb = (1.0 - ja * ja).sqrt() * p.jitter;
        let jc = 1.0 - ja;
        if jit_on {
            for i in 0..k {
                let sig = self.jit_sigma[i];
                if sig > 0.0 {
                    let d = self.jit_drive[i] * ja + sig * jb * self.rng.gauss();
                    self.jit_drive[i] = d;
                    let step = (d - self.jit_phase[i]) * jc;
                    jstep[i] = step * inv_n;
                    self.jit_phase[i] += step;
                }
            }
        }
        // shimmer: complex multiplier m = 1 + σ·u per partial (u: smoothed OU, E|u|² = 1);
        // |m| rides the gain ramp, arg m is spread over the block as a frequency offset
        if p.shimmer > 0.0 {
            let sa = (-dt / self.shim_tau).exp();
            // unit-variance driver → each smoothed component has variance ½, so E|u|² = 1
            let sb = (1.0 - sa * sa).sqrt();
            let scf = 1.0 - sa;
            for i in 0..k {
                let sig = self.shim_sigma[i] * p.shimmer;
                if sig <= 0.0 || (tgt_l[i] == 0.0 && tgt_r[i] == 0.0) {
                    continue;
                }
                let mut u = [0.0f32; 2];
                for c in 0..2 {
                    let d = self.shim_drive[i][c] * sa + sb * self.rng.gauss();
                    self.shim_drive[i][c] = d;
                    self.shim_u[i][c] += (d - self.shim_u[i][c]) * scf;
                    u[c] = self.shim_u[i][c];
                }
                let (mr, mi) = (1.0 + sig * u[0], sig * u[1]);
                let mag = (mr * mr + mi * mi).sqrt();
                // E|m|² = 1 + σ²: the smoothed line plus the fluctuation's own power, as measured
                let g = mag;
                tgt_l[i] *= g;
                tgt_r[i] *= g;
                let th = mi.atan2(mr);
                let mut dth = th - self.shim_theta[i];
                if dth > std::f32::consts::PI {
                    dth -= std::f32::consts::TAU;
                } else if dth < -std::f32::consts::PI {
                    dth += std::f32::consts::TAU;
                }
                self.shim_theta[i] = th;
                jstep[i] += dth * inv_n;
            }
        }
        let tgt_s = &mut sc.tgt_s;
        let tgt_ls = &mut sc.tgt_ls;
        tgt_s[..k].fill(0.0);
        tgt_ls[..k].fill(0.0);
        if self.has_st {
            for i in 0..k {
                tgt_s[i] = tgt_r[i] * self.st_s[i];
                tgt_r[i] *= self.st_c[i];
            }
        }
        if self.has_lph {
            for i in 0..k {
                tgt_ls[i] = tgt_l[i] * self.st_ls[i];
                tgt_l[i] *= self.st_lc[i];
            }
        }
        if super::osc_a64::enabled() {
            // the same, hand-written in AArch64 assembly (a prototype; bit-identical)
            let args = super::osc_a64::OscArgs {
                re: self.re.as_mut_ptr(),
                im: self.im.as_mut_ptr(),
                gl: self.gl.as_mut_ptr(),
                gr: self.gr.as_mut_ptr(),
                grs: self.grs.as_mut_ptr(),
                gls: self.gls.as_mut_ptr(),
                pend: self.pend.as_mut_ptr(),
                base_w: self.base_w.as_ptr(),
                jstep: jstep.as_ptr(),
                tgt_l: tgt_l.as_ptr(),
                tgt_r: tgt_r.as_ptr(),
                tgt_s: tgt_s.as_ptr(),
                tgt_ls: tgt_ls.as_ptr(),
                acc_l: sc.acc_l.as_mut_ptr() as *mut f32,
                acc_r: sc.acc_r.as_mut_ptr() as *mut f32,
                out_l: out_l.as_mut_ptr(),
                out_r: out_r.as_mut_ptr(),
                kp,
                n,
                k,
                ratio,
                inv_n,
                mode: if self.has_lph { 2 } else if self.has_st { 1 } else { 0 },
                nf: n as f32,
                consts: super::osc_a64::CONSTS.as_ptr(),
            };
            // SAFETY: the voice's arrays hold MAX_PARTIALS ≥ kp, the scratch BLOCK ≥ n rows,
            // `out_*` at least n samples
            unsafe { super::osc_a64::run(&args) };
        } else {
        let acc_l = &mut sc.acc_l;
        let acc_r = &mut sc.acc_r;
        acc_l[..n].fill([0.0; LANES]);
        acc_r[..n].fill([0.0; LANES]);
        let mut c0 = 0;
        while c0 < kp {
            let mut re = [0.0f32; LANES];
            let mut im = [0.0f32; LANES];
            let mut gl = [0.0f32; LANES];
            let mut gr = [0.0f32; LANES];
            let mut cr = [0.0f32; LANES];
            let mut ci = [0.0f32; LANES];
            let mut sl = [0.0f32; LANES];
            let mut sr = [0.0f32; LANES];
            // skip groups of partials that are silent for this whole block (every gain ±0)
            let mut bits = 0u32;
            for i in c0..c0 + LANES {
                bits |= (self.gl[i].to_bits() | self.gr[i].to_bits() | self.grs[i].to_bits() | self.gls[i].to_bits()) << 1;
                bits |= (tgt_l[i].to_bits() | tgt_r[i].to_bits() | tgt_s[i].to_bits() | tgt_ls[i].to_bits()) << 1;
            }
            let silent = bits == 0;
            // each partial's rotation per sample
            let mut wv = [0.0f32; LANES];
            for l in 0..LANES {
                wv[l] = clamp(self.base_w[c0 + l] * ratio + jstep[c0 + l], 0.0, std::f32::consts::PI * 0.98);
            }
            if silent {
                // still advance the phases: a partial fading in later (after a stored attack
                // transient, or after a cull) must continue the recording's phase
                for l in 0..LANES {
                    let a = self.pend[c0 + l] + wv[l] * n as f32;
                    const INV_TAU: f32 = 1.0 / std::f32::consts::TAU;
                    self.pend[c0 + l] = a - std::f32::consts::TAU * (a * INV_TAU).floor();
                }
                c0 += LANES;
                continue;
            }
            // the rotator's step and the gain ramps (only for groups that sound)
            let mut ss = [0.0f32; LANES];
            let mut sq = [0.0f32; LANES];
            for l in 0..LANES {
                let i = c0 + l;
                let (s, c) = sincos_0_pi(wv[l]);
                cr[l] = c;
                ci[l] = s;
                sl[l] = (tgt_l[i] - self.gl[i]) * inv_n;
                sr[l] = (tgt_r[i] - self.gr[i]) * inv_n;
                ss[l] = (tgt_s[i] - self.grs[i]) * inv_n;
                sq[l] = (tgt_ls[i] - self.gls[i]) * inv_n;
            }
            self.apply_pending(c0, c0 + LANES);
            re.copy_from_slice(&self.re[c0..c0 + LANES]);
            im.copy_from_slice(&self.im[c0..c0 + LANES]);
            gl.copy_from_slice(&self.gl[c0..c0 + LANES]);
            gr.copy_from_slice(&self.gr[c0..c0 + LANES]);
            if self.has_lph {
                let mut gs = [0.0f32; LANES];
                let mut gq = [0.0f32; LANES];
                gs.copy_from_slice(&self.grs[c0..c0 + LANES]);
                gq.copy_from_slice(&self.gls[c0..c0 + LANES]);
                for s in 0..n {
                    let al = &mut acc_l[s];
                    let ar = &mut acc_r[s];
                    for l in 0..LANES {
                        let nr = re[l] * cr[l] - im[l] * ci[l];
                        let ni = re[l] * ci[l] + im[l] * cr[l];
                        re[l] = nr;
                        im[l] = ni;
                        gl[l] += sl[l];
                        gr[l] += sr[l];
                        gs[l] += ss[l];
                        gq[l] += sq[l];
                        // each channel = Re(e^{iφ_c}·rot) = cos φ_c·re − sin φ_c·im
                        al[l] += gl[l] * nr - gq[l] * ni;
                        ar[l] += gr[l] * nr - gs[l] * ni;
                    }
                }
            } else if self.has_st {
                let mut gs = [0.0f32; LANES];
                gs.copy_from_slice(&self.grs[c0..c0 + LANES]);
                for s in 0..n {
                    let al = &mut acc_l[s];
                    let ar = &mut acc_r[s];
                    for l in 0..LANES {
                        let nr = re[l] * cr[l] - im[l] * ci[l];
                        let ni = re[l] * ci[l] + im[l] * cr[l];
                        re[l] = nr;
                        im[l] = ni;
                        gl[l] += sl[l];
                        gr[l] += sr[l];
                        gs[l] += ss[l];
                        al[l] += gl[l] * nr;
                        // right channel = Re(e^{iφ}·rot) = cos φ·re − sin φ·im
                        ar[l] += gr[l] * nr - gs[l] * ni;
                    }
                }
            } else {
                for s in 0..n {
                    let al = &mut acc_l[s];
                    let ar = &mut acc_r[s];
                    for l in 0..LANES {
                        let nr = re[l] * cr[l] - im[l] * ci[l];
                        let ni = re[l] * ci[l] + im[l] * cr[l];
                        re[l] = nr;
                        im[l] = ni;
                        gl[l] += sl[l];
                        gr[l] += sr[l];
                        al[l] += gl[l] * nr;
                        ar[l] += gr[l] * nr;
                    }
                }
            }
            // renormalise the rotators (prevents slow amplitude drift)
            for l in 0..LANES {
                let m2 = re[l] * re[l] + im[l] * im[l];
                let g = 1.5 - 0.5 * m2;
                re[l] *= g;
                im[l] *= g;
            }
            self.re[c0..c0 + LANES].copy_from_slice(&re);
            self.im[c0..c0 + LANES].copy_from_slice(&im);
            c0 += LANES;
        }
        // targets reached exactly at block end
        self.gl[..k].copy_from_slice(&tgt_l[..k]);
        self.gr[..k].copy_from_slice(&tgt_r[..k]);
        self.grs[..k].copy_from_slice(&tgt_s[..k]);
        self.gls[..k].copy_from_slice(&tgt_ls[..k]);
        // each sample: its lanes summed in order
        sum_lanes(&acc_l[..n], out_l);
        sum_lanes(&acc_r[..n], out_r);
        }

        // ── noise band powers (summed by the part's noise generator) ─────────
        let nb = self.nb;
        let mut noise_peak = -200.0f32;
        if nb > 0 {
            let noise_off = p.noise_db + common
                - if self.state == State::Released && self.t_rel >= 0.0 {
                    match m.params.release_mode {
                        ReleaseMode::Natural if self.in_rel_tail => 0.0,
                        ReleaseMode::Natural => self.noise_rel_rate / p.release_scale.max(0.01) * self.t_rel,
                        ReleaseMode::Damper => self.rel_db[0],
                        ReleaseMode::RingOut => 0.0,
                    }
                } else {
                    0.0
                }
                - if ended { self.rel_db[0] } else { 0.0 };
            let mut nrow0: [&[u8]; MAX_ZONES] = [&[]; MAX_ZONES];
            let mut nrow1: [&[u8]; MAX_ZONES] = [&[]; MAX_ZONES];
            for j in 0..self.nz {
                let z = &m.zones[self.zone[j]];
                let f0 = (self.pos[j].floor() as usize).min(self.last[j]);
                let f1 = (f0 + 1).min(self.last[j]);
                nrow0[j] = &z.noise[f0 * nb..(f0 + 1) * nb];
                nrow1[j] = &z.noise[f1 * nb..(f1 + 1) * nb];
            }
            let tr_db = if self.has_tr { 20.0 * ga.max(1e-6).log10() } else { 0.0 };
            for b in 0..nb {
                let mut db = 0.0;
                for j in 0..self.nz {
                    let a = DB_LUT[nrow0[j][b] as usize];
                    let c = DB_LUT[nrow1[j][b] as usize];
                    db += self.w[j] * (lerp(a, c, ftj[j]) + zgain[j]);
                }
                db += noise_off + tr_db;
                noise_peak = noise_peak.max(db);
                // stored as band power in dB (10·log10): linear power = 10^(dB/10)
                self.noise_pow[b] = if db < -150.0 { 0.0 } else { fast_exp2(db * 0.332_192_8) };
            }
        }

        // ── termination ────────────────────────────────────────────────────
        // (a noise recording has no partials: its noise bands and stored onset are the sound)
        self.noise_peak_db = noise_peak;
        let onset = self.has_tr && self.t < self.tr_fade.1;
        if peak.max(noise_peak) < SILENT_DB + 5.0 && self.t > 0.05 && !onset && (self.state != State::Playing || m.kind == Kind::Decaying) {
            self.state = State::Done;
            for b in 0..MAX_BANDS {
                self.noise_pow[b] = 0.0;
            }
        }
        played
    }

    /// The overload guard's partial cap: move `cap` towards its target (k/64 partials per
    /// 64-sample block, at least one) and fade the partials above it out over a soft edge
    /// (each partial fades over about four blocks; a silent group of partials costs nothing).
    fn apply_cap(&mut self, amp: &mut [f32], n: usize) {
        let k = amp.len() as f32;
        let unit = (k / 64.0).max(1.0);
        let step = unit * n as f32 / BLOCK as f32;
        let w = 4.0 * unit;
        let top = k + w;
        if self.cap == f32::INFINITY {
            self.cap = top;
        }
        let target = self.cap_target.min(top);
        self.cap = if self.cap > target { (self.cap - step).max(target) } else { (self.cap + step).min(target) };
        if self.cap_target == f32::INFINITY && self.cap >= top {
            // back to every partial
            self.cap = f32::INFINITY;
            return;
        }
        for (i, a) in amp.iter_mut().enumerate() {
            *a *= ((self.cap - i as f32) / w).clamp(0.0, 1.0);
        }
    }

    /// Fit the attack equaliser (see `tr_eq`): per octave band, the power of the tone the
    /// partials and noise will play (the zones' blend) over the power the dominant zone alone
    /// has there, over the frames its recorded onset covers.
    fn transient_eq(&mut self, m: &Model, f_target: f32) {
        use crate::dsp::biquad::{Biquad, Coeffs};
        self.tr_eq_n = 0;
        self.tr_eq_gain = 1.0;
        // (decaying instruments only: struck and plucked onsets that vary with velocity)
        if !self.has_tr || self.nz < 2 || m.kind != Kind::Decaying {
            return;
        }
        let dzi = self.dominant;
        let z = &m.zones[self.zone[dzi]];
        if z.onset_db.is_empty() {
            return;
        }
        let speed = f_target / z.f0;
        let mut pd = [0.0f64; TR_EQ_BANDS];
        let mut pb = [0.0f64; TR_EQ_BANDS];
        let band = |f: f32| ((f / 31.25).max(1.0).log2().round() as usize).min(TR_EQ_BANDS - 1);
        for i in 0..self.k_h {
            let f = self.base_w[i] * self.sr / std::f32::consts::TAU;
            let ii = self.look_i[dzi][i] as usize;
            let d = z.onset_db.get(ii).copied().unwrap_or(-200.0) + self.look_db[dzi][i] + z.gain_db;
            if d < -150.0 {
                continue;
            }
            let off = if self.morph_ok[i] { self.morph_off[i] } else { 0.0 };
            let b = band(f);
            let p = 10f64.powf(d as f64 / 10.0);
            pd[b] += p;
            pb[b] += p * 10f64.powf(off as f64 / 10.0);
        }
        // the noise bands (hammer, action): each zone's own, weighted like the noise is played
        let nb = m.noise_bands().min(MAX_BANDS);
        let edges = &m.noise_edges;
        for b in 0..nb {
            let lo = if edges[b] > 0.0 { edges[b] } else { edges[b + 1] * 0.5 };
            let fc = (lo * edges[b + 1]).sqrt() * speed;
            let mut blend = 0.0f32;
            let mut dom = -200.0f32;
            for j in 0..self.nz {
                let zj = &m.zones[self.zone[j]];
                // (a zone without a stored onset: its noise over the same span, at load)
                let Some(&nd) = zj.onset_noise.get(b) else { return };
                let db = nd + zj.gain_db;
                blend += self.w[j] * db;
                if j == dzi {
                    dom = db;
                }
            }
            if dom < -150.0 {
                continue;
            }
            let k = band(fc);
            pd[k] += 10f64.powf(dom as f64 / 10.0);
            pb[k] += 10f64.powf(blend as f64 / 10.0);
        }
        // gains per band; bands the onset has (almost) nothing in follow their neighbours
        let top = pd.iter().cloned().fold(0.0f64, f64::max);
        if top <= 0.0 {
            return;
        }
        let mut g = [f32::NAN; TR_EQ_BANDS];
        for b in 0..TR_EQ_BANDS {
            if pd[b] > top * 1e-6 {
                g[b] = (10.0 * (pb[b] / pd[b]).log10()).clamp(-18.0, 18.0) as f32;
            }
        }
        for b in 1..TR_EQ_BANDS {
            if g[b].is_nan() {
                g[b] = g[b - 1];
            }
        }
        for b in (0..TR_EQ_BANDS - 1).rev() {
            if g[b].is_nan() {
                g[b] = g[b + 1];
            }
        }
        if g[0].is_nan() {
            return;
        }
        self.tr_eq_gain = db_to_amp(g[0]);
        let mut n = 0;
        for b in 0..TR_EQ_BANDS - 1 {
            let edge = 31.25 * 2f32.powf(b as f32 + 0.5);
            let delta = g[b + 1] - g[b];
            if delta.abs() < 0.05 || edge > 0.45 * self.sr {
                continue;
            }
            let c = Coeffs::high_shelf(edge, delta, self.sr);
            self.tr_eq[0][n] = Biquad::new(c);
            self.tr_eq[1][n] = Biquad::new(c);
            n += 1;
        }
        self.tr_eq_n = n;
    }

    fn render_transient(&mut self, m: &Model, out_l: &mut [f32], out_r: &mut [f32], n: usize, common: f32) {
        let g = db_to_amp(common);
        let (pl, pr) = self.voice_pan;
        let t0 = self.t - n as f32 / self.sr;
        let inv_sr = 1.0 / self.sr;
        for j in 0..self.nz {
            let z = &m.zones[self.zone[j]];
            let Some(tr) = &z.transient else { continue };
            if self.tr_step[j] <= 0.0 {
                continue;
            }
            let gz = g * db_to_amp(z.gain_db);
            // (only the dominant zone's onset plays; the equaliser is fitted to it)
            let neq = if j == self.dominant { self.tr_eq_n } else { 0 };
            let last = tr.len() as f64 - 1.0;
            let mut pos = self.tr_pos[j];
            for s in 0..n {
                if pos >= last {
                    break;
                }
                let t = t0 + s as f32 * inv_sr;
                let gt = 1.0 - smoothstep(self.tr_fade.0, self.tr_fade.1, t);
                if gt <= 0.0 {
                    break;
                }
                let i = pos as usize;
                let fr = (pos - i as f64) as f32;
                let (a, b) = (tr.left(i), tr.left(i + 1));
                let mut v = a + (b - a) * fr;
                let mut vr = match &tr.data_r {
                    Some(_) => {
                        let (a, b) = (tr.right(i), tr.right(i + 1));
                        a + (b - a) * fr
                    }
                    None => v,
                };
                if neq > 0 {
                    v *= self.tr_eq_gain;
                    vr *= self.tr_eq_gain;
                    let stereo = tr.data_r.is_some();
                    for q in self.tr_eq[0][..neq].iter_mut() {
                        v = q.process(v);
                    }
                    if stereo {
                        for q in self.tr_eq[1][..neq].iter_mut() {
                            vr = q.process(vr);
                        }
                    } else {
                        vr = v;
                    }
                }
                out_l[s] += v * gz * gt * pl;
                out_r[s] += vr * gz * gt * pr;
                pos += self.tr_step[j];
            }
            self.tr_pos[j] = pos;
            for q in self.tr_eq.iter_mut().flatten() {
                q.flush_denormals();
            }
        }
    }

    #[doc(hidden)]
    pub fn debug_pos(&self) -> Vec<(usize, f32, f32)> {
        (0..self.nz).map(|j| (self.zone[j], self.w[j], self.pos[j])).collect()
    }

    /// Current loudness of the voice's strongest partial, linear (for the wind model).
    pub fn level(&self) -> f32 {
        if self.state == State::Done || self.peak_db < -150.0 {
            0.0
        } else {
            fast_db_to_amp(self.peak_db)
        }
    }

    /// (left, right) pan gains used for this voice's noise contribution.
    pub fn noise_pan(&self) -> (f32, f32) {
        self.voice_pan
    }

    /// Samples of [`pulse_buf`](Self::pulse_buf) the last block filled (from its start).
    pub fn pulse_len(&self) -> usize {
        self.pulse_len
    }

    /// Estimate of the voice's output level (dB of its own scale): the sum of its partials'
    /// amplitudes at the end of the last block, or its loudest noise band if that is louder.
    pub fn output_level_db(&self) -> f32 {
        let k = self.k;
        let a: f32 = self.gl[..k].iter().zip(&self.gr[..k]).map(|(l, r)| l.abs().max(r.abs())).sum();
        (20.0 * a.max(1e-10).log10()).max(self.noise_peak_db)
    }

    /// Partials (oscillators) of the current note.
    pub fn partials(&self) -> usize {
        self.k
    }

    pub fn noise_bands(&self) -> usize {
        self.nb
    }
}

/// `out[s] += acc[s][0] + acc[s][1] + … + acc[s][7]`, added in that order from zero (four
/// samples at a time: their lanes transposed into vectors, then added vertically).
#[inline(always)]
fn sum_lanes(acc: &[[f32; LANES]], out: &mut [f32]) {
    let n = acc.len().min(out.len());
    #[cfg_attr(not(any(target_arch = "x86_64", target_arch = "aarch64", all(target_arch = "wasm32", target_feature = "simd128"))), allow(unused_mut))]
    let mut s = 0;
    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::*;
        // SAFETY: SSE2 is part of x86-64; every load and store is within `acc` / `out`
        unsafe {
            /// columns of a 4×4 tile given as rows
            #[inline(always)]
            unsafe fn transpose(r0: __m128, r1: __m128, r2: __m128, r3: __m128) -> [__m128; 4] {
                let t0 = _mm_unpacklo_ps(r0, r1);
                let t1 = _mm_unpacklo_ps(r2, r3);
                let t2 = _mm_unpackhi_ps(r0, r1);
                let t3 = _mm_unpackhi_ps(r2, r3);
                [_mm_movelh_ps(t0, t1), _mm_movehl_ps(t1, t0), _mm_movelh_ps(t2, t3), _mm_movehl_ps(t3, t2)]
            }
            while s + 4 <= n {
                let p = acc.as_ptr().add(s) as *const f32;
                let lo = transpose(_mm_loadu_ps(p), _mm_loadu_ps(p.add(8)), _mm_loadu_ps(p.add(16)), _mm_loadu_ps(p.add(24)));
                let hi = transpose(_mm_loadu_ps(p.add(4)), _mm_loadu_ps(p.add(12)), _mm_loadu_ps(p.add(20)), _mm_loadu_ps(p.add(28)));
                let mut v = _mm_setzero_ps();
                for c in lo.into_iter().chain(hi) {
                    v = _mm_add_ps(v, c);
                }
                let o = out.as_mut_ptr().add(s);
                _mm_storeu_ps(o, _mm_add_ps(_mm_loadu_ps(o), v));
                s += 4;
            }
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        // SAFETY: NEON is part of AArch64; every load and store is within `acc` / `out`
        unsafe {
            #[inline(always)]
            unsafe fn transpose(r0: float32x4_t, r1: float32x4_t, r2: float32x4_t, r3: float32x4_t) -> [float32x4_t; 4] {
                let (t0, t1) = (vtrn1q_f32(r0, r1), vtrn2q_f32(r0, r1));
                let (t2, t3) = (vtrn1q_f32(r2, r3), vtrn2q_f32(r2, r3));
                let d = |x: float32x4_t| vreinterpretq_f64_f32(x);
                [
                    vreinterpretq_f32_f64(vtrn1q_f64(d(t0), d(t2))),
                    vreinterpretq_f32_f64(vtrn1q_f64(d(t1), d(t3))),
                    vreinterpretq_f32_f64(vtrn2q_f64(d(t0), d(t2))),
                    vreinterpretq_f32_f64(vtrn2q_f64(d(t1), d(t3))),
                ]
            }
            while s + 4 <= n {
                let p = acc.as_ptr().add(s) as *const f32;
                let lo = transpose(vld1q_f32(p), vld1q_f32(p.add(8)), vld1q_f32(p.add(16)), vld1q_f32(p.add(24)));
                let hi = transpose(vld1q_f32(p.add(4)), vld1q_f32(p.add(12)), vld1q_f32(p.add(20)), vld1q_f32(p.add(28)));
                let mut v = vdupq_n_f32(0.0);
                for c in lo.into_iter().chain(hi) {
                    v = vaddq_f32(v, c);
                }
                let o = out.as_mut_ptr().add(s);
                vst1q_f32(o, vaddq_f32(vld1q_f32(o), v));
                s += 4;
            }
        }
    }
    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use std::arch::wasm32::*;
        // SAFETY: every load and store is within `acc` / `out` (unaligned access is allowed)
        unsafe {
            #[inline(always)]
            fn transpose(r0: v128, r1: v128, r2: v128, r3: v128) -> [v128; 4] {
                let t0 = i32x4_shuffle::<0, 4, 1, 5>(r0, r1);
                let t1 = i32x4_shuffle::<0, 4, 1, 5>(r2, r3);
                let t2 = i32x4_shuffle::<2, 6, 3, 7>(r0, r1);
                let t3 = i32x4_shuffle::<2, 6, 3, 7>(r2, r3);
                [i64x2_shuffle::<0, 2>(t0, t1), i64x2_shuffle::<1, 3>(t0, t1), i64x2_shuffle::<0, 2>(t2, t3), i64x2_shuffle::<1, 3>(t2, t3)]
            }
            while s + 4 <= n {
                let p = acc.as_ptr().add(s) as *const f32;
                let ld = |k: usize| v128_load(p.add(k) as *const v128);
                let lo = transpose(ld(0), ld(8), ld(16), ld(24));
                let hi = transpose(ld(4), ld(12), ld(20), ld(28));
                let mut v = f32x4_splat(0.0);
                for c in lo.into_iter().chain(hi) {
                    v = f32x4_add(v, c);
                }
                let o = out.as_mut_ptr().add(s) as *mut v128;
                v128_store(o, f32x4_add(v128_load(o), v));
                s += 4;
            }
        }
    }
    for (a, o) in acc[s..n].iter().zip(&mut out[s..n]) {
        let mut l = 0.0;
        for &x in a {
            l += x;
        }
        *o += l;
    }
}

/// (cos, sin) of q/256 turns.
fn phase_lut() -> &'static [(f32, f32); 256] {
    static LUT: std::sync::OnceLock<[(f32, f32); 256]> = std::sync::OnceLock::new();
    LUT.get_or_init(|| {
        let mut t = [(1.0f32, 0.0f32); 256];
        for (q, v) in t.iter_mut().enumerate() {
            let a = q as f32 / 256.0 * std::f32::consts::TAU;
            *v = (a.cos(), a.sin());
        }
        t
    })
}

/// u8 → dB lookup (see `model::q_to_db`).
static DB_LUT: [f32; 256] = {
    let mut t = [0.0f32; 256];
    let mut i = 1;
    t[0] = -200.0;
    while i < 256 {
        t[i] = i as f32 * 0.5 - 120.0;
        i += 1;
    }
    t
};

/// 2^x, relative error < 2e-7 for x in [-126, 127].
#[inline]
// The polynomial's first coefficient is a fitted minimax value that happens to be close to
// ln 2; it is not meant to be `LN_2` (substituting it would change the fit).
#[allow(clippy::approx_constant)]
fn fast_exp2(x: f32) -> f32 {
    let x = x.clamp(-126.0, 126.0);
    let xi = x.floor();
    let f = x - xi;
    let p = 1.0 + f * (0.693_147_2 + f * (0.240_226_5 + f * (0.055_504_1 + f * (0.009_618_1 + f * 0.001_333_3))));
    f32::from_bits(((xi as i32 + 127) as u32) << 23) * p
}

#[inline]
fn fast_db_to_amp(db: f32) -> f32 {
    fast_exp2(db * 0.166_096_4)
}

/// (sin x, cos x) for x in [0, π], max error ~6e-8.
#[inline]
fn sincos_0_pi(x: f32) -> (f32, f32) {
    let half = std::f32::consts::FRAC_PI_2;
    // (selects rather than a branch, so that loops over partials vectorise)
    let big = x > half;
    let y = if big { std::f32::consts::PI - x } else { x };
    let sgn = if big { -1.0 } else { 1.0 };
    let y2 = y * y;
    let s = y * (1.0 - y2 / 6.0 * (1.0 - y2 / 20.0 * (1.0 - y2 / 42.0 * (1.0 - y2 / 72.0 * (1.0 - y2 / 110.0)))));
    let c = 1.0 - y2 / 2.0 * (1.0 - y2 / 12.0 * (1.0 - y2 / 30.0 * (1.0 - y2 / 56.0 * (1.0 - y2 / 90.0 * (1.0 - y2 / 132.0)))));
    (s, sgn * c)
}

/// `x.clamp(lo, hi)` (same result for every input, NaN included) as selects, which vectorise.
#[inline(always)]
fn clamp(x: f32, lo: f32, hi: f32) -> f32 {
    let x = if x < lo { lo } else { x };
    if x > hi {
        hi
    } else {
        x
    }
}

/// [`smoothstep`] as selects (same result), for loops that vectorise.
#[inline(always)]
fn smoothstep_sel(a: f32, b: f32, t: f32) -> f32 {
    let x = (t - a) / (b - a);
    let v = x * x * (3.0 - 2.0 * x);
    if t <= a {
        0.0
    } else if t >= b {
        1.0
    } else {
        v
    }
}

/// [`cubic`] as selects (same result), for loops that vectorise.
#[inline(always)]
fn cubic_sel(a: f32, b: f32, c: f32, d: f32, t: f32) -> f32 {
    let lin = lerp(b, c, t);
    let lo = a.min(b).min(c).min(d);
    let hi = a.max(b).max(c).max(d);
    let x = clamp(cubic_free(a, b, c, d, t), lo, hi);
    if (a < -150.0) | (b < -150.0) | (c < -150.0) | (d < -150.0) {
        lin
    } else {
        x
    }
}

/// Per-thread scratch memory of [`SpectralVoice::render_with`] (about 50 kB: kept off the
/// stack, and never cleared beyond what a block uses).
pub struct VoiceScratch {
    env: [f32; MAX_PARTIALS],
    zv: [f32; MAX_PARTIALS],
    acc: [f32; MAX_PARTIALS],
    db: [f32; MAX_PARTIALS],
    tmp: Gather,
    tgt_l: [f32; MAX_PARTIALS],
    tgt_r: [f32; MAX_PARTIALS],
    tgt_s: [f32; MAX_PARTIALS],
    tgt_ls: [f32; MAX_PARTIALS],
    jstep: [f32; MAX_PARTIALS],
    acc_l: [[f32; LANES]; BLOCK],
    acc_r: [[f32; LANES]; BLOCK],
    img: ImageScratch,
}

impl Default for VoiceScratch {
    fn default() -> Self {
        let z = [0.0; MAX_PARTIALS];
        Self {
            env: z,
            zv: z,
            acc: z,
            db: z,
            tmp: Gather { a: z, b: z, c: z, d: z },
            tgt_l: z,
            tgt_r: z,
            tgt_s: z,
            tgt_ls: z,
            jstep: z,
            acc_l: [[0.0; LANES]; BLOCK],
            acc_r: [[0.0; LANES]; BLOCK],
            img: ImageScratch::default(),
        }
    }
}

impl VoiceScratch {
    pub fn boxed() -> Box<Self> {
        Box::default()
    }
}

/// Scratch memory of [`SpectralVoice::update_image`]: the partials updated, and per partial
/// (in that list's order) the gathered image values of one zone and the sums over zones.
struct ImageScratch {
    idx: [u16; MAX_PARTIALS],
    case: [u8; MAX_PARTIALS],
    has_lph: [bool; MAX_PARTIALS],
    ic: [[f32; MAX_PARTIALS]; 4],
    is: [[f32; MAX_PARTIALS]; 4],
    lcq: [[f32; MAX_PARTIALS]; 4],
    lsq: [[f32; MAX_PARTIALS]; 4],
    ild: [[f32; MAX_PARTIALS]; 4],
    stl: [f32; MAX_PARTIALS],
    str_: [f32; MAX_PARTIALS],
    stc: [f32; MAX_PARTIALS],
    sts: [f32; MAX_PARTIALS],
    gl: [f32; MAX_PARTIALS],
    gr: [f32; MAX_PARTIALS],
    vc: [f32; MAX_PARTIALS],
    vs: [f32; MAX_PARTIALS],
    lc: [f32; MAX_PARTIALS],
    ls: [f32; MAX_PARTIALS],
}

impl Default for ImageScratch {
    fn default() -> Self {
        let z = [0.0; MAX_PARTIALS];
        Self {
            idx: [0; MAX_PARTIALS],
            case: [0; MAX_PARTIALS],
            has_lph: [false; MAX_PARTIALS],
            ic: [z; 4],
            is: [z; 4],
            lcq: [z; 4],
            lsq: [z; 4],
            ild: [z; 4],
            stl: z,
            str_: z,
            stc: z,
            sts: z,
            gl: z,
            gr: z,
            vc: z,
            vs: z,
            lc: z,
            ls: z,
        }
    }
}

/// Four frames' values (dB) of one zone's partials, gathered for interpolation.
struct Gather {
    a: [f32; MAX_PARTIALS],
    b: [f32; MAX_PARTIALS],
    c: [f32; MAX_PARTIALS],
    d: [f32; MAX_PARTIALS],
}

/// Each zone's amplitude rows around its playhead (frames f−1, f, f+1, f+2), harmonic count
/// and position between frames f and f+1.
struct ZoneRows<'a> {
    rowm: &'a [&'a [u16]; MAX_ZONES],
    row0: &'a [&'a [u16]; MAX_ZONES],
    row1: &'a [&'a [u16]; MAX_ZONES],
    row2: &'a [&'a [u16]; MAX_ZONES],
    kh: &'a [usize; MAX_ZONES],
    ft: &'a [f32; MAX_ZONES],
}

/// Partial `idx` of an amplitude row in dB, for a zone with `khj` harmonics (−200: none).
#[inline(always)]
fn q_db(row: &[u16], idx: usize, khj: usize) -> f32 {
    if idx < khj {
        a16_to_db(row[idx])
    } else {
        -200.0
    }
}

/// `out[i] = q_db(row, look[i] + off, khj)` for i < kh; `ident`: look[i] = i, off = 0.
#[inline(always)]
fn gather_db(out: &mut [f32; MAX_PARTIALS], row: &[u16], look: &[u16; MAX_PARTIALS], off: usize, khj: usize, kh: usize, ident: bool) {
    if ident {
        let m = kh.min(khj).min(row.len());
        for (o, &v) in out[..m].iter_mut().zip(&row[..m]) {
            *o = a16_to_db(v);
        }
        out[m..kh].fill(-200.0);
    } else {
        for (o, &ii) in out[..kh].iter_mut().zip(&look[..kh]) {
            *o = q_db(row, ii as usize + off, khj);
        }
    }
}

#[inline]
fn smoothstep(a: f32, b: f32, t: f32) -> f32 {
    if t <= a {
        0.0
    } else if t >= b {
        1.0
    } else {
        let x = (t - a) / (b - a);
        x * x * (3.0 - 2.0 * x)
    }
}

/// Catmull-Rom between `b` (t = 0) and `c` (t = 1), kept within the range of the four
/// points (no overshoot at onsets); linear next to silence.
#[inline]
fn cubic(a: f32, b: f32, c: f32, d: f32, t: f32) -> f32 {
    if a < -150.0 || b < -150.0 || c < -150.0 || d < -150.0 {
        return lerp(b, c, t);
    }
    let lo = a.min(b).min(c).min(d);
    let hi = a.max(b).max(c).max(d);
    cubic_free(a, b, c, d, t).clamp(lo, hi)
}

#[inline]
fn cubic_free(a: f32, b: f32, c: f32, d: f32, t: f32) -> f32 {
    let t2 = t * t;
    let t3 = t2 * t;
    0.5 * ((2.0 * b) + (c - a) * t + (2.0 * a - 5.0 * b + 4.0 * c - d) * t2 + (3.0 * b - a - 3.0 * c + d) * t3)
}

#[inline]
fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

/// Find the two entries bracketing `x` in a sorted sequence given by `key`.
/// Returns (lower index, upper index, weight of upper).
fn bracket(n: usize, key: impl Fn(usize) -> f32, x: f32) -> (usize, usize, f32) {
    if n <= 1 {
        return (0, 0, 0.0);
    }
    if x <= key(0) {
        return (0, 0, 0.0);
    }
    if x >= key(n - 1) {
        return (n - 1, n - 1, 0.0);
    }
    for i in 0..n - 1 {
        let (a, b) = (key(i), key(i + 1));
        if x >= a && x <= b {
            let w = if b > a { (x - a) / (b - a) } else { 0.0 };
            return (i, i + 1, w);
        }
    }
    (n - 1, n - 1, 0.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::testing;

    /// Render `blocks` blocks at a fixed bend, returning the left channel.
    fn run(v: &mut SpectralVoice, p: &SpectralParams, cents: f32, blocks: usize) -> Vec<f32> {
        let md = BlockMod { cents, ..BlockMod::default() };
        let mut out = Vec::new();
        for _ in 0..blocks {
            let (mut l, mut r) = ([0.0f32; BLOCK], [0.0f32; BLOCK]);
            v.render(&mut l, &mut r, p, &md);
            out.extend_from_slice(&l);
        }
        out
    }

    /// Fraction of the (Hann-windowed) power of the last 2048 samples above `frac` × Nyquist.
    fn top_band_fraction(x: &[f32], frac: f32) -> f32 {
        let n = 2048;
        let x = &x[x.len() - n..];
        let w: Vec<f32> = (0..n).map(|i| x[i] * (0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / n as f32).cos())).collect();
        let total: f32 = w.iter().map(|v| v * v).sum::<f32>() * n as f32 / 2.0;
        let mut top = 0.0f32;
        for k in (frac * n as f32 / 2.0) as usize..=n / 2 {
            let (mut re, mut im) = (0.0f32, 0.0f32);
            for (i, &v) in w.iter().enumerate() {
                let a = std::f32::consts::TAU * (k * i % n) as f32 / n as f32;
                re += v * a.cos();
                im -= v * a.sin();
            }
            top += re * re + im * im;
        }
        top / total
    }

    #[test]
    fn partials_bent_past_nyquist_fade_out_and_come_back() {
        let m = Arc::new(Model::from_bytes(&testing::bytes()).unwrap());
        let sr = 8000.0;
        let p = SpectralParams { jitter: 0.0, shimmer: 0.0, ..SpectralParams::default() };
        let mut rng = Rng::new(1);
        let mut v = SpectralVoice::default();
        // middle C at 8 kHz: harmonics up to 14 (3.66 kHz); an octave up, 8–14 lie above Nyquist
        v.start(NoteOn { model: &m, note: 60, velocity: 100, pitch: 60.0, pan: 0.0, params: &p, sample_rate: sr, rng: &mut rng });
        let flat = run(&mut v, &p, 0.0, 125);
        let bent = run(&mut v, &p, 1200.0, 125);
        let back = run(&mut v, &p, 0.0, 125);
        let top = top_band_fraction(&bent, 0.95);
        assert!(top < 1e-5, "power above 0.95 Nyquist under the bend: {top:e}");
        assert!(bent.iter().all(|x| x.is_finite()));
        let rms = |x: &[f32]| (x[x.len() - 4000..].iter().map(|v| v * v).sum::<f32>() / 4000.0).sqrt();
        let db = 20.0 * (rms(&back) / rms(&flat)).log10();
        assert!(db.abs() < 0.5, "partials come back after the bend: {db:.2} dB");
    }

    fn repo_model(path: &str) -> Option<Arc<Model>> {
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
        std::fs::read(format!("{root}/{path}.ssm")).ok().map(|b| Arc::new(Model::from_bytes(&b).expect("model parses")))
    }

    /// Start `note` on `v` with an rng in a fixed state and render `blocks` blocks, releasing
    /// halfway; returns both channels.
    fn play(v: &mut SpectralVoice, m: &Arc<Model>, note: u8, blocks: usize) -> Vec<f32> {
        let p = SpectralParams::default();
        let mut rng = Rng::new(7);
        v.start(NoteOn { model: m, note, velocity: 100, pitch: note as f32, pan: 0.2, params: &p, sample_rate: 48000.0, rng: &mut rng });
        let md = BlockMod::default();
        let mut out = Vec::new();
        for b in 0..blocks {
            if b == blocks / 2 {
                v.release();
            }
            let (mut l, mut r) = ([0.0f32; BLOCK], [0.0f32; BLOCK]);
            v.render(&mut l, &mut r, &p, &md);
            out.extend_from_slice(&l);
            out.extend_from_slice(&r);
        }
        out
    }

    #[test]
    fn a_deferred_start_sounds_and_draws_exactly_like_a_start() {
        let names = ["packages/instruments/models/grand-piano", "packages/instruments/models/violin", "packages/instruments/models/marimba", "packages/organ-burea/models/organ/great-mixture", "packages/organ-friesach/models/organ/friesach/pedal-posaune-32"];
        let mut models: Vec<Arc<Model>> = names.iter().filter_map(|n| repo_model(n)).collect();
        models.push(Arc::new(Model::from_bytes(&testing::bytes()).unwrap()));
        let params = [
            SpectralParams::default(),
            SpectralParams { humanize_cents: 3.0, inharmonicity: 1.7, max_partials: 40, formant: 0.6, ..SpectralParams::default() },
        ];
        for m in &models {
            for p in &params {
                for note in [21u8, 40, 60, 79, 100, 108] {
                    for sr in [22050.0, 48000.0] {
                        let md = BlockMod::default();
                        let (mut a, mut b) = (SpectralVoice::default(), SpectralVoice::default());
                        let (mut ra, mut rb) = (Rng::new(note as u64), Rng::new(note as u64));
                        a.start(NoteOn { model: m, note, velocity: 90, pitch: note as f32 + 0.3, pan: -0.2, params: p, sample_rate: sr, rng: &mut ra });
                        b.start_deferred(NoteOn { model: m, note, velocity: 90, pitch: note as f32 + 0.3, pan: -0.2, params: p, sample_rate: sr, rng: &mut rb });
                        assert_eq!(ra.next_u32(), rb.next_u32(), "{} note {note}: the caller's generator advanced differently", m.name);
                        for blk in 0..40 {
                            if blk == 30 {
                                a.release();
                                b.release();
                            }
                            let (mut la, mut lb) = ([0.0f32; BLOCK], [0.0f32; BLOCK]);
                            let (mut xa, mut xb) = ([0.0f32; BLOCK], [0.0f32; BLOCK]);
                            a.render(&mut la, &mut xa, p, &md);
                            b.render(&mut lb, &mut xb, p, &md);
                            assert!(la == lb && xa == xb, "{} note {note}: block {blk} differs", m.name);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn a_note_sounds_the_same_whatever_its_voice_slot_played_before() {
        let names = [
            "packages/instruments/models/grand-piano",
            "packages/instruments/models/violin",
            "packages/organ-burea/models/organ/great-principal-8",
            "packages/organ-friesach/models/organ/friesach/great-principal-8",
            "packages/organ-friesach/models/organ/friesach/great-mixtur-major-4-5f-2-2-3",
            "packages/organ-friesach/models/organ/friesach/pedal-posaune-16",
        ];
        let models: Vec<Arc<Model>> = names.iter().filter_map(|n| repo_model(n)).collect();
        let mut all = models.clone();
        all.push(Arc::new(Model::from_bytes(&testing::bytes()).unwrap()));
        for m in &all {
            for note in [36u8, 60, 84] {
                let fresh = play(&mut SpectralVoice::default(), m, note, 300);
                for prev in &all {
                    for pn in [30u8, 72] {
                        let mut v = SpectralVoice::default();
                        play(&mut v, prev, pn, 200);
                        if pn == 72 {
                            // stolen half way through its fade
                            v.kill();
                            let (mut l, mut r) = ([0.0f32; BLOCK], [0.0f32; BLOCK]);
                            v.render(&mut l, &mut r, &SpectralParams::default(), &BlockMod::default());
                        }
                        let again = play(&mut v, m, note, 300);
                        assert!(fresh == again, "{} note {note} after {} note {pn}: output depends on the slot's history", m.name, prev.name);
                    }
                }
            }
        }
    }
}
