// Copyright 2026 the Execution Tape Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Consumer checks for the portable interface.

#[cfg(test)]
mod tests {
    use crate::asm::{FunctionSig, ModuleBuilder, Reg};
    use crate::module::{Module, ValueType::I64};
    use crate::value::FuncId;
    use crate::verifier::{verify_module, verify_module_owned};

    #[test]
    fn named_bytes_do_not_depend_on_markers_or_pool_order() {
        let mut b = ModuleBuilder::new();
        b.const_bytes(b"TINYC\0\0\0ordinary literal");
        let id = b.define_data("memory", b"image").unwrap();
        assert!(b.define_data("memory", b"replacement").is_err());
        b.define_data("empty", b"").unwrap();
        let wrong = b.constant(crate::module::Const::I64(42));
        let mut raw = b.build();
        let encoded = raw.encode();
        let v =
            verify_module_owned(Module::decode(&encoded).unwrap(), &Default::default()).unwrap();
        assert_eq!(v.data("memory"), Some(&b"image"[..]));
        assert_eq!(v.data("empty"), Some(&b""[..]));
        assert_eq!(v.data("missing"), None);
        assert_eq!(
            v.data("memory").unwrap().as_ptr(),
            v.module().const_bytes(id).unwrap().as_ptr()
        );
        raw.data.insert("memory".into(), wrong);
        assert!(verify_module(&raw, &Default::default()).is_err());
    }

    #[test]
    fn stripping_debug_names_preserves_the_explicit_entry() {
        let mut b = ModuleBuilder::new();
        for (name, n) in [("helper", 7), ("main", 42)] {
            let f = b
                .declare_function(FunctionSig {
                    arg_types: alloc::vec![],
                    ret_types: alloc::vec![I64],
                })
                .unwrap();
            let mut a = b.function_asm(f).unwrap();
            let r = a.alloc_register(I64);
            a.const_i64(r, n).ret(Reg::EFFECT, &[r]);
            b.define_function(f, a).unwrap();
            b.set_function_name(f, name).unwrap();
        }
        assert!(b.set_entry(FuncId(2)).is_err());
        b.set_entry(FuncId(1)).unwrap();
        b.export_function("evaluate", FuncId(1)).unwrap();
        b.export_function("alias", FuncId(1)).unwrap();
        assert!(b.export_function("evaluate", FuncId(0)).is_err());
        assert!(b.export_function("", FuncId(0)).is_err());
        let mut raw = b.build();
        raw.function_names.clear();
        let encoded = raw.encode();
        let v =
            verify_module_owned(Module::decode(&encoded).unwrap(), &Default::default()).unwrap();
        assert_eq!(v.module().encode(), encoded);
        assert_eq!(v.entry(), Some(FuncId(1)));
        assert_eq!(v.export("main"), None);
        assert_eq!(v.export("evaluate"), v.entry());
        assert_eq!(v.export("alias"), v.entry());
        raw.entry = Some(FuncId(9));
        assert!(verify_module(&raw, &Default::default()).is_err());
        raw.entry = None;
        raw.exports.insert("bad".into(), FuncId(3));
        assert!(verify_module(&raw, &Default::default()).is_err());
    }
}
