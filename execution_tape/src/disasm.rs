// Copyright 2026 the Execution Tape Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Disassembler for `execution_tape` programs.
//!
//! This module provides:
//! - A structured view (`Disassembly`, `InstrView`) for tooling/tests.
//! - A stable, human-readable text format via [`core::fmt::Display`].
//!
//! The disassembly format is intentionally “assembly-like” (one instruction per line, label
//! resolution for branch targets) so it can plausibly be parsed in the future.

#![allow(clippy::module_name_repetitions, reason = "public API module")]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use crate::bytecode::{BytecodeError, DecodedInstr, Instr, decode_instructions};
use crate::format::DecodeError;
use crate::module::{
    CallSigId, ConstId, ElemTypeId, HostSigId, LinkId, Module, Pc, Reg, TagId, TypeId, ValueType,
};
use crate::opcode::{Opcode, OperandRole};
pub use crate::register_operands::{RegIter, RegList};
use crate::value::{Decimal, DecimalRounding, FuncId};
use crate::verifier::VerifiedModule;

/// Disassembles `program` into a structured view.
///
/// This is best-effort: if a function fails to decode, the error is recorded in the returned
/// [`FunctionDisassembly`] and other functions may still be disassembled.
#[must_use]
pub fn disassemble(program: &Module) -> Disassembly<'_> {
    let mut functions: Vec<FunctionDisassembly<'_>> = Vec::with_capacity(program.functions.len());
    for ix in 0..program.functions.len() {
        let func_id = FuncId(u32::try_from(ix).unwrap_or(u32::MAX));
        functions.push(
            disassemble_function(program, func_id)
                .unwrap_or_else(|e| FunctionDisassembly::from_error(program, func_id, e)),
        );
    }
    Disassembly {
        module: program,
        functions,
    }
}

/// Disassembles a [`VerifiedModule`].
///
/// This decodes the underlying [`Module`] bytecode to show source virtual-register operands.
/// For prepared instruction locations, register-bank requirements, and aggregate contracts, use
/// [`VerifiedModule::function`] or [`VerifiedModule::functions`] without decoding bytecode.
#[must_use]
pub fn disassemble_verified(program: &VerifiedModule) -> Disassembly<'_> {
    disassemble(program.module())
}

/// Disassembles a single function from `program`.
///
/// Returns [`DisasmError`] if the function is missing or its bytecode cannot be decoded.
/// For instruction locations alone, [`VerifiedModule::functions`] lets you iterate
/// already verified instructions without decoding the function again.
pub fn disassemble_function(
    program: &Module,
    func: FuncId,
) -> Result<FunctionDisassembly<'_>, DisasmError> {
    let func_def = program
        .functions
        .get(func.0 as usize)
        .ok_or(DisasmError::Decode(DecodeError::OutOfBounds))?;
    let bytes = func_def.bytecode(program).map_err(DisasmError::Decode)?;
    let decoded = decode_instructions(bytes).map_err(DisasmError::from_bytecode)?;
    Ok(FunctionDisassembly {
        program,
        func,
        decoded: Ok(decoded),
    })
}

impl<'a> FunctionDisassembly<'a> {
    fn from_error(program: &'a Module, func: FuncId, err: DisasmError) -> Self {
        Self {
            program,
            func,
            decoded: Err(err),
        }
    }

    /// Returns the underlying program reference.
    #[must_use]
    pub fn module(&self) -> &Module {
        self.program
    }

    /// Returns the disassembled function id.
    #[must_use]
    pub fn func(&self) -> FuncId {
        self.func
    }

    /// Returns the decode error, if the function could not be disassembled.
    #[must_use]
    pub fn error(&self) -> Option<&DisasmError> {
        self.decoded.as_ref().err()
    }

    /// Iterates the decoded instruction stream as lightweight [`InstrView`] values.
    pub fn instrs(&self) -> impl Iterator<Item = InstrView<'_>> + '_ {
        let decoded: &[DecodedInstr] = match &self.decoded {
            Ok(v) => v,
            Err(_) => &[],
        };
        decoded
            .iter()
            .map(move |di| instr_view(self.program, self.func, di))
    }

    /// Looks up one exact source instruction/declaration boundary in logarithmic time.
    /// Returns `None` for an absent PC or when decoding failed.
    #[must_use]
    pub fn instruction(&self, pc: Pc) -> Option<InstrView<'_>> {
        let decoded = self.decoded.as_ref().ok()?;
        let index = decoded
            .binary_search_by_key(&pc.0, |instruction| instruction.offset)
            .ok()?;
        Some(instr_view(self.program, self.func, &decoded[index]))
    }

    /// Maps a source instruction or declaration PC to its first executable instruction PC.
    ///
    /// Declarations carry no fuel or trace events. Returns `None` for non-boundaries, decode
    /// errors, or declarations with no following instruction. This does not verify control flow.
    #[must_use]
    pub fn executable_pc(&self, pc: Pc) -> Option<Pc> {
        let decoded = self.decoded.as_ref().ok()?;
        let ix = decoded.binary_search_by_key(&pc.0, |di| di.offset).ok()?;
        decoded[ix..]
            .iter()
            .find(|di| !matches!(di.instr, Instr::Block { .. }))
            .map(|di| Pc(di.offset))
    }

    /// Computes label indices for this function.
    ///
    /// Labels are derived from control-flow targets (`br`/`jmp`), block declarations, catch
    /// clause targets, plus the function entry (`pc=0`).
    /// If the function failed to decode, this returns an empty label set.
    #[must_use]
    pub fn labels(&self) -> Labels {
        if self.error().is_some() {
            return Labels { pcs: Vec::new() };
        }

        let mut pcs: Vec<Pc> = Vec::new();
        pcs.push(Pc(0));
        for iv in self.instrs() {
            if matches!(iv.decoded.instr, Instr::Block { .. }) {
                pcs.push(iv.pc());
            }
            crate::instr_operands::visit_pcs(&iv.decoded.instr, |pc| pcs.push(Pc(pc)));
        }
        if let Some(function) = self.program.functions.get(self.func.0 as usize)
            && let Ok(regions) = function.regions(self.program)
        {
            for region in regions {
                if let Ok(clauses) = self.program.region_clauses(region) {
                    pcs.extend(clauses.iter().map(|clause| clause.target()));
                }
            }
        }
        pcs.sort_unstable();
        pcs.dedup();
        Labels { pcs }
    }
}

/// Label indices for a function disassembly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Labels {
    pcs: Vec<Pc>,
}

impl Labels {
    /// Returns the sorted label pcs.
    #[must_use]
    pub fn pcs(&self) -> &[Pc] {
        &self.pcs
    }

    /// Returns the label index for `pc` if it is labeled.
    #[must_use]
    pub fn label_index(&self, pc: Pc) -> Option<usize> {
        self.pcs.binary_search(&pc).ok()
    }
}

/// A program disassembly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Disassembly<'a> {
    /// The program that was disassembled.
    pub module: &'a Module,
    /// Per-function disassemblies in `FuncId` order.
    pub functions: Vec<FunctionDisassembly<'a>>,
}

/// A single-function disassembly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FunctionDisassembly<'a> {
    program: &'a Module,
    func: FuncId,
    decoded: Result<Vec<DecodedInstr>, DisasmError>,
}

/// A disassembly error.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum DisasmError {
    /// The underlying data failed to decode.
    Decode(DecodeError),
    /// An instruction starts with an unassigned opcode.
    UnknownOpcode {
        /// Byte offset of the opcode.
        pc: Pc,
        /// The unassigned code: the lone byte, or `prefix << 8 | byte` (see [`Opcode::code`]).
        opcode: u16,
    },
}

impl fmt::Display for DisasmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Decode(error) => write!(f, "cannot decode function: {error}"),
            Self::UnknownOpcode { pc, opcode } => {
                write!(f, "unknown opcode {opcode:#04x} at pc {pc:04x}")
            }
        }
    }
}

impl core::error::Error for DisasmError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Decode(error) => Some(error),
            Self::UnknownOpcode { .. } => None,
        }
    }
}

impl DisasmError {
    fn from_bytecode(e: BytecodeError) -> Self {
        match e {
            BytecodeError::Decode(e) => Self::Decode(e),
            BytecodeError::UnknownOpcode { offset, opcode } => Self::UnknownOpcode {
                pc: Pc(offset),
                opcode,
            },
        }
    }
}

/// A register-like operand split for call-like instructions.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct CallOperands<'a> {
    /// Effect output register (`eff_out`).
    pub eff_out: Reg,
    /// Call target (function or host signature).
    pub callee: CallTarget<'a>,
    /// Effect input register (`eff_in`).
    pub eff_in: Reg,
    /// Argument registers.
    pub args: RegList<'a>,
    /// Return registers.
    pub rets: RegList<'a>,
}

/// The callee for a call-like instruction.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum CallTarget<'a> {
    /// A program function by id.
    Func(FuncId),
    /// A host signature table entry (id and best-effort resolved symbol).
    HostSig(HostSigId, Option<&'a str>),
    /// A register-held callee plus an expected call signature id.
    Indirect {
        /// Expected call signature table id.
        call_sig: CallSigId,
        /// Register holding the dynamic callee value.
        callee: Reg,
    },
    /// The function a link of the calling unit names when the call executes.
    Link {
        /// Link table id.
        link: LinkId,
        /// Best-effort resolved link name.
        name: Option<&'a str>,
    },
    /// A guarded link's target when the keys match the calling unit's guard, and its fallback
    /// otherwise.
    GuardedLink {
        /// Link table id.
        link: LinkId,
        /// Best-effort resolved link name.
        name: Option<&'a str>,
        /// Guard key registers.
        keys: RegList<'a>,
    },
}

