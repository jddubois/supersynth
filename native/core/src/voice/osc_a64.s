// The oscillator bank of a spectral voice for one block, hand-written for AArch64 (NEON).
//
// A prototype: the same IEEE operations in the same order as the Rust code it replaces in
// `SpectralVoice::render_model` (from `let acc_l = ...` to the second `sum_lanes`), so the
// output is bit-identical. No fused multiply-adds.
//
//   void supersynth_osc_bank_a64(const OscArgs *a)      (layout: `OscArgs` in osc_a64.rs)
//
// Per group of 8 partials (two NEON registers, "h0" and "h1"):
//   - silent (every gain and target ±0): advance the pending phase, next group
//   - apply pending phase offsets (sincosf, rare), the rotation per sample (clamped), its
//     sin/cos by polynomial, the gain steps
//   - 64 (n) samples of the complex rotators, accumulated into acc_l / acc_r (8 lanes a sample)
//   - renormalise the rotators
// then gains := targets (k partials) and out += the lanes of each sample summed in order.

// OscArgs offsets
.equ A_RE,      0
.equ A_IM,      8
.equ A_GL,      16
.equ A_GR,      24
.equ A_GRS,     32
.equ A_GLS,     40
.equ A_PEND,    48
.equ A_BASEW,   56
.equ A_JSTEP,   64
.equ A_TGTL,    72
.equ A_TGTR,    80
.equ A_TGTS,    88
.equ A_TGTLS,   96
.equ A_ACCL,    104
.equ A_ACCR,    112
.equ A_OUTL,    120
.equ A_OUTR,    128
.equ A_KP,      136
.equ A_N,       144
.equ A_K,       152
.equ A_RATIO,   160
.equ A_INVN,    164
.equ A_MODE,    168
.equ A_NF,      172
.equ A_CONSTS,  176

// constant table (4 equal lanes each, 16 bytes apart; `CONSTS` in osc_a64.rs)
.equ C_ZERO,    0*16
.equ C_WMAX,    1*16
.equ C_HALFPI,  2*16
.equ C_PI,      3*16
.equ C_ONE,     4*16
.equ C_MONE,    5*16
.equ C_D6,      6*16
.equ C_D20,     7*16
.equ C_D42,     8*16
.equ C_D72,     9*16
.equ C_D110,    10*16
.equ C_D2,      11*16
.equ C_D12,     12*16
.equ C_D30,     13*16
.equ C_D56,     14*16
.equ C_D90,     15*16
.equ C_D132,    16*16
.equ C_TAU,     17*16
.equ C_INVTAU,  18*16
.equ C_1P5,     19*16
.equ C_0P5,     20*16

// registers kept across the whole function (callee-saved)
//   x19 args   x20 byte offset of the group (c0*4)   x21 kp*4   x22 n
//   x23 re     x24 im     x25 gl     x26 gr     x27 grs    x28 gls
// x16 the constant table (reloaded after calls)

