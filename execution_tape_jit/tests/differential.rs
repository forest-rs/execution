// Copyright 2026 the Execution Tape Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Compiled kernels against the batched interpreter: every row must compute what
//! [`Kernel::run`] computes, which its own tests hold to what a run of the interpreter computes.

use std::sync::OnceLock;

use execution_tape::asm::{Asm, FunctionSig, ProgramBuilder, Reg};
use execution_tape::disasm::disassemble_verified;
use execution_tape::kernel::{
    Column, ColumnMut, Kernel, KernelRunError, KernelScratch, Scalar, ScalarType,
};
use execution_tape::program::{SpanId, ValueType};
use execution_tape::value::FuncId;
use execution_tape::verifier::VerifiedProgram;
use execution_tape_jit::{CompileError, CompiledKernel, InputKind, Jit};

const BOOL: ValueType = ValueType::Bool;
const I32: ValueType = ValueType::I32;
const U32: ValueType = ValueType::U32;
const I64: ValueType = ValueType::I64;
const U64: ValueType = ValueType::U64;
const F32: ValueType = ValueType::F32;
const F64: ValueType = ValueType::F64;

const BODY: SpanId = SpanId::new(11);
const RETURN: SpanId = SpanId::new(12);
const DIVIDE: SpanId = SpanId::new(13);

/// One function of `args` returning `rets`, whose body `emit` writes before `ret`.
fn function(
    args: &[ValueType],
    rets: &[ValueType],
    emit: impl FnOnce(&mut Asm, &[Reg], &[Reg]),
) -> VerifiedProgram {
    let mut builder = ProgramBuilder::new();
    let f = builder
        .declare_function(FunctionSig {
            arg_types: args.to_vec(),
            ret_types: rets.to_vec(),
        })
        .unwrap();
    let mut asm = builder.function_asm(f).unwrap();
    let params: Vec<Reg> = (1..=args.len())
        .map(|i| Reg(u32::try_from(i).unwrap()))
        .collect();
    let results: Vec<Reg> = rets.iter().map(|&ty| asm.alloc_register(ty)).collect();
    // Distinct spans for the body and the return, so traps report which they came from.
    asm.span(BODY);
    emit(&mut asm, &params, &results);
    asm.span(RETURN);
    asm.ret(Reg::EFFECT, &results);
    builder.define_function(f, asm).unwrap();
    builder.build_verified().unwrap()
}

/// Owned column storage.
enum Owned {
    Bool(Vec<bool>),
    I32(Vec<i32>),
    U32(Vec<u32>),
    I64(Vec<i64>),
    U64(Vec<u64>),
    F32(Vec<f32>),
    F64(Vec<f64>),
}

impl Owned {
    fn zeroed(ty: ScalarType, rows: usize) -> Self {
        match ty {
            ScalarType::Bool => Self::Bool(vec![false; rows]),
            ScalarType::I32 => Self::I32(vec![0; rows]),
            ScalarType::U32 => Self::U32(vec![0; rows]),
            ScalarType::I64 => Self::I64(vec![0; rows]),
            ScalarType::U64 => Self::U64(vec![0; rows]),
            ScalarType::F32 => Self::F32(vec![0.0; rows]),
            ScalarType::F64 => Self::F64(vec![0.0; rows]),
        }
    }

    fn from_values(ty: ScalarType, values: impl Iterator<Item = Scalar>) -> Self {
        let mut column = Self::zeroed(ty, 0);
        for value in values {
            match (&mut column, value) {
                (Self::Bool(c), Scalar::Bool(v)) => c.push(v),
                (Self::I32(c), Scalar::I32(v)) => c.push(v),
                (Self::U32(c), Scalar::U32(v)) => c.push(v),
                (Self::I64(c), Scalar::I64(v)) => c.push(v),
                (Self::U64(c), Scalar::U64(v)) => c.push(v),
                (Self::F32(c), Scalar::F32(v)) => c.push(v),
                (Self::F64(c), Scalar::F64(v)) => c.push(v),
                _ => panic!("value of another type"),
            }
        }
        column
    }

    fn column(&self) -> Column<'_> {
        match self {
            Self::Bool(c) => Column::Bool(c),
            Self::I32(c) => Column::I32(c),
            Self::U32(c) => Column::U32(c),
            Self::I64(c) => Column::I64(c),
            Self::U64(c) => Column::U64(c),
            Self::F32(c) => Column::F32(c),
            Self::F64(c) => Column::F64(c),
        }
    }

    fn column_mut(&mut self) -> ColumnMut<'_> {
        match self {
            Self::Bool(c) => ColumnMut::Bool(c),
            Self::I32(c) => ColumnMut::I32(c),
            Self::U32(c) => ColumnMut::U32(c),
            Self::I64(c) => ColumnMut::I64(c),
            Self::U64(c) => ColumnMut::U64(c),
            Self::F32(c) => ColumnMut::F32(c),
            Self::F64(c) => ColumnMut::F64(c),
        }
    }

    fn get(&self, row: usize) -> Scalar {
        match self {
            Self::Bool(c) => Scalar::Bool(c[row]),
            Self::I32(c) => Scalar::I32(c[row]),
            Self::U32(c) => Scalar::U32(c[row]),
            Self::I64(c) => Scalar::I64(c[row]),
            Self::U64(c) => Scalar::U64(c[row]),
            Self::F32(c) => Scalar::F32(c[row]),
            Self::F64(c) => Scalar::F64(c[row]),
        }
    }
}