/// Disassembled instruction operands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Operands<'a> {
    /// Typed parameter declaration; no runtime instruction is emitted.
    Block {
        /// Destination registers in declaration order.
        params: RegList<'a>,
    },
    /// Jump with simultaneous arguments.
    JmpArgs {
        /// Target header PC.
        pc_target: Pc,
        /// Source registers in parameter order.
        args: RegList<'a>,
    },
    /// Branch argument storage. Use [`InstrView::edge`] for per-arm borrowed views.
    BrArgs {
        /// Condition register.
        cond: Reg,
        /// True target header PC.
        pc_true: Pc,
        /// False target header PC.
        pc_false: Pc,
        /// Number of arguments belonging to the true arm.
        true_arg_count: u32,
        /// True then false arguments (one owned list in the decoded source).
        args: RegList<'a>,
    },
    /// Most instructions: `dst` + `srcs` + optional immediate/index.
    Simple,
    /// `br cond, pc_true, pc_false`.
    Br {
        /// Condition register.
        cond: Reg,
        /// Jump target if `cond` is true.
        pc_true: Pc,
        /// Jump target if `cond` is false.
        pc_false: Pc,
    },
    /// Indexed branch with a fallback.
    BrTable {
        /// Integer selector.
        index: Reg,
        /// Zero-based table of byte offsets.
        targets: &'a [u32],
        /// Fallback target.
        default: Pc,
    },
    /// `jmp pc_target`.
    Jmp {
        /// Jump target pc.
        pc_target: Pc,
    },
    /// `call eff_out, func_id, eff_in, args..., rets...`.
    Call(CallOperands<'a>),
    /// A terminating call with the enclosing function's return destination.
    TailCall {
        /// Direct, register-held or linked function.
        callee: CallTarget<'a>,
        /// Effect input.
        eff_in: Reg,
        /// Explicit arguments.
        args: RegList<'a>,
    },
    /// `ret eff_in, rets...`.
    Ret {
        /// Effect register.
        eff: Reg,
        /// Return registers.
        rets: RegList<'a>,
    },
    /// `throw eff_in, tag, payload...`.
    Throw {
        /// Effect register.
        eff: Reg,
        /// Raised exception tag.
        tag: TagId,
        /// Best-effort resolved tag name.
        name: Option<&'a str>,
        /// Payload registers in tag order.
        payload: RegList<'a>,
    },
    /// `throw_ref eff_in, exn`.
    ThrowRef {
        /// Effect register.
        eff: Reg,
        /// Exception reference register.
        exn: Reg,
    },
}

/// A borrowed source control-flow edge.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct BlockEdge<'a> {
    /// Target declaration or unparameterized source PC.
    pub target: Pc,
    /// Incoming argument registers in parameter order.
    pub args: RegList<'a>,
}

/// A table/index-like immediate operand.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum InputIndex {
    /// Trap code for [`Opcode::Trap`].
    TrapCode(u32),
    /// Constant pool index for [`Opcode::ConstPool`].
    Const(ConstId),
    /// Host signature table index for [`Opcode::HostCall`].
    HostSig(HostSigId),
    /// Function index for [`Opcode::Call`].
    Func(FuncId),
    /// Struct type index for [`Opcode::StructNew`].
    Type(TypeId),
    /// Array element type index for [`Opcode::ArrayNew`].
    ElemType(ElemTypeId),
    /// Exception tag index for [`Opcode::Throw`].
    Tag(TagId),
    /// Link table index for [`Opcode::CallLink`].
    Link(LinkId),
    /// Generic immediate index (tuple/struct/array access, decimal scale, etc.).
    Index(u32),
    /// Rounding-mode byte for [`Opcode::DecRescale`] and [`Opcode::DecDiv`].
    ///
    /// Kept raw because disassembly also reads unverified modules; [`DecimalRounding::from_byte`]
    /// decodes it.
    Rounding(u8),
}

/// A single disassembled instruction view.
///
/// This is a lightweight view over the decoded instruction stream: it does not allocate, and
/// exposes read/write register iterators.
#[derive(Copy, Clone, Debug)]
pub struct InstrView<'a> {
    program: &'a Module,
    func: FuncId,
    decoded: &'a DecodedInstr,
}

impl<'a> InstrView<'a> {
    /// Returns a virtual register's declared kind, or `None` for malformed or missing metadata.
    #[must_use]
    pub fn register_type(&self, reg: Reg) -> Option<ValueType> {
        let function = self.program.functions.get(self.func.0 as usize)?;
        function.register_type(self.program, reg).ok()
    }

    /// Function containing this instruction.
    #[must_use]
    pub fn func(&self) -> FuncId {
        self.func
    }

    /// Byte offset (pc) within the function bytecode stream.
    #[must_use]
    pub fn pc(&self) -> Pc {
        Pc(self.decoded.offset)
    }

    /// Decoded opcode.
    #[must_use]
    pub fn opcode(&self) -> Opcode {
        self.decoded.opcode
    }

    /// Returns `true` if this instruction is a terminator (e.g. `br`, `jmp`, `ret`, `trap`).
    #[must_use]
    pub fn is_terminator(&self) -> bool {
        self.opcode().is_terminator()
    }

    /// Primary destination register, when the instruction has a clear single `dst`.
    ///
    /// Overflow-checked arithmetic also writes a `bool` flag; [`Self::writes`] yields both.
    #[must_use]
    pub fn dst(&self) -> Option<Reg> {
        self.decoded.instr.writes().next().map(Reg)
    }

    /// Optional debug name for a global read, write or presence test.
    #[must_use]
    pub fn global_name(&self) -> Option<&str> {
        match &self.decoded.instr {
            Instr::GlobalHas { index, .. }
            | Instr::GlobalGet { index, .. }
            | Instr::GlobalSet { index, .. } => self.program.global_name(*index),
            _ => None,
        }
    }

    /// Optional index-like immediate operand (const pool, host sig table, type ids, etc.).
    #[must_use]
    pub fn input_index(&self) -> Option<InputIndex> {
        if let Instr::Throw { tag, .. } = &self.decoded.instr {
            return Some(InputIndex::Tag(TagId(*tag)));
        }
        if let Instr::CallLink { link, .. }
        | Instr::CallLinkGuard { link, .. }
        | Instr::TailCallLink { link, .. }
        | Instr::TailCallLinkGuard { link, .. } = &self.decoded.instr
        {
            return Some(InputIndex::Link(LinkId(*link)));
        }
        let operands = self.opcode().operands();
        // Keep the behavior stable: if there are multiple index-like roles, prefer the first one.
        if operands
            .iter()
            .any(|o| matches!(o.role, OperandRole::TrapCode))
        {
            let Instr::Trap { code } = &self.decoded.instr else {
                return None;
            };
            return Some(InputIndex::TrapCode(*code));
        }
        if operands
            .iter()
            .any(|o| matches!(o.role, OperandRole::Const))
        {
            let Instr::ConstPool { idx, .. } = &self.decoded.instr else {
                return None;
            };
            return Some(InputIndex::Const(*idx));
        }
        if operands
            .iter()
            .any(|o| matches!(o.role, OperandRole::HostSig))
        {
            let Instr::HostCall { host_sig, .. } = &self.decoded.instr else {
                return None;
            };
            return Some(InputIndex::HostSig(*host_sig));
        }
        if operands.iter().any(|o| matches!(o.role, OperandRole::Func)) {
            let func_id: FuncId = match &self.decoded.instr {
                Instr::Call { func_id, .. } | Instr::TailCall { func_id, .. } => *func_id,
                Instr::ConstFunc { func_id, .. } => *func_id,
                _ => return None,
            };
            return Some(InputIndex::Func(func_id));
        }
        if operands.iter().any(|o| matches!(o.role, OperandRole::Type)) {
            let Instr::StructNew { type_id, .. } = &self.decoded.instr else {
                return None;
            };
            return Some(InputIndex::Type(*type_id));
        }
        if operands
            .iter()
            .any(|o| matches!(o.role, OperandRole::ElemType))
        {
            let Instr::ArrayNew { elem_type_id, .. } = &self.decoded.instr else {
                return None;
            };
            return Some(InputIndex::ElemType(*elem_type_id));
        }
        if operands
            .iter()
            .any(|o| matches!(o.role, OperandRole::Index | OperandRole::FieldIndex))
        {
            let ix: u32 = match &self.decoded.instr {
                Instr::TupleGet { index, .. } => *index,
                Instr::StructGet { field_index, .. } => *field_index,
                Instr::ArrayGetImm { index, .. } => *index,
                Instr::BytesGetImm { index, .. } => *index,
                Instr::GlobalHas { index, .. }
                | Instr::GlobalGet { index, .. }
                | Instr::GlobalSet { index, .. } => *index,
                Instr::ObjField { field, .. } | Instr::ObjSetField { field, .. } => *field,
                _ => return None,
            };
            return Some(InputIndex::Index(ix));
        }
        // `dec.rescale`/`dec.div` read their scale from a register; only the rounding mode is an
        // immediate there.
        if operands
            .iter()
            .any(|o| matches!(o.role, OperandRole::Rounding))
        {
            let (Instr::DecRescale { rounding, .. } | Instr::DecDiv { rounding, .. }) =
                &self.decoded.instr
            else {
                return None;
            };
            return Some(InputIndex::Rounding(*rounding));
        }
        if operands
            .iter()
            .any(|o| matches!(o.role, OperandRole::Scale))
        {
            let scale: u8 = match &self.decoded.instr {
                Instr::I64ToDec { scale, .. } | Instr::U64ToDec { scale, .. } => *scale,
                _ => return None,
            };
            return Some(InputIndex::Index(u32::from(scale)));
        }
        None
    }

