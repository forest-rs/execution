// Copyright 2026 the Execution Tape Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! The batched interpreter: one dispatch per instruction for up to 64 rows at a time.
//!
//! Rows run in chunks of [`LANES`], one lane per row. Every slot holds one value per lane, so an
//! instruction is one loop over the lanes it runs for. Lanes that branch differently wait in
//! groups keyed by the instruction they continue at, and the group at the lowest instruction runs
//! next: lanes that took a forward branch's two sides meet again at the join, and lanes that left
//! a loop wait there for the lanes still in it.
//!
//! Each lane has its own fuel. A group pays for a whole block on entry when every lane can, and
//! otherwise counts the lanes that cannot one instruction at a time, so a lane runs out of fuel
//! at exactly the instruction a run would.

use alloc::vec::Vec;

use super::{
    BinaryOp, Column, ColumnMut, CompareOp, ConvertOp, Kernel, KernelOp, KernelRunError,
    KernelTrap, Scalar, ScalarType, Slot, UnaryOp,
};
use crate::math;
use crate::program::Pc;
use crate::vm::{Trap, float_to_int_trap as float_to_int};
use crate::{float, num32};

/// Rows per chunk: one bit of a [`Mask`] per row.
const LANES: usize = 64;

/// A set of lanes.
type Mask = u64;

/// Every lane.
const FULL: Mask = Mask::MAX;

/// The lanes of a mask, lowest first.
struct Lanes(Mask);

impl Iterator for Lanes {
    type Item = usize;

    #[inline(always)]
    fn next(&mut self) -> Option<usize> {
        if self.0 == 0 {
            return None;
        }
        let lane = self.0.trailing_zeros() as usize;
        self.0 &= self.0 - 1;
        Some(lane)
    }
}

/// One value per lane for every slot of each bank, slot-major.
#[derive(Debug, Default)]
struct Banks {
    bools: Vec<bool>,
    i64s: Vec<i64>,
    u64s: Vec<u64>,
    f64s: Vec<f64>,
    w32s: Vec<u32>,
}

/// Working state for [`Kernel::run`], reused between runs.
#[derive(Debug, Default)]
pub struct KernelScratch {
    banks: Banks,
    /// Fuel left per lane.
    fuel: Vec<u64>,
    /// The trap each lane stopped at, with the trapping instruction's index.
    traps: Vec<Option<(u32, Trap)>>,
    /// Lane groups waiting to run, by the instruction each continues at.
    pending: Vec<(u32, Mask)>,
}

impl KernelScratch {
    /// Empty scratch; it grows to fit the kernels it runs.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn fit(&mut self, kernel: &Kernel) {
        fn fit<T: Clone>(bank: &mut Vec<T>, slots: u32, fill: T) {
            let len = slots as usize * LANES;
            if bank.len() < len {
                bank.resize(len, fill);
            }
        }
        use super::Bank;
        fit(&mut self.banks.bools, kernel.slot_count(Bank::Bool), false);
        fit(&mut self.banks.i64s, kernel.slot_count(Bank::I64), 0);
        fit(&mut self.banks.u64s, kernel.slot_count(Bank::U64), 0);
        fit(&mut self.banks.f64s, kernel.slot_count(Bank::F64), 0.0);
        fit(&mut self.banks.w32s, kernel.slot_count(Bank::W32), 0);
        self.fuel.resize(LANES, 0);
        self.traps.resize(LANES, None);
    }
}

/// A value kept one per lane in a bank.
trait Lane: Copy + Default {
    fn read(banks: &Banks, slot: Slot) -> [Self; LANES];
    fn write(banks: &mut Banks, slot: Slot, mask: Mask, values: &[Self; LANES]);
}

macro_rules! lane {
    ($t:ty, $bank:ident, |$x:ident| $load:expr, |$y:ident| $store:expr) => {
        impl Lane for $t {
            #[inline(always)]
            fn read(banks: &Banks, slot: Slot) -> [Self; LANES] {
                let lanes = &banks.$bank[slot.index as usize * LANES..][..LANES];
                core::array::from_fn(|i| {
                    let $x = lanes[i];
                    $load
                })
            }

            #[inline(always)]
            fn write(banks: &mut Banks, slot: Slot, mask: Mask, values: &[Self; LANES]) {
                let lanes = &mut banks.$bank[slot.index as usize * LANES..][..LANES];
                if mask == FULL {
                    for (lane, &$y) in lanes.iter_mut().zip(values) {
                        *lane = $store;
                    }
                } else {
                    for i in Lanes(mask) {
                        let $y = values[i];
                        lanes[i] = $store;
                    }
                }
            }
        }
    };
}

lane!(bool, bools, |x| x, |y| y);
lane!(i64, i64s, |x| x, |y| y);
lane!(u64, u64s, |x| x, |y| y);
lane!(f64, f64s, |x| x, |y| y);
lane!(i32, w32s, |x| x.cast_signed(), |y| y.cast_unsigned());
lane!(u32, w32s, |x| x, |y| y);
lane!(f32, w32s, |x| f32::from_bits(x), |y| y.to_bits());

/// The state one instruction updates: slot values and lane traps.
struct Step<'a> {
    banks: &'a mut Banks,
    traps: &'a mut [Option<(u32, Trap)>],
    /// The instruction's index, which traps record.
    ix: u32,
    /// The lanes it runs for; lanes that trap leave.
    mask: Mask,
}