/// A trap as `(row, pc, span, trap)`.
type RowTrap = (usize, u32, Option<u64>, String);

/// Runs `rows` as columns through `run`, returning every row's results or the trap.
fn columns(
    kernel: &Kernel,
    rows: &[Vec<Scalar>],
    run: impl FnOnce(&[Column<'_>], &mut [ColumnMut<'_>]) -> Result<(), KernelRunError>,
) -> Result<Vec<Vec<Scalar>>, RowTrap> {
    columns_with(kernel, rows, &[], run)
}

/// As [`columns`], passing input `i` as a uniform of row 0's value where `uniform[i]`.
fn columns_with(
    kernel: &Kernel,
    rows: &[Vec<Scalar>],
    uniform: &[bool],
    run: impl FnOnce(&[Column<'_>], &mut [ColumnMut<'_>]) -> Result<(), KernelRunError>,
) -> Result<Vec<Vec<Scalar>>, RowTrap> {
    let inputs: Vec<Owned> = kernel
        .params()
        .iter()
        .enumerate()
        .map(|(i, slot)| Owned::from_values(slot.ty(), rows.iter().map(|row| row[i])))
        .collect();
    let mut outputs: Vec<Owned> = kernel
        .result_types()
        .iter()
        .map(|&ty| Owned::zeroed(ty, rows.len()))
        .collect();
    let columns: Vec<Column<'_>> = inputs
        .iter()
        .enumerate()
        .map(|(i, owned)| {
            if uniform.get(i).copied().unwrap_or(false) {
                Column::Uniform(rows[0][i])
            } else {
                owned.column()
            }
        })
        .collect();
    let mut columns_mut: Vec<ColumnMut<'_>> = outputs.iter_mut().map(Owned::column_mut).collect();
    match run(&columns, &mut columns_mut) {
        Ok(()) => {}
        Err(KernelRunError::Trap(trap)) => {
            return Err((
                trap.row,
                trap.pc.0,
                trap.span_id.map(|s| s.0.get()),
                format!("{:?}", trap.trap),
            ));
        }
        Err(other) => panic!("{other}"),
    }
    drop(columns_mut);
    Ok((0..rows.len())
        .map(|row| outputs.iter().map(|column| column.get(row)).collect())
        .collect())
}

/// One compiler for every test, shared across the test threads.
fn jit() -> &'static Jit {
    static JIT: OnceLock<Jit> = OnceLock::new();
    JIT.get_or_init(|| Jit::new().unwrap())
}

fn compile(program: &VerifiedProgram) -> (Kernel, CompiledKernel) {
    let kernel = Kernel::new(program, FuncId(0)).unwrap();
    let compiled = jit().compile(kernel.clone()).unwrap();
    (kernel, compiled)
}

/// How float results must agree.
#[derive(Copy, Clone, Debug)]
enum Nans {
    /// Every bit: for operations that only move bits or change a sign bit.
    Exact,
    /// Every bit of a result that is not NaN, and NaN-ness: the sign and payload of an
    /// arithmetic NaN are unspecified.
    Any,
}

/// Checks that the compiled kernel computes what the batched interpreter computes, at `fuel`:
/// the same results for every row, as [`Nans::Any`] compares them, or the same first trapping
/// row and trap.
fn check(program: &VerifiedProgram, rows: &[Vec<Scalar>], fuel: u64, what: &str) {
    let (kernel, compiled) = compile(program);
    check_compiled(&kernel, &compiled, rows, fuel, Nans::Any, what);
}

/// As [`check`], comparing every bit of every result.
fn check_bits(program: &VerifiedProgram, rows: &[Vec<Scalar>], fuel: u64, what: &str) {
    let (kernel, compiled) = compile(program);
    check_compiled(&kernel, &compiled, rows, fuel, Nans::Exact, what);
}

/// As [`check`], and when a row traps, also every row alone: each row that traps must trap
/// the same way, and the rows that return, run together, must return the same results.
fn check_compiled(
    kernel: &Kernel,
    compiled: &CompiledKernel,
    rows: &[Vec<Scalar>],
    fuel: u64,
    nans: Nans,
    what: &str,
) {
    let mut scratch = KernelScratch::new();
    let run = |rows: &[Vec<Scalar>], scratch: &mut KernelScratch| {
        let expected = columns(kernel, rows, |i, o| kernel.run(i, o, fuel, scratch));
        let actual = columns(kernel, rows, |i, o| compiled.run(i, o, fuel, scratch));
        (erase_nans(actual, nans), erase_nans(expected, nans))
    };
    let (actual, expected) = run(rows, &mut scratch);
    match (&actual, &expected) {
        (Ok(actual), Ok(expected)) => {
            for (row, (actual, expected)) in actual.iter().zip(expected).enumerate() {
                assert_eq!(actual, expected, "{what}: row {row} of {:?}", rows[row]);
            }
        }
        (Err(actual), Err(expected)) => {
            assert_eq!(actual, expected, "{what}: trap");
            let mut ok = Vec::new();
            for row in rows {
                let (actual, expected) = run(std::slice::from_ref(row), &mut scratch);
                assert_eq!(actual, expected, "{what}: {row:?} alone");
                if expected.is_ok() {
                    ok.push(row.clone());
                }
            }
            if !ok.is_empty() {
                check_compiled(kernel, compiled, &ok, fuel, nans, what);
            }
        }
        _ => panic!("{what}: compiled {actual:?} but interpreted {expected:?}"),
    }
}

