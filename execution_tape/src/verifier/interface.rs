// Copyright 2026 the Execution Tape Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Read-only interface discovery from verified declarations.

use super::{VerifiedFunction, VerifiedModule};
use crate::{
    contract::ContractId,
    module::{HostSigId, LinkId, TagId, ValueType},
    value::FuncId,
};

/// A cheap view of the module interface. Declarations include unused imports.
#[derive(Clone, Copy, Debug)]
pub struct ModuleInterface<'a>(&'a VerifiedModule);

/// A host operation required by the artifact, in declaration order.
#[derive(Clone, Copy, Debug)]
pub struct HostRequirement<'a> {
    /// Index in the originating module.
    pub id: HostSigId,
    /// Symbol used for host binding.
    pub symbol: &'a str,
    /// Exact argument kinds.
    pub args: &'a [ValueType],
    /// Exact result kinds.
    pub rets: &'a [ValueType],
}

/// A required guest function. Contract IDs belong to the importing module.
#[derive(Clone, Copy, Debug)]
pub struct GuestRequirement<'a> {
    /// Slot to bind at installation.
    pub link: LinkId,
    /// Name unique among this module's links.
    pub name: &'a str,
    /// Exact argument contracts.
    pub args: &'a [ContractId],
    /// Exact result contracts.
    pub rets: &'a [ContractId],
}

/// A tag resolved by name during installation.
#[derive(Clone, Copy, Debug)]
pub struct TagRequirement<'a> {
    /// Index in the originating module.
    pub id: TagId,
    /// VM tag name.
    pub name: &'a str,
    /// Module-local exception payload contracts.
    pub payload: &'a [ContractId],
    /// Module-local suspension result contracts.
    pub results: &'a [ContractId],
}

/// Structural counts for one verified artifact. No execution or call graph analysis.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ModuleSummary {
    /// Explicit default entry, if any.
    pub entry: Option<FuncId>,
    /// Declared functions.
    pub functions: usize,
    /// Prepared instructions, including unreachable code.
    pub instructions: usize,
    /// Number of distinct exported names, including aliases.
    pub exports: usize,
    /// Declared host signatures, including overloads.
    pub host_imports: usize,
    /// Links requiring a binding at installation.
    pub guest_imports: usize,
    /// Imported tags.
    pub tag_imports: usize,
    /// Number of relinkable slots.
    pub links: usize,
    /// Named data items.
    pub data_items: usize,
    /// Named payload bytes, counting aliases once per name.
    pub data_bytes: u64,
    /// Optional global debug names, including unused slots.
    pub global_names: usize,
    /// Optional debug names of functions.
    pub function_names: usize,
    /// Encoded span table entries, including mapping changes.
    pub span_entries: usize,
}

impl VerifiedModule {
    /// Borrows the module interface without decoding instructions.
    #[must_use]
    pub fn interface(&self) -> ModuleInterface<'_> {
        ModuleInterface(self)
    }

    /// Surveys the verified artifact in time proportional to function, link and data counts.
    #[must_use]
    pub fn summary(&self) -> ModuleSummary {
        let m = self.module();
        ModuleSummary {
            entry: m.entry,
            functions: m.functions.len(),
            instructions: self.verified_functions.iter().map(|f| f.instrs.len()).sum(),
            exports: m.exports.len(),
            host_imports: m.host_sigs.len(),
            guest_imports: m.links.iter().filter(|l| l.target.is_none()).count(),
            tag_imports: m.tag_imports.len(),
            links: m.links.len(),
            data_items: m.data.len(),
            data_bytes: self.interface().data().map(|(_, v)| v.len() as u64).sum(),
            global_names: m.global_names.len(),
            function_names: m.function_names.len(),
            span_entries: m.spans.len(),
        }
    }
}