    /// Resolved host symbol for `host_call` (best-effort).
    #[must_use]
    pub fn host_op_symbol(&self) -> Option<&'a str> {
        let Instr::HostCall { host_sig, .. } = &self.decoded.instr else {
            return None;
        };
        host_sig_symbol(self.program, *host_sig)
    }

    /// Literal constant value for `const.*` instructions (and best-effort for `const.pool`).
    #[must_use]
    pub fn const_value(&self) -> Option<ConstValue<'a>> {
        match &self.decoded.instr {
            Instr::ConstUnit { .. } => Some(ConstValue::Unit),
            Instr::ConstBool { imm, .. } => Some(ConstValue::Bool(*imm)),
            Instr::ConstI64 { imm, .. } => Some(ConstValue::I64(*imm)),
            Instr::ConstU64 { imm, .. } => Some(ConstValue::U64(*imm)),
            Instr::ConstF64 { bits, .. } => Some(ConstValue::F64Bits(*bits)),
            Instr::ConstI32 { imm, .. } => Some(ConstValue::I32(*imm)),
            Instr::ConstU32 { imm, .. } => Some(ConstValue::U32(*imm)),
            Instr::ConstF32 { bits, .. } => Some(ConstValue::F32Bits(*bits)),
            Instr::ConstDecimal { value, .. } => Some(ConstValue::Decimal(*value)),
            Instr::ConstPool { idx, .. } => const_pool_value(self.program, *idx),
            _ => None,
        }
    }

    /// Full-fidelity operands for instructions that don't fit the `dst/srcs/input_index` shape.
    #[must_use]
    pub fn operands(&self) -> Operands<'a> {
        let opcode = self.opcode();
        if opcode.is_call_like() {
            return match &self.decoded.instr {
                Instr::TailCall {
                    func_id,
                    eff_in,
                    args,
                } => Operands::TailCall {
                    callee: CallTarget::Func(*func_id),
                    eff_in: Reg(*eff_in),
                    args: RegList::new(args),
                },
                Instr::TailCallIndirect {
                    call_sig,
                    callee,
                    eff_in,
                    args,
                } => Operands::TailCall {
                    callee: CallTarget::Indirect {
                        call_sig: CallSigId(*call_sig),
                        callee: Reg(*callee),
                    },
                    eff_in: Reg(*eff_in),
                    args: RegList::new(args),
                },
                Instr::Call {
                    eff_out,
                    func_id,
                    eff_in,
                    args,
                    rets,
                } => Operands::Call(CallOperands {
                    eff_out: Reg(*eff_out),
                    callee: CallTarget::Func(*func_id),
                    eff_in: Reg(*eff_in),
                    args: RegList::new(args),
                    rets: RegList::new(rets),
                }),
                Instr::HostCall {
                    eff_out,
                    host_sig,
                    eff_in,
                    args,
                    rets,
                } => Operands::Call(CallOperands {
                    eff_out: Reg(*eff_out),
                    callee: CallTarget::HostSig(*host_sig, self.host_op_symbol()),
                    eff_in: Reg(*eff_in),
                    args: RegList::new(args),
                    rets: RegList::new(rets),
                }),
                Instr::CallIndirect {
                    eff_out,
                    call_sig,
                    callee,
                    eff_in,
                    args,
                    rets,
                } => Operands::Call(CallOperands {
                    eff_out: Reg(*eff_out),
                    callee: CallTarget::Indirect {
                        call_sig: CallSigId(*call_sig),
                        callee: Reg(*callee),
                    },
                    eff_in: Reg(*eff_in),
                    args: RegList::new(args),
                    rets: RegList::new(rets),
                }),
                Instr::TailCallLink { link, eff_in, args } => Operands::TailCall {
                    callee: CallTarget::Link {
                        link: LinkId(*link),
                        name: self.program.link_name(LinkId(*link)),
                    },
                    eff_in: Reg(*eff_in),
                    args: RegList::new(args),
                },
                Instr::TailCallLinkGuard {
                    link,
                    eff_in,
                    keys,
                    args,
                } => Operands::TailCall {
                    callee: CallTarget::GuardedLink {
                        link: LinkId(*link),
                        name: self.program.link_name(LinkId(*link)),
                        keys: RegList::new(keys),
                    },
                    eff_in: Reg(*eff_in),
                    args: RegList::new(args),
                },
                Instr::CallLink {
                    eff_out,
                    link,
                    eff_in,
                    args,
                    rets,
                } => Operands::Call(CallOperands {
                    eff_out: Reg(*eff_out),
                    callee: CallTarget::Link {
                        link: LinkId(*link),
                        name: self.program.link_name(LinkId(*link)),
                    },
                    eff_in: Reg(*eff_in),
                    args: RegList::new(args),
                    rets: RegList::new(rets),
                }),
                Instr::CallLinkGuard {
                    eff_out,
                    link,
                    eff_in,
                    keys,
                    args,
                    rets,
                } => Operands::Call(CallOperands {
                    eff_out: Reg(*eff_out),
                    callee: CallTarget::GuardedLink {
                        link: LinkId(*link),
                        name: self.program.link_name(LinkId(*link)),
                        keys: RegList::new(keys),
                    },
                    eff_in: Reg(*eff_in),
                    args: RegList::new(args),
                    rets: RegList::new(rets),
                }),
                Instr::Ret { eff_in, rets } => Operands::Ret {
                    eff: Reg(*eff_in),
                    rets: RegList::new(rets),
                },
                _ => Operands::Simple,
            };
        }

        match &self.decoded.instr {
            Instr::Block { params } => Operands::Block {
                params: RegList::new(params),
            },
            Instr::JmpArgs { pc_target, args } => Operands::JmpArgs {
                pc_target: Pc(*pc_target),
                args: RegList::new(args),
            },
            Instr::BrArgs {
                cond,
                pc_true,
                pc_false,
                true_arg_count,
                args,
            } => Operands::BrArgs {
                cond: Reg(*cond),
                pc_true: Pc(*pc_true),
                pc_false: Pc(*pc_false),
                true_arg_count: *true_arg_count,
                args: RegList::new(args),
            },
            Instr::Br {
                cond,
                pc_true,
                pc_false,
            } => Operands::Br {
                cond: Reg(*cond),
                pc_true: Pc(*pc_true),
                pc_false: Pc(*pc_false),
            },
            Instr::BrTable {
                index,
                targets,
                pc_default,
            } => Operands::BrTable {
                index: Reg(*index),
                targets,
                default: Pc(*pc_default),
            },
            Instr::Jmp { pc_target } => Operands::Jmp {
                pc_target: Pc(*pc_target),
            },
            Instr::Throw { eff_in, tag, args } => Operands::Throw {
                eff: Reg(*eff_in),
                tag: TagId(*tag),
                name: self.program.tag_name(TagId(*tag)),
                payload: RegList::new(args),
            },
            Instr::ThrowRef { eff_in, exn } => Operands::ThrowRef {
                eff: Reg(*eff_in),
                exn: Reg(*exn),
            },
            _ => Operands::Simple,
        }
    }

    /// Returns a source edge. Jump/true is arm zero and false is arm one.
    /// Table arms follow index order with the default last.
    ///
    /// Malformed argument splits return `None`; the verifier reports a structured error.
    #[must_use]
    pub fn edge(&self, arm: usize) -> Option<BlockEdge<'a>> {
        self.decoded
            .instr
            .edge(arm)
            .map(|(target, args)| BlockEdge {
                target: Pc(target),
                args: RegList::new(args),
            })
    }

    /// Registers read by this instruction (best-effort; intended for tooling/dataflow).
    #[must_use]
    pub fn reads(&self) -> RegIter<'a> {
        RegIter::from_operands(self.decoded.instr.reads())
    }

    /// Registers written by this instruction (best-effort; intended for tooling/dataflow).
    #[must_use]
    pub fn writes(&self) -> RegIter<'a> {
        RegIter::from_operands(self.decoded.instr.writes())
    }
}

