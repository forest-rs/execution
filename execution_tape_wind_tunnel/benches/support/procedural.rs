// Copyright 2026 the Execution Tape Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Procedural texture programs, each with a Rust reference that computes the same bits.
//!
//! Both are shaped like a texture generator's per-texel work: `f32` inputs that vary across a
//! tile (`u`, `v`) and parameters that do not. `stripes` is straight-line formula work with one
//! conditional, like a frontend's parameter expressions. `noise` is a loop of integer hashing
//! and `f32` accumulation, like fractal value noise.

use std::sync::Arc;

use execution_tape::asm::{FunctionSig, ProgramBuilder, Reg};
use execution_tape::math;
use execution_tape::program::ValueType;
use execution_tape::verifier::VerifiedProgram;

const F32: ValueType = ValueType::F32;
const I32: ValueType = ValueType::I32;
const U32: ValueType = ValueType::U32;
const BOOL: ValueType = ValueType::Bool;

/// The tile's side; a tile has `TILE * TILE` texels.
pub(super) const TILE: usize = 64;

/// The stripes frequency and base level.
pub(super) const STRIPES_PARAMS: [f32; 2] = [23.0, 0.125];

/// The noise octave count and starting frequency.
pub(super) const NOISE_PARAMS: (i32, f32) = (4, 8.0);

/// The texel center coordinates `(u, v)` of a tile, row by row.
pub(super) fn tile_coordinates() -> (Vec<f32>, Vec<f32>) {
    let step = 1.0 / TILE as f32;
    let mut us = Vec::with_capacity(TILE * TILE);
    let mut vs = Vec::with_capacity(TILE * TILE);
    for y in 0..TILE {
        for x in 0..TILE {
            us.push((x as f32 + 0.5) * step);
            vs.push((y as f32 + 0.5) * step);
        }
    }
    (us, vs)
}

/// `stripes(u, v, freq, base) -> (r, g, b)`: 20 instructions, or 23 where `v > 0.5`.
pub(super) fn stripes() -> Arc<VerifiedProgram> {
    let mut builder = ProgramBuilder::new();
    let function = builder
        .declare_function(FunctionSig {
            arg_types: vec![F32, F32, F32, F32],
            ret_types: vec![F32, F32, F32],
        })
        .unwrap();
    let mut a = builder.function_asm(function).unwrap();
    let (u, v, freq, base) = (Reg(1), Reg(2), Reg(3), Reg(4));
    let k = a.alloc_register(F32);
    let t = a.alloc_register(F32);
    let w = a.alloc_register(F32);
    let half = a.alloc_register(F32);
    let upper = a.alloc_register(BOOL);
    let dimmed = a.alloc_register(F32);
    let level = a.alloc_register(F32);
    let s = a.alloc_register(F32);
    let one = a.alloc_register(F32);
    let zero = a.alloc_register(F32);
    let (r, g, b) = (
        a.alloc_register(F32),
        a.alloc_register(F32),
        a.alloc_register(F32),
    );

    a.f32_mul(t, u, freq)
        .const_f32(k, 3.0)
        .f32_mul(w, v, k)
        .f32_add(t, t, w);
    a.f32_sin(t, t)
        .const_f32(half, 0.5)
        .f32_mul(t, t, half)
        .f32_add(t, t, half);
    let dim = a.label();
    let join = a.block(&[level]);
    a.f32_gt(upper, v, half)
        .br(upper, dim, join.with_args(&[t]));
    a.place(dim).unwrap();
    a.const_f32(k, 0.8)
        .f32_mul(dimmed, t, k)
        .jmp(join.with_args(&[dimmed]));
    a.place(join).unwrap();
    a.const_f32(k, 2.2).f32_pow(s, level, k);
    a.f32_max_num(r, s, base);
    a.const_f32(one, 1.0).f32_min_num(g, level, one);
    a.const_f32(zero, 0.0)
        .f32_mul(b, s, half)
        .f32_add(b, b, base)
        .f32_clamp(b, b, zero, one);
    a.ret(Reg::EFFECT, &[r, g, b]);
    builder.define_function(function, a).unwrap();
    Arc::new(builder.build_verified().unwrap())
}

/// The Rust reference for [`stripes`].
pub(super) fn stripes_native(u: f32, v: f32, freq: f32, base: f32) -> [f32; 3] {
    let t = math::sin_f32(u * freq + v * 3.0) * 0.5 + 0.5;
    let level = if v > 0.5 { t * 0.8 } else { t };
    let s = math::pow_f32(level, 2.2);
    let r = math::max_num_f32(s, base);
    let g = math::min_num_f32(level, 1.0);
    let b = math::clamp_f32(s * 0.5 + base, 0.0, 1.0).unwrap();
    [r, g, b]
}

