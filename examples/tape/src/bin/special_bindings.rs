// Copyright 2026 the Execution Tape Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! A Common Lisp-style special variable, dynamically rebound twice around a call.
//! The caller chooses the slot, result count and whether to return or throw.

use execution_tape::{
    asm::{Catch, FunctionSig, ProgramBuilder, Reg},
    host::{Host, HostContext, HostError, SigHash, ValueRef},
    program::{HostTypeId, ValueType},
    trace::TraceMask,
    value::{FuncId, FuncRef, Obj, ObjHandle, Value},
    verifier::VerifiedProgram,
    vm::{Limits, Vm},
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const SPECIALS: Obj = Obj {
    host_type: HostTypeId(1),
    handle: ObjHandle(0),
};

// The embedding owns one table per computation. A trap or cancellation discards
// the whole table. Only guest exceptions run the guest's unwind code.
#[derive(Clone)]
struct Bindings {
    slots: [i64; 2],
    writes: Vec<(u32, i64)>,
}

impl Host for Bindings {
    fn call(
        &mut self,
        _: &str,
        _: SigHash,
        _: &[ValueRef<'_>],
        _: &mut [Value],
        _: HostContext<'_, '_>,
    ) -> std::result::Result<u64, HostError> {
        unreachable!("no imports")
    }

    fn object_field(&self, object: Obj, field: u32) -> Option<Value> {
        if object != SPECIALS {
            return None;
        }
        self.slots.get(field as usize).copied().map(Value::I64)
    }

    fn set_object_field(&mut self, object: Obj, field: u32, value: Value) -> bool {
        let (SPECIALS, Some(slot), Value::I64(value)) =
            (object, self.slots.get_mut(field as usize), value)
        else {
            return false;
        };
        *slot = value;
        self.writes.push((field, value));
        true
    }
}

fn program() -> Result<(VerifiedProgram, FuncId)> {
    use ValueType::{Agg, Bool, Exn, I64, U32};
    let mut b = ProgramBuilder::new();
    let done = b.declare_tag("done", &[Agg.into()])?;
    let sig = FunctionSig {
        arg_types: vec![ValueType::Obj(SPECIALS.host_type), U32, U32, Bool],
        ret_types: vec![Agg],
    };
    let args = [Reg(1), Reg(2), Reg(3), Reg(4)];
    let [table, slot, count, escape] = args;

    // A tuple carries exactly the values produced. Even zero values can cross
    // either exit without reserving a sentinel or losing secondary values.
    let produce = b.declare_function(sig.clone())?;
    let mut a = b.function_asm(produce)?;
    let primary = a.alloc_register(I64);
    let secondary = a.alloc_register(I64);
    let values = a.alloc_register(Agg);
    let exit = a.label();
    let invalid = a.label();
    let cases = [a.label(), a.label(), a.label()];
    a.obj_field_at(primary, table, slot)
        .const_i64(secondary, 1)
        .i64_add(secondary, primary, secondary)
        .br_table(count, &cases, invalid);
    for (n, label) in cases.into_iter().enumerate() {
        a.place(label)?;
        a.tuple_new(values, &[primary, secondary][..n]).jmp(exit);
    }
    a.place(invalid)?;
    a.trap(1);
    a.place(exit)?;
    let (throw, normal) = (a.label(), a.label());
    a.br(escape, throw, normal);
    a.place(throw)?;
    a.throw(Reg::EFFECT, done, &[values]);
    a.place(normal)?;
    a.ret(Reg::EFFECT, &[values]);
    b.define_function(produce, a)?;

    // The forwarding call is in tail position. The two binding scopes below
    // must keep their frames until the call finishes so each can restore a slot.
    let link = b.declare_link("produce", produce)?;
    let mut body = b.declare_function(sig.clone())?;
    let mut a = b.function_asm(body)?;
    a.tail_call_link(link, Reg::EFFECT, &args);
    b.define_function(body, a)?;

    for temporary in [42, 10] {
        let scope = b.declare_function(sig.clone())?;
        let mut a = b.function_asm(scope)?;
        let previous = a.alloc_register(I64);
        let local = a.alloc_register(I64);
        let exception = a.alloc_register(Exn);
        let unwind = a.block(&[exception]);
        a.obj_field_at(previous, table, slot)
            .const_i64(local, temporary)
            .obj_set_field_at(table, slot, local);
        a.begin_region(&[Catch::AllRef(unwind)]);
        let [packet] = b.emit_call(&mut a, body, &args)?;
        a.end_region();
        a.obj_set_field_at(table, slot, previous)
            .ret(Reg::EFFECT, &[packet]);
        a.place(unwind)?;
        a.obj_set_field_at(table, slot, previous)
            .throw_ref(Reg::EFFECT, exception);
        b.define_function(scope, a)?;
        body = scope;
    }

    let entry = b.declare_function(sig)?;
    let mut a = b.function_asm(entry)?;
    let caught = a.alloc_register(Agg);
    let handler = a.block(&[caught]);
    a.begin_region(&[Catch::Tag(done, handler)]);
    let [packet] = b.emit_call(&mut a, body, &args)?;
    a.end_region();
    a.ret(Reg::EFFECT, &[packet]);
    a.place(handler)?;
    a.ret(Reg::EFFECT, &[caught]);
    b.define_function(entry, a)?;
    Ok((b.build_verified()?, entry))
}

fn run(slot: u32, count: u32, escape: bool) -> Result<(Vec<Value>, Bindings)> {
    let (program, entry) = program()?;
    let bindings = Bindings {
        slots: [1, 7],
        writes: vec![],
    };
    let mut vm = Vm::new(
        bindings,
        Limits {
            max_call_depth: 4,
            max_host_calls: 0,
            ..Limits::default()
        },
    );
    let unit = vm.install(program)?;
    let args = [
        Value::Obj(SPECIALS),
        Value::U32(slot),
        Value::U32(count),
        Value::Bool(escape),
    ];
    let result = vm.run(FuncRef::new(unit, entry), &args, TraceMask::NONE, None)?;
    let [Value::Agg(packet)] = result[..] else {
        return Err("expected a values tuple".into());
    };
    let heap = vm.aggregates();
    let values = (0..heap.tuple_len(packet)?)
        .map(|index| heap.tuple_get(packet, index))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok((values, vm.host().clone()))
}

fn main() -> Result<()> {
    for escape in [false, true] {
        let (values, bindings) = run(1, 2, escape)?;
        let path = if escape { "throw" } else { "return" };
        println!(
            "{path} {values:?}   (slot, value) writes {:?}   restored {:?}",
            bindings.writes, bindings.slots
        );
    }
    Ok(())
}

#[test]
fn both_exits_restore_the_selected_slot_and_preserve_every_value() -> Result<()> {
    for (slot, original) in [(0, 1), (1, 7)] {
        for escape in [false, true] {
            for count in 0..=2 {
                let (values, bindings) = run(slot, count, escape)?;
                assert_eq!(values, &[Value::I64(42), Value::I64(43)][..count as usize]);
                assert_eq!(
                    bindings.writes,
                    [(slot, 10), (slot, 42), (slot, 10), (slot, original)]
                );
                assert_eq!(bindings.slots, [1, 7]);
            }
        }
    }
    Ok(())
}