impl Step<'_> {
    #[inline(always)]
    fn map1<A: Lane, R: Lane>(&mut self, dst: Slot, a: Slot, f: impl Fn(A) -> R) {
        let a = A::read(self.banks, a);
        let out: [R; LANES] = if self.mask == FULL {
            core::array::from_fn(|i| f(a[i]))
        } else {
            let mut out = [R::default(); LANES];
            for i in Lanes(self.mask) {
                out[i] = f(a[i]);
            }
            out
        };
        R::write(self.banks, dst, self.mask, &out);
    }

    #[inline(always)]
    fn map2<A: Lane, B: Lane, R: Lane>(
        &mut self,
        dst: Slot,
        a: Slot,
        b: Slot,
        f: impl Fn(A, B) -> R,
    ) {
        let a = A::read(self.banks, a);
        let b = B::read(self.banks, b);
        let out: [R; LANES] = if self.mask == FULL {
            core::array::from_fn(|i| f(a[i], b[i]))
        } else {
            let mut out = [R::default(); LANES];
            for i in Lanes(self.mask) {
                out[i] = f(a[i], b[i]);
            }
            out
        };
        R::write(self.banks, dst, self.mask, &out);
    }

    /// Two results per lane, as the overflow-reporting instructions write.
    #[inline(always)]
    fn map2_pair<A: Lane, B: Lane, R: Lane, S: Lane>(
        &mut self,
        dst: Slot,
        flag: Slot,
        a: Slot,
        b: Slot,
        f: impl Fn(A, B) -> (R, S),
    ) {
        let a = A::read(self.banks, a);
        let b = B::read(self.banks, b);
        let mut out = [R::default(); LANES];
        let mut flags = [S::default(); LANES];
        for i in Lanes(self.mask) {
            (out[i], flags[i]) = f(a[i], b[i]);
        }
        R::write(self.banks, dst, self.mask, &out);
        S::write(self.banks, flag, self.mask, &flags);
    }

    #[inline(always)]
    fn map1_pair<A: Lane, R: Lane, S: Lane>(
        &mut self,
        dst: Slot,
        flag: Slot,
        a: Slot,
        f: impl Fn(A) -> (R, S),
    ) {
        let a = A::read(self.banks, a);
        let mut out = [R::default(); LANES];
        let mut flags = [S::default(); LANES];
        for i in Lanes(self.mask) {
            (out[i], flags[i]) = f(a[i]);
        }
        R::write(self.banks, dst, self.mask, &out);
        S::write(self.banks, flag, self.mask, &flags);
    }

    /// Records a trap for each lane `f` refuses; those lanes leave the step.
    #[inline(always)]
    fn try_map1<A: Lane, R: Lane>(&mut self, dst: Slot, a: Slot, f: impl Fn(A) -> Result<R, Trap>) {
        let a = A::read(self.banks, a);
        let mut out = [R::default(); LANES];
        let mut ok = self.mask;
        for i in Lanes(self.mask) {
            match f(a[i]) {
                Ok(value) => out[i] = value,
                Err(trap) => {
                    ok &= !(1 << i);
                    self.traps[i] = Some((self.ix, trap));
                }
            }
        }
        self.mask = ok;
        R::write(self.banks, dst, ok, &out);
    }

    #[inline(always)]
    fn try_map2<A: Lane, B: Lane, R: Lane>(
        &mut self,
        dst: Slot,
        a: Slot,
        b: Slot,
        f: impl Fn(A, B) -> Result<R, Trap>,
    ) {
        let a = A::read(self.banks, a);
        let b = B::read(self.banks, b);
        let mut out = [R::default(); LANES];
        let mut ok = self.mask;
        for i in Lanes(self.mask) {
            match f(a[i], b[i]) {
                Ok(value) => out[i] = value,
                Err(trap) => {
                    ok &= !(1 << i);
                    self.traps[i] = Some((self.ix, trap));
                }
            }
        }
        self.mask = ok;
        R::write(self.banks, dst, ok, &out);
    }

    #[inline(always)]
    fn constant<T: Lane>(&mut self, dst: Slot, value: T) {
        T::write(self.banks, dst, self.mask, &[value; LANES]);
    }

    #[inline(always)]
    fn select<T: Lane>(&mut self, dst: Slot, cond: Slot, a: Slot, b: Slot) {
        let cond = bool::read(self.banks, cond);
        let a = T::read(self.banks, a);
        let b = T::read(self.banks, b);
        let out: [T; LANES] = core::array::from_fn(|i| if cond[i] { a[i] } else { b[i] });
        T::write(self.banks, dst, self.mask, &out);
    }

    #[inline(always)]
    fn mov<T: Lane>(&mut self, dst: Slot, src: Slot) {
        let src = T::read(self.banks, src);
        T::write(self.banks, dst, self.mask, &src);
    }

    /// Lanes that reach an instruction the scalar form cannot have trap as a run would on
    /// malformed code.
    fn invalid(&mut self) {
        for i in Lanes(self.mask) {
            self.traps[i] = Some((self.ix, Trap::InvalidPc));
        }
        self.mask = 0;
    }
}

/// Float operations as the interpreter computes them.
trait Float: Lane + PartialOrd + core::ops::Neg<Output = Self> {
    fn add(a: Self, b: Self) -> Self;
    fn sub(a: Self, b: Self) -> Self;
    fn mul(a: Self, b: Self) -> Self;
    fn div(a: Self, b: Self) -> Self;
    fn rem(a: Self, b: Self) -> Self;
    fn min(a: Self, b: Self) -> Self;
    fn max(a: Self, b: Self) -> Self;
    fn min_num(a: Self, b: Self) -> Self;
    fn max_num(a: Self, b: Self) -> Self;
    fn copysign(a: Self, b: Self) -> Self;
    fn pow(a: Self, b: Self) -> Self;
    fn atan2(y: Self, x: Self) -> Self;
    fn abs(a: Self) -> Self;
    fn floor(a: Self) -> Self;
    fn ceil(a: Self) -> Self;
    fn trunc(a: Self) -> Self;
    fn nearest(a: Self) -> Self;
    fn round_half_away(a: Self) -> Self;
    fn sqrt(a: Self) -> Self;
    fn exp(a: Self) -> Self;
    fn ln(a: Self) -> Self;
    fn sin(a: Self) -> Self;
    fn cos(a: Self) -> Self;
    fn clamp(a: Self, lo: Self, hi: Self) -> Option<Self>;
}

