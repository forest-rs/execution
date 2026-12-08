// Copyright 2026 the Execution Tape Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Operations native code calls rather than inlines, because only `execution_tape`'s own
//! functions compute their defined results: the pinned `libm` intrinsics, and float remainder
//! and rounding half away from zero, which have no Cranelift instruction.
//!
//! Each is a plain Rust function with the C calling convention; defining one is safe.

use execution_tape::math;

/// A helper's name, its parameter and result types, and its address.
pub(crate) struct Helper {
    pub(crate) name: &'static str,
    pub(crate) params: &'static [Ty],
    pub(crate) result: Ty,
    pub(crate) address: *const u8,
}

/// The types helpers pass.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum Ty {
    F32,
    F64,
}

macro_rules! helpers {
    ($($name:ident($($arg:ident: $t:ident),*) -> $r:ident $body:block)*) => {
        $(
            extern "C" fn $name($($arg: helpers!(@rust $t)),*) -> helpers!(@rust $r) $body
        )*

        /// Every helper, for registering with the JIT and declaring in functions.
        pub(crate) fn all() -> Vec<Helper> {
            vec![$(Helper {
                name: stringify!($name),
                params: &[$(Ty::$t),*],
                result: Ty::$r,
                address: $name as *const u8,
            }),*]
        }
    };
    (@rust F32) => { f32 };
    (@rust F64) => { f64 };
}

helpers! {
    et_rem_f32(a: F32, b: F32) -> F32 { math::rem_f32(a, b) }
    et_pow_f32(a: F32, b: F32) -> F32 { math::pow_f32(a, b) }
    et_atan2_f32(y: F32, x: F32) -> F32 { math::atan2_f32(y, x) }
    et_exp_f32(a: F32) -> F32 { math::exp_f32(a) }
    et_ln_f32(a: F32) -> F32 { math::ln_f32(a) }
    et_sin_f32(a: F32) -> F32 { math::sin_f32(a) }
    et_cos_f32(a: F32) -> F32 { math::cos_f32(a) }
    et_round_half_away_f32(a: F32) -> F32 { math::round_half_away_f32(a) }

    et_rem_f64(a: F64, b: F64) -> F64 { math::rem_f64(a, b) }
    et_pow_f64(a: F64, b: F64) -> F64 { math::pow_f64(a, b) }
    et_atan2_f64(y: F64, x: F64) -> F64 { math::atan2_f64(y, x) }
    et_exp_f64(a: F64) -> F64 { math::exp_f64(a) }
    et_ln_f64(a: F64) -> F64 { math::ln_f64(a) }
    et_sin_f64(a: F64) -> F64 { math::sin_f64(a) }
    et_cos_f64(a: F64) -> F64 { math::cos_f64(a) }
    et_round_half_away_f64(a: F64) -> F64 { math::round_half_away_f64(a) }
}
