// Copyright 2026 the Execution Tape Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Operand-level bytecode codec.
//!
//! This module provides a minimal encode/decode API in terms of [`Opcode`] plus typed operands.
//! It intentionally does not expose the internal decoded instruction IR (`bytecode::Instr`).
//!
//! Encoding and decoding are validated against the JSON-derived opcode metadata:
//! - operand kinds (reg vs imm vs ids),
//! - and operand encodings (ULEB vs fixed-width, etc.).

extern crate alloc;

use alloc::vec::Vec;
use core::fmt;

use crate::bytecode::{BytecodeError, read_opcode};
use crate::format::{
    DecodeError as FormatDecodeError, Reader, write_sleb128_i64, write_uleb128_u64,
};
use crate::opcode::{CodeBytes, Opcode, OperandEncoding, OperandKind};
use crate::program::{ConstId, ElemTypeId, HostSigId, Pc, Reg, TypeId};
use crate::value::{Decimal, FuncId};

/// An operand value for encoding an instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operand<'a> {
    /// A single virtual register.
    Reg(Reg),
    /// A list of virtual registers.
    RegList(&'a [Reg]),
    /// Counted list of branch target offsets.
    PcList(&'a [Pc]),
    /// A bytecode position.
    Pc(Pc),

    /// An immediate `bool`.
    ImmBool(bool),
    /// An immediate `u8`.
    ImmU8(u8),
    /// An immediate `u32`.
    ImmU32(u32),
    /// An immediate `i32`.
    ImmI32(i32),
    /// An immediate `i64`.
    ImmI64(i64),
    /// A decimal literal, preserving mantissa and scale.
    Decimal(Decimal),
    /// An immediate `u64`.
    ImmU64(u64),

    /// A constant pool index.
    ConstId(ConstId),
    /// A function index.
    FuncId(FuncId),
    /// A host signature index.
    HostSigId(HostSigId),
    /// A struct type index.
    TypeId(TypeId),
    /// An array element type index.
    ElemTypeId(ElemTypeId),
}

impl Operand<'_> {
    /// Returns the operand kind corresponding to this value.
    #[must_use]
    pub fn kind(self) -> OperandKind {
        match self {
            Self::Reg(_) => OperandKind::Reg,
            Self::RegList(_) => OperandKind::RegList,
            Self::PcList(_) => OperandKind::PcList,
            Self::Pc(_) => OperandKind::Pc,
            Self::ImmBool(_) => OperandKind::ImmBool,
            Self::ImmU8(_) => OperandKind::ImmU8,
            Self::ImmU32(_) => OperandKind::ImmU32,
            Self::ImmI32(_) => OperandKind::ImmI32,
            Self::ImmI64(_) => OperandKind::ImmI64,
            Self::Decimal(_) => OperandKind::Decimal,
            Self::ImmU64(_) => OperandKind::ImmU64,
            Self::ConstId(_) => OperandKind::ConstId,
            Self::FuncId(_) => OperandKind::FuncId,
            Self::HostSigId(_) => OperandKind::HostSigId,
            Self::TypeId(_) => OperandKind::TypeId,
            Self::ElemTypeId(_) => OperandKind::ElemTypeId,
        }
    }
}

/// A decoded operand value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DecodedOperand {
    /// A single virtual register.
    Reg(Reg),
    /// A list of virtual registers.
    RegList(Vec<Reg>),
    /// Counted list of branch target offsets.
    PcList(Vec<Pc>),
    /// A bytecode position.
    Pc(Pc),

    /// An immediate `bool`.
    ImmBool(bool),
    /// An immediate `u8`.
    ImmU8(u8),
    /// An immediate `u32`.
    ImmU32(u32),
    /// An immediate `i32`.
    ImmI32(i32),
    /// An immediate `i64`.
    ImmI64(i64),
    /// A decimal literal, preserving mantissa and scale.
    Decimal(Decimal),
    /// An immediate `u64`.
    ImmU64(u64),

    /// A constant pool index.
    ConstId(ConstId),
    /// A function index.
    FuncId(FuncId),
    /// A host signature index.
    HostSigId(HostSigId),
    /// A struct type index.
    TypeId(TypeId),
    /// An array element type index.
    ElemTypeId(ElemTypeId),
}