/// A literal constant value.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ConstValue<'a> {
    /// `()`.
    Unit,
    /// Boolean literal.
    Bool(bool),
    /// Signed 64-bit integer literal.
    I64(i64),
    /// Unsigned 64-bit integer literal.
    U64(u64),
    /// IEEE 754 bits for an `f64` constant.
    F64Bits(u64),
    /// Signed 32-bit integer literal.
    I32(i32),
    /// Unsigned 32-bit integer literal.
    U32(u32),
    /// IEEE 754 bits for an `f32` constant.
    F32Bits(u32),
    /// Decimal literal.
    Decimal(Decimal),
    /// Bytes constant (borrowed from the program constant pool).
    Bytes(&'a [u8]),
    /// UTF-8 string constant (borrowed from the program constant pool).
    Str(&'a str),
}

#[cfg(any())]
fn instr_view<'a>(program: &'a Module, func: FuncId, di: DecodedInstr) -> InstrView<'a> {
    let opcode = Opcode::from_u8(di.opcode).unwrap();
    let mut view = InstrView {
        func,
        pc: di.offset,
        opcode,
        dst: None,
        srcs: Vec::new(),
        input_index: None,
        host_op_symbol: None,
        operands: Operands::Simple,
        const_value: None,
    };

    match di.instr {
        Instr::Nop => {}
        Instr::Mov { dst, src } => {
            view.dst = Some(dst);
            view.srcs = vec![src];
        }
        Instr::Trap { code } => {
            view.input_index = Some(InputIndex::TrapCode(code));
        }

        Instr::ConstUnit { dst } => {
            view.dst = Some(dst);
            view.const_value = Some(ConstValue::Unit);
        }
        Instr::ConstBool { dst, imm } => {
            view.dst = Some(dst);
            view.const_value = Some(ConstValue::Bool(imm));
        }
        Instr::ConstI64 { dst, imm } => {
            view.dst = Some(dst);
            view.const_value = Some(ConstValue::I64(imm));
        }
        Instr::ConstU64 { dst, imm } => {
            view.dst = Some(dst);
            view.const_value = Some(ConstValue::U64(imm));
        }
        Instr::ConstF64 { dst, bits } => {
            view.dst = Some(dst);
            view.const_value = Some(ConstValue::F64Bits(bits));
        }
        Instr::ConstDecimal { dst, value } => {
            view.dst = Some(dst);
            view.const_value = Some(ConstValue::Decimal(value));
        }
        Instr::ConstPool { dst, idx } => {
            view.dst = Some(dst);
            view.input_index = Some(InputIndex::Const(idx));
            view.const_value = const_pool_value(program, idx);
        }

        Instr::DecAdd { dst, a, b }
        | Instr::DecSub { dst, a, b }
        | Instr::DecMul { dst, a, b }
        | Instr::DecCmp { dst, a, b }
        | Instr::F64Add { dst, a, b }
        | Instr::F64Sub { dst, a, b }
        | Instr::F64Mul { dst, a, b }
        | Instr::F64Div { dst, a, b }
        | Instr::F64Min { dst, a, b }
        | Instr::F64Max { dst, a, b }
        | Instr::F64MinNum { dst, a, b }
        | Instr::F64MaxNum { dst, a, b }
        | Instr::F64Rem { dst, a, b }
        | Instr::F64CopySign { dst, a, b }
        | Instr::I64Add { dst, a, b }
        | Instr::I64Sub { dst, a, b }
        | Instr::I64Mul { dst, a, b }
        | Instr::U64Add { dst, a, b }
        | Instr::U64Sub { dst, a, b }
        | Instr::U64Mul { dst, a, b }
        | Instr::U64And { dst, a, b }
        | Instr::U64Or { dst, a, b }
        | Instr::U64Xor { dst, a, b }
        | Instr::U64Shl { dst, a, b }
        | Instr::U64Shr { dst, a, b }
        | Instr::U64Rotl { dst, a, b }
        | Instr::U64Rotr { dst, a, b }
        | Instr::I64And { dst, a, b }
        | Instr::I64Or { dst, a, b }
        | Instr::I64Xor { dst, a, b }
        | Instr::I64Shl { dst, a, b }
        | Instr::I64Shr { dst, a, b }
        | Instr::U64Div { dst, a, b }
        | Instr::U64Rem { dst, a, b }
        | Instr::I64Div { dst, a, b }
        | Instr::I64Rem { dst, a, b }
        | Instr::U64Eq { dst, a, b }
        | Instr::U64Lt { dst, a, b }
        | Instr::U64Gt { dst, a, b }
        | Instr::U64Le { dst, a, b }
        | Instr::U64Ge { dst, a, b }
        | Instr::I64Eq { dst, a, b }
        | Instr::I64Lt { dst, a, b }
        | Instr::I64Gt { dst, a, b }
        | Instr::I64Le { dst, a, b }
        | Instr::I64Ge { dst, a, b }
        | Instr::F64Eq { dst, a, b }
        | Instr::F64Lt { dst, a, b }
        | Instr::F64Gt { dst, a, b }
        | Instr::F64Le { dst, a, b }
        | Instr::F64Ge { dst, a, b }
        | Instr::F64Ne { dst, a, b }
        | Instr::BoolAnd { dst, a, b }
        | Instr::BoolOr { dst, a, b }
        | Instr::BoolXor { dst, a, b } => {
            view.dst = Some(dst);
            view.srcs = vec![a, b];
        }

        Instr::F64Neg { dst, a }
        | Instr::F64Abs { dst, a }
        | Instr::F64Floor { dst, a }
        | Instr::F64Ceil { dst, a }
        | Instr::F64Trunc { dst, a }
        | Instr::F64Nearest { dst, a }
        | Instr::F64Sqrt { dst, a }
        | Instr::U64Clz { dst, a }
        | Instr::ObjKey { dst, obj: a }
        | Instr::ObjConvert { dst, obj: a }
        | Instr::ObjBytesLen { dst, obj: a }
        | Instr::U64Ctz { dst, a }
        | Instr::U64Popcnt { dst, a }
        | Instr::BoolNot { dst, a } => {
            view.dst = Some(dst);
            view.srcs = vec![a];
        }

        Instr::F64ToBits { dst, a }
        | Instr::F64FromBits { dst, a }
        | Instr::I64ToU64 { dst, a }
        | Instr::U64ToI64 { dst, a }
        | Instr::I64ToF64 { dst, a }
        | Instr::U64ToF64 { dst, a }
        | Instr::F64ToI64 { dst, a }
        | Instr::F64ToU64 { dst, a }
        | Instr::F64ToI64Sat { dst, a }
        | Instr::F64ToU64Sat { dst, a }
        | Instr::DecToI64 { dst, a }
        | Instr::DecToU64 { dst, a } => {
            view.dst = Some(dst);
            view.srcs = vec![a];
        }

        Instr::I64ToDec { dst, a, scale } | Instr::U64ToDec { dst, a, scale } => {
            view.dst = Some(dst);
            view.srcs = vec![a];
            view.input_index = Some(InputIndex::Index(u32::from(scale)));
        }
        Instr::GlobalHas { dst, index } | Instr::GlobalGet { dst, index } => {
            view.dst = Some(dst);
            view.input_index = Some(InputIndex::Index(index));
        }
        Instr::GlobalSet { index, src } => {
            view.srcs = vec![src];
            view.input_index = Some(InputIndex::Index(index));
        }
        Instr::ObjField { dst, obj, field } => {
            view.dst = Some(dst);
            view.srcs = vec![obj];
            view.input_index = Some(InputIndex::Index(field));
        }
        Instr::ObjSetField { obj, field, src } => {
            view.srcs = vec![obj, src];
            view.input_index = Some(InputIndex::Index(field));
        }
        Instr::DecScale { dst, a } => {
            view.dst = Some(dst);
            view.srcs = vec![a];
        }
        Instr::ObjUtf8Next {
            scalar: dst,
            obj: a,
            pos: b,
            ..
        }
        | Instr::ObjUtf8Prev {
            scalar: dst,
            obj: a,
            pos: b,
            ..
        }
        | Instr::I64AddOvf { dst, a, b, .. }
        | Instr::I64SubOvf { dst, a, b, .. }
        | Instr::I64MulOvf { dst, a, b, .. }
        | Instr::U64AddOvf { dst, a, b, .. }
        | Instr::U64SubOvf { dst, a, b, .. }
        | Instr::U64MulOvf { dst, a, b, .. } => {
            view.dst = Some(dst);
            view.srcs = vec![a, b];
        }
        Instr::DecRescale {
            dst,
            a,
            scale,
            rounding,
        } => {
            view.dst = Some(dst);
            view.srcs = vec![a, scale];
            view.input_index = Some(InputIndex::Rounding(rounding));
        }
        Instr::DecDiv {
            dst,
            a,
            b,
            scale,
            rounding,
        } => {
            view.dst = Some(dst);
            view.srcs = vec![a, b, scale];
            view.input_index = Some(InputIndex::Rounding(rounding));
        }

        Instr::Select { dst, cond, a, b } => {
            view.dst = Some(dst);
            view.srcs = vec![cond, a, b];
        }

        Instr::Br {
            cond,
            pc_true,
            pc_false,
        } => {
            view.srcs = vec![cond];
            view.operands = Operands::Br {
                cond,
                pc_true,
                pc_false,
            };
        }
        Instr::Jmp { pc_target } => {
            view.operands = Operands::Jmp { pc_target };
        }

        Instr::Call {
            eff_out,
            func_id,
            eff_in,
            args,
            rets,
        } => {
            view.dst = Some(eff_out);
            view.input_index = Some(InputIndex::Func(func_id));
            view.srcs = Vec::with_capacity(1 + args.len() + rets.len());
            view.srcs.push(eff_in);
            view.srcs.extend(args.iter().copied());
            view.srcs.extend(rets.iter().copied());
            view.operands = Operands::Call(CallLikeOperands {
                eff_out,
                callee: CallTarget::Func(func_id),
                eff_in,
                args,
                rets,
            });
        }
        Instr::Ret { eff_in, rets } => {
            view.srcs = Vec::with_capacity(1 + rets.len());
            view.srcs.push(eff_in);
            view.srcs.extend(rets.iter().copied());
            view.operands = Operands::Ret { eff_in, rets };
        }
        Instr::HostCall {
            eff_out,
            host_sig,
            eff_in,
            args,
            rets,
        } => {
            view.dst = Some(eff_out);
            view.input_index = Some(InputIndex::HostSig(host_sig));
            view.host_op_symbol = host_sig_symbol(program, host_sig);
            view.srcs = Vec::with_capacity(1 + args.len() + rets.len());
            view.srcs.push(eff_in);
            view.srcs.extend(args.iter().copied());
            view.srcs.extend(rets.iter().copied());
            view.operands = Operands::Call(CallLikeOperands {
                eff_out,
                callee: CallTarget::HostSig(host_sig, view.host_op_symbol),
                eff_in,
                args,
                rets,
            });
        }
        Instr::CallIndirect {
            eff_out,
            call_sig,
            callee,
            eff_in,
            args,
            rets,
        } => {
            view.dst = Some(eff_out);
            view.input_index = Some(InputIndex::Index(call_sig));
            view.srcs = Vec::with_capacity(2 + args.len() + rets.len());
            view.srcs.push(callee);
            view.srcs.push(eff_in);
            view.srcs.extend(args.iter().copied());
            view.srcs.extend(rets.iter().copied());
        }
        Instr::ClosureNew { dst, func, env } => {
            view.dst = Some(dst);
            view.srcs = vec![func, env];
        }

        Instr::TupleNew { dst, values } => {
            view.dst = Some(dst);
            view.srcs = values;
        }
        Instr::TupleGet { dst, tuple, index } => {
            view.dst = Some(dst);
            view.srcs = vec![tuple];
            view.input_index = Some(InputIndex::Index(index));
        }
        Instr::StructNew {
            dst,
            type_id,
            values,
        } => {
            view.dst = Some(dst);
            view.srcs = values;
            view.input_index = Some(InputIndex::Type(type_id));
        }
        Instr::StructGet {
            dst,
            st,
            field_index,
        } => {
            view.dst = Some(dst);
            view.srcs = vec![st];
            view.input_index = Some(InputIndex::Index(field_index));
        }
        Instr::ArrayNew {
            dst,
            elem_type_id,
            len,
            values,
        } => {
            view.dst = Some(dst);
            view.srcs = values;
            // `len` is redundant with `values.len()` but is part of the encoding.
            view.input_index = Some(InputIndex::ElemType(elem_type_id));
            let _ = len;
        }
        Instr::ArrayLen { dst, arr } => {
            view.dst = Some(dst);
            view.srcs = vec![arr];
        }
        Instr::ArrayGet { dst, arr, index } => {
            view.dst = Some(dst);
            view.srcs = vec![arr, index];
        }
        Instr::ArrayGetImm { dst, arr, index } => {
            view.dst = Some(dst);
            view.srcs = vec![arr];
            view.input_index = Some(InputIndex::Index(index));
        }
        Instr::TupleLen { dst, tuple } => {
            view.dst = Some(dst);
            view.srcs = vec![tuple];
        }
        Instr::StructFieldCount { dst, st } => {
            view.dst = Some(dst);
            view.srcs = vec![st];
        }
        Instr::BytesLen { dst, bytes } => {
            view.dst = Some(dst);
            view.srcs = vec![bytes];
        }
        Instr::StrLen { dst, s } => {
            view.dst = Some(dst);
            view.srcs = vec![s];
        }
        Instr::BytesEq { dst, a, b } | Instr::StrEq { dst, a, b } | Instr::ObjEq { dst, a, b } => {
            view.dst = Some(dst);
            view.srcs = vec![a, b];
        }
        Instr::BytesConcat { dst, a, b } | Instr::StrConcat { dst, a, b } => {
            view.dst = Some(dst);
            view.srcs = vec![a, b];
        }
        Instr::BytesGet { dst, bytes, index }
        | Instr::ObjBytesGet {
            dst,
            obj: bytes,
            index,
        } => {
            view.dst = Some(dst);
            view.srcs = vec![bytes, index];
        }
        Instr::BytesGetImm { dst, bytes, index } => {
            view.dst = Some(dst);
            view.srcs = vec![bytes];
            view.input_index = Some(InputIndex::Index(index));
        }
        Instr::BytesSlice {
            dst,
            bytes,
            start,
            end,
        }
        | Instr::StrSlice {
            dst,
            s: bytes,
            start,
            end,
        } => {
            view.dst = Some(dst);
            view.srcs = vec![bytes, start, end];
        }
        Instr::StrToBytes { dst, s } | Instr::BytesToStr { dst, bytes: s } => {
            view.dst = Some(dst);
            view.srcs = vec![s];
        }
    }

    view
}