macro_rules! float {
    ($t:ty, f32) => {
        impl Float for $t {
            fn add(a: Self, b: Self) -> Self {
                a + b
            }
            fn sub(a: Self, b: Self) -> Self {
                a - b
            }
            fn mul(a: Self, b: Self) -> Self {
                a * b
            }
            fn div(a: Self, b: Self) -> Self {
                a / b
            }
            fn rem(a: Self, b: Self) -> Self {
                math::rem_f32(a, b)
            }
            fn min(a: Self, b: Self) -> Self {
                math::min_f32(a, b)
            }
            fn max(a: Self, b: Self) -> Self {
                math::max_f32(a, b)
            }
            fn min_num(a: Self, b: Self) -> Self {
                math::min_num_f32(a, b)
            }
            fn max_num(a: Self, b: Self) -> Self {
                math::max_num_f32(a, b)
            }
            fn copysign(a: Self, b: Self) -> Self {
                math::copysign_f32(a, b)
            }
            fn pow(a: Self, b: Self) -> Self {
                math::pow_f32(a, b)
            }
            fn atan2(y: Self, x: Self) -> Self {
                math::atan2_f32(y, x)
            }
            fn abs(a: Self) -> Self {
                math::abs_f32(a)
            }
            fn floor(a: Self) -> Self {
                math::floor_f32(a)
            }
            fn ceil(a: Self) -> Self {
                math::ceil_f32(a)
            }
            fn trunc(a: Self) -> Self {
                math::trunc_f32(a)
            }
            fn nearest(a: Self) -> Self {
                math::round_half_even_f32(a)
            }
            fn round_half_away(a: Self) -> Self {
                math::round_half_away_f32(a)
            }
            fn sqrt(a: Self) -> Self {
                math::sqrt_f32(a)
            }
            fn exp(a: Self) -> Self {
                math::exp_f32(a)
            }
            fn ln(a: Self) -> Self {
                math::ln_f32(a)
            }
            fn sin(a: Self) -> Self {
                math::sin_f32(a)
            }
            fn cos(a: Self) -> Self {
                math::cos_f32(a)
            }
            fn clamp(a: Self, lo: Self, hi: Self) -> Option<Self> {
                math::clamp_f32(a, lo, hi)
            }
        }
    };
    ($t:ty, f64) => {
        impl Float for $t {
            fn add(a: Self, b: Self) -> Self {
                a + b
            }
            fn sub(a: Self, b: Self) -> Self {
                a - b
            }
            fn mul(a: Self, b: Self) -> Self {
                a * b
            }
            fn div(a: Self, b: Self) -> Self {
                a / b
            }
            fn rem(a: Self, b: Self) -> Self {
                math::rem_f64(a, b)
            }
            fn min(a: Self, b: Self) -> Self {
                math::min_f64(a, b)
            }
            fn max(a: Self, b: Self) -> Self {
                math::max_f64(a, b)
            }
            fn min_num(a: Self, b: Self) -> Self {
                math::min_num_f64(a, b)
            }
            fn max_num(a: Self, b: Self) -> Self {
                math::max_num_f64(a, b)
            }
            fn copysign(a: Self, b: Self) -> Self {
                math::copysign_f64(a, b)
            }
            fn pow(a: Self, b: Self) -> Self {
                math::pow_f64(a, b)
            }
            fn atan2(y: Self, x: Self) -> Self {
                math::atan2_f64(y, x)
            }
            fn abs(a: Self) -> Self {
                math::abs_f64(a)
            }
            fn floor(a: Self) -> Self {
                math::floor_f64(a)
            }
            fn ceil(a: Self) -> Self {
                math::ceil_f64(a)
            }
            fn trunc(a: Self) -> Self {
                math::trunc_f64(a)
            }
            fn nearest(a: Self) -> Self {
                math::round_half_even_f64(a)
            }
            fn round_half_away(a: Self) -> Self {
                math::round_half_away_f64(a)
            }
            fn sqrt(a: Self) -> Self {
                math::sqrt_f64(a)
            }
            fn exp(a: Self) -> Self {
                math::exp_f64(a)
            }
            fn ln(a: Self) -> Self {
                math::ln_f64(a)
            }
            fn sin(a: Self) -> Self {
                math::sin_f64(a)
            }
            fn cos(a: Self) -> Self {
                math::cos_f64(a)
            }
            fn clamp(a: Self, lo: Self, hi: Self) -> Option<Self> {
                math::clamp_f64(a, lo, hi)
            }
        }
    };
}

float!(f32, f32);
float!(f64, f64);

/// Integer operations as the interpreter computes them.
trait Int: Lane + Ord {
    fn wrapping_add(a: Self, b: Self) -> Self;
    fn wrapping_sub(a: Self, b: Self) -> Self;
    fn wrapping_mul(a: Self, b: Self) -> Self;
    fn div(a: Self, b: Self) -> Result<Self, Trap>;
    fn rem(a: Self, b: Self) -> Result<Self, Trap>;
    fn and(a: Self, b: Self) -> Self;
    fn or(a: Self, b: Self) -> Self;
    fn xor(a: Self, b: Self) -> Self;
    fn shl(a: Self, b: Self) -> Self;
    fn shr(a: Self, b: Self) -> Self;
    fn rotl(a: Self, b: Self) -> Self;
    fn rotr(a: Self, b: Self) -> Self;
    fn clz(a: Self) -> Self;
    fn ctz(a: Self) -> Self;
    fn popcnt(a: Self) -> Self;
    fn overflowing_add(a: Self, b: Self) -> (Self, bool);
    fn overflowing_sub(a: Self, b: Self) -> (Self, bool);
    fn overflowing_mul(a: Self, b: Self) -> (Self, bool);
}

