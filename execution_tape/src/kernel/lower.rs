// Copyright 2026 the Execution Tape Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Lowering a verified function's prepared instructions to the scalar form.

use alloc::vec::Vec;

use super::{
    BinaryOp, CompareOp, ConvertOp, Edge, Kernel, KernelError, KernelInstruction, KernelOp, Scalar,
    ScalarType, Slot, SlotList, SlotRange, Transfer, UnaryOp,
};
use crate::opcode::Opcode;
use crate::program::{ConstEntry, ConstId, Pc, Program};
use crate::typed::{
    BoolReg, ExecFunc, ExecInstr, F32Reg, F64Reg, I32Reg, I64Reg, U32Reg, U64Reg, VReg, VRegSlice,
};
use crate::value::FuncId;
use crate::verifier::VerifiedProgram;

/// Why one instruction could not be lowered.
struct NotScalar;

pub(super) fn lower(program: &VerifiedProgram, func: FuncId) -> Result<Kernel, KernelError> {
    let source = program.program();
    let vf = program
        .verified(func)
        .ok_or(KernelError::UnknownFunction { func })?;
    let function = source
        .functions
        .get(func.0 as usize)
        .ok_or(KernelError::UnknownFunction { func })?;

    let mut params = Vec::with_capacity(vf.reg_layout.arg_regs.len());
    for (index, (&reg, &ty)) in vf.reg_layout.arg_regs.iter().zip(&vf.arg_types).enumerate() {
        params.push(slot(reg).ok_or(KernelError::Param { index, ty })?);
    }
    let mut results = Vec::new();
    // The verifier decoded every signature it accepted.
    let ret_types = function
        .ret_types(source)
        .map_err(|_| KernelError::UnknownFunction { func })?;
    for (index, &ty) in ret_types.iter().enumerate() {
        results.push(ScalarType::of(ty).ok_or(KernelError::Result { index, ty })?);
    }
    if !vf.contract_checks.is_empty() {
        return Err(KernelError::Contracts);
    }

    let mut lowering = Lowering {
        source,
        vf,
        slots: Vec::new(),
        transfers: Vec::new(),
    };
    let mut instructions = Vec::with_capacity(vf.instrs.len());
    for (index, decoded) in vf.instrs.iter().enumerate() {
        let pc = Pc(decoded.offset);
        let opcode = opcode_at(source, func, decoded.offset);
        let op = lowering
            .op(&decoded.instr)
            .map_err(|NotScalar| KernelError::Instruction { index, pc, opcode })?;
        instructions.push(KernelInstruction {
            op,
            opcode,
            pc,
            span_id: vf.span_at_ix(index),
        });
    }

    let counts = vf.reg_layout.counts;
    let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
    let slot_counts = [
        count(counts.bools),
        count(counts.i64s),
        count(counts.u64s),
        count(counts.f64s),
        count(counts.w32s),
    ];

    // Verified functions end every block with a terminator, so every instruction has one at or
    // after it.
    let mut block_end = alloc::vec![0; instructions.len()];
    let mut end = u32::try_from(instructions.len()).unwrap_or(u32::MAX);
    for (index, instruction) in instructions.iter().enumerate().rev() {
        if instruction.is_terminator() {
            end = u32::try_from(index).unwrap_or(u32::MAX);
        }
        block_end[index] = end;
    }

    Ok(Kernel {
        func,
        params,
        results,
        instructions,
        slots: lowering.slots,
        transfers: lowering.transfers,
        slot_counts,
        block_end,
    })
}

fn opcode_at(source: &Program, func: FuncId, offset: u32) -> Opcode {
    source
        .functions
        .get(func.0 as usize)
        .and_then(|f| {
            source
                .bytecode_data
                .get(f.bytecode.offset as usize + offset as usize..)
        })
        .and_then(crate::opcode::code_at)
        .and_then(Opcode::from_code)
        .unwrap_or(Opcode::Nop)
}

/// The slot a scalar register lowers to.
fn slot(reg: VReg) -> Option<Slot> {
    let (ty, index) = match reg {
        VReg::Bool(r) => (ScalarType::Bool, r.0),
        VReg::I32(r) => (ScalarType::I32, r.0),
        VReg::U32(r) => (ScalarType::U32, r.0),
        VReg::I64(r) => (ScalarType::I64, r.0),
        VReg::U64(r) => (ScalarType::U64, r.0),
        VReg::F32(r) => (ScalarType::F32, r.0),
        VReg::F64(r) => (ScalarType::F64, r.0),
        _ => return None,
    };
    Some(Slot { ty, index })
}