fn instr_view<'a>(program: &'a Module, func: FuncId, di: &'a DecodedInstr) -> InstrView<'a> {
    InstrView {
        program,
        func,
        decoded: di,
    }
}

fn host_sig_symbol(program: &Module, id: HostSigId) -> Option<&str> {
    let entry = program.host_sigs.get(id.0 as usize)?;
    program.symbol_str(entry.symbol).ok()
}

fn const_pool_value<'a>(program: &'a Module, id: ConstId) -> Option<ConstValue<'a>> {
    let entry = program.const_pool.get(id.0 as usize)?;
    match entry {
        crate::module::ConstEntry::Unit => Some(ConstValue::Unit),
        crate::module::ConstEntry::Bool(b) => Some(ConstValue::Bool(*b)),
        crate::module::ConstEntry::I64(i) => Some(ConstValue::I64(*i)),
        crate::module::ConstEntry::U64(u) => Some(ConstValue::U64(*u)),
        crate::module::ConstEntry::F64(bits) => Some(ConstValue::F64Bits(*bits)),
        crate::module::ConstEntry::Decimal(_) => {
            program.const_decimal(id).ok().map(ConstValue::Decimal)
        }
        crate::module::ConstEntry::Bytes(_) => program.const_bytes(id).ok().map(ConstValue::Bytes),
        crate::module::ConstEntry::Str(_) => program.const_str(id).ok().map(ConstValue::Str),
    }
}

fn fmt_reg(w: &mut fmt::Formatter<'_>, r: impl Into<u32>) -> fmt::Result {
    write!(w, "r{}", r.into())
}

fn fmt_reg_list(w: &mut fmt::Formatter<'_>, regs: &[u32]) -> fmt::Result {
    write!(w, "[")?;
    for (i, r) in regs.iter().enumerate() {
        if i != 0 {
            write!(w, ", ")?;
        }
        fmt_reg(w, *r)?;
    }
    write!(w, "]")
}

fn fmt_named_ret_list(
    w: &mut fmt::Formatter<'_>,
    program: &Module,
    func: FuncId,
    regs: &[u32],
) -> fmt::Result {
    write!(w, "[")?;
    for (i, r) in regs.iter().enumerate() {
        if i != 0 {
            write!(w, ", ")?;
        }
        let ret = u32::try_from(i).unwrap_or(u32::MAX);
        if let Some(name) = program.function_output_name(func, ret) {
            write!(w, "{name}=")?;
        }
        fmt_reg(w, *r)?;
    }
    write!(w, "]")
}

fn fmt_named_arg_list(
    w: &mut fmt::Formatter<'_>,
    program: &Module,
    func: FuncId,
    regs: &[u32],
) -> fmt::Result {
    write!(w, "[")?;
    for (i, r) in regs.iter().enumerate() {
        if i != 0 {
            write!(w, ", ")?;
        }
        let arg = u32::try_from(i).unwrap_or(u32::MAX);
        if let Some(name) = program.function_input_name(func, arg) {
            write!(w, "{name}=")?;
        }
        fmt_reg(w, *r)?;
    }
    write!(w, "]")
}

fn fmt_named_func_arg_bindings(
    w: &mut fmt::Formatter<'_>,
    program: &Module,
    func: FuncId,
) -> fmt::Result {
    let Some(f) = program.functions.get(func.0 as usize) else {
        return Ok(());
    };
    let argc = f.arg_count;
    let mut any = false;
    for arg in 0..argc {
        if program.function_input_name(func, arg).is_some() {
            any = true;
            break;
        }
    }
    if !any {
        return Ok(());
    }

    write!(w, "  ; args=[")?;
    for arg in 0..argc {
        if arg != 0 {
            write!(w, ", ")?;
        }
        if let Some(name) = program.function_input_name(func, arg) {
            write!(w, "{name}=")?;
        }
        fmt_reg(w, 1 + arg)?;
    }
    writeln!(w, "]")
}

fn fmt_reg_iter(w: &mut fmt::Formatter<'_>, mut regs: RegIter<'_>) -> fmt::Result {
    write!(w, "[")?;
    if let Some(first) = regs.next() {
        fmt_reg(w, first)?;
        for r in regs {
            write!(w, ", ")?;
            fmt_reg(w, r)?;
        }
    }
    write!(w, "]")
}

fn fmt_value_type(w: &mut fmt::Formatter<'_>, ty: ValueType) -> fmt::Result {
    match ty {
        ValueType::Unit => write!(w, "Unit"),
        ValueType::Bool => write!(w, "Bool"),
        ValueType::I64 => write!(w, "I64"),
        ValueType::U64 => write!(w, "U64"),
        ValueType::F64 => write!(w, "F64"),
        ValueType::I32 => write!(w, "I32"),
        ValueType::U32 => write!(w, "U32"),
        ValueType::F32 => write!(w, "F32"),
        ValueType::Decimal => write!(w, "Decimal"),
        ValueType::Bytes => write!(w, "Bytes"),
        ValueType::Str => write!(w, "Str"),
        ValueType::Obj(host_type) => write!(w, "Obj({})", host_type.0),
        ValueType::Agg => write!(w, "Agg"),
        ValueType::Func => write!(w, "Func"),
        ValueType::Closure => write!(w, "Closure"),
        ValueType::Exn => write!(w, "Exn"),
        ValueType::Cont => write!(w, "Cont"),
    }
}

fn fmt_value_type_list<'a>(
    w: &mut fmt::Formatter<'_>,
    types: impl IntoIterator<Item = &'a ValueType>,
) -> fmt::Result {
    write!(w, "[")?;
    for (i, ty) in types.into_iter().enumerate() {
        if i != 0 {
            write!(w, ", ")?;
        }
        fmt_value_type(w, *ty)?;
    }
    write!(w, "]")
}

fn fmt_throw(
    w: &mut fmt::Formatter<'_>,
    program: &Module,
    eff: u32,
    tag: TagId,
    name: Option<&str>,
    payload: &[u32],
) -> fmt::Result {
    write!(w, " eff=")?;
    fmt_reg(w, eff)?;
    write!(w, ", tag#{}", tag.0)?;
    if let Some(name) = name {
        write!(w, "(\"{name}\")")?;
    }
    write!(w, ", payload=")?;
    fmt_reg_list(w, payload)?;
    fmt_tag_payload_annotation(w, program, tag)
}

fn is_continuation(instr: &Instr) -> bool {
    matches!(
        instr,
        Instr::ContNew { .. }
            | Instr::ContBind { .. }
            | Instr::ContDrop { .. }
            | Instr::Resume { .. }
            | Instr::ResumeThrow { .. }
            | Instr::Suspend { .. }
    )
}

fn fmt_tag(w: &mut fmt::Formatter<'_>, program: &Module, tag: u32) -> fmt::Result {
    write!(w, "tag#{tag}")?;
    if let Some(name) = program.tag_name(TagId(tag)) {
        write!(w, "(\"{name}\")")?;
    }
    Ok(())
}

/// Formats the operands of a continuation instruction, naming its signature and tag roles.
fn fmt_continuation(w: &mut fmt::Formatter<'_>, program: &Module, instr: &Instr) -> fmt::Result {
    match instr {
        Instr::ContNew {
            dst,
            call_sig,
            func,
        } => {
            write!(w, " ")?;
            fmt_reg(w, *dst)?;
            write!(w, ", call_sig#{call_sig}, func=")?;
            fmt_reg(w, *func)?;
            fmt_call_sig_annotation(w, program, CallSigId(*call_sig))
        }
        Instr::ContBind {
            dst,
            from_sig,
            to_sig,
            cont,
            args,
        } => {
            write!(w, " ")?;
            fmt_reg(w, *dst)?;
            write!(w, ", call_sig#{from_sig} -> call_sig#{to_sig}, cont=")?;
            fmt_reg(w, *cont)?;
            write!(w, ", args=")?;
            fmt_reg_list(w, args)?;
            fmt_call_sig_annotation(w, program, CallSigId(*to_sig))
        }
        Instr::ContDrop { cont } => {
            write!(w, " cont=")?;
            fmt_reg(w, *cont)
        }
        Instr::Resume {
            eff_out,
            call_sig,
            cont,
            eff_in,
            args,
            rets,
        } => {
            write!(w, " eff_out=")?;
            fmt_reg(w, *eff_out)?;
            write!(w, ", call_sig#{call_sig}, cont=")?;
            fmt_reg(w, *cont)?;
            write!(w, ", eff_in=")?;
            fmt_reg(w, *eff_in)?;
            write!(w, ", args=")?;
            fmt_reg_list(w, args)?;
            write!(w, ", rets=")?;
            fmt_reg_list(w, rets)?;
            fmt_call_sig_annotation(w, program, CallSigId(*call_sig))
        }
        Instr::ResumeThrow {
            eff_out,
            call_sig,
            cont,
            eff_in,
            tag,
            args,
            rets,
        } => {
            write!(w, " eff_out=")?;
            fmt_reg(w, *eff_out)?;
            write!(w, ", call_sig#{call_sig}, cont=")?;
            fmt_reg(w, *cont)?;
            write!(w, ", eff_in=")?;
            fmt_reg(w, *eff_in)?;
            write!(w, ", ")?;
            fmt_tag(w, program, *tag)?;
            write!(w, ", payload=")?;
            fmt_reg_list(w, args)?;
            write!(w, ", rets=")?;
            fmt_reg_list(w, rets)?;
            fmt_call_sig_annotation(w, program, CallSigId(*call_sig))
        }
        Instr::Suspend {
            eff_out,
            tag,
            eff_in,
            args,
            rets,
        } => {
            write!(w, " eff_out=")?;
            fmt_reg(w, *eff_out)?;
            write!(w, ", ")?;
            fmt_tag(w, program, *tag)?;
            write!(w, ", eff_in=")?;
            fmt_reg(w, *eff_in)?;
            write!(w, ", payload=")?;
            fmt_reg_list(w, args)?;
            write!(w, ", rets=")?;
            fmt_reg_list(w, rets)?;
            fmt_tag_payload_annotation(w, program, TagId(*tag))
        }
        _ => Ok(()),
    }
}

fn fmt_throw_ref(w: &mut fmt::Formatter<'_>, eff: u32, exn: u32) -> fmt::Result {
    write!(w, " eff=")?;
    fmt_reg(w, eff)?;
    write!(w, ", exn=")?;
    fmt_reg(w, exn)
}

