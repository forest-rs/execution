// Copyright 2026 the Execution Tape Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Borrowed inspection of the exact artifact used by the interpreter.

use crate::contract::{ContractId, ContractKinds};
use core::fmt;
use core::mem::size_of;

use super::VerifiedProgram;
use crate::arena::{BytesHandle, StrHandle};
use crate::opcode::Opcode;
use crate::program::{Function, Pc, RegisterTypes, SpanEntry, SpanId, ValueType};
use crate::typed::{ExecFunc, RegCounts};
use crate::value::{AggHandle, Closure, Decimal, FuncId, Obj};

/// A borrowed function in a verified program, without decoding or copying its instructions.
///
/// The view exposes supported execution facts, not the interpreter's internal instruction or
/// register layout. All counts describe this function, including unreachable instructions.
#[derive(Clone, Copy)]
pub struct VerifiedFunction<'a> {
    pub(super) program: &'a VerifiedProgram,
    pub(super) id: FuncId,
    pub(super) definition: &'a Function,
    pub(super) executable: &'a ExecFunc,
}

impl fmt::Debug for VerifiedFunction<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VerifiedFunction")
            .field("id", &self.id)
            .field("arg_types", &self.arg_types())
            .field("ret_types", &self.ret_types())
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}

/// Function-local execution and storage requirements.
///
/// Byte counts use this build's layout and are not portable format sizes or allocator/RSS
/// measurements. Prepared-buffer counts exclude inline headers, the source program, and shared
/// signature caches. Frame counts exclude vector headers/capacity, call frames, payloads,
/// aggregates, and host-call scratch. They are a lower bound on execution-context storage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct FunctionStats {
    /// Encoded source bytecode length in bytes.
    pub bytecode_bytes: u32,
    /// Number of prepared instructions, including unreachable instructions.
    pub instruction_count: usize,
    /// Number of entries in the packed variable-length register operand buffer.
    pub operand_count: usize,
    /// Declared virtual register count, including the effect token and unused registers.
    pub virtual_registers: u32,
    /// Total class-local register slots, including Unit declarations and generated copy scratch.
    pub register_slots: usize,
    /// Bytes for the typed-bank elements of one frame; strings/bytes occupy handles only.
    /// Unit registers have no runtime bank or payload storage.
    pub register_bytes: usize,
    /// Bytes occupied by populated elements of this function's prepared buffers, including the
    /// table of registers initialized where its frames can pause, which inspection reads.
    pub prepared_used_bytes: usize,
    /// Bytes reserved by this function's prepared buffers, including spare capacity.
    pub prepared_capacity_bytes: usize,
}

/// A prepared instruction's source location, opcode and proofs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct InstructionInfo {
    /// Source byte offset within the function.
    pub pc: Pc,
    /// Lexical end of the instruction, not its control-flow successor.
    pub next_pc: Pc,
    /// Original bytecode opcode.
    pub opcode: Opcode,
    /// Resolved source span used by runtime tracing, if any.
    pub span: Option<SpanId>,
    /// True at the first instruction of a contiguous run of the same source span.
    ///
    /// This compares lexical neighbors within the function. A loop back to the
    /// same span's first instruction still hits a breakpoint there. Unmapped
    /// instructions never start a span.
    pub starts_span: bool,
    /// Whether this is a call or return whose contracts the verifier proved: every value it
    /// passes is known to satisfy its contract, so execution does not check them again. A
    /// closure call still checks the closure's environment. False for every other instruction.
    pub boundary_proved: bool,
}

impl<'a> VerifiedFunction<'a> {
    /// Returns the function's identifier in its originating program.
    #[must_use]
    pub fn id(self) -> FuncId {
        self.id
    }