macro_rules! int {
    ($t:ty, $unsigned:ty, signed) => {
        int!(@common $t, $unsigned);
        int!(@division $t, |a: $t, b: $t| a == <$t>::MIN && b == -1);
    };
    ($t:ty, $unsigned:ty, unsigned) => {
        int!(@common $t, $unsigned);
        int!(@division $t, |_a: $t, _b: $t| false);
    };
    (@common $t:ty, $unsigned:ty) => {
        impl IntBits for $t {
            #[inline(always)]
            #[allow(
                trivial_numeric_casts,
                clippy::cast_possible_truncation,
                reason = "the count is the low bits of the operand, whatever its type"
            )]
            fn shift(b: Self) -> u32 {
                // The shift count is the second operand's bits modulo the width.
                (b as $unsigned % <$unsigned>::BITS as $unsigned) as u32
            }
        }
    };
    (@division $t:ty, $overflows:expr) => {
        impl Int for $t {
            fn wrapping_add(a: Self, b: Self) -> Self {
                a.wrapping_add(b)
            }
            fn wrapping_sub(a: Self, b: Self) -> Self {
                a.wrapping_sub(b)
            }
            fn wrapping_mul(a: Self, b: Self) -> Self {
                a.wrapping_mul(b)
            }
            fn div(a: Self, b: Self) -> Result<Self, Trap> {
                if b == 0 {
                    return Err(Trap::DivByZero);
                }
                if ($overflows)(a, b) {
                    return Err(Trap::IntDivOverflow);
                }
                Ok(a / b)
            }
            fn rem(a: Self, b: Self) -> Result<Self, Trap> {
                if b == 0 {
                    return Err(Trap::DivByZero);
                }
                if ($overflows)(a, b) {
                    return Err(Trap::IntDivOverflow);
                }
                Ok(a % b)
            }
            fn and(a: Self, b: Self) -> Self {
                a & b
            }
            fn or(a: Self, b: Self) -> Self {
                a | b
            }
            fn xor(a: Self, b: Self) -> Self {
                a ^ b
            }
            fn shl(a: Self, b: Self) -> Self {
                a << <Self as IntBits>::shift(b)
            }
            fn shr(a: Self, b: Self) -> Self {
                a >> <Self as IntBits>::shift(b)
            }
            fn rotl(a: Self, b: Self) -> Self {
                a.rotate_left(<Self as IntBits>::shift(b))
            }
            fn rotr(a: Self, b: Self) -> Self {
                a.rotate_right(<Self as IntBits>::shift(b))
            }
            // Counts fit every integer type; only the unsigned types use these.
            #[allow(trivial_numeric_casts, reason = "a count is `u32`, as is one `Self`")]
            fn clz(a: Self) -> Self {
                a.leading_zeros() as Self
            }
            #[allow(trivial_numeric_casts, reason = "a count is `u32`, as is one `Self`")]
            fn ctz(a: Self) -> Self {
                a.trailing_zeros() as Self
            }
            #[allow(trivial_numeric_casts, reason = "a count is `u32`, as is one `Self`")]
            fn popcnt(a: Self) -> Self {
                a.count_ones() as Self
            }
            fn overflowing_add(a: Self, b: Self) -> (Self, bool) {
                a.overflowing_add(b)
            }
            fn overflowing_sub(a: Self, b: Self) -> (Self, bool) {
                a.overflowing_sub(b)
            }
            fn overflowing_mul(a: Self, b: Self) -> (Self, bool) {
                a.overflowing_mul(b)
            }
        }
    };
}

/// The shift count an integer operand gives.
trait IntBits {
    fn shift(b: Self) -> u32;
}

int!(i32, u32, signed);
int!(u32, u32, unsigned);
int!(i64, u64, signed);
int!(u64, u64, unsigned);

fn unary<T: Float>(step: &mut Step<'_>, op: UnaryOp, dst: Slot, a: Slot) {
    let f: fn(T) -> T = match op {
        UnaryOp::Neg => |x: T| -x,
        UnaryOp::Abs => T::abs,
        UnaryOp::Floor => T::floor,
        UnaryOp::Ceil => T::ceil,
        UnaryOp::Trunc => T::trunc,
        UnaryOp::Nearest => T::nearest,
        UnaryOp::RoundHalfAway => T::round_half_away,
        UnaryOp::Sqrt => T::sqrt,
        UnaryOp::Exp => T::exp,
        UnaryOp::Ln => T::ln,
        UnaryOp::Sin => T::sin,
        UnaryOp::Cos => T::cos,
        UnaryOp::Not | UnaryOp::Clz | UnaryOp::Ctz | UnaryOp::Popcnt => return step.invalid(),
    };
    step.map1(dst, a, f);
}

fn unary_int<T: Int>(step: &mut Step<'_>, op: UnaryOp, dst: Slot, a: Slot) {
    match op {
        UnaryOp::Clz => step.map1(dst, a, T::clz),
        UnaryOp::Ctz => step.map1(dst, a, T::ctz),
        UnaryOp::Popcnt => step.map1(dst, a, T::popcnt),
        _ => step.invalid(),
    }
}

