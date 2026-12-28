// Copyright 2026 the Execution Tape Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Two reusable Scheme continuations alternate between sibling dynamic extents.
//! A visitor can escape both generators with two values. See scheme_generators.md.

use execution_tape::{
    asm::{Catch, FunctionSig, ProgramBuilder, Reg},
    host_binding::HostFunctions,
    program::ValueType::{Bool, Closure, Exn, U64},
    trace::TraceMask,
    value::{FuncId, FuncRef, Value},
    verifier::VerifiedProgram,
    vm::{Limits, Vm},
};
use std::sync::Arc;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

// Outside a generator the parameter counts visits. Inside, it holds that
// generator's next value. The two parked cells belong to this computation.
const CURRENT: u32 = 0;
const LEFT: u32 = 1;
const RIGHT: u32 = 2;

fn wind(b: &mut ProgramBuilder) -> Result<FuncId> {
    let f = b.declare_function(FunctionSig {
        arg_types: vec![Bool],
        ret_types: vec![],
    })?;
    b.set_function_name(f, "swap-parameter")?;
    let mut a = b.function_asm(f)?;
    let current = a.alloc_register(U64);
    let parked = a.alloc_register(U64);
    let (left, right) = (a.label(), a.label());
    a.global_get(current, CURRENT).br(Reg(1), left, right);
    for (label, slot) in [(left, LEFT), (right, RIGHT)] {
        a.place(label)?;
        a.global_get(parked, slot)
            .global_set(slot, current)
            .global_set(CURRENT, parked)
            .ret(Reg::EFFECT, &[]);
    }
    b.define_function(f, a)?;
    Ok(f)
}

fn program() -> Result<(VerifiedProgram, FuncId)> {
    let mut b = ProgramBuilder::new();
    let swap = wind(&mut b)?;
    let found = b.declare_tag("found", &[Bool.into(), U64.into()])?;

    // The visitor reads the dynamic parameter rather than a closure capture.
    // Advancing before the escape makes the last mutation observable on unwind.
    let visit = b.declare_function(FunctionSig {
        arg_types: vec![Bool, U64, U64],
        ret_types: vec![],
    })?;
    b.set_function_name(visit, "visit")?;
    let mut a = b.function_asm(visit)?;
    let (left, stride, threshold) = (Reg(1), Reg(2), Reg(3));
    let value = a.alloc_register(U64);
    let next = a.alloc_register(U64);
    let hit = a.alloc_register(Bool);
    let (escape, yield_back) = (a.label(), a.label());
    a.global_get(value, CURRENT)
        .u64_add(next, value, stride)
        .global_set(CURRENT, next)
        .u64_le(hit, threshold, value)
        .br(hit, escape, yield_back);
    a.place(escape)?;
    a.throw(Reg::EFFECT, found, &[left, value]);
    a.place(yield_back)?;
    a.ret(Reg::EFFECT, &[]);
    b.define_function(visit, a)?;

    // Each closure captures its side, increment and shared threshold once.
    // The caller threads the two continuations and the visit limit through
    // each handoff, so the closures never need to capture each other.
    let resume = b.declare_closure(
        &[Bool.into(), U64.into(), U64.into()],
        FunctionSig {
            arg_types: vec![Closure, Closure, U64],
            ret_types: vec![],
        },
    )?;
    b.set_function_name(resume.function(), "resume-generator")?;
    let mut a = b.function_asm(resume.function())?;
    let [left, stride, threshold] = resume.load_captures(&mut a)?;
    let this = resume.argument(0)?;
    let other = resume.argument(1)?;
    let limit = resume.argument(2)?;
    let count = a.alloc_register(U64);
    let one = a.alloc_register(U64);
    let more = a.alloc_register(Bool);
    let exn = a.alloc_register(Exn);
    let unwind = a.block(&[exn]);
    let (enter, done) = (a.label(), a.label());
    a.global_get(count, CURRENT)
        .u64_lt(more, count, limit)
        .br(more, enter, done);
    a.place(done)?;
    a.ret(Reg::EFFECT, &[]);
    a.place(enter)?;
    a.const_u64(one, 1)
        .u64_add(count, count, one)
        .global_set(CURRENT, count);
    let [] = b.emit_call(&mut a, swap, &[left])?;
    a.begin_region(&[Catch::AllRef(unwind)]);
    let [] = b.emit_call(&mut a, visit, &[left, stride, threshold])?;
    a.end_region();
    let [] = b.emit_call(&mut a, swap, &[left])?;
    a.tail_call_indirect(
        resume.call_signature(),
        other,
        Reg::EFFECT,
        &[other, this, limit],
    );
    a.place(unwind)?;
    let [] = b.emit_call(&mut a, swap, &[left])?;
    a.throw_ref(Reg::EFFECT, exn);
    b.define_function(resume.function(), a)?;

    // A single prompt surrounds the entire search. Both exits report the
    // restored outer parameter and both generators' parked values.
    let entry = b.declare_function(FunctionSig {
        arg_types: vec![U64, U64],
        ret_types: vec![Bool, Bool, U64, U64, U64, U64],
    })?;
    b.set_function_name(entry, "search")?;
    let mut a = b.function_asm(entry)?;
    let (threshold, limit) = (Reg(1), Reg(2));
    let left = a.alloc_register(Bool);
    let hit = a.alloc_register(Bool);
    let value = a.alloc_register(U64);
    let stride = a.alloc_register(U64);
    let handler = a.block(&[left, value]);
    let report = a.block(&[]);
    a.const_u64(value, 0)
        .global_set(CURRENT, value)
        .const_u64(stride, 2)
        .global_set(LEFT, stride)
        .const_u64(stride, 3)
        .global_set(RIGHT, stride)
        .const_bool(left, true)
        .const_u64(stride, 4);
    let first = resume.instantiate(&mut a, &[left, stride, threshold])?;
    a.const_bool(left, false).const_u64(stride, 5);
    let second = resume.instantiate(&mut a, &[left, stride, threshold])?;
    a.begin_region(&[Catch::Tag(found, handler)]);
    a.call_indirect(
        Reg::EFFECT,
        resume.call_signature(),
        first,
        Reg::EFFECT,
        &[first, second, limit],
        &[],
    );
    a.end_region();
    a.const_bool(hit, false).jmp(report);
    a.place(handler)?;
    a.const_bool(hit, true).jmp(report);
    a.place(report)?;
    let [visits, l, r] = [(); 3].map(|_| a.alloc_register(U64));
    a.global_get(visits, CURRENT)
        .global_get(l, LEFT)
        .global_get(r, RIGHT)
        .ret(Reg::EFFECT, &[hit, left, value, visits, l, r]);
    b.define_function(entry, a)?;
    Ok((b.build_verified()?, entry))
}