/// `result` with every NaN replaced by the same NaN, under [`Nans::Any`].
fn erase_nans(
    mut result: Result<Vec<Vec<Scalar>>, RowTrap>,
    nans: Nans,
) -> Result<Vec<Vec<Scalar>>, RowTrap> {
    if let (Nans::Any, Ok(rows)) = (nans, &mut result) {
        for value in rows.iter_mut().flatten() {
            match value {
                Scalar::F32(x) if x.is_nan() => *x = f32::NAN,
                Scalar::F64(x) if x.is_nan() => *x = f64::NAN,
                _ => {}
            }
        }
    }
    result
}

fn samples(ty: ValueType) -> Vec<Scalar> {
    match ty {
        BOOL => vec![Scalar::Bool(false), Scalar::Bool(true)],
        I32 => [
            0,
            1,
            -1,
            2,
            7,
            -7,
            31,
            32,
            33,
            100,
            i32::MIN,
            i32::MAX,
            i32::MIN + 1,
        ]
        .map(Scalar::I32)
        .to_vec(),
        U32 => [
            0,
            1,
            2,
            7,
            31,
            32,
            33,
            100,
            0x8000_0000,
            u32::MAX,
            u32::MAX - 1,
        ]
        .map(Scalar::U32)
        .to_vec(),
        I64 => [
            0,
            1,
            -1,
            7,
            -7,
            63,
            64,
            65,
            i64::from(i32::MAX) + 1,
            i64::from(i32::MIN) - 1,
            i64::from(u32::MAX),
            i64::MIN,
            i64::MAX,
        ]
        .map(Scalar::I64)
        .to_vec(),
        U64 => [
            0,
            1,
            7,
            63,
            64,
            65,
            u64::from(u32::MAX),
            u64::from(u32::MAX) + 1,
            1 << 63,
            u64::MAX,
            (1 << 53) + 1,
            // With the top bit set, halfway between two floats, and just above halfway.
            0x8000_0080_0000_0000,
            0x8000_0080_0000_0001,
            0x8000_0000_0000_0400,
            0x8000_0000_0000_0401,
            0xFFFF_FF7F_FFFF_FFFF,
        ]
        .map(Scalar::U64)
        .to_vec(),
        F32 => [
            0.0,
            -0.0,
            1.0,
            -1.0,
            0.5,
            2.5,
            -2.5,
            0.1,
            3.0e9,
            -3.0e9,
            2_147_483_520.0,
            -2_147_483_648.0,
            4_294_967_040.0,
            1.0e-40,
            f32::MAX,
            f32::MIN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            f32::NAN,
            -f32::NAN,
            f32::from_bits(0x7F80_0001),
            f32::from_bits(0xFFC1_2345),
        ]
        .map(Scalar::F32)
        .to_vec(),
        F64 => [
            0.0,
            -0.0,
            1.0,
            -1.0,
            0.5,
            2.5,
            -2.5,
            0.1,
            3.0e9,
            -3.0e9,
            2_147_483_647.5,
            -2_147_483_648.5,
            -2_147_483_649.0,
            4_294_967_295.5,
            1.0e19,
            -1.0e19,
            9_223_372_036_854_775_808.0,
            -9_223_372_036_854_775_808.0,
            -9_223_372_036_854_777_856.0,
            18_446_744_073_709_551_616.0,
            1.0e-310,
            f64::MAX,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NAN,
            -f64::NAN,
            f64::from_bits(0x7FF0_0000_0000_0001),
            f64::from_bits(0xFFF8_1234_5678_9ABC),
        ]
        .map(Scalar::F64)
        .to_vec(),
        other => panic!("no samples for {other:?}"),
    }
}

/// Every combination of the argument types' samples.
fn grid(args: &[ValueType]) -> Vec<Vec<Scalar>> {
    let mut rows = vec![Vec::new()];
    for &ty in args {
        let values = samples(ty);
        rows = rows
            .into_iter()
            .flat_map(|row| {
                values.iter().map(move |value| {
                    let mut row = row.clone();
                    row.push(*value);
                    row
                })
            })
            .collect();
    }
    rows
}

type Emit = fn(&mut Asm, &[Reg], &[Reg]);

macro_rules! cases {
    ($($kind:ident $name:ident ($($arg:ident),*) -> ($($ret:ident),*);)*) => {
        [$((stringify!($name), &[$($arg),*][..], &[$($ret),*][..], cases!(@emit $kind $name))),*]
    };
    (@emit unary $name:ident) => { (|a: &mut Asm, x: &[Reg], r: &[Reg]| { a.$name(r[0], x[0]); }) as Emit };
    (@emit binary $name:ident) => { (|a: &mut Asm, x: &[Reg], r: &[Reg]| { a.$name(r[0], x[0], x[1]); }) as Emit };
    (@emit ternary $name:ident) => { (|a: &mut Asm, x: &[Reg], r: &[Reg]| { a.$name(r[0], x[0], x[1], x[2]); }) as Emit };
    (@emit flagged $name:ident) => { (|a: &mut Asm, x: &[Reg], r: &[Reg]| { a.$name(r[0], r[1], x[0]); }) as Emit };
    (@emit flagged2 $name:ident) => { (|a: &mut Asm, x: &[Reg], r: &[Reg]| { a.$name(r[0], r[1], x[0], x[1]); }) as Emit };
}