fn binary<T: Float>(step: &mut Step<'_>, op: BinaryOp, dst: Slot, a: Slot, b: Slot) {
    // Arithmetic stays in line so the full-mask loop vectorizes; the rest call `math`.
    match op {
        BinaryOp::Add => step.map2(dst, a, b, T::add),
        BinaryOp::Sub => step.map2(dst, a, b, T::sub),
        BinaryOp::Mul => step.map2(dst, a, b, T::mul),
        BinaryOp::Div => step.map2(dst, a, b, T::div),
        BinaryOp::Rem => step.map2(dst, a, b, T::rem),
        BinaryOp::Min => step.map2(dst, a, b, T::min),
        BinaryOp::Max => step.map2(dst, a, b, T::max),
        BinaryOp::MinNum => step.map2(dst, a, b, T::min_num),
        BinaryOp::MaxNum => step.map2(dst, a, b, T::max_num),
        BinaryOp::CopySign => step.map2(dst, a, b, T::copysign),
        BinaryOp::Pow => step.map2(dst, a, b, T::pow),
        BinaryOp::Atan2 => step.map2(dst, a, b, T::atan2),
        BinaryOp::And
        | BinaryOp::Or
        | BinaryOp::Xor
        | BinaryOp::Shl
        | BinaryOp::Shr
        | BinaryOp::Rotl
        | BinaryOp::Rotr => step.invalid(),
    }
}

fn binary_int<T: Int>(step: &mut Step<'_>, op: BinaryOp, dst: Slot, a: Slot, b: Slot) {
    match op {
        BinaryOp::Add => step.map2(dst, a, b, T::wrapping_add),
        BinaryOp::Sub => step.map2(dst, a, b, T::wrapping_sub),
        BinaryOp::Mul => step.map2(dst, a, b, T::wrapping_mul),
        BinaryOp::Div => step.try_map2(dst, a, b, T::div),
        BinaryOp::Rem => step.try_map2(dst, a, b, T::rem),
        BinaryOp::And => step.map2(dst, a, b, T::and),
        BinaryOp::Or => step.map2(dst, a, b, T::or),
        BinaryOp::Xor => step.map2(dst, a, b, T::xor),
        BinaryOp::Shl => step.map2(dst, a, b, T::shl),
        BinaryOp::Shr => step.map2(dst, a, b, T::shr),
        BinaryOp::Rotl => step.map2(dst, a, b, T::rotl),
        BinaryOp::Rotr => step.map2(dst, a, b, T::rotr),
        _ => step.invalid(),
    }
}

fn overflowing<T: Int>(step: &mut Step<'_>, op: BinaryOp, dst: Slot, flag: Slot, a: Slot, b: Slot) {
    match op {
        BinaryOp::Add => step.map2_pair(dst, flag, a, b, T::overflowing_add),
        BinaryOp::Sub => step.map2_pair(dst, flag, a, b, T::overflowing_sub),
        BinaryOp::Mul => step.map2_pair(dst, flag, a, b, T::overflowing_mul),
        _ => step.invalid(),
    }
}

fn compare<T: Lane + PartialOrd>(step: &mut Step<'_>, op: CompareOp, dst: Slot, a: Slot, b: Slot) {
    match op {
        CompareOp::Eq => step.map2(dst, a, b, |x: T, y: T| x == y),
        CompareOp::Ne => step.map2(dst, a, b, |x: T, y: T| x != y),
        CompareOp::Lt => step.map2(dst, a, b, |x: T, y: T| x < y),
        CompareOp::Gt => step.map2(dst, a, b, |x: T, y: T| x > y),
        CompareOp::Le => step.map2(dst, a, b, |x: T, y: T| x <= y),
        CompareOp::Ge => step.map2(dst, a, b, |x: T, y: T| x >= y),
    }
}

fn convert(step: &mut Step<'_>, op: ConvertOp, dst: Slot, a: Slot) {
    use ConvertOp::{Bits, Saturate, Value, Wrap};
    use ScalarType::{F32, F64, I32, I64, U32, U64};
    let overflow = |_| Trap::IntCastOverflow;
    match (op, a.ty, dst.ty) {
        (Value, I32, I64) => step.map1(dst, a, |x: i32| i64::from(x)),
        (Value, U32, U64) => step.map1(dst, a, |x: u32| u64::from(x)),
        (Value, U32, I64) => step.map1(dst, a, |x: u32| i64::from(x)),
        (Value, I64, I32) => step.try_map1(dst, a, |x: i64| i32::try_from(x).map_err(overflow)),
        (Value, U64, U32) => step.try_map1(dst, a, |x: u64| u32::try_from(x).map_err(overflow)),
        (Value, I32, U32) => step.try_map1(dst, a, |x: i32| u32::try_from(x).map_err(overflow)),
        (Value, U32, I32) => step.try_map1(dst, a, |x: u32| i32::try_from(x).map_err(overflow)),
        (Value, U64, I64) => step.try_map1(dst, a, |x: u64| i64::try_from(x).map_err(overflow)),
        (Value, I64, U64) => step.try_map1(dst, a, |x: i64| u64::try_from(x).map_err(overflow)),
        (Wrap, I64, I32) => step.map1(dst, a, num32::wrap_i32),
        (Wrap, U64, U32) => step.map1(dst, a, num32::wrap_u32),
        (Wrap, I32, U32) => step.map1(dst, a, i32::cast_unsigned),
        (Wrap, U32, I32) => step.map1(dst, a, u32::cast_signed),
        (Wrap, I64, U64) => step.map1(dst, a, i64::cast_unsigned),
        (Wrap, U64, I64) => step.map1(dst, a, u64::cast_signed),
        (Value, F32, F64) => step.map1(dst, a, num32::promote),
        (Value, F64, F32) => step.map1(dst, a, num32::demote),
        (Bits, F32, U32) => step.map1(dst, a, f32::to_bits),
        (Bits, U32, F32) => step.map1(dst, a, f32::from_bits),
        (Bits, F64, U64) => step.map1(dst, a, f64::to_bits),
        (Bits, U64, F64) => step.map1(dst, a, f64::from_bits),
        (Value, F32, I32) => step.try_map1(dst, a, |x: f32| {
            num32::to_i32(num32::promote(x)).map_err(float_to_int)
        }),
        (Value, F32, U32) => step.try_map1(dst, a, |x: f32| {
            num32::to_u32(num32::promote(x)).map_err(float_to_int)
        }),
        (Value, F64, I32) => step.try_map1(dst, a, |x: f64| num32::to_i32(x).map_err(float_to_int)),
        (Value, F64, U32) => step.try_map1(dst, a, |x: f64| num32::to_u32(x).map_err(float_to_int)),
        (Value, F64, I64) => step.try_map1(dst, a, |x: f64| float::to_i64(x).map_err(float_to_int)),
        (Value, F64, U64) => step.try_map1(dst, a, |x: f64| float::to_u64(x).map_err(float_to_int)),
        (Saturate, F32, I32) => step.map1(dst, a, |x: f32| num32::to_i32_sat(num32::promote(x))),
        (Saturate, F32, U32) => step.map1(dst, a, |x: f32| num32::to_u32_sat(num32::promote(x))),
        (Saturate, F64, I32) => step.map1(dst, a, num32::to_i32_sat),
        (Saturate, F64, U32) => step.map1(dst, a, num32::to_u32_sat),
        (Saturate, F64, I64) => step.map1(dst, a, float::to_i64_sat),
        (Saturate, F64, U64) => step.map1(dst, a, float::to_u64_sat),
        (Value, I32, F32) => step.map1(dst, a, |x: i32| x as f32),
        (Value, U32, F32) => step.map1(dst, a, |x: u32| x as f32),
        (Value, I64, F32) => step.map1(dst, a, |x: i64| x as f32),
        (Value, U64, F32) => step.map1(dst, a, |x: u64| x as f32),
        (Value, I32, F64) => step.map1(dst, a, |x: i32| f64::from(x)),
        (Value, U32, F64) => step.map1(dst, a, |x: u32| f64::from(x)),
        (Value, I64, F64) => step.map1(dst, a, |x: i64| x as f64),
        (Value, U64, F64) => step.map1(dst, a, |x: u64| x as f64),
        _ => step.invalid(),
    }
}