fn bools(r: &BoolReg) -> Slot {
    Slot {
        ty: ScalarType::Bool,
        index: r.0,
    }
}
fn i32s(r: &I32Reg) -> Slot {
    Slot {
        ty: ScalarType::I32,
        index: r.0,
    }
}
fn u32s(r: &U32Reg) -> Slot {
    Slot {
        ty: ScalarType::U32,
        index: r.0,
    }
}
fn i64s(r: &I64Reg) -> Slot {
    Slot {
        ty: ScalarType::I64,
        index: r.0,
    }
}
fn u64s(r: &U64Reg) -> Slot {
    Slot {
        ty: ScalarType::U64,
        index: r.0,
    }
}
fn f32s(r: &F32Reg) -> Slot {
    Slot {
        ty: ScalarType::F32,
        index: r.0,
    }
}
fn f64s(r: &F64Reg) -> Slot {
    Slot {
        ty: ScalarType::F64,
        index: r.0,
    }
}

struct Lowering<'a> {
    source: &'a Program,
    vf: &'a ExecFunc,
    slots: Vec<Slot>,
    transfers: Vec<Transfer>,
}

impl Lowering<'_> {
    fn range(start: usize, len: usize) -> Result<SlotRange, NotScalar> {
        Ok(SlotRange {
            start: u32::try_from(start).map_err(|_| NotScalar)?,
            len: u32::try_from(len).map_err(|_| NotScalar)?,
        })
    }

    fn edge(&mut self, target: u32, copies: VRegSlice) -> Result<Edge, NotScalar> {
        let start = self.transfers.len();
        // Copies are `[dst, src]` pairs, scheduled to run in order.
        for pair in self.vf.vregs(copies).as_chunks::<2>().0 {
            let (dst, src) = (pair[0], pair[1]);
            if matches!((dst, src), (VReg::Unit, VReg::Unit)) {
                continue;
            }
            self.transfers.push(Transfer {
                dst: slot(dst).ok_or(NotScalar)?,
                src: slot(src).ok_or(NotScalar)?,
            });
        }
        Ok(Edge {
            target,
            transfers: Self::range(start, self.transfers.len() - start)?,
        })
    }

    fn list(&mut self, regs: VRegSlice) -> Result<SlotList, NotScalar> {
        let start = self.slots.len();
        for &reg in self.vf.vregs(regs) {
            self.slots.push(slot(reg).ok_or(NotScalar)?);
        }
        Ok(SlotList(Self::range(start, self.slots.len() - start)?))
    }

    fn pool(&self, idx: ConstId) -> Result<&ConstEntry, NotScalar> {
        self.source.const_pool.get(idx.0 as usize).ok_or(NotScalar)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one arm per scalar instruction keeps the mapping auditable"
    )]
    fn op(&mut self, instr: &ExecInstr) -> Result<KernelOp, NotScalar> {
        use BinaryOp as B;
        use CompareOp as C;
        use ConvertOp as V;
        use ExecInstr as E;
        use UnaryOp as U;

        let unary = |op, dst, a| KernelOp::Unary { op, dst, a };
        let binary = |op, dst, a, b| KernelOp::Binary { op, dst, a, b };
        let compare = |op, dst, a, b| KernelOp::Compare { op, dst, a, b };
        let convert = |op, dst, a| KernelOp::Convert { op, dst, a };
        let overflowing = |op, dst, overflow, a, b| KernelOp::Overflowing {
            op,
            dst,
            overflow,
            a,
            b,
        };
        let checked = |dst, flag, a| KernelOp::ConvertChecked { dst, flag, a };
        let constant = |dst, value| KernelOp::Const { dst, value };

        Ok(match instr {
            E::Nop => KernelOp::Nop,
            E::Trap { code } => KernelOp::Trap { code: *code },

            E::MovBool { dst, src } => KernelOp::Mov {
                dst: bools(dst),
                src: bools(src),
            },
            E::MovI64 { dst, src } => KernelOp::Mov {
                dst: i64s(dst),
                src: i64s(src),
            },
            E::MovU64 { dst, src } => KernelOp::Mov {
                dst: u64s(dst),
                src: u64s(src),
            },
            E::MovF64 { dst, src } => KernelOp::Mov {
                dst: f64s(dst),
                src: f64s(src),
            },
            E::MovI32 { dst, src } => KernelOp::Mov {
                dst: i32s(dst),
                src: i32s(src),
            },
            E::MovU32 { dst, src } => KernelOp::Mov {
                dst: u32s(dst),
                src: u32s(src),
            },
            E::MovF32 { dst, src } => KernelOp::Mov {
                dst: f32s(dst),
                src: f32s(src),
            },

            E::ConstBool { dst, imm } => constant(bools(dst), Scalar::Bool(*imm)),
            E::ConstI64 { dst, imm } => constant(i64s(dst), Scalar::I64(*imm)),
            E::ConstU64 { dst, imm } => constant(u64s(dst), Scalar::U64(*imm)),
            E::ConstF64 { dst, bits } => constant(f64s(dst), Scalar::F64(f64::from_bits(*bits))),
            E::ConstI32 { dst, imm } => constant(i32s(dst), Scalar::I32(*imm)),
            E::ConstU32 { dst, imm } => constant(u32s(dst), Scalar::U32(*imm)),
            E::ConstF32 { dst, bits } => constant(f32s(dst), Scalar::F32(f32::from_bits(*bits))),
            E::ConstPoolBool { dst, idx } => match self.pool(*idx)? {
                ConstEntry::Bool(v) => constant(bools(dst), Scalar::Bool(*v)),
                _ => return Err(NotScalar),
            },
            E::ConstPoolI64 { dst, idx } => match self.pool(*idx)? {
                ConstEntry::I64(v) => constant(i64s(dst), Scalar::I64(*v)),
                _ => return Err(NotScalar),
            },
            E::ConstPoolU64 { dst, idx } => match self.pool(*idx)? {
                ConstEntry::U64(v) => constant(u64s(dst), Scalar::U64(*v)),
                _ => return Err(NotScalar),
            },
            E::ConstPoolF64 { dst, idx } => match self.pool(*idx)? {
                ConstEntry::F64(bits) => constant(f64s(dst), Scalar::F64(f64::from_bits(*bits))),
                _ => return Err(NotScalar),
            },

            // f64
            E::F64Add { dst, a, b } => binary(B::Add, f64s(dst), f64s(a), f64s(b)),
            E::F64Sub { dst, a, b } => binary(B::Sub, f64s(dst), f64s(a), f64s(b)),
            E::F64Mul { dst, a, b } => binary(B::Mul, f64s(dst), f64s(a), f64s(b)),
            E::F64Div { dst, a, b } => binary(B::Div, f64s(dst), f64s(a), f64s(b)),
            E::F64Rem { dst, a, b } => binary(B::Rem, f64s(dst), f64s(a), f64s(b)),
            E::F64Min { dst, a, b } => binary(B::Min, f64s(dst), f64s(a), f64s(b)),
            E::F64Max { dst, a, b } => binary(B::Max, f64s(dst), f64s(a), f64s(b)),
            E::F64MinNum { dst, a, b } => binary(B::MinNum, f64s(dst), f64s(a), f64s(b)),
            E::F64MaxNum { dst, a, b } => binary(B::MaxNum, f64s(dst), f64s(a), f64s(b)),
            E::F64CopySign { dst, a, b } => binary(B::CopySign, f64s(dst), f64s(a), f64s(b)),
            E::F64Pow { dst, a, b } => binary(B::Pow, f64s(dst), f64s(a), f64s(b)),
            E::F64Atan2 { dst, y, x } => binary(B::Atan2, f64s(dst), f64s(y), f64s(x)),
            E::F64Neg { dst, a } => unary(U::Neg, f64s(dst), f64s(a)),
            E::F64Abs { dst, a } => unary(U::Abs, f64s(dst), f64s(a)),
            E::F64Floor { dst, a } => unary(U::Floor, f64s(dst), f64s(a)),
            E::F64Ceil { dst, a } => unary(U::Ceil, f64s(dst), f64s(a)),
            E::F64Trunc { dst, a } => unary(U::Trunc, f64s(dst), f64s(a)),
            E::F64Nearest { dst, a } => unary(U::Nearest, f64s(dst), f64s(a)),
            E::F64RoundHalfAway { dst, a } => unary(U::RoundHalfAway, f64s(dst), f64s(a)),
            E::F64Sqrt { dst, a } => unary(U::Sqrt, f64s(dst), f64s(a)),
            E::F64Exp { dst, a } => unary(U::Exp, f64s(dst), f64s(a)),
            E::F64Ln { dst, a } => unary(U::Ln, f64s(dst), f64s(a)),
            E::F64Sin { dst, a } => unary(U::Sin, f64s(dst), f64s(a)),
            E::F64Cos { dst, a } => unary(U::Cos, f64s(dst), f64s(a)),
            E::F64Clamp { dst, a, lo, hi } => KernelOp::Clamp {
                dst: f64s(dst),
                a: f64s(a),
                lo: f64s(lo),
                hi: f64s(hi),
            },
            E::F64Eq { dst, a, b } => compare(C::Eq, bools(dst), f64s(a), f64s(b)),
            E::F64Ne { dst, a, b } => compare(C::Ne, bools(dst), f64s(a), f64s(b)),
            E::F64Lt { dst, a, b } => compare(C::Lt, bools(dst), f64s(a), f64s(b)),
            E::F64Gt { dst, a, b } => compare(C::Gt, bools(dst), f64s(a), f64s(b)),
            E::F64Le { dst, a, b } => compare(C::Le, bools(dst), f64s(a), f64s(b)),
            E::F64Ge { dst, a, b } => compare(C::Ge, bools(dst), f64s(a), f64s(b)),

            // f32
            E::F32Add { dst, a, b } => binary(B::Add, f32s(dst), f32s(a), f32s(b)),
            E::F32Sub { dst, a, b } => binary(B::Sub, f32s(dst), f32s(a), f32s(b)),
            E::F32Mul { dst, a, b } => binary(B::Mul, f32s(dst), f32s(a), f32s(b)),
            E::F32Div { dst, a, b } => binary(B::Div, f32s(dst), f32s(a), f32s(b)),
            E::F32Rem { dst, a, b } => binary(B::Rem, f32s(dst), f32s(a), f32s(b)),
            E::F32Min { dst, a, b } => binary(B::Min, f32s(dst), f32s(a), f32s(b)),
            E::F32Max { dst, a, b } => binary(B::Max, f32s(dst), f32s(a), f32s(b)),
            E::F32MinNum { dst, a, b } => binary(B::MinNum, f32s(dst), f32s(a), f32s(b)),
            E::F32MaxNum { dst, a, b } => binary(B::MaxNum, f32s(dst), f32s(a), f32s(b)),
            E::F32CopySign { dst, a, b } => binary(B::CopySign, f32s(dst), f32s(a), f32s(b)),
            E::F32Pow { dst, a, b } => binary(B::Pow, f32s(dst), f32s(a), f32s(b)),
            E::F32Atan2 { dst, y, x } => binary(B::Atan2, f32s(dst), f32s(y), f32s(x)),
            E::F32Neg { dst, a } => unary(U::Neg, f32s(dst), f32s(a)),
            E::F32Abs { dst, a } => unary(U::Abs, f32s(dst), f32s(a)),
            E::F32Floor { dst, a } => unary(U::Floor, f32s(dst), f32s(a)),
            E::F32Ceil { dst, a } => unary(U::Ceil, f32s(dst), f32s(a)),
            E::F32Trunc { dst, a } => unary(U::Trunc, f32s(dst), f32s(a)),
            E::F32Nearest { dst, a } => unary(U::Nearest, f32s(dst), f32s(a)),
            E::F32RoundHalfAway { dst, a } => unary(U::RoundHalfAway, f32s(dst), f32s(a)),
            E::F32Sqrt { dst, a } => unary(U::Sqrt, f32s(dst), f32s(a)),
            E::F32Exp { dst, a } => unary(U::Exp, f32s(dst), f32s(a)),
            E::F32Ln { dst, a } => unary(U::Ln, f32s(dst), f32s(a)),
            E::F32Sin { dst, a } => unary(U::Sin, f32s(dst), f32s(a)),
            E::F32Cos { dst, a } => unary(U::Cos, f32s(dst), f32s(a)),
            E::F32Clamp { dst, a, lo, hi } => KernelOp::Clamp {
                dst: f32s(dst),
                a: f32s(a),
                lo: f32s(lo),
                hi: f32s(hi),
            },
            E::F32Eq { dst, a, b } => compare(C::Eq, bools(dst), f32s(a), f32s(b)),
            E::F32Ne { dst, a, b } => compare(C::Ne, bools(dst), f32s(a), f32s(b)),
            E::F32Lt { dst, a, b } => compare(C::Lt, bools(dst), f32s(a), f32s(b)),
            E::F32Gt { dst, a, b } => compare(C::Gt, bools(dst), f32s(a), f32s(b)),
            E::F32Le { dst, a, b } => compare(C::Le, bools(dst), f32s(a), f32s(b)),
            E::F32Ge { dst, a, b } => compare(C::Ge, bools(dst), f32s(a), f32s(b)),

            // i64
            E::I64Add { dst, a, b } => binary(B::Add, i64s(dst), i64s(a), i64s(b)),
            E::I64Sub { dst, a, b } => binary(B::Sub, i64s(dst), i64s(a), i64s(b)),
            E::I64Mul { dst, a, b } => binary(B::Mul, i64s(dst), i64s(a), i64s(b)),
            E::I64Div { dst, a, b } => binary(B::Div, i64s(dst), i64s(a), i64s(b)),
            E::I64Rem { dst, a, b } => binary(B::Rem, i64s(dst), i64s(a), i64s(b)),
            E::I64And { dst, a, b } => binary(B::And, i64s(dst), i64s(a), i64s(b)),
            E::I64Or { dst, a, b } => binary(B::Or, i64s(dst), i64s(a), i64s(b)),
            E::I64Xor { dst, a, b } => binary(B::Xor, i64s(dst), i64s(a), i64s(b)),
            E::I64Shl { dst, a, b } => binary(B::Shl, i64s(dst), i64s(a), i64s(b)),
            E::I64Shr { dst, a, b } => binary(B::Shr, i64s(dst), i64s(a), i64s(b)),
            E::I64AddOvf {
                dst,
                overflow,
                a,
                b,
            } => overflowing(B::Add, i64s(dst), bools(overflow), i64s(a), i64s(b)),
            E::I64SubOvf {
                dst,
                overflow,
                a,
                b,
            } => overflowing(B::Sub, i64s(dst), bools(overflow), i64s(a), i64s(b)),
            E::I64MulOvf {
                dst,
                overflow,
                a,
                b,
            } => overflowing(B::Mul, i64s(dst), bools(overflow), i64s(a), i64s(b)),
            E::I64Eq { dst, a, b } => compare(C::Eq, bools(dst), i64s(a), i64s(b)),
            E::I64Lt { dst, a, b } => compare(C::Lt, bools(dst), i64s(a), i64s(b)),
            E::I64Gt { dst, a, b } => compare(C::Gt, bools(dst), i64s(a), i64s(b)),
            E::I64Le { dst, a, b } => compare(C::Le, bools(dst), i64s(a), i64s(b)),
            E::I64Ge { dst, a, b } => compare(C::Ge, bools(dst), i64s(a), i64s(b)),

            // u64
            E::U64Add { dst, a, b } => binary(B::Add, u64s(dst), u64s(a), u64s(b)),
            E::U64Sub { dst, a, b } => binary(B::Sub, u64s(dst), u64s(a), u64s(b)),
            E::U64Mul { dst, a, b } => binary(B::Mul, u64s(dst), u64s(a), u64s(b)),
            E::U64Div { dst, a, b } => binary(B::Div, u64s(dst), u64s(a), u64s(b)),
            E::U64Rem { dst, a, b } => binary(B::Rem, u64s(dst), u64s(a), u64s(b)),
            E::U64And { dst, a, b } => binary(B::And, u64s(dst), u64s(a), u64s(b)),
            E::U64Or { dst, a, b } => binary(B::Or, u64s(dst), u64s(a), u64s(b)),
            E::U64Xor { dst, a, b } => binary(B::Xor, u64s(dst), u64s(a), u64s(b)),
            E::U64Shl { dst, a, b } => binary(B::Shl, u64s(dst), u64s(a), u64s(b)),
            E::U64Shr { dst, a, b } => binary(B::Shr, u64s(dst), u64s(a), u64s(b)),
            E::U64Rotl { dst, a, b } => binary(B::Rotl, u64s(dst), u64s(a), u64s(b)),
            E::U64Rotr { dst, a, b } => binary(B::Rotr, u64s(dst), u64s(a), u64s(b)),
            E::U64Clz { dst, a } => unary(U::Clz, u64s(dst), u64s(a)),
            E::U64Ctz { dst, a } => unary(U::Ctz, u64s(dst), u64s(a)),
            E::U64Popcnt { dst, a } => unary(U::Popcnt, u64s(dst), u64s(a)),
            E::U64AddOvf {
                dst,
                overflow,
                a,
                b,
            } => overflowing(B::Add, u64s(dst), bools(overflow), u64s(a), u64s(b)),
            E::U64SubOvf {
                dst,
                overflow,
                a,
                b,
            } => overflowing(B::Sub, u64s(dst), bools(overflow), u64s(a), u64s(b)),
            E::U64MulOvf {
                dst,
                overflow,
                a,
                b,
            } => overflowing(B::Mul, u64s(dst), bools(overflow), u64s(a), u64s(b)),
            E::U64Eq { dst, a, b } => compare(C::Eq, bools(dst), u64s(a), u64s(b)),
            E::U64Lt { dst, a, b } => compare(C::Lt, bools(dst), u64s(a), u64s(b)),
            E::U64Gt { dst, a, b } => compare(C::Gt, bools(dst), u64s(a), u64s(b)),
            E::U64Le { dst, a, b } => compare(C::Le, bools(dst), u64s(a), u64s(b)),
            E::U64Ge { dst, a, b } => compare(C::Ge, bools(dst), u64s(a), u64s(b)),

            // i32
            E::I32Add { dst, a, b } => binary(B::Add, i32s(dst), i32s(a), i32s(b)),
            E::I32Sub { dst, a, b } => binary(B::Sub, i32s(dst), i32s(a), i32s(b)),
            E::I32Mul { dst, a, b } => binary(B::Mul, i32s(dst), i32s(a), i32s(b)),
            E::I32Div { dst, a, b } => binary(B::Div, i32s(dst), i32s(a), i32s(b)),
            E::I32Rem { dst, a, b } => binary(B::Rem, i32s(dst), i32s(a), i32s(b)),
            E::I32And { dst, a, b } => binary(B::And, i32s(dst), i32s(a), i32s(b)),
            E::I32Or { dst, a, b } => binary(B::Or, i32s(dst), i32s(a), i32s(b)),
            E::I32Xor { dst, a, b } => binary(B::Xor, i32s(dst), i32s(a), i32s(b)),
            E::I32Shl { dst, a, b } => binary(B::Shl, i32s(dst), i32s(a), i32s(b)),
            E::I32Shr { dst, a, b } => binary(B::Shr, i32s(dst), i32s(a), i32s(b)),
            E::I32AddOvf {
                dst,
                overflow,
                a,
                b,
            } => overflowing(B::Add, i32s(dst), bools(overflow), i32s(a), i32s(b)),
            E::I32SubOvf {
                dst,
                overflow,
                a,
                b,
            } => overflowing(B::Sub, i32s(dst), bools(overflow), i32s(a), i32s(b)),
            E::I32MulOvf {
                dst,
                overflow,
                a,
                b,
            } => overflowing(B::Mul, i32s(dst), bools(overflow), i32s(a), i32s(b)),
            E::I32Eq { dst, a, b } => compare(C::Eq, bools(dst), i32s(a), i32s(b)),
            E::I32Lt { dst, a, b } => compare(C::Lt, bools(dst), i32s(a), i32s(b)),
            E::I32Gt { dst, a, b } => compare(C::Gt, bools(dst), i32s(a), i32s(b)),
            E::I32Le { dst, a, b } => compare(C::Le, bools(dst), i32s(a), i32s(b)),
            E::I32Ge { dst, a, b } => compare(C::Ge, bools(dst), i32s(a), i32s(b)),

            // u32
            E::U32Add { dst, a, b } => binary(B::Add, u32s(dst), u32s(a), u32s(b)),
            E::U32Sub { dst, a, b } => binary(B::Sub, u32s(dst), u32s(a), u32s(b)),
            E::U32Mul { dst, a, b } => binary(B::Mul, u32s(dst), u32s(a), u32s(b)),
            E::U32Div { dst, a, b } => binary(B::Div, u32s(dst), u32s(a), u32s(b)),
            E::U32Rem { dst, a, b } => binary(B::Rem, u32s(dst), u32s(a), u32s(b)),
            E::U32And { dst, a, b } => binary(B::And, u32s(dst), u32s(a), u32s(b)),
            E::U32Or { dst, a, b } => binary(B::Or, u32s(dst), u32s(a), u32s(b)),
            E::U32Xor { dst, a, b } => binary(B::Xor, u32s(dst), u32s(a), u32s(b)),
            E::U32Shl { dst, a, b } => binary(B::Shl, u32s(dst), u32s(a), u32s(b)),
            E::U32Shr { dst, a, b } => binary(B::Shr, u32s(dst), u32s(a), u32s(b)),
            E::U32Rotl { dst, a, b } => binary(B::Rotl, u32s(dst), u32s(a), u32s(b)),
            E::U32Rotr { dst, a, b } => binary(B::Rotr, u32s(dst), u32s(a), u32s(b)),
            E::U32Clz { dst, a } => unary(U::Clz, u32s(dst), u32s(a)),
            E::U32Ctz { dst, a } => unary(U::Ctz, u32s(dst), u32s(a)),
            E::U32Popcnt { dst, a } => unary(U::Popcnt, u32s(dst), u32s(a)),
            E::U32AddOvf {
                dst,
                overflow,
                a,
                b,
            } => overflowing(B::Add, u32s(dst), bools(overflow), u32s(a), u32s(b)),
            E::U32SubOvf {
                dst,
                overflow,
                a,
                b,
            } => overflowing(B::Sub, u32s(dst), bools(overflow), u32s(a), u32s(b)),
            E::U32MulOvf {
                dst,
                overflow,
                a,
                b,
            } => overflowing(B::Mul, u32s(dst), bools(overflow), u32s(a), u32s(b)),
            E::U32Eq { dst, a, b } => compare(C::Eq, bools(dst), u32s(a), u32s(b)),
            E::U32Lt { dst, a, b } => compare(C::Lt, bools(dst), u32s(a), u32s(b)),
            E::U32Gt { dst, a, b } => compare(C::Gt, bools(dst), u32s(a), u32s(b)),
            E::U32Le { dst, a, b } => compare(C::Le, bools(dst), u32s(a), u32s(b)),
            E::U32Ge { dst, a, b } => compare(C::Ge, bools(dst), u32s(a), u32s(b)),

            // bool
            E::BoolNot { dst, a } => unary(U::Not, bools(dst), bools(a)),
            E::BoolAnd { dst, a, b: rhs } => binary(B::And, bools(dst), bools(a), bools(rhs)),
            E::BoolOr { dst, a, b: rhs } => binary(B::Or, bools(dst), bools(a), bools(rhs)),
            E::BoolXor { dst, a, b: rhs } => binary(B::Xor, bools(dst), bools(a), bools(rhs)),

            // Conversions: the operand and destination slots carry the types.
            E::I32ToI64 { dst, a } => convert(V::Value, i64s(dst), i32s(a)),
            E::I64ToI32 { dst, a } => convert(V::Value, i32s(dst), i64s(a)),
            E::I64ToI32Wrap { dst, a } => convert(V::Wrap, i32s(dst), i64s(a)),
            E::U32ToU64 { dst, a } => convert(V::Value, u64s(dst), u32s(a)),
            E::U64ToU32 { dst, a } => convert(V::Value, u32s(dst), u64s(a)),
            E::U64ToU32Wrap { dst, a } => convert(V::Wrap, u32s(dst), u64s(a)),
            E::U32ToI64 { dst, a } => convert(V::Value, i64s(dst), u32s(a)),
            E::I32ToU32 { dst, a } => convert(V::Value, u32s(dst), i32s(a)),
            E::U32ToI32 { dst, a } => convert(V::Value, i32s(dst), u32s(a)),
            E::I32ToU32Wrap { dst, a } => convert(V::Wrap, u32s(dst), i32s(a)),
            E::U32ToI32Wrap { dst, a } => convert(V::Wrap, i32s(dst), u32s(a)),
            E::I64ToU64Wrap { dst, a } => convert(V::Wrap, u64s(dst), i64s(a)),
            E::U64ToI64Wrap { dst, a } => convert(V::Wrap, i64s(dst), u64s(a)),
            E::U64ToI64 { dst, a } => convert(V::Value, i64s(dst), u64s(a)),
            E::I64ToU64 { dst, a } => convert(V::Value, u64s(dst), i64s(a)),
            E::F32ToF64 { dst, a } => convert(V::Value, f64s(dst), f32s(a)),
            E::F64ToF32 { dst, a } => convert(V::Value, f32s(dst), f64s(a)),
            E::F32ToBits { dst, a } => convert(V::Bits, u32s(dst), f32s(a)),
            E::F32FromBits { dst, a } => convert(V::Bits, f32s(dst), u32s(a)),
            E::F64ToBits { dst, a } => convert(V::Bits, u64s(dst), f64s(a)),
            E::F64FromBits { dst, a } => convert(V::Bits, f64s(dst), u64s(a)),
            E::F32ToI32 { dst, a } => convert(V::Value, i32s(dst), f32s(a)),
            E::F32ToU32 { dst, a } => convert(V::Value, u32s(dst), f32s(a)),
            E::F32ToI32Sat { dst, a } => convert(V::Saturate, i32s(dst), f32s(a)),
            E::F32ToU32Sat { dst, a } => convert(V::Saturate, u32s(dst), f32s(a)),
            E::F64ToI32 { dst, a } => convert(V::Value, i32s(dst), f64s(a)),
            E::F64ToU32 { dst, a } => convert(V::Value, u32s(dst), f64s(a)),
            E::F64ToI32Sat { dst, a } => convert(V::Saturate, i32s(dst), f64s(a)),
            E::F64ToU32Sat { dst, a } => convert(V::Saturate, u32s(dst), f64s(a)),
            E::F64ToI64 { dst, a } => convert(V::Value, i64s(dst), f64s(a)),
            E::F64ToU64 { dst, a } => convert(V::Value, u64s(dst), f64s(a)),
            E::F64ToI64Sat { dst, a } => convert(V::Saturate, i64s(dst), f64s(a)),
            E::F64ToU64Sat { dst, a } => convert(V::Saturate, u64s(dst), f64s(a)),
            E::I32ToF32 { dst, a } => convert(V::Value, f32s(dst), i32s(a)),
            E::U32ToF32 { dst, a } => convert(V::Value, f32s(dst), u32s(a)),
            E::I64ToF32 { dst, a } => convert(V::Value, f32s(dst), i64s(a)),
            E::U64ToF32 { dst, a } => convert(V::Value, f32s(dst), u64s(a)),
            E::I32ToF64 { dst, a } => convert(V::Value, f64s(dst), i32s(a)),
            E::U32ToF64 { dst, a } => convert(V::Value, f64s(dst), u32s(a)),
            E::I64ToF64 { dst, a } => convert(V::Value, f64s(dst), i64s(a)),
            E::U64ToF64 { dst, a } => convert(V::Value, f64s(dst), u64s(a)),
            E::I64ToI32Ovf { dst, overflow, a } => checked(i32s(dst), bools(overflow), i64s(a)),
            E::I64ToU32Ovf { dst, overflow, a } => checked(u32s(dst), bools(overflow), i64s(a)),
            E::U64ToU32Ovf { dst, overflow, a } => checked(u32s(dst), bools(overflow), u64s(a)),
            E::I32ToU32Ovf { dst, overflow, a } => checked(u32s(dst), bools(overflow), i32s(a)),
            E::U32ToI32Ovf { dst, overflow, a } => checked(i32s(dst), bools(overflow), u32s(a)),
            E::I64ToU64Ovf { dst, overflow, a } => checked(u64s(dst), bools(overflow), i64s(a)),
            E::U64ToI64Ovf { dst, overflow, a } => checked(i64s(dst), bools(overflow), u64s(a)),
            E::F32ToI32Exact { dst, inexact, a } => checked(i32s(dst), bools(inexact), f32s(a)),
            E::F32ToU32Exact { dst, inexact, a } => checked(u32s(dst), bools(inexact), f32s(a)),
            E::F64ToI32Exact { dst, inexact, a } => checked(i32s(dst), bools(inexact), f64s(a)),
            E::F64ToU32Exact { dst, inexact, a } => checked(u32s(dst), bools(inexact), f64s(a)),
            E::F64ToI64Exact { dst, inexact, a } => checked(i64s(dst), bools(inexact), f64s(a)),
            E::F64ToU64Exact { dst, inexact, a } => checked(u64s(dst), bools(inexact), f64s(a)),

            E::SelectBool {
                dst,
                cond,
                a,
                b: rhs,
            } => select(bools(dst), bools(cond), bools(a), bools(rhs)),
            E::SelectI64 { dst, cond, a, b } => select(i64s(dst), bools(cond), i64s(a), i64s(b)),
            E::SelectU64 { dst, cond, a, b } => select(u64s(dst), bools(cond), u64s(a), u64s(b)),
            E::SelectF64 { dst, cond, a, b } => select(f64s(dst), bools(cond), f64s(a), f64s(b)),
            E::SelectI32 { dst, cond, a, b } => select(i32s(dst), bools(cond), i32s(a), i32s(b)),
            E::SelectU32 { dst, cond, a, b } => select(u32s(dst), bools(cond), u32s(a), u32s(b)),
            E::SelectF32 { dst, cond, a, b } => select(f32s(dst), bools(cond), f32s(a), f32s(b)),

            E::Br {
                cond,
                true_ix,
                false_ix,
                true_copies,
                false_copies,
            } => KernelOp::Br {
                cond: bools(cond),
                if_true: self.edge(*true_ix, *true_copies)?,
                if_false: self.edge(*false_ix, *false_copies)?,
            },
            E::Jmp { target_ix, copies } => KernelOp::Jmp {
                edge: self.edge(*target_ix, *copies)?,
            },
            // A kernel checks no contracts (see `lower`), so `rets_proved` changes nothing.
            E::Ret { rets, .. } => KernelOp::Ret {
                values: self.list(*rets)?,
            },

            _ => return Err(NotScalar),
        })
    }
}

fn select(dst: Slot, cond: Slot, a: Slot, b: Slot) -> KernelOp {
    KernelOp::Select { dst, cond, a, b }
}
