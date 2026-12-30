// Copyright 2026 the Execution Tape Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Compile a caller and two providers separately. Replace the provider while
//! the first of two guest calls is already running.

use std::{error::Error, sync::Arc};

use execution_tape::{
    asm::{FunctionSig, ModuleBuilder, Reg},
    host_binding::HostFunctions,
    module::{DecodeLimits, Module, ValueType::I64},
    trace::TraceMask,
    value::Value,
    verifier::{VerifiedModule, VerifyConfig, verify_module_owned},
    vm::{InstallError, Limits, RunStatus, TurnOptions, TurnOutcome, Vm},
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

fn signature() -> FunctionSig {
    FunctionSig {
        arg_types: vec![],
        ret_types: vec![I64],
    }
}

fn provider(answer: i64) -> Result<Vec<u8>> {
    let mut b = ModuleBuilder::new();
    let f = b.declare_function(signature())?;
    let mut a = b.function_asm(f)?;
    let result = a.alloc_register(I64);
    a.const_i64(result, answer).ret(Reg::EFFECT, &[result]);
    b.define_function(f, a)?;
    b.export_function("answer", f)?;
    Ok(b.build().try_encode()?)
}

fn client() -> Result<Vec<u8>> {
    let mut b = ModuleBuilder::new();
    b.const_bytes(b"IMAGE:ordinary literal");
    b.define_data("image", b"IMAGE:initial state")?;
    let answer = b.import_function("answer", signature())?;

    // A helper comes first. Entrypoint discovery must survive debug stripping.
    let helper = b.declare_function(FunctionSig {
        arg_types: vec![],
        ret_types: vec![],
    })?;
    let mut a = b.function_asm(helper)?;
    a.ret(Reg::EFFECT, &[]);
    b.define_function(helper, a)?;
    let entry = b.declare_function(FunctionSig {
        arg_types: vec![],
        ret_types: vec![I64, I64],
    })?;
    let mut a = b.function_asm(entry)?;
    let [first] = b.emit_call(&mut a, answer, &[])?;
    let [second] = b.emit_call(&mut a, answer, &[])?;
    a.ret(Reg::EFFECT, &[first, second]);
    b.define_function(entry, a)?;
    b.set_function_name(entry, "main")?;
    b.set_entry(entry)?;
    let mut module = b.build();
    module.function_names.clear();
    Ok(module.try_encode()?)
}

fn load(bytes: &[u8]) -> Result<Arc<VerifiedModule>> {
    // These example budgets cover small guest modules.
    let module = Module::decode_with_limits(
        bytes,
        DecodeLimits {
            max_bytes: 64 * 1024,
            max_entries: 4096,
            max_functions: 64,
            max_constants: 256,
            max_regs_per_function: 128,
        },
    )?;
    let config = VerifyConfig {
        max_instructions: 4096,
        max_work: 1_000_000,
        ..VerifyConfig::default()
    };
    Ok(Arc::new(
        verify_module_owned(module, &config).map_err(|e| e.error)?,
    ))
}

fn replace_between_calls() -> Result<(Vec<Value>, Vec<Value>)> {
    let client = load(&client()?)?;
    let original = load(&provider(7)?)?;
    let replacement = load(&provider(42)?)?;
    assert_eq!(client.data("image"), Some(&b"IMAGE:initial state"[..]));
    let import = client
        .interface()
        .guest_imports()
        .next()
        .ok_or("missing import")?;

    let functions = HostFunctions::<()>::new();
    let mut bindings = functions.bind(&client)?;
    bindings.bind(&functions, &original)?;
    bindings.bind(&functions, &replacement)?;
    let mut vm = Vm::new(bindings.with_state(()), Limits::default());
    assert_eq!(
        vm.install(client.clone()),
        Err(InstallError::MissingImport(import.link))
    );
    let old = vm.install(original)?;
    let target = vm
        .units()
        .export(old, import.name)
        .ok_or("missing provider export")?;
    let caller = vm.install_with_imports(client.clone(), &[(import.link, target)])?;
    let entry = vm.units().entry(caller).ok_or("missing entry")?;

    // Execute just the first call instruction. Its frame now owns the old target.
    let mut turn = vm.start(entry, &[], TurnOptions::default())?;
    assert_eq!(turn.drive(1)?, RunStatus::Suspended);
    let Ok(TurnOutcome::Saved(id)) = turn.finish() else {
        return Err("expected to save the first call".into());
    };

    let new = vm.install(replacement)?;
    let target = vm
        .units()
        .export(new, import.name)
        .ok_or("missing replacement export")?;
    vm.relink(caller, import.link, target)?;
    let mut turn = vm.resume(id, TurnOptions::default())?;
    turn.drive(u64::MAX)?;
    let Ok(TurnOutcome::Returned(resumed)) = turn.finish() else {
        return Err("expected both calls to return".into());
    };
    let fresh = vm.run(entry, &[], TraceMask::NONE, None)?;
    Ok((resumed, fresh))
}

fn main() -> Result<()> {
    let (resumed, fresh) = replace_between_calls()?;
    println!("Resumed caller returned {resumed:?}. A fresh call returned {fresh:?}.");
    Ok(())
}

#[test]
fn replacement_only_affects_future_calls() {
    let (resumed, fresh) = replace_between_calls().unwrap();
    assert_eq!(resumed, [Value::I64(7), Value::I64(42)]);
    assert_eq!(fresh, [Value::I64(42), Value::I64(42)]);
}