fn convert_checked(step: &mut Step<'_>, dst: Slot, flag: Slot, a: Slot) {
    use ScalarType::{F32, F64, I32, I64, U32, U64};
    match (a.ty, dst.ty) {
        (I64, I32) => step.map1_pair(dst, flag, a, |x: i64| {
            (num32::wrap_i32(x), i32::try_from(x).is_err())
        }),
        (I64, U32) => step.map1_pair(dst, flag, a, |x: i64| {
            (
                num32::wrap_u32(x.cast_unsigned()),
                u32::try_from(x).is_err(),
            )
        }),
        (U64, U32) => step.map1_pair(dst, flag, a, |x: u64| {
            (num32::wrap_u32(x), u32::try_from(x).is_err())
        }),
        (I32, U32) => step.map1_pair(dst, flag, a, |x: i32| (x.cast_unsigned(), x < 0)),
        (U32, I32) => step.map1_pair(dst, flag, a, |x: u32| {
            (x.cast_signed(), i32::try_from(x).is_err())
        }),
        (I64, U64) => step.map1_pair(dst, flag, a, |x: i64| (x.cast_unsigned(), x < 0)),
        (U64, I64) => step.map1_pair(dst, flag, a, |x: u64| {
            (x.cast_signed(), i64::try_from(x).is_err())
        }),
        (F32, I32) => step.map1_pair(dst, flag, a, |x: f32| {
            num32::to_i32_exact(num32::promote(x))
        }),
        (F32, U32) => step.map1_pair(dst, flag, a, |x: f32| {
            num32::to_u32_exact(num32::promote(x))
        }),
        (F64, I32) => step.map1_pair(dst, flag, a, num32::to_i32_exact),
        (F64, U32) => step.map1_pair(dst, flag, a, num32::to_u32_exact),
        (F64, I64) => step.map1_pair(dst, flag, a, float::to_i64_exact),
        (F64, U64) => step.map1_pair(dst, flag, a, float::to_u64_exact),
        _ => step.invalid(),
    }
}

fn clamp<T: Float>(step: &mut Step<'_>, dst: Slot, a: Slot, lo: Slot, hi: Slot) {
    let lo = T::read(step.banks, lo);
    let hi = T::read(step.banks, hi);
    let a = T::read(step.banks, a);
    let mut out = [T::default(); LANES];
    let mut ok = step.mask;
    for i in Lanes(step.mask) {
        match T::clamp(a[i], lo[i], hi[i]) {
            Some(value) => out[i] = value,
            None => {
                ok &= !(1 << i);
                step.traps[i] = Some((step.ix, Trap::ClampBoundsInvalid));
            }
        }
    }
    step.mask = ok;
    T::write(step.banks, dst, ok, &out);
}