#[test]
fn every_scalar_instruction_matches_the_interpreter() {
    let cases = cases! {
        binary f64_add(F64, F64) -> (F64);
        binary f64_sub(F64, F64) -> (F64);
        binary f64_mul(F64, F64) -> (F64);
        binary f64_div(F64, F64) -> (F64);
        binary f64_rem(F64, F64) -> (F64);
        binary f64_min(F64, F64) -> (F64);
        binary f64_max(F64, F64) -> (F64);
        binary f64_min_num(F64, F64) -> (F64);
        binary f64_max_num(F64, F64) -> (F64);
        binary f64_copysign(F64, F64) -> (F64);
        binary f64_pow(F64, F64) -> (F64);
        binary f64_atan2(F64, F64) -> (F64);
        unary f64_neg(F64) -> (F64);
        unary f64_abs(F64) -> (F64);
        unary f64_floor(F64) -> (F64);
        unary f64_ceil(F64) -> (F64);
        unary f64_trunc(F64) -> (F64);
        unary f64_nearest(F64) -> (F64);
        unary f64_round_half_away(F64) -> (F64);
        unary f64_sqrt(F64) -> (F64);
        unary f64_exp(F64) -> (F64);
        unary f64_ln(F64) -> (F64);
        unary f64_sin(F64) -> (F64);
        unary f64_cos(F64) -> (F64);
        ternary f64_clamp(F64, F64, F64) -> (F64);
        binary f64_eq(F64, F64) -> (BOOL);
        binary f64_ne(F64, F64) -> (BOOL);
        binary f64_lt(F64, F64) -> (BOOL);
        binary f64_gt(F64, F64) -> (BOOL);
        binary f64_le(F64, F64) -> (BOOL);
        binary f64_ge(F64, F64) -> (BOOL);

        binary f32_add(F32, F32) -> (F32);
        binary f32_sub(F32, F32) -> (F32);
        binary f32_mul(F32, F32) -> (F32);
        binary f32_div(F32, F32) -> (F32);
        binary f32_rem(F32, F32) -> (F32);
        binary f32_min(F32, F32) -> (F32);
        binary f32_max(F32, F32) -> (F32);
        binary f32_min_num(F32, F32) -> (F32);
        binary f32_max_num(F32, F32) -> (F32);
        binary f32_copysign(F32, F32) -> (F32);
        binary f32_pow(F32, F32) -> (F32);
        binary f32_atan2(F32, F32) -> (F32);
        unary f32_neg(F32) -> (F32);
        unary f32_abs(F32) -> (F32);
        unary f32_floor(F32) -> (F32);
        unary f32_ceil(F32) -> (F32);
        unary f32_trunc(F32) -> (F32);
        unary f32_nearest(F32) -> (F32);
        unary f32_round_half_away(F32) -> (F32);
        unary f32_sqrt(F32) -> (F32);
        unary f32_exp(F32) -> (F32);
        unary f32_ln(F32) -> (F32);
        unary f32_sin(F32) -> (F32);
        unary f32_cos(F32) -> (F32);
        ternary f32_clamp(F32, F32, F32) -> (F32);
        binary f32_eq(F32, F32) -> (BOOL);
        binary f32_ne(F32, F32) -> (BOOL);
        binary f32_lt(F32, F32) -> (BOOL);
        binary f32_gt(F32, F32) -> (BOOL);
        binary f32_le(F32, F32) -> (BOOL);
        binary f32_ge(F32, F32) -> (BOOL);

        binary i64_add(I64, I64) -> (I64);
        binary i64_sub(I64, I64) -> (I64);
        binary i64_mul(I64, I64) -> (I64);
        binary i64_div(I64, I64) -> (I64);
        binary i64_rem(I64, I64) -> (I64);
        binary i64_and(I64, I64) -> (I64);
        binary i64_or(I64, I64) -> (I64);
        binary i64_xor(I64, I64) -> (I64);
        binary i64_shl(I64, I64) -> (I64);
        binary i64_shr(I64, I64) -> (I64);
        flagged2 i64_add_ovf(I64, I64) -> (I64, BOOL);
        flagged2 i64_sub_ovf(I64, I64) -> (I64, BOOL);
        flagged2 i64_mul_ovf(I64, I64) -> (I64, BOOL);
        binary i64_eq(I64, I64) -> (BOOL);
        binary i64_lt(I64, I64) -> (BOOL);
        binary i64_gt(I64, I64) -> (BOOL);
        binary i64_le(I64, I64) -> (BOOL);
        binary i64_ge(I64, I64) -> (BOOL);

        binary u64_add(U64, U64) -> (U64);
        binary u64_sub(U64, U64) -> (U64);
        binary u64_mul(U64, U64) -> (U64);
        binary u64_div(U64, U64) -> (U64);
        binary u64_rem(U64, U64) -> (U64);
        binary u64_and(U64, U64) -> (U64);
        binary u64_or(U64, U64) -> (U64);
        binary u64_xor(U64, U64) -> (U64);
        binary u64_shl(U64, U64) -> (U64);
        binary u64_shr(U64, U64) -> (U64);
        binary u64_rotl(U64, U64) -> (U64);
        binary u64_rotr(U64, U64) -> (U64);
        unary u64_clz(U64) -> (U64);
        unary u64_ctz(U64) -> (U64);
        unary u64_popcnt(U64) -> (U64);
        flagged2 u64_add_ovf(U64, U64) -> (U64, BOOL);
        flagged2 u64_sub_ovf(U64, U64) -> (U64, BOOL);
        flagged2 u64_mul_ovf(U64, U64) -> (U64, BOOL);
        binary u64_eq(U64, U64) -> (BOOL);
        binary u64_lt(U64, U64) -> (BOOL);
        binary u64_gt(U64, U64) -> (BOOL);
        binary u64_le(U64, U64) -> (BOOL);
        binary u64_ge(U64, U64) -> (BOOL);

        binary i32_add(I32, I32) -> (I32);
        binary i32_sub(I32, I32) -> (I32);
        binary i32_mul(I32, I32) -> (I32);
        binary i32_div(I32, I32) -> (I32);
        binary i32_rem(I32, I32) -> (I32);
        binary i32_and(I32, I32) -> (I32);
        binary i32_or(I32, I32) -> (I32);
        binary i32_xor(I32, I32) -> (I32);
        binary i32_shl(I32, I32) -> (I32);
        binary i32_shr(I32, I32) -> (I32);
        flagged2 i32_add_ovf(I32, I32) -> (I32, BOOL);
        flagged2 i32_sub_ovf(I32, I32) -> (I32, BOOL);
        flagged2 i32_mul_ovf(I32, I32) -> (I32, BOOL);
        binary i32_eq(I32, I32) -> (BOOL);
        binary i32_lt(I32, I32) -> (BOOL);
        binary i32_gt(I32, I32) -> (BOOL);
        binary i32_le(I32, I32) -> (BOOL);
        binary i32_ge(I32, I32) -> (BOOL);

        binary u32_add(U32, U32) -> (U32);
        binary u32_sub(U32, U32) -> (U32);
        binary u32_mul(U32, U32) -> (U32);
        binary u32_div(U32, U32) -> (U32);
        binary u32_rem(U32, U32) -> (U32);
        binary u32_and(U32, U32) -> (U32);
        binary u32_or(U32, U32) -> (U32);
        binary u32_xor(U32, U32) -> (U32);
        binary u32_shl(U32, U32) -> (U32);
        binary u32_shr(U32, U32) -> (U32);
        binary u32_rotl(U32, U32) -> (U32);
        binary u32_rotr(U32, U32) -> (U32);
        unary u32_clz(U32) -> (U32);
        unary u32_ctz(U32) -> (U32);
        unary u32_popcnt(U32) -> (U32);
        flagged2 u32_add_ovf(U32, U32) -> (U32, BOOL);
        flagged2 u32_sub_ovf(U32, U32) -> (U32, BOOL);
        flagged2 u32_mul_ovf(U32, U32) -> (U32, BOOL);
        binary u32_eq(U32, U32) -> (BOOL);
        binary u32_lt(U32, U32) -> (BOOL);
        binary u32_gt(U32, U32) -> (BOOL);
        binary u32_le(U32, U32) -> (BOOL);
        binary u32_ge(U32, U32) -> (BOOL);

        unary bool_not(BOOL) -> (BOOL);
        binary bool_and(BOOL, BOOL) -> (BOOL);
        binary bool_or(BOOL, BOOL) -> (BOOL);
        binary bool_xor(BOOL, BOOL) -> (BOOL);

        unary i32_to_i64(I32) -> (I64);
        unary i64_to_i32(I64) -> (I32);
        unary i64_to_i32_wrap(I64) -> (I32);
        unary u32_to_u64(U32) -> (U64);
        unary u64_to_u32(U64) -> (U32);
        unary u64_to_u32_wrap(U64) -> (U32);
        unary u32_to_i64(U32) -> (I64);
        unary i32_to_u32(I32) -> (U32);
        unary u32_to_i32(U32) -> (I32);
        unary i32_to_u32_wrap(I32) -> (U32);
        unary u32_to_i32_wrap(U32) -> (I32);
        unary i64_to_u64_wrap(I64) -> (U64);
        unary u64_to_i64_wrap(U64) -> (I64);
        unary u64_to_i64(U64) -> (I64);
        unary i64_to_u64(I64) -> (U64);
        unary f32_to_f64(F32) -> (F64);
        unary f64_to_f32(F64) -> (F32);
        unary f32_to_bits(F32) -> (U32);
        unary f32_from_bits(U32) -> (F32);
        unary f64_to_bits(F64) -> (U64);
        unary f64_from_bits(U64) -> (F64);
        unary f32_to_i32(F32) -> (I32);
        unary f32_to_u32(F32) -> (U32);
        unary f32_to_i32_sat(F32) -> (I32);
        unary f32_to_u32_sat(F32) -> (U32);
        unary f64_to_i32(F64) -> (I32);
        unary f64_to_u32(F64) -> (U32);
        unary f64_to_i32_sat(F64) -> (I32);
        unary f64_to_u32_sat(F64) -> (U32);
        unary f64_to_i64(F64) -> (I64);
        unary f64_to_u64(F64) -> (U64);
        unary f64_to_i64_sat(F64) -> (I64);
        unary f64_to_u64_sat(F64) -> (U64);
        unary i32_to_f32(I32) -> (F32);
        unary u32_to_f32(U32) -> (F32);
        unary i64_to_f32(I64) -> (F32);
        unary u64_to_f32(U64) -> (F32);
        unary i32_to_f64(I32) -> (F64);
        unary u32_to_f64(U32) -> (F64);
        unary i64_to_f64(I64) -> (F64);
        unary u64_to_f64(U64) -> (F64);
        flagged i64_to_i32_ovf(I64) -> (I32, BOOL);
        flagged i64_to_u32_ovf(I64) -> (U32, BOOL);
        flagged u64_to_u32_ovf(U64) -> (U32, BOOL);
        flagged i32_to_u32_ovf(I32) -> (U32, BOOL);
        flagged u32_to_i32_ovf(U32) -> (I32, BOOL);
        flagged i64_to_u64_ovf(I64) -> (U64, BOOL);
        flagged u64_to_i64_ovf(U64) -> (I64, BOOL);
        flagged f32_to_i32_exact(F32) -> (I32, BOOL);
        flagged f32_to_u32_exact(F32) -> (U32, BOOL);
        flagged f64_to_i32_exact(F64) -> (I32, BOOL);
        flagged f64_to_u32_exact(F64) -> (U32, BOOL);
        flagged f64_to_i64_exact(F64) -> (I64, BOOL);
        flagged f64_to_u64_exact(F64) -> (U64, BOOL);
    };
    // Operations that only move bits or change a sign bit keep every bit of a NaN; arithmetic
    // only keeps NaN-ness.
    let moves_bits = |name: &str| {
        ["_neg", "_abs", "_copysign", "_to_bits", "_from_bits"]
            .iter()
            .any(|suffix| name.ends_with(suffix))
    };
    for (name, args, rets, emit) in cases {
        let program = function(args, rets, emit);
        if moves_bits(name) {
            check_bits(&program, &grid(args), 100, name);
        } else {
            check(&program, &grid(args), 100, name);
        }
    }
}

