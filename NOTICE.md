# Third-party material

The instrument models are spectral analyses (partial envelopes, noise spectra and short attack
excerpts) of the following recordings. The core models ship in `@supersynth/instruments`
(`packages/instruments/`, installed with supersynth), all CC0 but the Salamander piano (CC BY
3.0); each organ sample set ships in an npm package of its own (`@supersynth/organ-<id>`,
source in `packages/organ-<id>/`), which carries its own NOTICE.md and license.

## Versilian Community Sample Library (VCSL)
Versilian Studios LLC — https://github.com/sgossner/VCSL — **CC0 1.0** (public domain).
Models: grand-piano, upright-piano, harpsichord, harpsichord-flemish (and their `*-release`
key-up models), pipe-organ, pipe-organ-soft, pipe-organ-pedal, pipe-organ-pedal-soft,
renaissance-organ-*, harp, tenor-sax, marimba, vibraphone, xylophone, glockenspiel, tubular-bells.

## Salamander Grand Piano V3
Alexander Holm — https://freepats.zenvoid.org/Piano/acoustic-grand-piano.html — **CC BY 3.0**
(credit "Salamander Grand Piano by Alexander Holm"). A Yamaha C5 grand.
Models: salamander-grand, salamander-grand-release (in `@supersynth/instruments` 0.5.2 and later).

## VSCO 2 Community Edition
Versilian Studios LLC — https://github.com/sgossner/VSCO-2-CE — **CC0 1.0** (public domain).
Models: violin, violins, violas, cellos, contrabass, violin-pizzicato, cello-pizzicato,
contrabass-pizzicato, flute, flute-vibrato, piccolo, oboe, clarinet, bassoon, trumpet,
trumpet-muted, french-horn, trombone, tuba.

## Bureå Church organ
Organ by Nils Hammarberg (1967), Bureå Church, Sweden. GrandOrgue sample set recorded by
**Lars Palo** (2010, updated 2023) — https://familjenpalo.se/vpo/ — licensed under
**Creative Commons Attribution-ShareAlike 2.5 Sweden** (http://creativecommons.org/licenses/by-sa/2.5/se/).
Models: `models/organ/*` in the package `@supersynth/organ-burea` (`packages/organ-burea/`). These
models are an adaptation of that work and are distributed under the same license (CC BY-SA 2.5 SE).

## Piotr Grabowski's free organ sample sets
Sample sets recorded and produced by **Piotr Grabowski** (Piotr Grabowski Wirtualne Organy) —
https://piotrgrabowski.pl/instruments/ — distributed by him free of charge. Models:
`models/organ/<organ>/*` in the package `@supersynth/organ-<organ>` (`packages/organ-<organ>/`) for
the organs `azzio`, `cracow`, `dluga-koscielna`, `friesach`, `giubiasco`, `green-positiv`,
`harmonium`, `ledziny`, `lipiny`, `melcer`, `raszczyce`, `saint-jean-de-luz`, `skrzatusz`,
`strassburg`, `szczecinek`. Each stop was analysed from the sample set's recordings as its organ
definition plays them. None of them is in the `supersynth` package itself.

These models are **not** covered by supersynth's MIT license. The sample sets' terms
(https://piotrgrabowski.pl, Terms and Conditions → Licence) do not allow free sample sets, as a
whole or in part, to be sold, or to be included in computers or products intended for sale
(e.g. a MIDI console with a built-in system); the same restriction applies to these models.
Recordings made with them may be distributed, for commercial and non-commercial purposes; note
that such recordings were made on a virtual instrument, not on the real organ.

## FreePats rock organ emulation
Strix SoundFont Team, for the FreePats project — https://freepats.zenvoid.org/Organ/electric-organ.html
— **CC0 1.0** (public domain). Recorded from the setBfree tonewheel organ synthesizer.
Model: rock-organ (the organ's steady tone; the rotary speaker is supersynth's own, fitted to
the same recordings).

## Rock synth
No third-party material: the tones the model `rock-synth` is analysed from are computed by
supersynth's own `tools/ssm/rocksynth.py` (a sawtooth through an enveloped low-pass filter),
not recorded, and are covered by supersynth's license.