/// Runs one non-terminator instruction for `step.mask`'s lanes.
fn exec(step: &mut Step<'_>, op: &KernelOp) {
    use ScalarType as T;
    match *op {
        KernelOp::Nop => {}
        KernelOp::Const { dst, value } => match value {
            Scalar::Bool(v) => step.constant(dst, v),
            Scalar::I32(v) => step.constant(dst, v),
            Scalar::U32(v) => step.constant(dst, v),
            Scalar::I64(v) => step.constant(dst, v),
            Scalar::U64(v) => step.constant(dst, v),
            Scalar::F32(v) => step.constant(dst, v),
            Scalar::F64(v) => step.constant(dst, v),
        },
        KernelOp::Mov { dst, src } => match dst.ty {
            T::Bool => step.mov::<bool>(dst, src),
            T::I64 => step.mov::<i64>(dst, src),
            T::U64 => step.mov::<u64>(dst, src),
            T::F64 => step.mov::<f64>(dst, src),
            T::I32 | T::U32 | T::F32 => step.mov::<u32>(dst, src),
        },
        KernelOp::Unary { op, dst, a } => match a.ty {
            T::F32 => unary::<f32>(step, op, dst, a),
            T::F64 => unary::<f64>(step, op, dst, a),
            T::U32 => unary_int::<u32>(step, op, dst, a),
            T::U64 => unary_int::<u64>(step, op, dst, a),
            T::Bool if op == UnaryOp::Not => step.map1(dst, a, |x: bool| !x),
            _ => step.invalid(),
        },
        KernelOp::Binary { op, dst, a, b } => match a.ty {
            T::F32 => binary::<f32>(step, op, dst, a, b),
            T::F64 => binary::<f64>(step, op, dst, a, b),
            T::I32 => binary_int::<i32>(step, op, dst, a, b),
            T::U32 => binary_int::<u32>(step, op, dst, a, b),
            T::I64 => binary_int::<i64>(step, op, dst, a, b),
            T::U64 => binary_int::<u64>(step, op, dst, a, b),
            T::Bool => match op {
                BinaryOp::And => step.map2(dst, a, b, |x: bool, y: bool| x & y),
                BinaryOp::Or => step.map2(dst, a, b, |x: bool, y: bool| x | y),
                BinaryOp::Xor => step.map2(dst, a, b, |x: bool, y: bool| x ^ y),
                _ => step.invalid(),
            },
        },
        KernelOp::Overflowing {
            op,
            dst,
            overflow,
            a,
            b,
        } => match a.ty {
            T::I32 => overflowing::<i32>(step, op, dst, overflow, a, b),
            T::U32 => overflowing::<u32>(step, op, dst, overflow, a, b),
            T::I64 => overflowing::<i64>(step, op, dst, overflow, a, b),
            T::U64 => overflowing::<u64>(step, op, dst, overflow, a, b),
            _ => step.invalid(),
        },
        KernelOp::Compare { op, dst, a, b } => match a.ty {
            T::F32 => compare::<f32>(step, op, dst, a, b),
            T::F64 => compare::<f64>(step, op, dst, a, b),
            T::I32 => compare::<i32>(step, op, dst, a, b),
            T::U32 => compare::<u32>(step, op, dst, a, b),
            T::I64 => compare::<i64>(step, op, dst, a, b),
            T::U64 => compare::<u64>(step, op, dst, a, b),
            T::Bool => compare::<bool>(step, op, dst, a, b),
        },
        KernelOp::Convert { op, dst, a } => convert(step, op, dst, a),
        KernelOp::ConvertChecked { dst, flag, a } => convert_checked(step, dst, flag, a),
        KernelOp::Clamp { dst, a, lo, hi } => match a.ty {
            T::F32 => clamp::<f32>(step, dst, a, lo, hi),
            T::F64 => clamp::<f64>(step, dst, a, lo, hi),
            _ => step.invalid(),
        },
        KernelOp::Select { dst, cond, a, b } => match dst.ty {
            T::Bool => step.select::<bool>(dst, cond, a, b),
            T::I64 => step.select::<i64>(dst, cond, a, b),
            T::U64 => step.select::<u64>(dst, cond, a, b),
            T::F64 => step.select::<f64>(dst, cond, a, b),
            T::I32 | T::U32 | T::F32 => step.select::<u32>(dst, cond, a, b),
        },
        KernelOp::Trap { .. }
        | KernelOp::Br { .. }
        | KernelOp::Jmp { .. }
        | KernelOp::Ret { .. } => {
            step.invalid();
        }
    }
}

/// Runs an edge's transfers for `mask`'s lanes.
fn transfer(kernel: &Kernel, banks: &mut Banks, edge: super::Edge, mask: Mask) {
    for t in kernel.transfers(edge) {
        let mut step = Step {
            banks,
            traps: &mut [],
            ix: 0,
            mask,
        };
        match t.dst.ty {
            ScalarType::Bool => step.mov::<bool>(t.dst, t.src),
            ScalarType::I64 => step.mov::<i64>(t.dst, t.src),
            ScalarType::U64 => step.mov::<u64>(t.dst, t.src),
            ScalarType::F64 => step.mov::<f64>(t.dst, t.src),
            ScalarType::I32 | ScalarType::U32 | ScalarType::F32 => {
                step.mov::<u32>(t.dst, t.src);
            }
        }
    }
}

/// The lanes below the lowest of `trapped`, which must not be empty: once a lane traps, the
/// lanes above it cannot change which row is reported, so they stop.
const fn below_lowest(trapped: Mask) -> Mask {
    (trapped & trapped.wrapping_neg()) - 1
}

/// Adds `mask`'s lanes to the group waiting at instruction `ix`.
fn wait(pending: &mut Vec<(u32, Mask)>, ix: u32, mask: Mask) {
    if mask == 0 {
        return;
    }
    match pending.iter_mut().find(|(at, _)| *at == ix) {
        Some((_, lanes)) => *lanes |= mask,
        None => pending.push((ix, mask)),
    }
}