    /// Borrows the function's encoded bytecode, as the verifier accepted it.
    ///
    /// Offsets into it are the [`Pc`]s that instructions, traps and traces report.
    #[must_use]
    pub fn bytecode(self) -> &'a [u8] {
        self.definition
            .bytecode(self.program.program())
            .expect("verified bytecode range")
    }

    /// Borrows the function's source span table, as `(pc_delta, span_id)` entries in pc order.
    ///
    /// [`InstructionInfo::span`] gives the span already resolved for each instruction.
    #[must_use]
    pub fn spans(self) -> &'a [SpanEntry] {
        self.definition
            .spans(self.program.program())
            .expect("verified span range")
    }

    /// Borrows declared virtual-register kinds, including unused registers and r0.
    #[must_use]
    pub fn register_types(self) -> RegisterTypes<'a> {
        self.definition
            .verified_register_types(self.program.program())
    }

    /// Returns value argument types, excluding the implicit effect token.
    #[must_use]
    pub fn arg_types(self) -> ContractKinds<'a> {
        self.definition
            .arg_types(self.program.program())
            .expect("verified argument range")
    }

    /// Returns return-value types.
    #[must_use]
    pub fn ret_types(self) -> ContractKinds<'a> {
        self.definition
            .ret_types(self.program.program())
            .expect("verified return range")
    }

    /// Borrows this function's authoritative argument contracts.
    #[must_use]
    pub fn arg_contracts(self) -> &'a [ContractId] {
        self.definition
            .arg_contracts(self.program.program())
            .expect("verified contracts")
    }

    /// Borrows this function's authoritative result contracts.
    #[must_use]
    pub fn ret_contracts(self) -> &'a [ContractId] {
        self.definition
            .ret_contracts(self.program.program())
            .expect("verified contracts")
    }

    /// Returns the number of slots in the register bank used by `value_type` for one frame.
    ///
    /// All host object type IDs share one bank, and `I32`, `U32` and `F32` share one bank of
    /// 32-bit slots. Unit counts describe declarations with no
    /// runtime bank or payload storage. This is a
    /// bank requirement, not a mapping from source register numbers to physical locations.
    #[must_use]
    pub fn register_slots(self, value_type: ValueType) -> usize {
        let counts = self.executable.reg_layout.counts;
        match value_type {
            ValueType::Unit => counts.unit,
            ValueType::Bool => counts.bools,
            ValueType::I64 => counts.i64s,
            ValueType::U64 => counts.u64s,
            ValueType::F64 => counts.f64s,
            ValueType::I32 | ValueType::U32 | ValueType::F32 => counts.w32s,
            ValueType::Decimal => counts.decimals,
            ValueType::Bytes => counts.bytes,
            ValueType::Str => counts.strs,
            ValueType::Obj(_) => counts.objs,
            ValueType::Agg => counts.aggs,
            ValueType::Func => counts.funcs,
            ValueType::Closure => counts.closures,
            ValueType::Exn => counts.exns,
            ValueType::Cont => counts.conts,
        }
    }

    /// Looks up an exact instruction boundary in logarithmic time.
    ///
    /// Returns `None` for operand bytes and offsets at or beyond the end of the
    /// function. A valid instruction can have no source span.
    #[must_use]
    pub fn instruction_at(self, pc: Pc) -> Option<InstructionInfo> {
        let index = self
            .executable
            .instrs
            .binary_search_by_key(&pc.0, |instruction| instruction.offset)
            .ok()?;
        self.instructions().nth(index)
    }

    /// Iterates prepared instruction locations without reparsing source bytecode.
    pub fn instructions(self) -> impl ExactSizeIterator<Item = InstructionInfo> + 'a {
        let source = self.bytecode();
        self.executable
            .instrs
            .iter()
            .enumerate()
            .map(move |(index, instruction)| {
                let span = self.executable.span_at_ix(index);
                InstructionInfo {
                    pc: Pc(instruction.offset),
                    next_pc: Pc(instruction.end),
                    opcode: crate::opcode::code_at(&source[instruction.offset as usize..])
                        .and_then(Opcode::from_code)
                        .expect("verified opcode"),
                    span,
                    starts_span: span.is_some()
                        && (index == 0 || self.executable.span_at_ix(index - 1) != span),
                    boundary_proved: instruction.instr.boundary_proved(),
                }
            })
    }

    /// Returns constant-time function-local execution and buffer statistics.
    #[must_use]
    pub fn stats(self) -> FunctionStats {
        let executable = self.executable;
        let init = self
            .program
            .init_table(self.id)
            .expect("verified function table");
        let buffers = [
            buffer_bytes(&executable.contract_checks),
            buffer_bytes(&executable.reg_layout.arg_regs),
            buffer_bytes(&executable.operands),
            buffer_bytes(&executable.instrs),
            buffer_bytes(&executable.span_by_instr_ix),
            (init.bytes(), init.bytes()),
        ];
        let counts = executable.reg_layout.counts;
        FunctionStats {
            bytecode_bytes: executable.byte_len,
            instruction_count: executable.instrs.len(),
            operand_count: executable.operands.len(),
            virtual_registers: self.definition.reg_count,
            register_slots: [
                counts.unit,
                counts.bools,
                counts.i64s,
                counts.u64s,
                counts.f64s,
                counts.w32s,
                counts.decimals,
                counts.bytes,
                counts.strs,
                counts.objs,
                counts.aggs,
                counts.funcs,
                counts.closures,
            ]
            .into_iter()
            .sum(),
            register_bytes: register_bytes(counts),
            prepared_used_bytes: buffers.iter().map(|&(used, _)| used).sum(),
            prepared_capacity_bytes: buffers.iter().map(|&(_, capacity)| capacity).sum(),
        }
    }
}