#[test]
fn moves_constants_and_selects_match_the_interpreter() {
    for ty in [BOOL, I32, U32, I64, U64, F32, F64] {
        let program = function(&[BOOL, ty, ty], &[ty, ty], |a, x, r| {
            a.select(r[0], x[0], x[1], x[2]).mov(r[1], x[2]);
        });
        check_bits(&program, &grid(&[BOOL, ty, ty]), 100, "select and mov");
    }
    let program = function(&[], &[BOOL, I32, U32, I64, U64, F32, F64], |a, _, r| {
        a.const_bool(r[0], true)
            .const_i32(r[1], -3)
            .const_u32(r[2], 3)
            .const_i64(r[3], i64::MIN)
            .const_u64(r[4], u64::MAX)
            .const_f32(r[5], -0.0)
            .const_f64(r[6], f64::NAN);
    });
    check_bits(&program, &[vec![], vec![]], 100, "constants");
}

/// `count(n, step) -> (sum, steps)`: a loop that runs `n` times, with a block argument, and
/// divides by `step` on its way out.
fn counting_loop() -> VerifiedProgram {
    function(&[I32, I32], &[I32, I32], |a, x, r| {
        let (n, step) = (x[0], x[1]);
        let i = a.alloc_register(I32);
        let one = a.alloc_register(I32);
        let more = a.alloc_register(BOOL);
        a.const_i32(r[0], 0).const_i32(i, 0).const_i32(one, 1);
        let top = a.block(&[r[0]]);
        let done = a.label();
        a.jmp(top.with_args(&[r[0]]));
        a.place(top).unwrap();
        a.i32_lt(more, i, n);
        let body = a.label();
        a.br(more, body, done);
        a.place(body).unwrap();
        let next = a.alloc_register(I32);
        a.i32_add(next, r[0], i).i32_add(i, i, one);
        a.jmp(top.with_args(&[next]));
        a.place(done).unwrap();
        a.span(DIVIDE).i32_div(r[1], r[0], step);
    })
}