fn fmt_tag_payload_annotation(
    w: &mut fmt::Formatter<'_>,
    program: &Module,
    tag: TagId,
) -> fmt::Result {
    write!(w, " ; payload=")?;
    let Some(entry) = program.tag(tag) else {
        return write!(w, "<invalid>");
    };
    let Ok(payload) = program.tag_payload(entry) else {
        return write!(w, "<malformed>");
    };
    fmt_value_type_list(w, payload)?;
    match program.tag_results(entry) {
        Ok(results) if results.is_empty() => Ok(()),
        Ok(results) => {
            write!(w, " results=")?;
            fmt_value_type_list(w, results)
        }
        Err(_) => write!(w, " results=<malformed>"),
    }
}

fn fmt_link(w: &mut fmt::Formatter<'_>, link: LinkId, name: Option<&str>) -> fmt::Result {
    write!(w, "link#{}", link.0)?;
    if let Some(name) = name {
        write!(w, "(\"{name}\")")?;
    }
    Ok(())
}

fn fmt_call(
    f: &mut fmt::Formatter<'_>,
    program: &Module,
    target: CallTarget<'_>,
    eff_in: Reg,
    args: RegList<'_>,
    outputs: Option<(Reg, RegList<'_>)>,
) -> fmt::Result {
    write!(f, " ")?;
    if let Some((eff_out, _)) = outputs {
        write!(f, "eff_out=")?;
        fmt_reg(f, eff_out)?;
        write!(f, ", ")?;
    }
    let mut callee_func_for_names: Option<FuncId> = None;
    let mut call_sig_for_annotation: Option<CallSigId> = None;
    match target {
        CallTarget::Func(id) => {
            callee_func_for_names = Some(id);
            write!(f, "f{}", id.0)?;
        }
        CallTarget::HostSig(id, sym) => {
            write!(f, "host_sig#{}", id.0)?;
            if let Some(s) = sym {
                write!(f, "(\"{s}\")")?;
            }
        }
        CallTarget::Indirect { call_sig, callee } => {
            call_sig_for_annotation = Some(call_sig);
            write!(f, "call_sig#{}", call_sig.0)?;
            write!(f, ", callee=")?;
            fmt_reg(f, callee)?;
        }
        CallTarget::Link { link, name } => {
            call_sig_for_annotation = program.link(link).map(|entry| entry.call_sig);
            fmt_link(f, link, name)?;
        }
        CallTarget::GuardedLink { link, name, keys } => {
            call_sig_for_annotation = program.link(link).map(|entry| entry.call_sig);
            fmt_link(f, link, name)?;
            write!(f, ", keys=")?;
            fmt_reg_list(f, keys.raw())?;
        }
    }
    write!(f, ", eff_in=")?;
    fmt_reg(f, eff_in)?;
    write!(f, ", args=")?;
    if let Some(callee) = callee_func_for_names {
        fmt_named_arg_list(f, program, callee, args.raw())?;
    } else {
        fmt_reg_list(f, args.raw())?;
    }
    if let Some((_, rets)) = outputs {
        write!(f, ", rets=")?;
        if let Some(callee) = callee_func_for_names {
            fmt_named_ret_list(f, program, callee, rets.raw())?;
        } else {
            fmt_reg_list(f, rets.raw())?;
        }
    }
    if let Some(call_sig) = call_sig_for_annotation {
        fmt_call_sig_annotation(f, program, call_sig)?;
    }
    Ok(())
}

fn fmt_call_sig_annotation(
    w: &mut fmt::Formatter<'_>,
    program: &Module,
    call_sig: CallSigId,
) -> fmt::Result {
    write!(w, " ; sig=")?;
    let Some(entry) = program.call_sig(call_sig) else {
        write!(w, "<invalid>")?;
        return Ok(());
    };
    let Ok(args) = program.call_sig_args(entry) else {
        write!(w, "<malformed>")?;
        return Ok(());
    };
    let Ok(rets) = program.call_sig_rets(entry) else {
        write!(w, "<malformed>")?;
        return Ok(());
    };
    fmt_value_type_list(w, args)?;
    write!(w, " -> ")?;
    fmt_value_type_list(w, rets)
}

impl fmt::Display for Disassembly<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(name) = self.module.name() {
            writeln!(f, "; module=\"{name}\"")?;
            writeln!(f)?;
        }
        if !self.module.tags.is_empty() {
            for index in 0..self.module.tags.len() {
                let tag = TagId(u32::try_from(index).unwrap_or(u32::MAX));
                write!(f, "tag#{}", tag.0)?;
                if self.module.tag_imports.contains(&tag) {
                    write!(f, " import")?;
                }
                match self.module.tag_name(tag) {
                    Some(name) => write!(f, " \"{name}\"")?,
                    None => write!(f, " <invalid name>")?,
                }
                fmt_tag_payload_annotation(f, self.module, tag)?;
                writeln!(f)?;
            }
            writeln!(f)?;
        }
        if !self.module.links.is_empty() {
            for (index, entry) in self.module.links.iter().enumerate() {
                let link = LinkId(u32::try_from(index).unwrap_or(u32::MAX));
                write!(f, "link#{}", link.0)?;
                match self.module.link_name(link) {
                    Some(name) => write!(f, " \"{name}\"")?,
                    None => write!(f, " <invalid name>")?,
                }
                match entry.target {
                    Some(func) => write!(f, " -> f{}", func.0)?,
                    None => f.write_str(" -> import")?,
                }
                fmt_call_sig_annotation(f, self.module, entry.call_sig)?;
                writeln!(f)?;
            }
            writeln!(f)?;
        }
        for (i, fd) in self.functions.iter().enumerate() {
            if i != 0 {
                writeln!(f)?;
            }
            write!(f, "func f{}:", fd.func().0)?;
            if let Some(name) = self.module.function_name(fd.func()) {
                write!(f, " ; name=\"{name}\"")?;
            }
            writeln!(f)?;
            fmt_named_func_arg_bindings(f, self.module, fd.func())?;
            if let Some(e) = fd.error() {
                writeln!(f, "  <decode error: {e:?}>")?;
                continue;
            }

            let labels = fd.labels();
            fmt_regions(f, self.module, fd.func(), labels.pcs())?;

            for iv in fd.instrs() {
                let pc = iv.pc();
                if let Some(label_ix) = labels.label_index(pc) {
                    write!(f, "  @L{label_ix}:")?;
                    if let Some(name) = self.module.label_name(fd.func(), pc) {
                        write!(f, " ; name=\"{name}\"")?;
                    }
                    writeln!(f)?;
                }
                fmt_instr_with_labels(f, &iv, labels.pcs())?;
                writeln!(f)?;
            }
        }
        Ok(())
    }
}

/// Lists each protected region with the instruction ranges it covers and its clauses.
fn fmt_regions(
    f: &mut fmt::Formatter<'_>,
    program: &Module,
    func: FuncId,
    label_pcs: &[Pc],
) -> fmt::Result {
    let Some(function) = program.functions.get(func.0 as usize) else {
        return Ok(());
    };
    let (Ok(regions), Ok(runs)) = (function.regions(program), function.region_runs(program)) else {
        return writeln!(f, "  <malformed regions>");
    };
    for (index, region) in regions.iter().enumerate() {
        write!(f, "  region#{index}")?;
        if let Some(parent) = region.parent {
            write!(f, " in region#{}", parent.0)?;
        }
        write!(f, " covers")?;
        let mut covered = false;
        for run in runs.iter().filter(|run| run.region.0 as usize == index) {
            write!(f, " [{:04x}, {:04x})", run.start_pc, run.end_pc)?;
            covered = true;
        }
        if !covered {
            write!(f, " nothing")?;
        }
        let Ok(clauses) = program.region_clauses(region) else {
            writeln!(f, " <malformed clauses>")?;
            continue;
        };
        for (clause, catch) in clauses.iter().enumerate() {
            write!(f, "{} ", if clause == 0 { ":" } else { "," })?;
            let suffix = if catch.binds_exception() { "_ref" } else { "" };
            let kind = if catch.handles_suspension() {
                "on"
            } else {
                "catch"
            };
            match catch.tag() {
                Some(tag) => {
                    write!(f, "{kind}{suffix} tag#{}", tag.0)?;
                    if let Some(name) = program.tag_name(tag) {
                        write!(f, "(\"{name}\")")?;
                    }
                }
                None => write!(f, "catch_all{suffix}")?,
            }
            write!(f, " -> ")?;
            fmt_label_ref(f, catch.target(), label_pcs)?;
        }
        writeln!(f)?;
    }
    Ok(())
}

fn fmt_label_ref(f: &mut fmt::Formatter<'_>, pc: Pc, label_pcs: &[Pc]) -> fmt::Result {
    match label_pcs.binary_search(&pc) {
        Ok(ix) => write!(f, "@L{ix}"),
        Err(_) => write!(f, "@{:04x}", pc),
    }
}

fn fmt_block(f: &mut fmt::Formatter<'_>, params: &[u32], iv: &InstrView<'_>) -> fmt::Result {
    write!(f, " (")?;
    for (ix, reg) in params.iter().enumerate() {
        if ix != 0 {
            write!(f, ", ")?;
        }
        write!(f, "r{reg}:")?;
        if let Some(ty) = iv.register_type(Reg(*reg)) {
            write!(f, "{ty:?}")?;
        } else {
            write!(f, "?")?;
        }
    }
    write!(f, ")")?;
    Ok(())
}

fn fmt_branch_args(
    f: &mut fmt::Formatter<'_>,
    cond: u32,
    t: Pc,
    false_pc: Pc,
    split: u32,
    args: &[u32],
    labels: &[Pc],
) -> fmt::Result {
    let split = split as usize;
    if split > args.len() {
        return write!(
            f,
            " r{cond}, @{t:04x}, @{false_pc:04x}, invalid split={split}, args={args:?}"
        );
    }
    write!(f, " r{cond}, ")?;
    for (ix, (pc, values)) in [(t, &args[..split]), (false_pc, &args[split..])]
        .into_iter()
        .enumerate()
    {
        if ix != 0 {
            write!(f, ", ")?;
        }
        fmt_label_ref(f, pc, labels)?;
        write!(f, "(")?;
        fmt_reg_iter(f, RegIter::slice(RegList::new(values)))?;
        write!(f, ")")?;
    }
    Ok(())
}

