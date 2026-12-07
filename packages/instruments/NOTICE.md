# Third-party material

The models in `models/` are spectral analyses (partial envelopes, noise spectra and short attack
excerpts) of the following recordings, all public domain but the Salamander Grand Piano
(CC BY 3.0, below), and of one set of computed tones.

## Versilian Community Sample Library (VCSL)
Versilian Studios LLC — https://github.com/sgossner/VCSL — **CC0 1.0** (public domain).
Models: grand-piano, upright-piano, harpsichord, harpsichord-flemish (and their `*-release`
key-up models), pipe-organ, pipe-organ-soft, pipe-organ-pedal, pipe-organ-pedal-soft,
renaissance-organ-*, harp, tenor-sax, marimba, vibraphone, xylophone, glockenspiel, tubular-bells.

## Salamander Grand Piano V3
Alexander Holm — https://freepats.zenvoid.org/Piano/acoustic-grand-piano.html —
**CC BY 3.0** (https://creativecommons.org/licenses/by/3.0/). A Yamaha C5 grand recorded at
48 kHz/24-bit with two AKG C414s; this package's models are analyses of those recordings, not
the recordings themselves. Changes made in the analysis: the C8 recordings are left out, every
key's tuning is moved onto a smooth stretch curve and every key's stereo image is centred.
Models: salamander-grand, salamander-grand-release (key-up noise, meant to be played 37 dB down).
Using these models requires crediting: "Salamander Grand Piano by Alexander Holm, CC BY 3.0".

## VSCO 2 Community Edition
Versilian Studios LLC — https://github.com/sgossner/VSCO-2-CE — **CC0 1.0** (public domain).
Models: violin, violins, violas, cellos, contrabass, violin-pizzicato, cello-pizzicato,
contrabass-pizzicato, flute, flute-vibrato, piccolo, oboe, clarinet, bassoon, trumpet,
trumpet-muted, french-horn, trombone, tuba.

## FreePats rock organ emulation
Strix SoundFont Team, for the FreePats project — https://freepats.zenvoid.org/Organ/electric-organ.html
— **CC0 1.0** (public domain). Recorded from the setBfree tonewheel organ synthesizer.
Model: rock-organ (the organ's steady tone; the rotary speaker is supersynth's own, fitted to
the same recordings).

## Rock synth
No third-party material: the tones the model `rock-synth` is analysed from are computed by
supersynth's own `tools/ssm/rocksynth.py` (a sawtooth through an enveloped low-pass filter),
not recorded, and are covered by supersynth's license.