fn counting_rows(rows: usize) -> Vec<Vec<Scalar>> {
    (0..rows)
        .map(|row| {
            let n = i32::try_from(row * 7 % 23).unwrap();
            // Every eleventh row divides by zero.
            let step = if row % 11 == 10 {
                0
            } else {
                1 + i32::try_from(row % 3).unwrap()
            };
            vec![Scalar::I32(n), Scalar::I32(step)]
        })
        .collect()
}

#[test]
fn loops_and_traps_match_the_interpreter() {
    let program = counting_loop();
    let rows = counting_rows(150);
    check(&program, &rows, 10_000, "loop");
    let no_traps: Vec<Vec<Scalar>> = rows
        .iter()
        .filter(|row| row[1] != Scalar::I32(0))
        .cloned()
        .collect();
    check(&program, &no_traps, 10_000, "loop without traps");
}

#[test]
fn every_fuel_budget_traps_where_the_interpreter_does() {
    let (kernel, compiled) = compile(&counting_loop());
    let rows: Vec<Vec<Scalar>> = counting_rows(70)
        .into_iter()
        .filter(|row| row[1] != Scalar::I32(0))
        .collect();
    // The longest row runs 4 + 22 * 6 + 4 instructions; go past it.
    for fuel in 0..150 {
        check_compiled(
            &kernel,
            &compiled,
            &rows,
            fuel,
            Nans::Any,
            &format!("fuel {fuel}"),
        );
    }
}