impl DecodedOperand {
    /// Returns the operand kind corresponding to this value.
    #[must_use]
    pub fn kind(&self) -> OperandKind {
        match self {
            Self::Reg(_) => OperandKind::Reg,
            Self::RegList(_) => OperandKind::RegList,
            Self::PcList(_) => OperandKind::PcList,
            Self::Pc(_) => OperandKind::Pc,
            Self::ImmBool(_) => OperandKind::ImmBool,
            Self::ImmU8(_) => OperandKind::ImmU8,
            Self::ImmU32(_) => OperandKind::ImmU32,
            Self::ImmI32(_) => OperandKind::ImmI32,
            Self::ImmI64(_) => OperandKind::ImmI64,
            Self::Decimal(_) => OperandKind::Decimal,
            Self::ImmU64(_) => OperandKind::ImmU64,
            Self::ConstId(_) => OperandKind::ConstId,
            Self::FuncId(_) => OperandKind::FuncId,
            Self::HostSigId(_) => OperandKind::HostSigId,
            Self::TypeId(_) => OperandKind::TypeId,
            Self::ElemTypeId(_) => OperandKind::ElemTypeId,
        }
    }
}

/// A decoded instruction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedInstruction {
    /// Opcode for this instruction.
    pub opcode: Opcode,
    /// Operands for this instruction.
    pub operands: Vec<DecodedOperand>,
    /// Total instruction byte length, including the opcode's one or two bytes.
    pub byte_len: usize,
}

/// Encoding failure.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum EncodeError {
    /// Operand count mismatch for an opcode.
    ArityMismatch {
        /// Opcode being encoded.
        opcode: Opcode,
        /// Expected operand count.
        expected: usize,
        /// Actual operand count.
        actual: usize,
    },
    /// Operand kind mismatch at a particular operand index.
    KindMismatch {
        /// Opcode being encoded.
        opcode: Opcode,
        /// Operand index.
        index: usize,
        /// Expected kind.
        expected: OperandKind,
        /// Provided kind.
        got: OperandKind,
    },
    /// Operand kind/encoding pair is not supported by this codec.
    UnsupportedEncoding {
        /// Opcode being encoded.
        opcode: Opcode,
        /// Operand index.
        index: usize,
        /// Expected encoding.
        encoding: OperandEncoding,
    },
    /// A value was too large to encode for this operand encoding.
    OutOfBounds,
}

impl fmt::Display for EncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ArityMismatch {
                opcode,
                expected,
                actual,
            } => write!(
                f,
                "arity mismatch for {opcode:?}: expected {expected}, got {actual}"
            ),
            Self::KindMismatch {
                opcode,
                index,
                expected,
                got,
            } => write!(
                f,
                "operand {index} kind mismatch for {opcode:?}: expected {expected:?}, got {got:?}"
            ),
            Self::UnsupportedEncoding {
                opcode,
                index,
                encoding,
            } => write!(
                f,
                "operand {index} encoding unsupported for {opcode:?}: {encoding:?}"
            ),
            Self::OutOfBounds => write!(f, "out of bounds"),
        }
    }
}

impl core::error::Error for EncodeError {}