// wv (h0 → v16, h1 → v17) = clamp(base_w·ratio + jstep, 0, 0.98π)
.macro WV
    ldp     x9, x10, [x19, #A_BASEW]
    add     x9, x9, x20
    add     x10, x10, x20
    ldp     q16, q17, [x9]
    ldp     q18, q19, [x10]
    ldr     s20, [x19, #A_RATIO]
    fmul    v16.4s, v16.4s, v20.s[0]
    fmul    v17.4s, v17.4s, v20.s[0]
    fadd    v16.4s, v16.4s, v18.4s
    fadd    v17.4s, v17.4s, v19.4s
    ldr     q21, [x16, #C_ZERO]
    fcmgt   v22.4s, v21.4s, v16.4s
    fcmgt   v23.4s, v21.4s, v17.4s
    bit     v16.16b, v21.16b, v22.16b
    bit     v17.16b, v21.16b, v23.16b
    ldr     q21, [x16, #C_WMAX]
    fcmgt   v22.4s, v16.4s, v21.4s
    fcmgt   v23.4s, v17.4s, v21.4s
    bit     v16.16b, v21.16b, v22.16b
    bit     v17.16b, v21.16b, v23.16b
.endm

// one step of a Horner chain: a = 1 - (y2 / d) * a
.macro HSTEP a, y2, b, d
    ldr     q\b, [x16, #\d]
    fdiv    v\b\().4s, v\y2\().4s, v\b\().4s
    fmul    v\a\().4s, v\b\().4s, v\a\().4s
    ldr     q\b, [x16, #C_ONE]
    fsub    v\a\().4s, v\b\().4s, v\a\().4s
.endm

// (s, c) = sincos_0_pi(x): sine to v\so, cosine to v\co; temporaries big, y, y2, a, b
.macro SINCOS x, so, co, big, y, y2, a, b
    ldr     q\b, [x16, #C_HALFPI]
    fcmgt   v\big\().4s, v\x\().4s, v\b\().4s
    ldr     q\b, [x16, #C_PI]
    fsub    v\a\().4s, v\b\().4s, v\x\().4s
    mov     v\y\().16b, v\x\().16b
    bit     v\y\().16b, v\a\().16b, v\big\().16b
    fmul    v\y2\().4s, v\y\().4s, v\y\().4s
    // sine: y · (1 − y²/6 · (1 − y²/20 · (1 − y²/42 · (1 − y²/72 · (1 − y²/110)))))
    ldr     q\b, [x16, #C_D110]
    fdiv    v\a\().4s, v\y2\().4s, v\b\().4s
    ldr     q\b, [x16, #C_ONE]
    fsub    v\a\().4s, v\b\().4s, v\a\().4s
    HSTEP   \a, \y2, \b, C_D72
    HSTEP   \a, \y2, \b, C_D42
    HSTEP   \a, \y2, \b, C_D20
    HSTEP   \a, \y2, \b, C_D6
    fmul    v\so\().4s, v\y\().4s, v\a\().4s
    // cosine: 1 − y²/2 · (1 − y²/12 · (1 − y²/30 · (1 − y²/56 · (1 − y²/90 · (1 − y²/132)))))
    ldr     q\b, [x16, #C_D132]
    fdiv    v\a\().4s, v\y2\().4s, v\b\().4s
    ldr     q\b, [x16, #C_ONE]
    fsub    v\a\().4s, v\b\().4s, v\a\().4s
    HSTEP   \a, \y2, \b, C_D90
    HSTEP   \a, \y2, \b, C_D56
    HSTEP   \a, \y2, \b, C_D30
    HSTEP   \a, \y2, \b, C_D12
    HSTEP   \a, \y2, \b, C_D2
    // sgn · c, sgn = −1 past π/2
    ldr     q\y, [x16, #C_ONE]
    ldr     q\b, [x16, #C_MONE]
    bit     v\y\().16b, v\b\().16b, v\big\().16b
    fmul    v\co\().4s, v\y\().4s, v\a\().4s
.endm

// dst[0..k] = src[0..k] (x registers; uses x9-x11, v0)
.macro COPYK dst, src
    ldr     x11, [x19, #A_K]
    lsr     x9, x11, #2
    mov     x10, #0
1:  cbz     x9, 2f
    ldr     q0, [\src, x10]
    str     q0, [\dst, x10]
    add     x10, x10, #16
    sub     x9, x9, #1
    b       1b
2:  and     x11, x11, #3
3:  cbz     x11, 4f
    ldr     w9, [\src, x10]
    str     w9, [\dst, x10]
    add     x10, x10, #4
    sub     x11, x11, #1
    b       3b
4:
.endm

// out[s] += acc[s][0] + … + acc[s][7] (in that order, from 0), s < n: x9 acc, x10 out, x11 n
.macro SUMLANES
    movi    v31.2d, #0
5:  cmp     x11, #4
    b.lo    6f
    ldp     q0, q4, [x9]
    ldp     q1, q5, [x9, #32]
    ldp     q2, q6, [x9, #64]
    ldp     q3, q7, [x9, #96]
    // 4×4 transposes: lanes 0-3 → v16-v19, lanes 4-7 → v20-v23 (one vector per lane)
    trn1    v24.4s, v0.4s, v1.4s
    trn2    v25.4s, v0.4s, v1.4s
    trn1    v26.4s, v2.4s, v3.4s
    trn2    v27.4s, v2.4s, v3.4s
    trn1    v16.2d, v24.2d, v26.2d
    trn1    v17.2d, v25.2d, v27.2d
    trn2    v18.2d, v24.2d, v26.2d
    trn2    v19.2d, v25.2d, v27.2d
    trn1    v24.4s, v4.4s, v5.4s
    trn2    v25.4s, v4.4s, v5.4s
    trn1    v26.4s, v6.4s, v7.4s
    trn2    v27.4s, v6.4s, v7.4s
    trn1    v20.2d, v24.2d, v26.2d
    trn1    v21.2d, v25.2d, v27.2d
    trn2    v22.2d, v24.2d, v26.2d
    trn2    v23.2d, v25.2d, v27.2d
    fadd    v28.4s, v31.4s, v16.4s
    fadd    v28.4s, v28.4s, v17.4s
    fadd    v28.4s, v28.4s, v18.4s
    fadd    v28.4s, v28.4s, v19.4s
    fadd    v28.4s, v28.4s, v20.4s
    fadd    v28.4s, v28.4s, v21.4s
    fadd    v28.4s, v28.4s, v22.4s
    fadd    v28.4s, v28.4s, v23.4s
    ldr     q29, [x10]
    fadd    v29.4s, v29.4s, v28.4s
    str     q29, [x10], #16
    add     x9, x9, #128
    sub     x11, x11, #4
    b       5b
6:  cbz     x11, 8f
7:  fmov    s28, wzr
    ldp     s0, s1, [x9]
    ldp     s2, s3, [x9, #8]
    ldp     s4, s5, [x9, #16]
    ldp     s6, s7, [x9, #24]
    fadd    s28, s28, s0
    fadd    s28, s28, s1
    fadd    s28, s28, s2
    fadd    s28, s28, s3
    fadd    s28, s28, s4
    fadd    s28, s28, s5
    fadd    s28, s28, s6
    fadd    s28, s28, s7
    ldr     s29, [x10]
    fadd    s29, s29, s28
    str     s29, [x10], #4
    add     x9, x9, #32
    subs    x11, x11, #1
    b.ne    7b
8:
.endm

// the complex rotation of one sample, both halves: (re, im) := (re·cr − im·ci, re·ci + im·cr)
//   re v0/v1, im v2/v3, cr v4/v5, ci v6/v7; temporaries v24-v31
.macro ROTATE
    fmul    v24.4s, v0.4s, v4.4s
    fmul    v25.4s, v2.4s, v6.4s
    fmul    v26.4s, v0.4s, v6.4s
    fmul    v27.4s, v2.4s, v4.4s
    fmul    v28.4s, v1.4s, v5.4s
    fmul    v29.4s, v3.4s, v7.4s
    fmul    v30.4s, v1.4s, v7.4s
    fmul    v31.4s, v3.4s, v5.4s
    fsub    v0.4s, v24.4s, v25.4s
    fadd    v2.4s, v26.4s, v27.4s
    fsub    v1.4s, v28.4s, v29.4s
    fadd    v3.4s, v30.4s, v31.4s
.endm

    .text
    .p2align 4
    .globl  supersynth_osc_bank_a64
    .hidden supersynth_osc_bank_a64
    .type   supersynth_osc_bank_a64, %function
supersynth_osc_bank_a64:
    stp     x29, x30, [sp, #-176]!
    mov     x29, sp
    stp     x19, x20, [sp, #16]
    stp     x21, x22, [sp, #32]
    stp     x23, x24, [sp, #48]
    stp     x25, x26, [sp, #64]
    stp     x27, x28, [sp, #80]
    stp     d8, d9, [sp, #96]
    stp     d10, d11, [sp, #112]
    stp     d12, d13, [sp, #128]
    stp     d14, d15, [sp, #144]
    // [sp, #160]: sin, [sp, #164]: cos (sincosf's results)

    mov     x19, x0
    ldp     x23, x24, [x19, #A_RE]
    ldp     x25, x26, [x19, #A_GL]
    ldp     x27, x28, [x19, #A_GRS]
    ldr     x21, [x19, #A_KP]
    lsl     x21, x21, #2
    ldr     x22, [x19, #A_N]
    mov     x20, #0

    // acc_l[..n] = acc_r[..n] = 0
    ldp     x9, x10, [x19, #A_ACCL]
    movi    v0.2d, #0
    mov     x11, x22
    cbz     x11, .Lgroup
.Lzero:
    stp     q0, q0, [x9], #32
    stp     q0, q0, [x10], #32
    subs    x11, x11, #1
    b.ne    .Lzero

.Lgroup:
    cmp     x20, x21
    b.hs    .Ldone
    ldr     x16, [x19, #A_CONSTS]

    // ── silent group? (every gain and target ±0) ──
    add     x9, x25, x20
    ldp     q0, q1, [x9]
    add     x9, x26, x20
    ldp     q2, q3, [x9]
    orr     v0.16b, v0.16b, v1.16b
    orr     v0.16b, v0.16b, v2.16b
    orr     v0.16b, v0.16b, v3.16b
    add     x9, x27, x20
    ldp     q2, q3, [x9]
    orr     v0.16b, v0.16b, v2.16b
    orr     v0.16b, v0.16b, v3.16b
    add     x9, x28, x20
    ldp     q2, q3, [x9]
    orr     v0.16b, v0.16b, v2.16b
    orr     v0.16b, v0.16b, v3.16b
    ldp     x12, x13, [x19, #A_TGTL]
    ldp     x14, x15, [x19, #A_TGTS]
    add     x9, x12, x20
    ldp     q2, q3, [x9]
    orr     v0.16b, v0.16b, v2.16b
    orr     v0.16b, v0.16b, v3.16b
    add     x9, x13, x20
    ldp     q2, q3, [x9]
    orr     v0.16b, v0.16b, v2.16b
    orr     v0.16b, v0.16b, v3.16b
    add     x9, x14, x20
    ldp     q2, q3, [x9]
    orr     v0.16b, v0.16b, v2.16b
    orr     v0.16b, v0.16b, v3.16b
    add     x9, x15, x20
    ldp     q2, q3, [x9]
    orr     v0.16b, v0.16b, v2.16b
    orr     v0.16b, v0.16b, v3.16b
    shl     v0.4s, v0.4s, #1
    umaxv   s0, v0.4s
    fmov    w9, s0
    cbnz    w9, .Lsound

    // silent: pend := (pend + wv·n) mod 2π
    WV
    ldr     x9, [x19, #A_PEND]
    add     x9, x9, x20
    ldp     q18, q19, [x9]
    ldr     s20, [x19, #A_NF]
    fmul    v16.4s, v16.4s, v20.s[0]
    fmul    v17.4s, v17.4s, v20.s[0]
    fadd    v18.4s, v18.4s, v16.4s
    fadd    v19.4s, v19.4s, v17.4s
    ldr     q21, [x16, #C_INVTAU]
    ldr     q20, [x16, #C_TAU]
    fmul    v22.4s, v18.4s, v21.4s
    fmul    v23.4s, v19.4s, v21.4s
    frintm  v22.4s, v22.4s
    frintm  v23.4s, v23.4s
    fmul    v22.4s, v20.4s, v22.4s
    fmul    v23.4s, v20.4s, v23.4s
    fsub    v18.4s, v18.4s, v22.4s
    fsub    v19.4s, v19.4s, v23.4s
    stp     q18, q19, [x9]
    add     x20, x20, #32
    b       .Lgroup

.Lsound:
    // ── phase owed from silent blocks (any lane ≠ 0, NaN included) ──
    ldr     x9, [x19, #A_PEND]
    add     x9, x9, x20
    ldp     q0, q1, [x9]
    fcmeq   v2.4s, v0.4s, #0.0
    fcmeq   v3.4s, v1.4s, #0.0
    and     v2.16b, v2.16b, v3.16b
    uminv   s2, v2.4s
    fmov    w10, s2
    cmn     w10, #1
    b.eq    .Lrun
    // (x27, x28 serve as lane index and pend pointer here; restored below)
    mov     x28, x9
    mov     x27, #0
.Lpend:
    ldr     s0, [x28, x27, lsl #2]
    fcmp    s0, #0.0
    b.eq    .Lpend_next
    add     x0, sp, #160
    add     x1, sp, #164
    bl      sincosf
    ldp     s1, s2, [sp, #160]
    add     x9, x20, x27, lsl #2
    ldr     s3, [x23, x9]
    ldr     s4, [x24, x9]
    fmul    s5, s3, s2
    fmul    s6, s4, s1
    fsub    s5, s5, s6
    fmul    s6, s3, s1
    fmul    s7, s4, s2
    fadd    s6, s6, s7
    str     s5, [x23, x9]
    str     s6, [x24, x9]
    str     wzr, [x28, x27, lsl #2]
.Lpend_next:
    add     x27, x27, #1
    cmp     x27, #8
    b.lo    .Lpend
    ldp     x27, x28, [x19, #A_GRS]
    ldr     x16, [x19, #A_CONSTS]
    ldp     x12, x13, [x19, #A_TGTL]
    ldp     x14, x15, [x19, #A_TGTS]

.Lrun:
    // ── rotation per sample and its sin/cos: cr v4/v5, ci v6/v7 ──
    WV
    SINCOS  16, 6, 4, 24, 25, 26, 27, 28
    SINCOS  17, 7, 5, 24, 25, 26, 27, 28

    // ── gains (state) and their steps to the targets ──
    ldr     s30, [x19, #A_INVN]
    add     x9, x25, x20
    ldp     q16, q17, [x9]
    add     x9, x12, x20
    ldp     q24, q25, [x9]
    fsub    v20.4s, v24.4s, v16.4s
    fsub    v21.4s, v25.4s, v17.4s
    fmul    v20.4s, v20.4s, v30.s[0]
    fmul    v21.4s, v21.4s, v30.s[0]
    add     x9, x26, x20
    ldp     q18, q19, [x9]
    add     x9, x13, x20
    ldp     q24, q25, [x9]
    fsub    v22.4s, v24.4s, v18.4s
    fsub    v23.4s, v25.4s, v19.4s
    fmul    v22.4s, v22.4s, v30.s[0]
    fmul    v23.4s, v23.4s, v30.s[0]
    ldr     w15, [x19, #A_MODE]
    cbz     w15, 1f
    add     x9, x27, x20
    ldp     q8, q9, [x9]
    add     x9, x14, x20
    ldp     q24, q25, [x9]
    fsub    v10.4s, v24.4s, v8.4s
    fsub    v11.4s, v25.4s, v9.4s
    fmul    v10.4s, v10.4s, v30.s[0]
    fmul    v11.4s, v11.4s, v30.s[0]
    cmp     w15, #2
    b.ne    1f
    ldr     x14, [x19, #A_TGTLS]
    add     x9, x28, x20
    ldp     q12, q13, [x9]
    add     x9, x14, x20
    ldp     q24, q25, [x9]
    fsub    v14.4s, v24.4s, v12.4s
    fsub    v15.4s, v25.4s, v13.4s
    fmul    v14.4s, v14.4s, v30.s[0]
    fmul    v15.4s, v15.4s, v30.s[0]
1:
    add     x9, x23, x20
    ldp     q0, q1, [x9]
    add     x9, x24, x20
    ldp     q2, q3, [x9]
    ldp     x9, x10, [x19, #A_ACCL]
    mov     x11, x22
    cbz     x11, .Lrenorm
    cmp     w15, #1
    b.eq    .Lst
    b.hi    .Llph

    // ── plain: al += gl·nr, ar += gr·nr ──
.Lplain:
    ROTATE
    fadd    v16.4s, v16.4s, v20.4s
    fadd    v17.4s, v17.4s, v21.4s
    fadd    v18.4s, v18.4s, v22.4s
    fadd    v19.4s, v19.4s, v23.4s
    ldp     q24, q25, [x9]
    ldp     q26, q27, [x10]
    fmul    v28.4s, v16.4s, v0.4s
    fmul    v29.4s, v17.4s, v1.4s
    fmul    v30.4s, v18.4s, v0.4s
    fmul    v31.4s, v19.4s, v1.4s
    fadd    v24.4s, v24.4s, v28.4s
    fadd    v25.4s, v25.4s, v29.4s
    fadd    v26.4s, v26.4s, v30.4s
    fadd    v27.4s, v27.4s, v31.4s
    stp     q24, q25, [x9], #32
    stp     q26, q27, [x10], #32
    subs    x11, x11, #1
    b.ne    .Lplain
    b       .Lrenorm

    // ── right channel's phase: ar += gr·nr − gs·ni ──
.Lst:
    ROTATE
    fadd    v16.4s, v16.4s, v20.4s
    fadd    v17.4s, v17.4s, v21.4s
    fadd    v18.4s, v18.4s, v22.4s
    fadd    v19.4s, v19.4s, v23.4s
    fadd    v8.4s, v8.4s, v10.4s
    fadd    v9.4s, v9.4s, v11.4s
    ldp     q24, q25, [x9]
    fmul    v28.4s, v16.4s, v0.4s
    fmul    v29.4s, v17.4s, v1.4s
    fadd    v24.4s, v24.4s, v28.4s
    fadd    v25.4s, v25.4s, v29.4s
    stp     q24, q25, [x9], #32
    fmul    v26.4s, v18.4s, v0.4s
    fmul    v27.4s, v8.4s, v2.4s
    fmul    v28.4s, v19.4s, v1.4s
    fmul    v29.4s, v9.4s, v3.4s
    fsub    v26.4s, v26.4s, v27.4s
    fsub    v28.4s, v28.4s, v29.4s
    ldp     q30, q31, [x10]
    fadd    v30.4s, v30.4s, v26.4s
    fadd    v31.4s, v31.4s, v28.4s
    stp     q30, q31, [x10], #32
    subs    x11, x11, #1
    b.ne    .Lst
    b       .Lrenorm

    // ── both channels' phases: al += gl·nr − gq·ni, ar += gr·nr − gs·ni ──
.Llph:
    ROTATE
    fadd    v16.4s, v16.4s, v20.4s
    fadd    v17.4s, v17.4s, v21.4s
    fadd    v18.4s, v18.4s, v22.4s
    fadd    v19.4s, v19.4s, v23.4s
    fadd    v8.4s, v8.4s, v10.4s
    fadd    v9.4s, v9.4s, v11.4s
    fadd    v12.4s, v12.4s, v14.4s
    fadd    v13.4s, v13.4s, v15.4s
    fmul    v24.4s, v16.4s, v0.4s
    fmul    v25.4s, v12.4s, v2.4s
    fmul    v26.4s, v17.4s, v1.4s
    fmul    v27.4s, v13.4s, v3.4s
    fsub    v24.4s, v24.4s, v25.4s
    fsub    v26.4s, v26.4s, v27.4s
    ldp     q28, q29, [x9]
    fadd    v28.4s, v28.4s, v24.4s
    fadd    v29.4s, v29.4s, v26.4s
    stp     q28, q29, [x9], #32
    fmul    v24.4s, v18.4s, v0.4s
    fmul    v25.4s, v8.4s, v2.4s
    fmul    v26.4s, v19.4s, v1.4s
    fmul    v27.4s, v9.4s, v3.4s
    fsub    v24.4s, v24.4s, v25.4s
    fsub    v26.4s, v26.4s, v27.4s
    ldp     q28, q29, [x10]
    fadd    v28.4s, v28.4s, v24.4s
    fadd    v29.4s, v29.4s, v26.4s
    stp     q28, q29, [x10], #32
    subs    x11, x11, #1
    b.ne    .Llph

    // ── renormalise: g = 1.5 − 0.5·(re² + im²) ──
.Lrenorm:
    fmul    v24.4s, v0.4s, v0.4s
    fmul    v25.4s, v2.4s, v2.4s
    fadd    v24.4s, v24.4s, v25.4s
    fmul    v26.4s, v1.4s, v1.4s
    fmul    v27.4s, v3.4s, v3.4s
    fadd    v26.4s, v26.4s, v27.4s
    ldr     q28, [x16, #C_0P5]
    ldr     q29, [x16, #C_1P5]
    fmul    v24.4s, v28.4s, v24.4s
    fmul    v26.4s, v28.4s, v26.4s
    fsub    v24.4s, v29.4s, v24.4s
    fsub    v26.4s, v29.4s, v26.4s
    fmul    v0.4s, v0.4s, v24.4s
    fmul    v2.4s, v2.4s, v24.4s
    fmul    v1.4s, v1.4s, v26.4s
    fmul    v3.4s, v3.4s, v26.4s
    add     x9, x23, x20
    stp     q0, q1, [x9]
    add     x9, x24, x20
    stp     q2, q3, [x9]
    add     x20, x20, #32
    b       .Lgroup

.Ldone:
    // ── targets reached at block end ──
    ldp     x12, x13, [x19, #A_TGTL]
    COPYK   x25, x12
    COPYK   x26, x13
    ldp     x12, x13, [x19, #A_TGTS]
    COPYK   x27, x12
    COPYK   x28, x13
    // ── each sample: its lanes summed in order ──
    ldr     x9, [x19, #A_ACCL]
    ldr     x10, [x19, #A_OUTL]
    mov     x11, x22
    SUMLANES
    ldr     x9, [x19, #A_ACCR]
    ldr     x10, [x19, #A_OUTR]
    mov     x11, x22
    SUMLANES

    ldp     d14, d15, [sp, #144]
    ldp     d12, d13, [sp, #128]
    ldp     d10, d11, [sp, #112]
    ldp     d8, d9, [sp, #96]
    ldp     x27, x28, [sp, #80]
    ldp     x25, x26, [sp, #64]
    ldp     x23, x24, [sp, #48]
    ldp     x21, x22, [sp, #32]
    ldp     x19, x20, [sp, #16]
    ldp     x29, x30, [sp], #176
    ret
    .size   supersynth_osc_bank_a64, . - supersynth_osc_bank_a64
