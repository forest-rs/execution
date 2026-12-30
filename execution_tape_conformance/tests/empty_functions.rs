// Copyright 2026 the Execution Tape Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Raw containers must satisfy the same executable-body invariant as assembled functions.

use execution_tape::value::FuncId;
use execution_tape::{
    module::{FunctionDef, Module, Pc, TypeTableDef, ValueType},
    verifier::{
        ModuleAnalysis, VerifyConfig, VerifyError, verify_module, verify_module_owned,
        verify_module_owned_with_lints, verify_module_with_lints,
    },
};
#[test]
fn empty_function_is_rejected_at_every_preparation_entrypoint() {
    let program = Module::new(
        vec![],
        vec![],
        vec![],
        TypeTableDef::default(),
        vec![FunctionDef {
            arg_types: vec![],
            ret_types: vec![],
            register_types: vec![ValueType::Unit],
            bytecode: vec![],
            spans: vec![],
        }],
    );
    let config = VerifyConfig::default();
    let expected = VerifyError::MissingTerminator {
        func: FuncId(0),
        pc: Pc(0),
    };
    assert_eq!(verify_module(&program, &config), Err(expected.clone()));
    assert!(
        matches!(verify_module_owned(program.clone(), &config), Err(rejected) if rejected.error == expected)
    );
    assert!(matches!(verify_module_with_lints(&program, &config), Err(error) if error == expected));
    assert!(
        matches!(verify_module_owned_with_lints(program.clone(), &config), Err(rejected) if rejected.error == expected)
    );
    assert!(matches!(ModuleAnalysis::new(&program, &config), Err(error) if error == expected));
    let roundtrip = Module::decode(&program.encode().unwrap()).unwrap();
    assert_eq!(verify_module(&roundtrip, &config), Err(expected));
}