#[test]
fn trap_instructions_report_their_code() {
    let program = function(&[BOOL], &[I32], |a, x, r| {
        let fail = a.label();
        let ok = a.label();
        a.br(x[0], fail, ok);
        a.place(fail).unwrap();
        a.trap(7);
        a.place(ok).unwrap();
        a.const_i32(r[0], 1);
    });
    let rows = [false, true, false].map(|b| vec![Scalar::Bool(b)]);
    check(&program, &rows, 100, "trap");
}

#[test]
fn uniform_columns_feed_every_row() {
    let program = function(&[F32, I64, BOOL], &[F64], |a, x, r| {
        let wide = a.alloc_register(F64);
        let n = a.alloc_register(F64);
        a.f32_to_f64(wide, x[0])
            .i64_to_f64(n, x[1])
            .f64_mul(r[0], wide, n)
            .select(r[0], x[2], r[0], wide);
    });
    let (_, compiled) = compile(&program);
    let xs: Vec<f32> = (0..100_u8).map(f32::from).collect();
    let mut ys = vec![0.0; 100];
    compiled
        .run(
            &[
                Column::F32(&xs),
                Column::Uniform(Scalar::I64(-3)),
                Column::Uniform(Scalar::Bool(true)),
            ],
            &mut [ColumnMut::F64(&mut ys)],
            10,
            &mut KernelScratch::new(),
        )
        .unwrap();
    assert!(
        xs.iter().zip(&ys).all(|(x, y)| f64::from(*x) * -3.0 == *y),
        "{ys:?}"
    );
}

#[test]
fn columns_must_fit_the_kernel() {
    let program = function(&[F32, F32], &[F32], |a, x, r| {
        a.f32_add(r[0], x[0], x[1]);
    });
    let (_, compiled) = compile(&program);
    let mut scratch = KernelScratch::new();
    let (two, three) = ([0.0_f32; 2], [0.0_f32; 3]);
    let mut out = [0.0_f32; 2];
    let error = compiled
        .run(
            &[Column::F32(&two), Column::F32(&three)],
            &mut [ColumnMut::F32(&mut out)],
            10,
            &mut scratch,
        )
        .unwrap_err();
    assert!(
        matches!(
            error,
            KernelRunError::RowCount {
                expected: 2,
                actual: 3,
                ..
            }
        ),
        "{error:?}"
    );
}

#[test]
fn many_rows_match_the_interpreter() {
    // Enough rows to cross many of the batched interpreter's 64-row chunks: without traps, and
    // then with fuel that only the longer loops run out of.
    let program = counting_loop();
    let rows: Vec<Vec<Scalar>> = counting_rows(1000)
        .into_iter()
        .map(|mut row| {
            if row[1] == Scalar::I32(0) {
                row[1] = Scalar::I32(5);
            }
            row
        })
        .collect();
    check(&program, &rows, 10_000, "many rows");
    check(&program, &rows, 40, "short fuel");
}

/// `f(spin, d) -> 1 / d`, or a loop forever when `spin`. The division comes first.
fn spin_or_divide() -> VerifiedProgram {
    function(&[BOOL, I32], &[I32], |a, x, r| {
        let spin = a.label();
        let divide = a.label();
        let done = a.label();
        a.br(x[0], spin, divide);
        a.place(divide).unwrap();
        a.const_i32(r[0], 1).span(DIVIDE).i32_div(r[0], r[0], x[1]);
        a.span(BODY).jmp(done);
        a.place(spin).unwrap();
        a.jmp(spin);
        a.place(done).unwrap();
    })
}

#[test]
fn a_trap_stops_the_rows_above_it() {
    // Row 70 divides by zero and every row above it loops forever: with unlimited fuel, only
    // reporting row 70's trap without running the rows above it lets the run finish.
    let (_, compiled) = compile(&spin_or_divide());
    let spin: Vec<bool> = (0..128).map(|row| row > 70).collect();
    let d: Vec<i32> = (0..128).map(|row| i32::from(row != 70)).collect();
    let mut out = vec![0; 128];
    let error = compiled
        .run(
            &[Column::Bool(&spin), Column::I32(&d)],
            &mut [ColumnMut::I32(&mut out)],
            u64::MAX,
            &mut KernelScratch::new(),
        )
        .unwrap_err();
    let KernelRunError::Trap(trap) = error else {
        panic!("{error:?}");
    };
    assert_eq!((trap.row, trap.span_id), (70, Some(DIVIDE)), "{trap:?}");
    assert!(out[..70].iter().all(|&v| v == 1), "{out:?}");
}