fn buffer_bytes<T>(buffer: &alloc::vec::Vec<T>) -> (usize, usize) {
    (
        buffer.len() * size_of::<T>(),
        buffer.capacity() * size_of::<T>(),
    )
}

fn register_bytes(counts: RegCounts) -> usize {
    counts.bools * size_of::<bool>()
        + counts.i64s * size_of::<i64>()
        + counts.u64s * size_of::<u64>()
        + counts.f64s * size_of::<f64>()
        + counts.w32s * size_of::<u32>()
        + counts.decimals * size_of::<Decimal>()
        + counts.bytes * size_of::<BytesHandle>()
        + counts.strs * size_of::<StrHandle>()
        + counts.objs * size_of::<Obj>()
        + counts.aggs * size_of::<AggHandle>()
        + counts.funcs * size_of::<FuncId>()
        + counts.closures * size_of::<Closure>()
        + counts.exns * size_of::<Option<alloc::sync::Arc<crate::vm::Exception>>>()
        + counts.conts * size_of::<crate::vm::ContRef>()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::asm::{Asm, FunctionSig, ProgramBuilder, Reg};
    use crate::disasm::disassemble_function;
    use crate::program::HostTypeId;
    use alloc::{format, vec, vec::Vec};

    #[test]
    fn unit_declarations_do_not_require_frame_payload_storage() {
        let mut body = Asm::new();
        // Effect token, argument, and unused declaration remain visible without a payload bank.
        body.set_register_types(vec![ValueType::Unit; 3]);
        body.ret(Reg::EFFECT, &[Reg(1)]);
        let mut builder = ProgramBuilder::new();
        let id = builder
            .push_function_checked(
                body,
                FunctionSig {
                    arg_types: vec![ValueType::Unit],
                    ret_types: vec![ValueType::Unit],
                },
            )
            .unwrap();
        let program = builder.build_verified().unwrap();
        let function = program.function(id).unwrap();
        assert_eq!(function.register_slots(ValueType::Unit), 3);
        assert_eq!(function.stats().register_bytes, 0);
    }

    #[test]
    fn signatures_and_bank_requirements_describe_one_function() {
        let types = vec![
            ValueType::Unit,
            ValueType::Bool,
            ValueType::I64,
            ValueType::U64,
            ValueType::F64,
            ValueType::Decimal,
            ValueType::Bytes,
            ValueType::Str,
            ValueType::Obj(HostTypeId(11)),
            ValueType::Obj(HostTypeId(22)),
            ValueType::Agg,
            ValueType::Func,
            ValueType::Closure,
        ];
        let mut body = Asm::new();
        body.set_register_types(vec![
            ValueType::Unit,
            ValueType::Unit,
            ValueType::Bool,
            ValueType::I64,
            ValueType::U64,
            ValueType::F64,
            ValueType::Decimal,
            ValueType::Bytes,
            ValueType::Str,
            ValueType::Obj(HostTypeId(11)),
            ValueType::Obj(HostTypeId(22)),
            ValueType::Agg,
            ValueType::Func,
            ValueType::Closure,
        ]);
        body.ret(
            Reg::EFFECT,
            &(1..=u32::try_from(types.len()).unwrap())
                .map(Reg)
                .collect::<Vec<_>>(),
        );
        let mut pb = ProgramBuilder::new();
        let id = pb
            .push_function_checked(
                body,
                FunctionSig {
                    arg_types: types.clone(),
                    ret_types: types.clone(),
                },
            )
            .unwrap();
        let mut unrelated = Asm::new();
        unrelated.set_register_types(vec![ValueType::Unit]);
        unrelated.ret(Reg::EFFECT, &[]);
        let other = pb
            .push_function_checked(
                unrelated,
                FunctionSig {
                    arg_types: vec![],
                    ret_types: vec![],
                },
            )
            .unwrap();
        pb.set_function_name(other, "unrelated sentinel").unwrap();
        let p = pb.build_verified().unwrap();
        let f = p.function(id).unwrap();
        assert_eq!(f.id(), id);
        assert_eq!(f.arg_types(), types);
        assert_eq!(f.ret_types(), types);
        assert_eq!(
            p.functions().map(|f| f.id()).collect::<Vec<_>>(),
            [id, other]
        );
        assert!(p.function(FuncId(99)).is_none());
        for ty in &types {
            assert_eq!(
                f.register_slots(*ty),
                if matches!(ty, ValueType::Unit | ValueType::Obj(_)) {
                    2
                } else {
                    1
                }
            );
        }
        assert_eq!(f.register_slots(ValueType::Obj(HostTypeId(999))), 2);
        let stats = f.stats();
        assert_eq!(stats.instruction_count, 1);
        assert_eq!(stats.operand_count, types.len());
        assert_eq!(stats.virtual_registers as usize, types.len() + 1);
        assert_eq!(stats.register_slots, types.len() + 1);
        assert!(stats.register_bytes > 0);
        assert!(stats.register_bytes < stats.register_slots * size_of::<crate::value::Value>());
        assert!(stats.prepared_used_bytes > 0);
        assert!(stats.prepared_capacity_bytes >= stats.prepared_used_bytes);
        assert!(!format!("{f:?}").contains("unrelated sentinel"));
    }

    #[test]
    fn contract_views_borrow_only_the_selected_signature() {
        use crate::asm::{FunctionAbi, Reg};
        use crate::contract::Contract;
        let mut pb = ProgramBuilder::new();
        let integer = pb.contract(Contract::Kind(ValueType::I64)).unwrap();
        let opaque = pb.contract(Contract::Kind(ValueType::Agg)).unwrap();
        let first = pb.contract(Contract::Tuple(&[Some(integer)])).unwrap();
        let last = pb.contract(Contract::Tuple(&[])).unwrap();
        let mut body = Asm::new();
        body.set_register_types(vec![
            ValueType::Unit,
            ValueType::Agg,
            ValueType::Agg,
            ValueType::Agg,
        ]);
        body.ret(Reg::EFFECT, &[Reg(1)]);
        let id = pb
            .push_function_checked(
                body,
                FunctionAbi {
                    args: vec![first.into(), opaque.into(), last.into()],
                    rets: vec![first.into()],
                },
            )
            .unwrap();
        let mut unrelated = Asm::new();
        unrelated.set_register_types(vec![ValueType::Unit]);
        unrelated.ret(Reg::EFFECT, &[]);
        pb.push_function_checked(
            unrelated,
            FunctionSig {
                arg_types: vec![],
                ret_types: vec![],
            },
        )
        .unwrap();
        let p = pb.build_verified().unwrap();
        let function = p.function(id).unwrap();
        assert_eq!(function.arg_contracts(), &[first, opaque, last]);
        assert_eq!(function.ret_contracts(), &[first]);
        assert_eq!(
            p.program().contracts.get(first),
            Some(Contract::Tuple(&[Some(integer)]))
        );
    }

    #[test]
    fn prepared_instruction_locations_match_source_decoding_and_runtime_spans() {
        let first_span = SpanId::new(5);
        let last_span = SpanId::new(7);
        let mut body = Asm::new();
        body.set_register_types(vec![ValueType::Unit, ValueType::Bool]);
        let yes = body.label();
        let no = body.label();
        body.const_bool(Reg(1), true);
        body.span(first_span);
        body.br(Reg(1), yes, no);
        body.place(yes).unwrap();
        body.ret(Reg::EFFECT, &[]);
        body.place(no).unwrap();
        body.span(last_span);
        body.ret(Reg::EFFECT, &[]);
        let mut pb = ProgramBuilder::new();
        let id = pb
            .push_function_checked(
                body,
                FunctionSig {
                    arg_types: vec![],
                    ret_types: vec![],
                },
            )
            .unwrap();
        let p = pb.build_verified().unwrap();
        let f = p.function(id).unwrap();
        let instructions: Vec<_> = f.instructions().collect();
        let source = disassemble_function(p.program(), id).unwrap();
        let source: Vec<_> = source.instrs().map(|i| (i.pc(), i.opcode())).collect();
        assert_eq!(
            instructions
                .iter()
                .map(|i| (i.pc, i.opcode))
                .collect::<Vec<_>>(),
            source
        );
        assert_eq!(
            instructions.iter().map(|i| i.span).collect::<Vec<_>>(),
            [None, Some(first_span), Some(first_span), Some(last_span)]
        );
        assert_eq!(
            instructions
                .iter()
                .map(|i| i.starts_span)
                .collect::<Vec<_>>(),
            [false, true, false, true]
        );
        for offset in 0..=f.stats().bytecode_bytes {
            let pc = Pc(offset);
            assert_eq!(
                f.instruction_at(pc),
                instructions.iter().copied().find(|info| info.pc == pc)
            );
        }
        assert_eq!(f.instruction_at(Pc(u32::MAX)), None);
        for pair in instructions.windows(2) {
            assert_eq!(pair[0].next_pc, pair[1].pc);
        }
        assert_eq!(
            instructions.last().unwrap().next_pc,
            Pc(f.stats().bytecode_bytes)
        );
        assert_eq!(f.instructions().len(), f.stats().instruction_count);
    }

    #[test]
    fn bytecode_and_spans_are_the_verified_source() {
        let span = SpanId::new(3);
        let mut body = Asm::new();
        body.set_register_types(vec![ValueType::Unit, ValueType::I64]);
        body.span(span)
            .const_i64(Reg(1), 42)
            .ret(Reg::EFFECT, &[Reg(1)]);
        let mut pb = ProgramBuilder::new();
        let id = pb
            .push_function_checked(
                body,
                FunctionSig {
                    arg_types: vec![],
                    ret_types: vec![ValueType::I64],
                },
            )
            .unwrap();
        let p = pb.build_verified().unwrap();
        let f = p.function(id).unwrap();
        let definition = p.program().function(id).unwrap();
        assert_eq!(f.bytecode(), definition.bytecode(p.program()).unwrap());
        assert!(f.instruction_at(Pc(0)).unwrap().starts_span);
        assert_eq!(f.spans(), definition.spans(p.program()).unwrap());
        assert_eq!(f.bytecode().len(), f.stats().bytecode_bytes as usize);
        assert_eq!(
            f.spans()
                .iter()
                .map(|entry| entry.span_id)
                .collect::<Vec<_>>(),
            [span]
        );
    }
}