/// Decoding failure.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum DecodeError {
    /// Byte stream was malformed.
    Format(FormatDecodeError),
    /// The instruction starts with an unassigned opcode: an unknown byte, or an assigned
    /// [prefix](crate::opcode::OpcodePrefix) followed by an unknown byte.
    UnknownOpcode {
        /// The unassigned code: the lone byte, or `prefix << 8 | byte` (see [`Opcode::code`]).
        opcode: u16,
    },
    /// Operand kind/encoding pair is not supported by this codec.
    UnsupportedEncoding {
        /// Opcode being decoded.
        opcode: Opcode,
        /// Operand index.
        index: usize,
        /// Expected kind.
        kind: OperandKind,
        /// Expected encoding.
        encoding: OperandEncoding,
    },
    /// A decoded size was too large to represent.
    OutOfBounds,
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Format(e) => write!(f, "decode error: {e}"),
            Self::UnknownOpcode { opcode } => write!(f, "unknown opcode {}", CodeBytes(*opcode)),
            Self::UnsupportedEncoding {
                opcode,
                index,
                kind,
                encoding,
            } => write!(
                f,
                "unsupported operand encoding for {opcode:?} operand {index}: {kind:?}/{encoding:?}"
            ),
            Self::OutOfBounds => write!(f, "out of bounds"),
        }
    }
}

impl core::error::Error for DecodeError {}

impl From<FormatDecodeError> for DecodeError {
    fn from(e: FormatDecodeError) -> Self {
        Self::Format(e)
    }
}

