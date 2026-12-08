// Copyright 2026 the Execution Tape Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Kernels against the interpreter: every row must compute what a run of it computes.

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use super::{
    Column, ColumnMut, Kernel, KernelError, KernelOp, KernelRunError, KernelScratch, Scalar,
    ScalarType,
};
use crate::asm::{Asm, FunctionSig, ProgramBuilder, Reg};
use crate::host::{Host, HostContext, HostError, SigHash, ValueRef};
use crate::program::{SpanId, ValueType};
use crate::trace::TraceMask;
use crate::value::{FuncId, FuncRef, Value};
use crate::verifier::VerifiedProgram;
use crate::vm::{Limits, Vm};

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

struct NoHost;

impl Host for NoHost {
    fn call(
        &mut self,
        _: &str,
        _: SigHash,
        _: &[ValueRef<'_>],
        _: &mut [Value],
        _: HostContext<'_, '_>,
    ) -> Result<u64, HostError> {
        Err(HostError::UnknownSymbol)
    }
}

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

fn scalar(value: &Value) -> Scalar {
    match *value {
        Value::Bool(v) => Scalar::Bool(v),
        Value::I32(v) => Scalar::I32(v),
        Value::U32(v) => Scalar::U32(v),
        Value::I64(v) => Scalar::I64(v),
        Value::U64(v) => Scalar::U64(v),
        Value::F32(v) => Scalar::F32(v),
        Value::F64(v) => Scalar::F64(v),
        ref other => panic!("not a scalar: {other:?}"),
    }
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

/// A run's outcome for one row: its results, or its trap as `(pc, span, trap)`.
type Outcome = Result<Vec<Scalar>, (u32, Option<u64>, String)>;

/// Runs every row through the interpreter, one run each.
fn interpret(program: &VerifiedProgram, rows: &[Vec<Value>], fuel: u64) -> Vec<Outcome> {
    let mut vm = Vm::new(
        NoHost,
        Limits {
            fuel,
            ..Limits::default()
        },
    );
    let unit = vm.install(program.clone()).unwrap();
    let entry = FuncRef::new(unit, FuncId(0));
    rows.iter()
        .map(|args| match vm.run(entry, args, TraceMask::NONE, None) {
            Ok(values) => Ok(values.iter().map(scalar).collect()),
            Err(info) => Err((
                info.pc.0,
                info.span_id.map(|s| s.0.get()),
                format!("{:?}", info.trap),
            )),
        })
        .collect()
}

/// A kernel trap as `(row, pc, span, trap)`.
type RowTrap = (usize, u32, Option<u64>, String);

/// Runs `rows` through the kernel as columns, returning its outputs or its trap.
fn batch(
    kernel: &Kernel,
    rows: &[Vec<Value>],
    fuel: u64,
    scratch: &mut KernelScratch,
) -> Result<Vec<Vec<Scalar>>, RowTrap> {
    let inputs: Vec<Owned> = kernel
        .params()
        .iter()
        .enumerate()
        .map(|(i, slot)| Owned::from_values(slot.ty(), rows.iter().map(|row| scalar(&row[i]))))
        .collect();
    let mut outputs: Vec<Owned> = kernel
        .result_types()
        .iter()
        .map(|&ty| Owned::zeroed(ty, rows.len()))
        .collect();
    let columns: Vec<Column<'_>> = inputs.iter().map(Owned::column).collect();
    let mut columns_mut: Vec<ColumnMut<'_>> = outputs.iter_mut().map(Owned::column_mut).collect();
    match kernel.run(&columns, &mut columns_mut, fuel, scratch) {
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

/// Checks that the kernel computes what the interpreter computes for every row, at `fuel`.
fn check(program: &VerifiedProgram, rows: &[Vec<Value>], fuel: u64, what: &str) {
    let kernel = Kernel::new(program, FuncId(0)).unwrap();
    let mut scratch = KernelScratch::new();
    let expected = interpret(program, rows, fuel);
    let first_trap = expected.iter().position(Result::is_err);
    match (batch(&kernel, rows, fuel, &mut scratch), first_trap) {
        (Ok(actual), None) => {
            for (row, (actual, expected)) in actual.iter().zip(&expected).enumerate() {
                assert_eq!(
                    Ok(actual),
                    expected.as_ref(),
                    "{what}: row {row} of {:?}",
                    rows[row]
                );
            }
        }
        (Err((row, pc, span, trap)), Some(first)) => {
            assert_eq!(row, first, "{what}: first trapping row");
            assert_eq!(
                Err((pc, span, trap)),
                expected[first],
                "{what}: trap of row {row} {:?}",
                rows[row]
            );
            // Every trapping row, alone, must trap as its run does.
            for (row, outcome) in rows.iter().zip(&expected) {
                if let Err(expected) = outcome {
                    let alone = batch(&kernel, core::slice::from_ref(row), fuel, &mut scratch)
                        .map(|_| ())
                        .map_err(|(_, pc, span, trap)| (pc, span, trap));
                    assert_eq!(alone, Err(expected.clone()), "{what}: trap of {row:?}");
                }
            }
            // The rows that return must still agree when run without the trapping ones.
            let ok: Vec<Vec<Value>> = rows
                .iter()
                .zip(&expected)
                .filter(|(_, outcome)| outcome.is_ok())
                .map(|(row, _)| row.clone())
                .collect();
            if !ok.is_empty() {
                check(program, &ok, fuel, what);
            }
        }
        (actual, first) => panic!(
            "{what}: kernel {:?} but first interpreter trap at {first:?}",
            actual.map(|_| ())
        ),
    }
}

fn samples(ty: ValueType) -> Vec<Value> {
    match ty {
        BOOL => vec![Value::Bool(false), Value::Bool(true)],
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
        .map(Value::I32)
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
        .map(Value::U32)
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
            i64::MIN,
            i64::MAX,
        ]
        .map(Value::I64)
        .to_vec(),
        U64 => [
            0,
            1,
            7,
            63,
            64,
            65,
            u64::from(u32::MAX) + 1,
            1 << 63,
            u64::MAX,
        ]
        .map(Value::U64)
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
            1.0e-40,
            f32::MAX,
            f32::MIN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            f32::NAN,
            -f32::NAN,
            f32::from_bits(0x7F80_0001),
        ]
        .map(Value::F32)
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
            1.0e19,
            -1.0e19,
            1.0e-310,
            f64::MAX,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NAN,
            -f64::NAN,
            f64::from_bits(0x7FF0_0000_0000_0001),
        ]
        .map(Value::F64)
        .to_vec(),
        other => panic!("no samples for {other:?}"),
    }
}

/// Every combination of the argument types' samples.
fn grid(args: &[ValueType]) -> Vec<Vec<Value>> {
    let mut rows = vec![Vec::new()];
    for &ty in args {
        let values = samples(ty);
        rows = rows
            .into_iter()
            .flat_map(|row| {
                values.iter().map(move |value| {
                    let mut row = row.clone();
                    row.push(value.clone());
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
    for (name, args, rets, emit) in cases {
        let program = function(args, rets, emit);
        check(&program, &grid(args), 100, name);
    }
}

#[test]
fn moves_constants_and_selects_match_the_interpreter() {
    for ty in [BOOL, I32, U32, I64, U64, F32, F64] {
        let program = function(&[BOOL, ty, ty], &[ty, ty], |a, x, r| {
            a.select(r[0], x[0], x[1], x[2]).mov(r[1], x[2]);
        });
        check(&program, &grid(&[BOOL, ty, ty]), 100, "select and mov");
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
    check(&program, &[vec![], vec![]], 100, "constants");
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

fn counting_rows(rows: usize) -> Vec<Vec<Value>> {
    (0..rows)
        .map(|row| {
            let n = i32::try_from(row * 7 % 23).unwrap();
            // Every eleventh row divides by zero.
            let step = if row % 11 == 10 {
                0
            } else {
                1 + i32::try_from(row % 3).unwrap()
            };
            vec![Value::I32(n), Value::I32(step)]
        })
        .collect()
}

#[test]
fn diverging_loops_match_the_interpreter_across_chunks() {
    let program = counting_loop();
    let rows = counting_rows(150);
    check(&program, &rows, 10_000, "loop");
    let no_traps: Vec<Vec<Value>> = rows
        .iter()
        .filter(|row| row[1] != Value::I32(0))
        .cloned()
        .collect();
    check(&program, &no_traps, 10_000, "loop without traps");
}

#[test]
fn every_fuel_budget_traps_where_the_interpreter_does() {
    let program = counting_loop();
    let rows: Vec<Vec<Value>> = counting_rows(70)
        .into_iter()
        .filter(|row| row[1] != Value::I32(0))
        .collect();
    // The longest row runs 4 + 22 * 6 + 4 instructions; go past it.
    for fuel in 0..150 {
        check(&program, &rows, fuel, &format!("fuel {fuel}"));
    }
}

/// `f(spin, d) -> 1 / d`, or a loop forever when `spin`. The division comes first, so a row
/// that divides by zero traps before a spinning row's first iteration.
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
    // stopping them once row 70's trap settles which row is reported lets the run finish.
    let kernel = Kernel::new(&spin_or_divide(), FuncId(0)).unwrap();
    let spin: Vec<bool> = (0..128).map(|row| row > 70).collect();
    let d: Vec<i32> = (0..128).map(|row| i32::from(row != 70)).collect();
    let mut out = vec![0; 128];
    let error = kernel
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
    assert_eq!(trap.row, 70);
    assert_eq!(trap.span_id, Some(DIVIDE));
    assert!(matches!(trap.trap, crate::vm::Trap::DivByZero), "{trap:?}");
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
    let rows = vec![
        vec![Value::Bool(false)],
        vec![Value::Bool(true)],
        vec![Value::Bool(false)],
    ];
    check(&program, &rows, 100, "trap");
}

#[test]
fn uniform_columns_feed_every_row() {
    let program = function(&[F32, F32], &[F32], |a, x, r| {
        a.f32_mul(r[0], x[0], x[1]);
    });
    let kernel = Kernel::new(&program, FuncId(0)).unwrap();
    let xs: Vec<f32> = (0..100).map(|i| i as f32).collect();
    let mut ys = vec![0.0; 100];
    kernel
        .run(
            &[Column::F32(&xs), Column::Uniform(Scalar::F32(0.5))],
            &mut [ColumnMut::F32(&mut ys)],
            2,
            &mut KernelScratch::new(),
        )
        .unwrap();
    assert!(xs.iter().zip(&ys).all(|(x, y)| x * 0.5 == *y), "{ys:?}");
}

#[test]
fn columns_must_fit_the_kernel() {
    let program = function(&[F32, F32], &[F32], |a, x, r| {
        a.f32_add(r[0], x[0], x[1]);
    });
    let kernel = Kernel::new(&program, FuncId(0)).unwrap();
    let mut scratch = KernelScratch::new();
    let (two, three) = ([0.0_f32; 2], [0.0_f32; 3]);
    let mut out = [0.0_f32; 2];
    let mut run = |inputs: &[Column<'_>], out: &mut [ColumnMut<'_>]| {
        kernel.run(inputs, out, 10, &mut scratch).unwrap_err()
    };
    assert!(matches!(
        run(&[Column::F32(&two)], &mut [ColumnMut::F32(&mut out)]),
        KernelRunError::InputCount {
            expected: 2,
            actual: 1
        }
    ));
    assert!(matches!(
        run(
            &[Column::F32(&two), Column::I32(&[0, 0])],
            &mut [ColumnMut::F32(&mut out)]
        ),
        KernelRunError::InputType { index: 1, .. }
    ));
    assert!(matches!(
        run(
            &[Column::F32(&two), Column::F32(&three)],
            &mut [ColumnMut::F32(&mut out)]
        ),
        KernelRunError::RowCount {
            expected: 2,
            actual: 3,
            ..
        }
    ));
    assert!(matches!(
        run(&[Column::F32(&two), Column::F32(&two)], &mut []),
        KernelRunError::OutputCount { .. }
    ));
}

#[test]
fn work_other_than_scalar_computation_is_named() {
    let mut builder = ProgramBuilder::new();
    let f = builder
        .declare_function(FunctionSig {
            arg_types: vec![I64],
            ret_types: vec![I64],
        })
        .unwrap();
    let g = builder
        .declare_function(FunctionSig {
            arg_types: vec![I64],
            ret_types: vec![I64],
        })
        .unwrap();
    let mut asm = builder.function_asm(f).unwrap();
    let out = asm.alloc_register(I64);
    asm.call(Reg::EFFECT, g, Reg::EFFECT, &[Reg(1)], &[out])
        .ret(Reg::EFFECT, &[out]);
    builder.define_function(f, asm).unwrap();
    let mut asm = builder.function_asm(g).unwrap();
    asm.ret(Reg::EFFECT, &[Reg(1)]);
    builder.define_function(g, asm).unwrap();
    let program = builder.build_verified().unwrap();
    let error = Kernel::new(&program, f).unwrap_err();
    assert!(
        matches!(error, KernelError::Instruction { index: 0, .. }),
        "{error:?}"
    );
    assert_eq!(format!("{error}"), "`call` at pc 0 is not scalar work");
    assert!(Kernel::new(&program, g).is_ok(), "a leaf is a kernel");
    assert!(matches!(
        Kernel::new(&program, FuncId(9)),
        Err(KernelError::UnknownFunction { .. })
    ));

    let program = function(&[ValueType::Str], &[I64], |a, _, r| {
        a.const_i64(r[0], 0);
    });
    assert!(matches!(
        Kernel::new(&program, FuncId(0)),
        Err(KernelError::Param { index: 0, .. })
    ));
}

#[test]
fn the_scalar_form_names_slots_edges_and_sources() {
    let program = counting_loop();
    let kernel = Kernel::new(&program, FuncId(0)).unwrap();
    let ops: Vec<&KernelOp> = kernel.instructions().iter().map(|i| i.op()).collect();
    let jumps: Vec<_> = ops
        .iter()
        .filter_map(|op| match op {
            KernelOp::Jmp { edge } => Some(*edge),
            _ => None,
        })
        .collect();
    assert_eq!(jumps.len(), 2, "{ops:?}");
    // Both jumps reach the loop header. Entry passes the sum's own slot, which needs no
    // transfer; the back edge transfers the next sum.
    assert_eq!(jumps[0].target(), jumps[1].target());
    assert!(jumps[0].is_plain(), "{:?}", kernel.transfers(jumps[0]));
    assert_eq!(kernel.transfers(jumps[1]).len(), 1, "{jumps:?}");
    let ret = ops
        .iter()
        .find_map(|op| match op {
            KernelOp::Ret { values } => Some(*values),
            _ => None,
        })
        .unwrap();
    assert_eq!(kernel.slots(ret).len(), 2);
    assert_eq!(kernel.params().len(), 2);
    assert!(kernel.params().iter().all(|s| s.ty() == ScalarType::I32));
    let pcs: Vec<u32> = kernel.instructions().iter().map(|i| i.pc().0).collect();
    assert!(pcs.windows(2).all(|w| w[0] < w[1]), "{pcs:?}");
}