/// Copies one chunk's inputs into the parameter slots.
fn load_inputs(kernel: &Kernel, banks: &mut Banks, inputs: &[Column<'_>], start: usize, n: usize) {
    fn load<T: Lane>(banks: &mut Banks, slot: Slot, n: usize, value: impl Fn(usize) -> T) {
        let mut lanes = [T::default(); LANES];
        for (i, lane) in lanes.iter_mut().enumerate().take(n) {
            *lane = value(i);
        }
        T::write(banks, slot, FULL, &lanes);
    }
    for (column, &slot) in inputs.iter().zip(kernel.params()) {
        match *column {
            Column::Bool(v) => load(banks, slot, n, |i| v[start + i]),
            Column::I32(v) => load(banks, slot, n, |i| v[start + i]),
            Column::U32(v) => load(banks, slot, n, |i| v[start + i]),
            Column::I64(v) => load(banks, slot, n, |i| v[start + i]),
            Column::U64(v) => load(banks, slot, n, |i| v[start + i]),
            Column::F32(v) => load(banks, slot, n, |i| v[start + i]),
            Column::F64(v) => load(banks, slot, n, |i| v[start + i]),
            Column::Uniform(value) => match value {
                Scalar::Bool(x) => load(banks, slot, n, |_| x),
                Scalar::I32(x) => load(banks, slot, n, |_| x),
                Scalar::U32(x) => load(banks, slot, n, |_| x),
                Scalar::I64(x) => load(banks, slot, n, |_| x),
                Scalar::U64(x) => load(banks, slot, n, |_| x),
                Scalar::F32(x) => load(banks, slot, n, |_| x),
                Scalar::F64(x) => load(banks, slot, n, |_| x),
            },
        }
    }
}

/// Writes returning lanes' results to their rows.
fn store_outputs(
    kernel: &Kernel,
    banks: &Banks,
    values: super::SlotList,
    outputs: &mut [ColumnMut<'_>],
    start: usize,
    mask: Mask,
) {
    fn store<T: Lane>(banks: &Banks, slot: Slot, out: &mut [T], start: usize, mask: Mask) {
        let lanes = T::read(banks, slot);
        for i in Lanes(mask) {
            out[start + i] = lanes[i];
        }
    }
    for (column, &slot) in outputs.iter_mut().zip(kernel.slots(values)) {
        match column {
            ColumnMut::Bool(out) => store(banks, slot, out, start, mask),
            ColumnMut::I32(out) => store(banks, slot, out, start, mask),
            ColumnMut::U32(out) => store(banks, slot, out, start, mask),
            ColumnMut::I64(out) => store(banks, slot, out, start, mask),
            ColumnMut::U64(out) => store(banks, slot, out, start, mask),
            ColumnMut::F32(out) => store(banks, slot, out, start, mask),
            ColumnMut::F64(out) => store(banks, slot, out, start, mask),
        }
    }
}

pub(super) fn run(
    kernel: &Kernel,
    inputs: &[Column<'_>],
    outputs: &mut [ColumnMut<'_>],
    rows: usize,
    fuel: u64,
    scratch: &mut KernelScratch,
) -> Result<(), KernelRunError> {
    scratch.fit(kernel);
    let KernelScratch {
        banks,
        fuel: lane_fuel,
        traps,
        pending,
    } = scratch;
    let instructions = kernel.instructions();
    for start in (0..rows).step_by(LANES) {
        let n = (rows - start).min(LANES);
        let chunk: Mask = if n == LANES { FULL } else { (1 << n) - 1 };
        load_inputs(kernel, banks, inputs, start, n);
        lane_fuel.fill(fuel);
        traps.fill(None);
        pending.clear();
        pending.push((0, chunk));
        // The lanes whose outcome can still matter: all of them, until one traps.
        let mut live = chunk;

        while let Some(next) = pending
            .iter()
            .enumerate()
            .min_by_key(|(_, (ix, _))| *ix)
            .map(|(i, _)| i)
        {
            let (first, mut mask) = pending.swap_remove(next);
            mask &= live;
            if mask == 0 {
                continue;
            }
            let Some(&end) = kernel.block_end.get(first as usize) else {
                for i in Lanes(mask) {
                    traps[i] = Some((first, Trap::InvalidPc));
                }
                live &= below_lowest(mask);
                continue;
            };
            // Lanes that can pay for the whole block do so now; the rest pay as they go.
            let cost = u64::from(end - first) + 1;
            let mut short: Mask = 0;
            for i in Lanes(mask) {
                if lane_fuel[i] >= cost {
                    lane_fuel[i] -= cost;
                } else {
                    short |= 1 << i;
                }
            }
            for ix in first..=end {
                if short != 0 {
                    for i in Lanes(short & mask) {
                        if lane_fuel[i] == 0 {
                            traps[i] = Some((ix, Trap::FuelExceeded));
                            live &= below_lowest(1 << i);
                            short &= !(1 << i);
                        } else {
                            lane_fuel[i] -= 1;
                        }
                    }
                }
                mask &= live;
                if mask == 0 {
                    break;
                }
                let op = instructions[ix as usize].op();
                match *op {
                    KernelOp::Br {
                        cond,
                        if_true,
                        if_false,
                    } => {
                        let cond = bool::read(banks, cond);
                        let mut taken: Mask = 0;
                        for i in Lanes(mask) {
                            taken |= Mask::from(cond[i]) << i;
                        }
                        let (yes, no) = (mask & taken, mask & !taken);
                        transfer(kernel, banks, if_true, yes);
                        transfer(kernel, banks, if_false, no);
                        wait(pending, if_true.target, yes);
                        wait(pending, if_false.target, no);
                    }
                    KernelOp::Jmp { edge } => {
                        transfer(kernel, banks, edge, mask);
                        wait(pending, edge.target, mask);
                    }
                    KernelOp::Ret { values } => {
                        store_outputs(kernel, banks, values, outputs, start, mask);
                    }
                    KernelOp::Trap { code } => {
                        for i in Lanes(mask) {
                            traps[i] = Some((ix, Trap::TrapCode(code)));
                        }
                        live &= below_lowest(mask);
                    }
                    _ => {
                        let mut step = Step {
                            banks,
                            traps,
                            ix,
                            mask,
                        };
                        exec(&mut step, op);
                        let trapped = mask & !step.mask;
                        if trapped != 0 {
                            live &= below_lowest(trapped);
                        }
                        mask = step.mask & live;
                    }
                }
            }
        }

        if let Some((lane, (ix, trap))) = traps
            .iter()
            .enumerate()
            .find_map(|(lane, trap)| trap.clone().map(|t| (lane, t)))
        {
            let instruction = instructions.get(ix as usize);
            return Err(KernelRunError::Trap(KernelTrap {
                row: start + lane,
                pc: instruction.map_or(Pc(0), |i| i.pc()),
                span_id: instruction.and_then(|i| i.span_id()),
                trap,
            }));
        }
    }
    Ok(())
}
