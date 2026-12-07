# @supersynth/instruments

The core instrument models for [supersynth](https://www.npmjs.com/package/@supersynth/core): pianos,
harpsichords, strings, winds, brass, mallets, the VCSL organs and a rock organ, analysed from public-domain
(CC0) recordings, a Yamaha C5 grand (`salamander-grand`) analysed from the Salamander Grand
Piano (CC BY 3.0: credit Alexander Holm), and a rock synth, analysed from computed tones. supersynth depends on this package, so `npm install @supersynth/core` installs it;
you don't need to install it yourself.

The organs' models are in packages of their own (`@supersynth/organ-<id>`, or every organ with
`@supersynth/organs`). See [NOTICE.md](NOTICE.md) for where the recordings come from.
