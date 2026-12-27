// Copyright 2026 the Execution Tape Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! A hand-lowered Scheme continuation in continuation-passing style (CPS).
//! One wind extent, entered repeatedly from outside. The saved continuation is
//! an ordinary reusable guest closure. There is no VM stack capture here.

use execution_tape::{
    asm::{FunctionSig, ProgramBuilder, Reg},
    host::{Host, HostContext, HostError, SigHash, ValueRef},
    program::ValueType::{Bool, Closure, U64},
    trace::TraceMask,
    value::{FuncId, FuncRef, Value},
    verifier::VerifiedProgram,
    vm::{Limits, Vm},
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

// Per-computation cells. The parameter's current binding swaps with its
// inactive binding on both entry and exit, retaining mutations across jumps.
const PARAM: u32 = 0;
const INACTIVE: u32 = 1;
const ENTRIES: u32 = 2;
const EXITS: u32 = 3;

struct NoHost;
impl Host for NoHost {
    fn call(
        &mut self,
        _: &str,
        _: SigHash,
        _: &[ValueRef<'_>],
        _: &mut [Value],
        _: HostContext<'_, '_>,
    ) -> std::result::Result<u64, HostError> {
        Err(HostError::UnknownSymbol)
    }
}

fn wind_thunk(b: &mut ProgramBuilder, name: &str, counter: u32) -> Result<FuncId> {
    let f = b.declare_function(FunctionSig {
        arg_types: vec![],
        ret_types: vec![],
    })?;
    b.set_function_name(f, name)?;
    let mut a = b.function_asm(f)?;
    let active = a.alloc_register(U64);
    let inactive = a.alloc_register(U64);
    let count = a.alloc_register(U64);
    let one = a.alloc_register(U64);
    a.global_get(active, PARAM)
        .global_get(inactive, INACTIVE)
        .global_set(PARAM, inactive)
        .global_set(INACTIVE, active)
        .global_get(count, counter)
        .const_u64(one, 1)
        .u64_add(count, count, one)
        .global_set(counter, count)
        .ret(Reg::EFFECT, &[]);
    b.define_function(f, a)?;
    Ok(f)
}

fn program() -> Result<(VerifiedProgram, FuncId)> {
    let mut b = ProgramBuilder::new();
    let before = wind_thunk(&mut b, "before", ENTRIES)?;
    let after = wind_thunk(&mut b, "after", EXITS)?;
    // Final answer, parameter inside and outside, number of entries and exits.
    let results = [U64; 5];
    let entry = b.declare_function(FunctionSig {
        arg_types: vec![U64],
        ret_types: results.to_vec(),
    })?;
    let k = b.declare_closure(
        &[U64.into()],
        FunctionSig {
            arg_types: vec![Closure, U64],
            ret_types: results.to_vec(),
        },
    )?;
    let resume = k.function();
    let inside = b.declare_function(FunctionSig {
        arg_types: vec![Closure, U64, U64],
        ret_types: results.to_vec(),
    })?;
    let outside = b.declare_function(FunctionSig {
        arg_types: vec![Closure, U64, U64, U64],
        ret_types: results.to_vec(),
    })?;
    for (func, name) in [
        (entry, "capture"),
        (resume, "resume"),
        (inside, "inside"),
        (outside, "outside"),
    ] {
        b.set_function_name(func, name)?;
    }

    // Capture once inside the extent. The closure saves the lexical limit.
    // The compiler threads the mutable "saved" variable as an extra argument.
    let mut a = b.function_asm(entry)?;
    let limit = Reg(1);
    let n = a.alloc_register(U64);
    a.const_u64(n, 1)
        .global_set(PARAM, n)
        .const_u64(n, 2)
        .global_set(INACTIVE, n)
        .const_u64(n, 0)
        .global_set(ENTRIES, n)
        .global_set(EXITS, n);
    let [] = b.emit_call(&mut a, before, &[])?;
    let saved = k.instantiate(&mut a, &[limit])?;
    a.tail_call(inside, Reg::EFFECT, &[saved, n, limit]);
    b.define_function(entry, a)?;

    // Every subsequent invocation re-enters from outside. It resumes just
    // after the capture, with the supplied value in place of the initial zero.
    let mut a = b.function_asm(resume)?;
    let (saved, n) = (k.argument(0)?, k.argument(1)?);
    let [limit] = k.load_captures(&mut a)?;
    let [] = b.emit_call(&mut a, before, &[])?;
    a.tail_call(inside, Reg::EFFECT, &[saved, n, limit]);
    b.define_function(resume, a)?;

    let mut a = b.function_asm(inside)?;
    let (saved, n, limit) = (Reg(1), Reg(2), Reg(3));
    let inner = a.alloc_register(U64);
    let next = a.alloc_register(U64);
    a.global_get(inner, PARAM)
        .const_u64(next, 1)
        .u64_add(next, inner, next)
        .global_set(PARAM, next);
    let [] = b.emit_call(&mut a, after, &[])?;
    a.tail_call(outside, Reg::EFFECT, &[saved, n, limit, inner]);
    b.define_function(inside, a)?;

    let mut a = b.function_asm(outside)?;
    let (saved, n, limit, inner) = (Reg(1), Reg(2), Reg(3), Reg(4));
    let outer = a.alloc_register(U64);
    let again = a.alloc_register(Bool);
    let next = a.alloc_register(U64);
    let entries = a.alloc_register(U64);
    let exits = a.alloc_register(U64);
    let (jump, finish) = (a.label(), a.label());
    a.global_get(outer, PARAM)
        .u64_lt(again, n, limit)
        .br(again, jump, finish);
    a.place(jump)?;
    a.const_u64(next, 1)
        .u64_add(next, n, next)
        .tail_call_indirect(k.call_signature(), saved, Reg::EFFECT, &[saved, next]);
    a.place(finish)?;
    a.global_get(entries, ENTRIES)
        .global_get(exits, EXITS)
        .ret(Reg::EFFECT, &[n, inner, outer, entries, exits]);
    b.define_function(outside, a)?;
    Ok((b.build_verified()?, entry))
}

fn run(jumps: u64) -> Result<Vec<Value>> {
    let (program, entry) = program()?;
    // One CPS frame and at most one before/after thunk.
    let mut vm = Vm::new(
        NoHost,
        Limits {
            max_call_depth: 2,
            max_host_calls: 0,
            ..Limits::default()
        },
    );
    let unit = vm.install(program)?;
    Ok(vm.run(
        FuncRef::new(unit, entry),
        &[Value::U64(jumps)],
        TraceMask::NONE,
        None,
    )?)
}

fn main() -> Result<()> {
    for jumps in [0, 2] {
        let answer = run(jumps)?;
        let [n, inner, outer, entries, exits] = answer.as_slice() else {
            return Err("unexpected result count".into());
        };
        println!(
            "jumps {n:?}   inner {inner:?}   outer {outer:?}   before {entries:?}   after {exits:?}"
        );
    }
    Ok(())
}

#[test]
fn repeated_reentry_preserves_mutation_and_restores_the_outer_binding() -> Result<()> {
    for n in [0, 1, 2, 10_000] {
        assert_eq!(run(n)?, [n, n + 2, 1, n + 1, n + 1].map(Value::U64));
    }
    Ok(())
}