fn run(threshold: u64, limit: u64) -> Result<Vec<Value>> {
    let (program, entry) = program()?;
    let program = Arc::new(program);
    let host = HostFunctions::<()>::new().bind(&program)?.with_state(());
    let mut vm = Vm::new(
        host,
        Limits {
            max_call_depth: 3,
            max_host_calls: 0,
            ..Limits::default()
        },
    );
    let unit = vm.install(program)?;
    Ok(vm.run(
        FuncRef::new(unit, entry),
        &[Value::U64(threshold), Value::U64(limit)],
        TraceMask::NONE,
        None,
    )?)
}

fn main() -> Result<()> {
    for (threshold, limit) in [(8, 8), (9, 8), (99, 4)] {
        let result = run(threshold, limit)?;
        let [
            Value::Bool(hit),
            Value::Bool(left),
            Value::U64(value),
            Value::U64(visits),
            Value::U64(l),
            Value::U64(r),
        ] = result.as_slice()
        else {
            return Err("unexpected search result".into());
        };
        let outcome = if *hit {
            format!("{} yielded {value}", if *left { "left" } else { "right" })
        } else {
            "exhausted".into()
        };
        println!("threshold {threshold}   {outcome}   visits {visits}   next ({l}, {r})");
    }
    Ok(())
}

#[test]
fn both_escapes_and_exhaustion_restore_the_parent() -> Result<()> {
    use Value::{Bool, U64};
    for (threshold, limit, hit, left, value, visits, l, r) in [
        (0, 0, false, false, 0, 0, 2, 3),
        (2, 1, true, true, 2, 1, 6, 3),
        (3, 2, true, false, 3, 2, 6, 8),
        (6, 3, true, true, 6, 3, 10, 8),
        (8, 4, true, false, 8, 4, 10, 13),
        (9, 4, false, false, 0, 4, 10, 13),
        (9, 5, true, true, 10, 5, 14, 13),
        (u64::MAX, 10_000, false, false, 0, 10_000, 20_002, 25_003),
    ] {
        assert_eq!(
            run(threshold, limit)?,
            [
                Bool(hit),
                Bool(left),
                U64(value),
                U64(visits),
                U64(l),
                U64(r)
            ]
        );
    }
    Ok(())
}