fn fmt_instr_with_labels(
    f: &mut fmt::Formatter<'_>,
    iv: &InstrView<'_>,
    label_pcs: &[Pc],
) -> fmt::Result {
    write!(f, "  {:04x}: {}", iv.pc(), iv.opcode().mnemonic())?;
    match iv.operands() {
        Operands::Block { params } => fmt_block(f, params.raw(), iv)?,
        Operands::JmpArgs { pc_target, args } => {
            write!(f, " ")?;
            fmt_label_ref(f, pc_target, label_pcs)?;
            write!(f, "(")?;
            fmt_reg_iter(f, RegIter::slice(args))?;
            write!(f, ")")?;
        }
        Operands::BrArgs {
            cond,
            pc_true,
            pc_false,
            true_arg_count,
            args,
        } => fmt_branch_args(
            f,
            cond.0,
            pc_true,
            pc_false,
            true_arg_count,
            args.raw(),
            label_pcs,
        )?,
        Operands::Simple if is_continuation(&iv.decoded.instr) => {
            fmt_continuation(f, iv.program, &iv.decoded.instr)?;
        }
        Operands::Simple => {
            // Most instructions write one register; overflow-checked arithmetic writes two
            // and UTF-8 decoding three.
            let mut writes = iv.writes();
            if let Some(dst) = writes.next() {
                write!(f, " ")?;
                fmt_reg(f, dst)?;
                for extra in writes {
                    write!(f, ", ")?;
                    fmt_reg(f, extra)?;
                }
            }
            let reads = iv.reads();
            if reads.clone().next().is_some() {
                write!(f, ", ")?;
                fmt_reg_iter(f, reads)?;
            }
            if let Some(ix) = iv.input_index() {
                if iv
                    .opcode()
                    .operands()
                    .iter()
                    .any(|o| matches!(o.role, OperandRole::Const))
                {
                    write!(f, ", {ix}")?;
                } else {
                    write!(f, " ; {ix}")?;
                }
            }
            if let Some(sym) = iv.host_op_symbol() {
                write!(f, " ; host=\"{sym}\"")?;
            }
            if let Some(v) = iv.const_value() {
                write!(f, " ; ")?;
                fmt_const_value(f, v)?;
            }
        }
        Operands::Br {
            cond,
            pc_true,
            pc_false,
        } => {
            write!(f, " ")?;
            fmt_reg(f, cond)?;
            write!(f, ", ")?;
            fmt_label_ref(f, pc_true, label_pcs)?;
            write!(f, ", ")?;
            fmt_label_ref(f, pc_false, label_pcs)?;
        }
        Operands::BrTable {
            index,
            targets,
            default,
        } => {
            write!(f, " {index}, [")?;
            for (i, &pc) in targets.iter().enumerate() {
                if i > 0 {
                    write!(f, ", ")?;
                }
                fmt_label_ref(f, Pc(pc), label_pcs)?;
            }
            write!(f, "], ")?;
            fmt_label_ref(f, default, label_pcs)?;
        }
        Operands::Jmp { pc_target } => {
            write!(f, " ")?;
            fmt_label_ref(f, pc_target, label_pcs)?;
        }
        Operands::Call(call) => fmt_call(
            f,
            iv.program,
            call.callee,
            call.eff_in,
            call.args,
            Some((call.eff_out, call.rets)),
        )?,
        Operands::TailCall {
            callee,
            eff_in,
            args,
        } => fmt_call(f, iv.program, callee, eff_in, args, None)?,
        Operands::Ret { eff, rets } => {
            write!(f, " eff=")?;
            fmt_reg(f, eff)?;
            write!(f, ", rets=")?;
            fmt_named_ret_list(f, iv.program, iv.func(), rets.raw())?;
        }
        Operands::Throw {
            eff,
            tag,
            name,
            payload,
        } => fmt_throw(f, iv.program, eff.0, tag, name, payload.raw())?,
        Operands::ThrowRef { eff, exn } => fmt_throw_ref(f, eff.0, exn.0)?,
    }
    if let Some(name) = iv.global_name() {
        write!(f, " ; global={name:?}")?;
    }
    Ok(())
}

fn fmt_const_value(f: &mut fmt::Formatter<'_>, v: ConstValue<'_>) -> fmt::Result {
    match v {
        ConstValue::Unit => write!(f, "()"),
        ConstValue::Bool(b) => write!(f, "{b}"),
        ConstValue::I64(i) => write!(f, "{i}"),
        ConstValue::U64(u) => write!(f, "{u}"),
        ConstValue::F64Bits(bits) => {
            let as_f = f64::from_bits(bits);
            write!(f, "{as_f} (bits=0x{bits:016X})")
        }
        ConstValue::I32(i) => write!(f, "{i}"),
        ConstValue::U32(u) => write!(f, "{u}"),
        ConstValue::F32Bits(bits) => {
            let as_f = f32::from_bits(bits);
            write!(f, "{as_f} (bits=0x{bits:08X})")
        }
        ConstValue::Decimal(value) => {
            let mantissa = value.mantissa();
            let scale = value.scale();
            write!(f, "dec(mantissa={mantissa}, scale={scale})")
        }
        ConstValue::Bytes(b) => {
            let max = 32_usize;
            write!(f, "bytes[len={}]", b.len())?;
            write!(f, " 0x")?;
            for (i, byte) in b.iter().take(max).enumerate() {
                let _ = i;
                write!(f, "{byte:02X}")?;
            }
            if b.len() > max {
                write!(f, "…")?;
            }
            Ok(())
        }
        ConstValue::Str(s) => {
            let max = 64_usize;
            let shown: String = s.chars().take(max).collect();
            if s.chars().nth(max).is_some() {
                write!(f, "str[len={}] \"{}…\"", s.len(), shown.escape_default())
            } else {
                write!(f, "str[len={}] \"{}\"", s.len(), shown.escape_default())
            }
        }
    }
}

impl fmt::Display for InstrView<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04x}: {}", self.pc(), self.opcode().mnemonic())?;
        match self.operands() {
            Operands::Block { params } => fmt_block(f, params.raw(), self)?,
            Operands::JmpArgs { pc_target, args } => {
                write!(f, " @{pc_target:04x}(")?;
                fmt_reg_iter(f, RegIter::slice(args))?;
                write!(f, ")")?;
            }
            Operands::BrArgs {
                cond,
                pc_true,
                pc_false,
                true_arg_count,
                args,
            } => fmt_branch_args(
                f,
                cond.0,
                pc_true,
                pc_false,
                true_arg_count,
                args.raw(),
                &[],
            )?,
            Operands::Simple if is_continuation(&self.decoded.instr) => {
                fmt_continuation(f, self.program, &self.decoded.instr)?;
            }
            Operands::Simple => {
                // Most instructions write one register; overflow-checked arithmetic writes two
                // and UTF-8 decoding three.
                let mut writes = self.writes();
                if let Some(dst) = writes.next() {
                    write!(f, " ")?;
                    fmt_reg(f, dst)?;
                    for extra in writes {
                        write!(f, ", ")?;
                        fmt_reg(f, extra)?;
                    }
                }
                let reads = self.reads();
                if reads.clone().next().is_some() {
                    write!(f, ", ")?;
                    fmt_reg_iter(f, reads)?;
                }
                if let Some(ix) = self.input_index() {
                    if self
                        .opcode()
                        .operands()
                        .iter()
                        .any(|o| matches!(o.role, OperandRole::Const))
                    {
                        write!(f, ", {ix}")?;
                    } else {
                        write!(f, " ; {ix}")?;
                    }
                }
                if let Some(sym) = self.host_op_symbol() {
                    write!(f, " ; host=\"{sym}\"")?;
                }
                if let Some(v) = self.const_value() {
                    write!(f, " ; ")?;
                    fmt_const_value(f, v)?;
                }
            }
            Operands::Br {
                cond,
                pc_true,
                pc_false,
            } => {
                write!(f, " ")?;
                fmt_reg(f, cond)?;
                write!(f, ", @{:04x}, @{:04x}", pc_true, pc_false)?;
            }
            Operands::BrTable {
                index,
                targets,
                default,
            } => {
                write!(f, " {index}, [")?;
                for (i, &pc) in targets.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "@{pc:04x}")?;
                }
                write!(f, "], @{:04x}", default.0)?;
            }
            Operands::Jmp { pc_target } => {
                write!(f, " @{:04x}", pc_target)?;
            }
            Operands::Call(call) => fmt_call(
                f,
                self.program,
                call.callee,
                call.eff_in,
                call.args,
                Some((call.eff_out, call.rets)),
            )?,
            Operands::TailCall {
                callee,
                eff_in,
                args,
            } => fmt_call(f, self.program, callee, eff_in, args, None)?,
            Operands::Ret { eff, rets } => {
                write!(f, " eff=")?;
                fmt_reg(f, eff)?;
                write!(f, ", rets=")?;
                fmt_named_ret_list(f, self.program, self.func, rets.raw())?;
            }
            Operands::Throw {
                eff,
                tag,
                name,
                payload,
            } => fmt_throw(f, self.program, eff.0, tag, name, payload.raw())?,
            Operands::ThrowRef { eff, exn } => fmt_throw_ref(f, eff.0, exn.0)?,
        }
        if let Some(name) = self.global_name() {
            write!(f, " ; global={name:?}")?;
        }
        Ok(())
    }
}