/// `noise(u, v, octaves, frequency) -> value`: hashed value noise summed over octaves, 29
/// instructions per octave and 10 more (126 for four octaves).
pub(super) fn noise() -> Arc<VerifiedProgram> {
    let mut builder = ProgramBuilder::new();
    let function = builder
        .declare_function(FunctionSig {
            arg_types: vec![F32, F32, I32, F32],
            ret_types: vec![F32],
        })
        .unwrap();
    let mut a = builder.function_asm(function).unwrap();
    let (u, v, octaves, frequency) = (Reg(1), Reg(2), Reg(3), Reg(4));
    let sum = a.alloc_register(F32);
    let amp = a.alloc_register(F32);
    let f = a.alloc_register(F32);
    let i = a.alloc_register(I32);
    let t = a.alloc_register(F32);
    let ti = a.alloc_register(I32);
    let x = a.alloc_register(U32);
    let y = a.alloc_register(U32);
    let k = a.alloc_register(U32);
    let h = a.alloc_register(U32);
    let n = a.alloc_register(F32);
    let half = a.alloc_register(F32);
    let two = a.alloc_register(F32);
    let scale = a.alloc_register(F32);
    let one = a.alloc_register(I32);
    let more = a.alloc_register(BOOL);

    a.const_f32(sum, 0.0)
        .const_f32(amp, 0.5)
        .mov(f, frequency)
        .const_i32(i, 0);
    a.const_f32(half, 0.5).const_f32(two, 2.0).const_i32(one, 1);
    a.const_f32(scale, 1.0 / 16_777_216.0);
    let top = a.label();
    a.jmp(top).place(top).unwrap();
    a.f32_mul(t, u, f)
        .f32_floor(t, t)
        .f32_to_i32_sat(ti, t)
        .i32_to_u32_wrap(x, ti);
    a.f32_mul(t, v, f)
        .f32_floor(t, t)
        .f32_to_i32_sat(ti, t)
        .i32_to_u32_wrap(y, ti);
    a.const_u32(k, 374_761_393).u32_mul(x, x, k);
    a.const_u32(k, 668_265_263)
        .u32_mul(y, y, k)
        .u32_add(h, x, y);
    a.const_u32(k, 13).u32_shr(x, h, k).u32_xor(h, h, x);
    a.const_u32(k, 1_274_126_177).u32_mul(h, h, k);
    a.const_u32(k, 8)
        .u32_shr(h, h, k)
        .u32_to_f32(n, h)
        .f32_mul(n, n, scale);
    a.f32_mul(n, n, amp).f32_add(sum, sum, n);
    a.f32_mul(amp, amp, half).f32_mul(f, f, two);
    a.i32_add(i, i, one).i32_lt(more, i, octaves);
    let done = a.label();
    a.br(more, top, done);
    a.place(done).unwrap();
    a.ret(Reg::EFFECT, &[sum]);
    builder.define_function(function, a).unwrap();
    Arc::new(builder.build_verified().unwrap())
}

/// The Rust reference for [`noise`].
pub(super) fn noise_native(u: f32, v: f32, octaves: i32, frequency: f32) -> f32 {
    noise_native_with(u, v, octaves, frequency, math::floor_f32)
}

/// [`noise_native`] rounding down with `floor`. With the hardware `f32::floor`, it computes the same
/// bits on the tile's finite coordinates.
pub(super) fn noise_native_with(
    u: f32,
    v: f32,
    octaves: i32,
    frequency: f32,
    floor: impl Fn(f32) -> f32,
) -> f32 {
    let (mut sum, mut amp, mut f) = (0.0_f32, 0.5_f32, frequency);
    let mut i = 0;
    loop {
        let x = (floor(u * f) as i32).cast_unsigned();
        let y = (floor(v * f) as i32).cast_unsigned();
        let mut h = x
            .wrapping_mul(374_761_393)
            .wrapping_add(y.wrapping_mul(668_265_263));
        h ^= h >> 13;
        h = h.wrapping_mul(1_274_126_177);
        let n = (h >> 8) as f32 * (1.0 / 16_777_216.0);
        sum += n * amp;
        amp *= 0.5;
        f *= 2.0;
        i += 1;
        if i >= octaves {
            return sum;
        }
    }
}