#[test]
fn kernels_with_many_live_values_run() {
    // Thousands of values live at once spill to a frame of several pages, which the compiled
    // code probes page by page on entry. Each value is a helper call's result, which the
    // optimizer cannot move to its use, so every one stays live until the sum.
    const VALUES: u32 = 2_000;
    let program = function(&[F64], &[F64], |a, x, r| {
        let values: Vec<Reg> = (0..VALUES)
            .map(|i| {
                let (angle, value) = (a.alloc_register(F64), a.alloc_register(F64));
                a.const_f64(angle, f64::from(i))
                    .f64_add(angle, angle, x[0])
                    .f64_sin(value, angle);
                value
            })
            .collect();
        a.const_f64(r[0], 0.0);
        for &value in values.iter().rev() {
            a.f64_add(r[0], r[0], value);
        }
    });
    check(&program, &grid(&[F64]), 100_000, "many live values");
}

#[test]
fn compiled_kernels_run_on_many_threads_at_once() {
    fn shared<T: Send + Sync>(_: &T) {}
    let (kernel, compiled) = compile(&counting_loop());
    shared(jit());
    shared(&compiled);
    let rows = counting_rows(500);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| check_compiled(&kernel, &compiled, &rows, 10_000, Nans::Any, "threads"));
        }
    });
}

#[test]
fn listings_show_each_stage_marked_with_pcs() {
    let (_, plain) = compile(&counting_loop());
    assert!(
        plain.listing().is_none(),
        "listings are kept only on request"
    );

    let program = counting_loop();
    let kernel = Kernel::new(&program, FuncId(0)).unwrap();
    let jit = jit().clone().with_listings(true);
    let compiled = jit.compile(kernel.clone()).unwrap();
    let listing = compiled.listing().expect("a listing");
    if std::env::var_os("SHOW_LISTING").is_some() {
        println!("{listing}");
    }
    // The division traps on zero, so its pc marks the CLIF that tests the divisor, written as
    // the bytecode disassembly writes it.
    let division = kernel
        .instructions()
        .iter()
        .find(|i| i.span_id() == Some(DIVIDE))
        .unwrap();
    let tape = disassemble_verified(&program).to_string();
    let line = format!("{:04x}: {}", division.pc(), division.opcode().mnemonic());
    assert!(tape.contains(&line), "{line} in {tape}");
    let mark = format!("@{:04x} ", division.pc());
    for clif in [listing.clif(), listing.optimized_clif()] {
        assert!(clif.starts_with("function "), "{clif}");
        assert!(clif.contains(&mark), "{mark} in {clif}");
    }
    assert!(!listing.asm().trim().is_empty());
    let shown = listing.to_string();
    for heading in ["; CLIF", "; optimized CLIF", "; machine code"] {
        assert!(shown.contains(heading), "{heading} in {shown}");
    }
    // A listing does not change what runs.
    check_compiled(
        &kernel,
        &compiled,
        &counting_rows(70),
        10_000,
        Nans::Any,
        "listed",
    );
}

#[test]
fn kernels_compiled_for_input_kinds_match_the_interpreter() {
    // Inputs of every scalar width, each passed as a column or a uniform in every combination;
    // uniform inputs take row 0's value in every row.
    let program = function(&[F32, F64, I32, BOOL], &[F64, I32], |a, x, r| {
        let wide = a.alloc_register(F64);
        a.f32_to_f64(wide, x[0])
            .f64_mul(r[0], wide, x[1])
            .select(r[1], x[3], x[2], x[2])
            .i32_add(r[1], r[1], x[2]);
    });
    let kernel = Kernel::new(&program, FuncId(0)).unwrap();
    let mut rows = grid(&[F32, F64, I32, BOOL]);
    rows.truncate(300);
    let mut scratch = KernelScratch::new();
    for mask in 0_u32..16 {
        let uniform: Vec<bool> = (0..4).map(|i| mask & (1 << i) != 0).collect();
        let kinds: Vec<InputKind> = uniform
            .iter()
            .map(|&u| {
                if u {
                    InputKind::Uniform
                } else {
                    InputKind::Column
                }
            })
            .collect();
        let compiled = jit().compile_for(kernel.clone(), &kinds).unwrap();
        assert_eq!(compiled.input_kinds(), Some(&kinds[..]));
        let expected = columns_with(&kernel, &rows, &uniform, |i, o| {
            kernel.run(i, o, 100, &mut scratch)
        });
        let actual = columns_with(&kernel, &rows, &uniform, |i, o| {
            assert!(compiled.fits(i), "{kinds:?}");
            compiled.run(i, o, 100, &mut scratch)
        });
        assert_eq!(
            erase_nans(actual, Nans::Any),
            erase_nans(expected.clone(), Nans::Any),
            "{kinds:?}"
        );
        // Inputs of other kinds still compute the same results, through the interpreter.
        let other: Vec<bool> = uniform.iter().map(|u| !u).collect();
        let expected = columns_with(&kernel, &rows, &other, |i, o| {
            kernel.run(i, o, 100, &mut scratch)
        });
        let actual = columns_with(&kernel, &rows, &other, |i, o| {
            assert!(!compiled.fits(i), "{kinds:?}");
            compiled.run(i, o, 100, &mut scratch)
        });
        assert_eq!(
            erase_nans(actual, Nans::Any),
            erase_nans(expected, Nans::Any),
            "{kinds:?} given the others"
        );
    }
    let error = jit().compile_for(kernel, &[InputKind::Column]).unwrap_err();
    assert!(
        matches!(
            error,
            CompileError::InputKinds {
                params: 4,
                kinds: 1
            }
        ),
        "{error}"
    );
}