/// Encodes a single instruction into `out`.
pub fn encode_instruction(
    opcode: Opcode,
    operands: &[Operand<'_>],
    out: &mut Vec<u8>,
) -> Result<(), EncodeError> {
    let schema = opcode.operands();
    if operands.len() != schema.len() {
        return Err(EncodeError::ArityMismatch {
            opcode,
            expected: schema.len(),
            actual: operands.len(),
        });
    }

    opcode.encode(out);
    for (i, (operand, spec)) in operands.iter().copied().zip(schema.iter()).enumerate() {
        let got_kind = operand.kind();
        if got_kind != spec.kind {
            return Err(EncodeError::KindMismatch {
                opcode,
                index: i,
                expected: spec.kind,
                got: got_kind,
            });
        }

        match (operand, spec.kind, spec.encoding) {
            (Operand::Reg(r), OperandKind::Reg, OperandEncoding::RegU32Uleb) => {
                write_uleb128_u64(out, u64::from(r.0));
            }
            (
                Operand::RegList(rs),
                OperandKind::RegList,
                OperandEncoding::RegListU32UlebCountThenRegs,
            ) => {
                let n: u32 = rs.len().try_into().map_err(|_| EncodeError::OutOfBounds)?;
                write_uleb128_u64(out, u64::from(n));
                for &r in rs {
                    write_uleb128_u64(out, u64::from(r.0));
                }
            }
            (Operand::PcList(pcs), OperandKind::PcList, OperandEncoding::PcListU32Uleb) => {
                let n: u32 = pcs.len().try_into().map_err(|_| EncodeError::OutOfBounds)?;
                write_uleb128_u64(out, u64::from(n));
                for pc in pcs {
                    write_uleb128_u64(out, u64::from(pc.0));
                }
            }
            (Operand::Pc(Pc(value)), OperandKind::Pc, OperandEncoding::U32Uleb)
            | (Operand::ImmU32(value), OperandKind::ImmU32, OperandEncoding::U32Uleb) => {
                write_uleb128_u64(out, u64::from(value));
            }
            (Operand::ImmBool(b), OperandKind::ImmBool, OperandEncoding::BoolU8) => {
                out.push(u8::from(b));
            }
            (Operand::ImmU8(v), OperandKind::ImmU8, OperandEncoding::U8Raw) => out.push(v),
            (Operand::ImmU32(v), OperandKind::ImmU32, OperandEncoding::U32Le) => {
                out.extend_from_slice(&v.to_le_bytes());
            }
            (Operand::ImmI32(v), OperandKind::ImmI32, OperandEncoding::I32Sleb) => {
                write_sleb128_i64(out, i64::from(v));
            }
            (Operand::ImmI64(v), OperandKind::ImmI64, OperandEncoding::I64Sleb) => {
                write_sleb128_i64(out, v);
            }
            (Operand::Decimal(v), OperandKind::Decimal, OperandEncoding::DecimalSleb) => {
                crate::codec_primitives::write_decimal(out, v);
            }
            (Operand::ImmU64(v), OperandKind::ImmU64, OperandEncoding::U64Uleb) => {
                write_uleb128_u64(out, v);
            }
            (Operand::ImmU64(v), OperandKind::ImmU64, OperandEncoding::U64Le) => {
                out.extend_from_slice(&v.to_le_bytes());
            }

            (Operand::ConstId(id), OperandKind::ConstId, OperandEncoding::U32Uleb) => {
                write_uleb128_u64(out, u64::from(id.0));
            }
            (Operand::FuncId(id), OperandKind::FuncId, OperandEncoding::U32Uleb) => {
                write_uleb128_u64(out, u64::from(id.0));
            }
            (Operand::HostSigId(id), OperandKind::HostSigId, OperandEncoding::U32Uleb) => {
                write_uleb128_u64(out, u64::from(id.0));
            }
            (Operand::TypeId(id), OperandKind::TypeId, OperandEncoding::U32Uleb) => {
                write_uleb128_u64(out, u64::from(id.0));
            }
            (Operand::ElemTypeId(id), OperandKind::ElemTypeId, OperandEncoding::U32Uleb) => {
                write_uleb128_u64(out, u64::from(id.0));
            }

            _ => {
                return Err(EncodeError::UnsupportedEncoding {
                    opcode,
                    index: i,
                    encoding: spec.encoding,
                });
            }
        }
    }
    Ok(())
}

fn read_u32_uleb(r: &mut Reader<'_>) -> Result<u32, DecodeError> {
    let v = r.read_uleb128_u64()?;
    u32::try_from(v).map_err(|_| DecodeError::OutOfBounds)
}

/// Decodes a single instruction from the start of `bytes`.
pub fn decode_instruction(bytes: &[u8]) -> Result<DecodedInstruction, DecodeError> {
    let mut r = Reader::new(bytes);
    let opcode = read_opcode(&mut r, 0).map_err(|e| match e {
        BytecodeError::Decode(e) => DecodeError::Format(e),
        BytecodeError::UnknownOpcode { opcode, .. } => DecodeError::UnknownOpcode { opcode },
    })?;
    let schema = opcode.operands();

    let mut operands: Vec<DecodedOperand> = Vec::with_capacity(schema.len());
    for (i, spec) in schema.iter().enumerate() {
        let operand = match (spec.kind, spec.encoding) {
            (OperandKind::Reg, OperandEncoding::RegU32Uleb) => {
                DecodedOperand::Reg(Reg(read_u32_uleb(&mut r)?))
            }
            (OperandKind::RegList, OperandEncoding::RegListU32UlebCountThenRegs) => {
                DecodedOperand::RegList(
                    crate::codec_primitives::read_u32_list(&mut r)?
                        .into_iter()
                        .map(Reg)
                        .collect(),
                )
            }
            (OperandKind::PcList, OperandEncoding::PcListU32Uleb) => DecodedOperand::PcList(
                crate::codec_primitives::read_u32_list(&mut r)?
                    .into_iter()
                    .map(Pc)
                    .collect(),
            ),
            (OperandKind::Pc, OperandEncoding::U32Uleb) => {
                DecodedOperand::Pc(Pc(read_u32_uleb(&mut r)?))
            }
            (OperandKind::ImmBool, OperandEncoding::BoolU8) => {
                DecodedOperand::ImmBool(r.read_u8()? != 0)
            }
            (OperandKind::ImmU8, OperandEncoding::U8Raw) => DecodedOperand::ImmU8(r.read_u8()?),
            (OperandKind::ImmU32, OperandEncoding::U32Uleb) => {
                DecodedOperand::ImmU32(read_u32_uleb(&mut r)?)
            }
            (OperandKind::ImmU32, OperandEncoding::U32Le) => {
                DecodedOperand::ImmU32(r.read_u32_le()?)
            }
            (OperandKind::ImmI32, OperandEncoding::I32Sleb) => {
                DecodedOperand::ImmI32(crate::codec_primitives::read_i32_sleb(&mut r)?)
            }
            (OperandKind::ImmI64, OperandEncoding::I64Sleb) => {
                DecodedOperand::ImmI64(r.read_sleb128_i64()?)
            }
            (OperandKind::Decimal, OperandEncoding::DecimalSleb) => {
                DecodedOperand::Decimal(crate::codec_primitives::read_decimal(&mut r)?)
            }
            (OperandKind::ImmU64, OperandEncoding::U64Uleb) => {
                DecodedOperand::ImmU64(r.read_uleb128_u64()?)
            }
            (OperandKind::ImmU64, OperandEncoding::U64Le) => {
                DecodedOperand::ImmU64(r.read_u64_le()?)
            }

            (OperandKind::ConstId, OperandEncoding::U32Uleb) => {
                DecodedOperand::ConstId(ConstId(read_u32_uleb(&mut r)?))
            }
            (OperandKind::FuncId, OperandEncoding::U32Uleb) => {
                DecodedOperand::FuncId(FuncId(read_u32_uleb(&mut r)?))
            }
            (OperandKind::HostSigId, OperandEncoding::U32Uleb) => {
                DecodedOperand::HostSigId(HostSigId(read_u32_uleb(&mut r)?))
            }
            (OperandKind::TypeId, OperandEncoding::U32Uleb) => {
                DecodedOperand::TypeId(TypeId(read_u32_uleb(&mut r)?))
            }
            (OperandKind::ElemTypeId, OperandEncoding::U32Uleb) => {
                DecodedOperand::ElemTypeId(ElemTypeId(read_u32_uleb(&mut r)?))
            }

            (kind, encoding) => {
                return Err(DecodeError::UnsupportedEncoding {
                    opcode,
                    index: i,
                    kind,
                    encoding,
                });
            }
        };
        operands.push(operand);
    }

    Ok(DecodedInstruction {
        opcode,
        operands,
        byte_len: r.offset(),
    })
}

/// Decodes a bytecode stream into a list of operand-level instructions.
pub fn decode_all(bytes: &[u8]) -> Result<Vec<DecodedInstruction>, DecodeError> {
    let mut out: Vec<DecodedInstruction> = Vec::new();
    let mut offset: usize = 0;
    while offset < bytes.len() {
        let di = decode_instruction(&bytes[offset..])?;
        if di.byte_len == 0 {
            return Err(DecodeError::OutOfBounds);
        }
        offset = offset
            .checked_add(di.byte_len)
            .ok_or(DecodeError::OutOfBounds)?;
        out.push(di);
    }
    Ok(out)
}

/// Canonicalizes a byte stream by decoding all instructions and re-encoding them.
///
/// This is useful for normalizing non-canonical (but accepted) encodings like ULEB128 values with
/// redundant continuation bytes.
pub fn canonicalize(bytes: &[u8]) -> Result<Vec<u8>, DecodeError> {
    let decoded = decode_all(bytes)?;
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());

    for di in &decoded {
        let mut operands: Vec<Operand<'_>> = Vec::with_capacity(di.operands.len());
        for o in &di.operands {
            operands.push(match o {
                DecodedOperand::Reg(r) => Operand::Reg(*r),
                DecodedOperand::RegList(rs) => Operand::RegList(rs.as_slice()),
                DecodedOperand::PcList(pcs) => Operand::PcList(pcs),
                DecodedOperand::Pc(pc) => Operand::Pc(*pc),
                DecodedOperand::ImmBool(b) => Operand::ImmBool(*b),
                DecodedOperand::ImmU8(v) => Operand::ImmU8(*v),
                DecodedOperand::ImmU32(v) => Operand::ImmU32(*v),
                DecodedOperand::ImmI32(v) => Operand::ImmI32(*v),
                DecodedOperand::ImmI64(v) => Operand::ImmI64(*v),
                DecodedOperand::Decimal(v) => Operand::Decimal(*v),
                DecodedOperand::ImmU64(v) => Operand::ImmU64(*v),
                DecodedOperand::ConstId(id) => Operand::ConstId(*id),
                DecodedOperand::FuncId(id) => Operand::FuncId(*id),
                DecodedOperand::HostSigId(id) => Operand::HostSigId(*id),
                DecodedOperand::TypeId(id) => Operand::TypeId(*id),
                DecodedOperand::ElemTypeId(id) => Operand::ElemTypeId(*id),
            });
        }

        encode_instruction(di.opcode, &operands, &mut out).map_err(|_| DecodeError::OutOfBounds)?;
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn encode_decode_roundtrip_smoke() {
        let mut bytes: Vec<u8> = Vec::new();

        encode_instruction(Opcode::Nop, &[], &mut bytes).unwrap();
        encode_instruction(Opcode::Trap, &[Operand::ImmU32(7)], &mut bytes).unwrap();
        encode_instruction(
            Opcode::ConstF64,
            &[Operand::Reg(Reg(1)), Operand::ImmU64(0x3ff0_0000_0000_0000)],
            &mut bytes,
        )
        .unwrap();
        encode_instruction(
            Opcode::ArrayNew,
            &[
                Operand::Reg(Reg(1)),
                Operand::ElemTypeId(ElemTypeId(0)),
                Operand::RegList(&[Reg(2), Reg(3)]),
            ],
            &mut bytes,
        )
        .unwrap();

        let decoded = decode_all(&bytes).unwrap();
        assert_eq!(decoded.len(), 4);
        assert_eq!(decoded[0].opcode, Opcode::Nop);
        assert_eq!(decoded[1].operands, vec![DecodedOperand::ImmU32(7)]);
        assert_eq!(
            decoded[2].operands,
            vec![
                DecodedOperand::Reg(Reg(1)),
                DecodedOperand::ImmU64(0x3ff0_0000_0000_0000)
            ]
        );
        assert_eq!(decoded[3].opcode, Opcode::ArrayNew);
        assert_eq!(
            decoded[3].operands,
            vec![
                DecodedOperand::Reg(Reg(1)),
                DecodedOperand::ElemTypeId(ElemTypeId(0)),
                DecodedOperand::RegList(vec![Reg(2), Reg(3)])
            ]
        );
    }

    #[test]
    fn table_offsets_are_counted_and_bounded_by_the_remaining_bytes() {
        let mut bytes = Vec::new();
        encode_instruction(
            Opcode::BrTable,
            &[
                Operand::Reg(Reg(1)),
                Operand::PcList(&[Pc(0), Pc(4321)]),
                Operand::Pc(Pc(3)),
            ],
            &mut bytes,
        )
        .unwrap();
        assert_eq!(canonicalize(&bytes).unwrap(), bytes);
        for end in 1..bytes.len() {
            assert!(decode_all(&bytes[..end]).is_err());
        }
        assert!(decode_all(&[0x44, 1, 255, 255, 255, 255, 15]).is_err());
    }

    #[test]
    fn encode_rejects_kind_mismatch() {
        let mut out = Vec::new();
        let err = encode_instruction(
            Opcode::Mov,
            &[Operand::ImmU32(1), Operand::Reg(Reg(2))],
            &mut out,
        )
        .unwrap_err();
        assert!(matches!(err, EncodeError::KindMismatch { .. }));
    }

    #[test]
    fn canonicalize_normalizes_noncanonical_uleb() {
        let mut canonical: Vec<u8> = Vec::new();
        encode_instruction(Opcode::ConstUnit, &[Operand::Reg(Reg(0))], &mut canonical).unwrap();
        assert_eq!(canonical.as_slice(), &[Opcode::ConstUnit as u8, 0x00]);

        let noncanonical = vec![Opcode::ConstUnit as u8, 0x80, 0x00];
        let out = canonicalize(&noncanonical).unwrap();
        assert_eq!(out, canonical);

        // Idempotent.
        let out2 = canonicalize(&out).unwrap();
        assert_eq!(out2, out);
    }
}