impl fmt::Display for InputIndex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::TrapCode(code) => write!(f, "trap_code={code}"),
            Self::Const(id) => write!(f, "const#{}", id.0),
            Self::HostSig(id) => write!(f, "host_sig#{}", id.0),
            Self::Func(id) => write!(f, "func#{}", id.0),
            Self::Type(id) => write!(f, "type#{}", id.0),
            Self::ElemType(id) => write!(f, "elem_type#{}", id.0),
            Self::Tag(id) => write!(f, "tag#{}", id.0),
            Self::Link(id) => write!(f, "link#{}", id.0),
            Self::Index(ix) => write!(f, "index={ix}"),
            Self::Rounding(byte) => match DecimalRounding::from_byte(byte) {
                Some(mode) => write!(f, "rounding={}", mode.name()),
                None => write!(f, "rounding=<invalid {byte}>"),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::asm::{Asm, FunctionSig, ModuleBuilder, Reg};
    use crate::module::ValueType;
    use alloc::string::ToString;
    use alloc::vec;

    #[test]
    fn disasm_errors_keep_decode_causes_and_opcode_locations() {
        use core::error::Error;

        fn inspect(program: &Module) -> Result<(), alloc::boxed::Box<dyn Error>> {
            disassemble_function(program, FuncId(0))?;
            Ok(())
        }

        let program = ModuleBuilder::new().build();
        let error = inspect(&program).unwrap_err();
        assert_eq!(error.to_string(), "cannot decode function: out of bounds");
        assert_eq!(
            error.source().unwrap().downcast_ref::<DecodeError>(),
            Some(&DecodeError::OutOfBounds)
        );
        let error = DisasmError::UnknownOpcode {
            pc: Pc(26),
            opcode: 0xfcff,
        };
        assert_eq!(error.to_string(), "unknown opcode 0xfcff at pc 001a");
        assert!(error.source().is_none());
    }

    #[test]
    fn disasm_formats_labels_for_branches() {
        let mut a = Asm::new();
        a.set_register_types(vec![ValueType::Unit, ValueType::Bool, ValueType::I64]);
        let l_then = a.label();
        let l_else = a.label();
        a.const_bool(Reg(1), true);
        a.br(Reg(1), l_then, l_else);
        a.place(l_then).unwrap();
        a.const_i64(Reg(2), 1);
        a.ret(Reg::EFFECT, &[Reg(2)]);
        a.place(l_else).unwrap();
        a.const_i64(Reg(2), 2);
        a.ret(Reg::EFFECT, &[Reg(2)]);

        let mut pb = ModuleBuilder::new();
        pb.push_function_checked(
            a,
            FunctionSig {
                arg_types: vec![],
                ret_types: vec![ValueType::I64],
            },
        )
        .unwrap();
        let vp = pb.build_verified().unwrap();

        let dis = disassemble(vp.module());
        let text = dis.to_string();
        assert!(text.contains("@L"));
        assert!(text.contains("br"));
    }

    #[test]
    fn disasm_includes_program_and_function_and_label_names() {
        let mut a = Asm::new();
        a.set_register_types(vec![ValueType::Unit, ValueType::Bool, ValueType::I64]);
        let l_then = a.label_named("then");
        let l_else = a.label_named("else");
        a.const_bool(Reg(1), true);
        a.br(Reg(1), l_then, l_else);
        a.place(l_then).unwrap();
        a.const_i64(Reg(2), 1);
        a.ret(Reg::EFFECT, &[Reg(2)]);
        a.place(l_else).unwrap();
        a.const_i64(Reg(2), 2);
        a.ret(Reg::EFFECT, &[Reg(2)]);

        let mut pb = ModuleBuilder::new();
        pb.set_module_name("my_program");
        let func = pb
            .push_function_checked(
                a,
                FunctionSig {
                    arg_types: vec![],
                    ret_types: vec![ValueType::I64],
                },
            )
            .unwrap();
        pb.set_function_name(func, "main").unwrap();
        let vp = pb.build_verified().unwrap();

        let text = disassemble(vp.module()).to_string();
        assert!(text.contains("; module=\"my_program\""));
        assert!(text.contains("func f0: ; name=\"main\""));
        assert!(text.contains("; name=\"then\""));
        assert!(text.contains("; name=\"else\""));
    }

    #[test]
    fn disasm_includes_function_output_names_for_call_and_ret() {
        let mut pb = ModuleBuilder::new();

        let mut callee = Asm::new();
        callee.set_register_types(vec![ValueType::Unit, ValueType::I64]);
        callee.ret(Reg::EFFECT, &[Reg(1)]);
        let callee_id = pb
            .push_function_checked(
                callee,
                FunctionSig {
                    arg_types: vec![ValueType::I64],
                    ret_types: vec![ValueType::I64],
                },
            )
            .unwrap();
        pb.set_function_input_name(callee_id, 0, "x").unwrap();
        pb.set_function_output_name(callee_id, 0, "value").unwrap();

        let mut main = Asm::new();
        main.set_register_types(vec![ValueType::Unit, ValueType::I64, ValueType::I64]);
        main.const_i64(Reg(1), 7);
        main.call(Reg::EFFECT, callee_id, Reg::EFFECT, &[Reg(1)], &[Reg(2)]);
        main.ret(Reg::EFFECT, &[Reg(2)]);
        let main_id = pb
            .push_function_checked(
                main,
                FunctionSig {
                    arg_types: vec![],
                    ret_types: vec![ValueType::I64],
                },
            )
            .unwrap();
        pb.set_function_output_name(main_id, 0, "result").unwrap();

        let vp = pb.build_verified().unwrap();
        let text = disassemble(vp.module()).to_string();
        assert!(text.contains("args=[x=r1]"));
        assert!(text.contains("rets=[value=r2]"));
        assert!(text.contains("rets=[result=r2]"));
    }

    #[test]
    fn disasm_includes_function_input_names_in_function_header() {
        let mut pb = ModuleBuilder::new();

        let mut a = Asm::new();
        a.set_register_types(vec![
            ValueType::Unit,
            ValueType::Bool,
            ValueType::I64,
            ValueType::I64,
        ]);
        // Return argument `a` (r2) so the function verifies without additional setup.
        a.ret(Reg::EFFECT, &[Reg(2)]);
        let func = pb
            .push_function_checked(
                a,
                FunctionSig {
                    arg_types: vec![ValueType::Bool, ValueType::I64, ValueType::I64],
                    ret_types: vec![ValueType::I64],
                },
            )
            .unwrap();
        pb.set_function_input_name(func, 0, "cond").unwrap();
        pb.set_function_input_name(func, 1, "a").unwrap();
        pb.set_function_input_name(func, 2, "b").unwrap();

        let vp = pb.build_verified().unwrap();
        let text = disassemble(vp.module()).to_string();
        assert!(text.contains("; args=[cond=r1, a=r2, b=r3]"));
    }

    #[test]
    fn function_labels_map_pcs_to_indices() {
        let mut a = Asm::new();
        a.set_register_types(vec![ValueType::Unit, ValueType::Bool, ValueType::I64]);
        let l_then = a.label();
        let l_else = a.label();
        a.const_bool(Reg(1), true);
        a.br(Reg(1), l_then, l_else);
        a.place(l_then).unwrap();
        a.const_i64(Reg(2), 1);
        a.ret(Reg::EFFECT, &[Reg(2)]);
        a.place(l_else).unwrap();
        a.const_i64(Reg(2), 2);
        a.ret(Reg::EFFECT, &[Reg(2)]);

        let mut pb = ModuleBuilder::new();
        pb.push_function_checked(
            a,
            FunctionSig {
                arg_types: vec![],
                ret_types: vec![ValueType::I64],
            },
        )
        .unwrap();
        let vp = pb.build_verified().unwrap();

        let fd = disassemble_function(vp.module(), FuncId(0)).unwrap();
        let labels = fd.labels();
        assert_eq!(labels.label_index(Pc(0)), Some(0));

        let mut targets = None;
        for iv in fd.instrs() {
            if let Operands::Br {
                pc_true, pc_false, ..
            } = iv.operands()
            {
                targets = Some((pc_true, pc_false));
                break;
            }
        }
        let (pc_true, pc_false) = targets.expect("expected br");

        assert!(labels.label_index(pc_true).is_some());
        assert!(labels.label_index(pc_false).is_some());
    }

    #[test]
    fn instr_view_is_terminator_matches_opcode() {
        let mut a = Asm::new();
        a.set_register_types(vec![ValueType::Unit, ValueType::I64]);
        a.const_i64(Reg(1), 7);
        a.ret(Reg::EFFECT, &[Reg(1)]);

        let mut pb = ModuleBuilder::new();
        pb.push_function_checked(
            a,
            FunctionSig {
                arg_types: vec![],
                ret_types: vec![ValueType::I64],
            },
        )
        .unwrap();
        let vp = pb.build_verified().unwrap();

        let fd = disassemble_function(vp.module(), FuncId(0)).unwrap();
        let mut it = fd.instrs();
        let first = it.next().expect("expected const");
        assert!(!first.is_terminator());
        let second = it.next().expect("expected ret");
        assert!(second.is_terminator());
    }

    #[test]
    fn disasm_formats_call_indirect_with_callee_and_call_sig_annotation() {
        let mut pb = ModuleBuilder::new();

        let mut callee = Asm::new();
        callee.set_register_types(vec![ValueType::Unit, ValueType::I64]);
        callee.ret(Reg::EFFECT, &[Reg(1)]);
        let callee_id = pb
            .push_function_checked(
                callee,
                FunctionSig {
                    arg_types: vec![ValueType::I64],
                    ret_types: vec![ValueType::I64],
                },
            )
            .unwrap();

        let call_sig = pb
            .call_sig(FunctionSig {
                arg_types: vec![ValueType::I64],
                ret_types: vec![ValueType::I64],
            })
            .unwrap();
        let mut caller = Asm::new();
        caller.set_register_types(vec![
            ValueType::Unit,
            ValueType::Func,
            ValueType::I64,
            ValueType::I64,
        ]);
        caller.const_func(Reg(1), callee_id);
        caller.const_i64(Reg(2), 7);
        caller.call_indirect(
            Reg::EFFECT,
            call_sig,
            Reg(1),
            Reg::EFFECT,
            &[Reg(2)],
            &[Reg(3)],
        );
        caller.ret(Reg::EFFECT, &[Reg(3)]);
        pb.push_function_checked(
            caller,
            FunctionSig {
                arg_types: vec![],
                ret_types: vec![ValueType::I64],
            },
        )
        .unwrap();

        let vp = pb.build_verified().unwrap();
        let text = disassemble(vp.module()).to_string();
        assert!(text.contains("call.indirect"));
        assert!(text.contains("call_sig#0, callee=r1"));
        assert!(text.contains("args=[r2], rets=[r3]"));
        assert!(text.contains("; sig=[I64] -> [I64]"));
    }

    #[test]
    fn disasm_formats_closure_new_operands() {
        let mut pb = ModuleBuilder::new();

        let mut a = Asm::new();
        a.set_register_types(vec![
            ValueType::Unit,
            ValueType::Func,
            ValueType::Agg,
            ValueType::Closure,
        ]);
        a.closure_new(Reg(3), Reg(1), Reg(2));
        a.ret(Reg::EFFECT, &[Reg(3)]);
        pb.push_function_checked(
            a,
            FunctionSig {
                arg_types: vec![ValueType::Func, ValueType::Agg],
                ret_types: vec![ValueType::Closure],
            },
        )
        .unwrap();

        let vp = pb.build_verified().unwrap();
        let text = disassemble(vp.module()).to_string();
        assert!(text.contains("closure.new r3, [r1, r2]"));
    }
}