impl<'a> ModuleInterface<'a> {
    /// Default function, including its argument and result contracts.
    #[must_use]
    pub fn entry(self) -> Option<VerifiedFunction<'a>> {
        self.0.function(self.0.entry()?)
    }

    /// Public names and their precise signatures, ordered by name.
    pub fn exports(self) -> impl ExactSizeIterator<Item = (&'a str, VerifiedFunction<'a>)> + 'a {
        self.0.module().exports.iter().map(move |(name, id)| {
            (
                name.as_str(),
                self.0.function(*id).expect("verified export"),
            )
        })
    }

    /// Optional debug names ordered by global index.
    pub fn global_names(self) -> impl ExactSizeIterator<Item = (u32, &'a str)> + 'a {
        let module = self.0.module();
        module
            .global_names
            .iter()
            .map(move |(&index, &id)| (index, module.symbol_str(id).expect("verified global name")))
    }

    /// Named immutable payloads in name order.
    pub fn data(self) -> impl ExactSizeIterator<Item = (&'a str, &'a [u8])> + 'a {
        let m = self.0.module();
        m.data
            .iter()
            .map(move |(name, id)| (name.as_str(), m.const_bytes(*id).expect("verified data")))
    }

    /// Host requirements in import order. Use [`VerifiedModule::host_call_sites`]
    /// for a separate analysis of uses reachable from each function's own entry.
    pub fn host_imports(self) -> impl ExactSizeIterator<Item = HostRequirement<'a>> + 'a {
        let m = self.0.module();
        m.host_sigs
            .iter()
            .enumerate()
            .map(move |(index, sig)| HostRequirement {
                id: HostSigId(u32::try_from(index).expect("verified import index")),
                symbol: m.symbol_str(sig.symbol).expect("verified host symbol"),
                args: m.host_sig_args(sig).expect("verified arguments"),
                rets: m.host_sig_rets(sig).expect("verified results"),
            })
    }

    /// Required guest functions in link order, including unused declarations.
    pub fn guest_imports(self) -> impl Iterator<Item = GuestRequirement<'a>> + 'a {
        let m = self.0.module();
        m.links
            .iter()
            .enumerate()
            .filter(|(_, l)| l.target.is_none())
            .map(move |(i, l)| {
                let link = LinkId(u32::try_from(i).expect("verified link index"));
                let sig = m.call_sig(l.call_sig).expect("verified link signature");
                GuestRequirement {
                    link,
                    name: m.link_name(link).expect("verified link name"),
                    args: m.call_sig_arg_contracts(sig).expect("verified arguments"),
                    rets: m.call_sig_ret_contracts(sig).expect("verified results"),
                }
            })
    }

    /// Imported exception and suspension tags in tag ID order.
    pub fn tag_imports(self) -> impl ExactSizeIterator<Item = TagRequirement<'a>> + 'a {
        let m = self.0.module();
        m.tag_imports.iter().map(move |&id| {
            let tag = m.tag(id).expect("verified tag");
            TagRequirement {
                id,
                name: m.tag_name(id).expect("verified tag name"),
                payload: m.tag_payload_contracts(tag).expect("verified payload"),
                results: m.tag_result_contracts(tag).expect("verified results"),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::asm::{FunctionSig, ModuleBuilder, Reg};
    use crate::module::{Module, ValueType::I64};
    use crate::value::FuncId;
    use crate::verifier::{verify_module, verify_module_owned};

    #[test]
    fn load_limits_are_inclusive_and_cumulative() {
        use crate::format::{DecodeError, Resource};
        use crate::module::DecodeLimits;
        use crate::verifier::{VerifyConfig, VerifyError};
        let mut b = ModuleBuilder::new();
        b.define_data("payload", b"test").unwrap();
        for _ in 0..2 {
            let f = b
                .declare_function(FunctionSig {
                    arg_types: alloc::vec![],
                    ret_types: alloc::vec![],
                })
                .unwrap();
            let mut a = b.function_asm(f).unwrap();
            a.ret(Reg::EFFECT, &[]);
            b.define_function(f, a).unwrap();
        }
        let raw = b.build();
        let encoded = raw.encode().unwrap();
        let limits = DecodeLimits::bounded()
            .with_max_bytes(encoded.len())
            .with_max_constants(1)
            .with_max_functions(2)
            .with_max_regs_per_function(1);
        Module::decode_with_limits(&encoded, limits).unwrap();
        for (bad, want) in [
            (
                limits.with_max_bytes(encoded.len() - 1),
                Resource::EncodedBytes,
            ),
            (limits.with_max_constants(0), Resource::Constants),
            (limits.with_max_entries(1), Resource::Entries),
            (limits.with_max_functions(1), Resource::Functions),
            (limits.with_max_regs_per_function(0), Resource::Registers),
        ] {
            assert!(
                matches!(Module::decode_with_limits(&encoded,bad),Err(DecodeError::Limit{resource,..}) if resource==want)
            );
        }
        let cfg = VerifyConfig::bounded()
            .with_max_regs_per_function(1)
            .with_max_work(raw.bytecode_data.len() + 2)
            .with_max_instructions(2);
        verify_module(&raw, &cfg).unwrap();
        for (bad, want) in [
            (
                cfg.with_max_work(cfg.max_work - 1),
                Resource::VerificationWork,
            ),
            (cfg.with_max_instructions(1), Resource::Instructions),
        ] {
            let err = verify_module(&raw, &bad).unwrap_err();
            assert!(matches!(err,VerifyError::Limit{func:FuncId(1),resource,..} if resource==want));
            assert_eq!(
                verify_module_owned(raw.clone(), &bad).unwrap_err().error,
                err
            );
        }
    }

    #[test]
    fn encoding_never_erases_a_region_parent_on_overflow() {
        use crate::module::{ByteRange, RegionEntry, RegionId};
        let mut b = ModuleBuilder::new();
        let f = b
            .declare_function(FunctionSig {
                arg_types: alloc::vec![],
                ret_types: alloc::vec![],
            })
            .unwrap();
        let mut a = b.function_asm(f).unwrap();
        a.ret(Reg::EFFECT, &[]);
        b.define_function(f, a).unwrap();
        let mut raw = b.build();
        raw.regions.push(RegionEntry {
            parent: Some(RegionId(u32::MAX)),
            clauses: ByteRange { offset: 0, len: 0 },
        });
        raw.functions[0].regions = ByteRange { offset: 0, len: 1 };
        assert_eq!(raw.encode(), Err(crate::format::EncodeError::RegionParent));
    }

    #[test]
    fn malformed_raw_ranges_are_encoding_errors() {
        let mut b = ModuleBuilder::new();
        b.define_data("image", b"contents").unwrap();
        let mut module = b.build();
        module.const_bytes_data.clear();
        assert!(module.encode().is_err());
    }

    #[test]
    fn named_bytes_do_not_depend_on_markers_or_pool_order() {
        let mut b = ModuleBuilder::new();
        b.const_bytes(b"TINYC\0\0\0ordinary literal");
        let id = b.define_data("memory", b"image").unwrap();
        assert!(b.define_data("memory", b"replacement").is_err());
        b.define_data("empty", b"").unwrap();
        let wrong = b.constant(crate::module::Const::I64(42));
        let mut raw = b.build();
        let encoded = raw.encode().unwrap();
        let v = verify_module_owned(
            Module::decode(&encoded).unwrap(),
            &crate::verifier::VerifyConfig::default(),
        )
        .unwrap();
        assert_eq!(v.summary().data_bytes, 5);
        assert_eq!(v.data("memory"), Some(&b"image"[..]));
        assert_eq!(v.data("empty"), Some(&b""[..]));
        assert_eq!(v.data("missing"), None);
        assert_eq!(
            v.data("memory").unwrap().as_ptr(),
            v.module().const_bytes(id).unwrap().as_ptr()
        );
        raw.data.insert("memory".into(), wrong);
        assert!(verify_module(&raw, &crate::verifier::VerifyConfig::default()).is_err());
    }

    #[test]
    fn global_names_survive_round_trip_without_changing_storage() {
        use crate::verifier::{MAX_GLOBALS, VerifyConfig};
        let mut b = ModuleBuilder::new();
        b.set_global_name(21, "NEXT_PC").unwrap();
        b.set_global_name(0, "old").unwrap();
        b.set_global_name(0, "D0").unwrap();
        assert!(b.set_global_name(MAX_GLOBALS, "invalid").is_err());
        let f = b
            .declare_function(FunctionSig {
                arg_types: alloc::vec![I64],
                ret_types: alloc::vec![],
            })
            .unwrap();
        b.set_function_input_name(f, 0, "value").unwrap();
        let mut a = b.function_asm(f).unwrap();
        a.global_set(0, Reg(1)).ret(Reg::EFFECT, &[]);
        b.define_function(f, a).unwrap();
        b.export_function("run", f).unwrap();
        let bytes = b.build_verified().unwrap().encode();
        let mut raw = Module::decode(&bytes).unwrap();
        let v = verify_module_owned(raw.clone(), &VerifyConfig::default()).unwrap();
        assert_eq!(v.global_count(), 1);
        assert_eq!(
            v.interface().global_names().collect::<alloc::vec::Vec<_>>(),
            [(0, "D0"), (21, "NEXT_PC")]
        );
        assert!(alloc::format!("{}", crate::disasm::disassemble(&raw)).contains("D0"));
        assert_eq!(v.encode(), bytes);
        raw.strip_debug_names();
        assert_eq!(raw.global_name(0), None);
        assert_eq!(raw.function_input_name(f, 0), None);
        assert_eq!(
            verify_module_owned(raw, &VerifyConfig::default())
                .unwrap()
                .export("run"),
            Some(f)
        );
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
        let encoded = raw.encode().unwrap();
        let v = verify_module_owned(
            Module::decode(&encoded).unwrap(),
            &crate::verifier::VerifyConfig::default(),
        )
        .unwrap();
        assert_eq!(v.encode(), encoded);
        assert_eq!(v.entry(), Some(FuncId(1)));
        let summary = v.summary();
        assert_eq!(
            (
                summary.functions,
                summary.instructions,
                summary.exports,
                summary.function_names
            ),
            (2, 4, 2, 0)
        );
        let api = v.interface();
        assert_eq!(api.entry().unwrap().id(), FuncId(1));
        assert_eq!(
            api.exports()
                .map(|(n, _)| n)
                .collect::<alloc::vec::Vec<_>>(),
            ["alias", "evaluate"]
        );
        assert_eq!(v.export("main"), None);
        assert_eq!(v.export("evaluate"), v.entry());
        assert_eq!(v.export("alias"), v.entry());
        raw.entry = Some(FuncId(9));
        assert!(verify_module(&raw, &crate::verifier::VerifyConfig::default()).is_err());
        raw.entry = None;
        raw.exports.insert("bad".into(), FuncId(3));
        assert!(verify_module(&raw, &crate::verifier::VerifyConfig::default()).is_err());
    }
}
