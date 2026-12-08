// Copyright 2026 the Execution Tape Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Pure scalar functions evaluated over many rows at once.
//!
//! A texture generator, a spreadsheet column or a particle system runs one small function
//! thousands of times on different inputs. Through [`Vm::run`](crate::vm::Vm::run) each of those
//! is a run: entry, argument conversion, frame setup and result conversion cost more than a short
//! function's instructions. A [`Kernel`] is a verified function that needs none of that, because
//! it computes only with scalars, and [`Kernel::run`] evaluates it for every row of a batch of
//! typed input [`Column`]s, writing typed output [`ColumnMut`]s.
//!
//! A function is a kernel when its parameters and results are scalars ([`ScalarType`]) and every
//! instruction it can execute is scalar work: constants, moves, arithmetic, comparisons,
//! conversions, the math intrinsics, `select`, branches with block arguments, `trap` and `ret`.
//! Calls, host calls, aggregates, bytes, strings, host objects, decimals, globals, exceptions and
//! continuations make it something else; [`Kernel::new`] names the first such instruction.
//!
//! # Same results as a run
//!
//! Each row computes exactly what [`Vm::run`](crate::vm::Vm::run) computes for that row's inputs
//! with [`Limits::fuel`](crate::vm::Limits::fuel) set to the fuel given to [`Kernel::run`]:
//! the same bits, the same instruction counts against fuel, and the same trap at the same
//! instruction. Kernels have no frames, so call depth and host-call limits do not apply. When
//! rows trap, [`Kernel::run`] reports the lowest-numbered one; which rows' outputs it wrote by
//! then is unspecified.
//!
//! ```
//! # extern crate alloc;
//! # use alloc::vec;
//! use execution_tape::asm::{FunctionSig, ProgramBuilder, Reg};
//! use execution_tape::kernel::{Column, ColumnMut, Kernel, KernelScratch, Scalar};
//! use execution_tape::program::ValueType;
//! use execution_tape::value::FuncId;
//!
//! # fn main() -> Result<(), Box<dyn core::error::Error>> {
//! // `scale(x, k) = x * k`
//! let mut builder = ProgramBuilder::new();
//! let f = builder.declare_function(FunctionSig {
//!     arg_types: vec![ValueType::F32, ValueType::F32],
//!     ret_types: vec![ValueType::F32],
//! })?;
//! let mut asm = builder.function_asm(f)?;
//! let out = asm.alloc_register(ValueType::F32);
//! asm.f32_mul(out, Reg(1), Reg(2)).ret(Reg::EFFECT, &[out]);
//! builder.define_function(f, asm)?;
//! let program = builder.build_verified()?;
//!
//! let kernel = Kernel::new(&program, FuncId(0))?;
//! let xs = [1.0_f32, 2.0, 3.0];
//! let mut ys = [0.0_f32; 3];
//! let mut scratch = KernelScratch::new();
//! kernel.run(
//!     &[Column::F32(&xs), Column::Uniform(Scalar::F32(0.5))],
//!     &mut [ColumnMut::F32(&mut ys)],
//!     2,
//!     &mut scratch,
//! )?;
//! assert_eq!(ys, [0.5, 1.0, 1.5]);
//! # Ok(())
//! # }
//! ```
//!
//! # The scalar form
//!
//! A kernel keeps its function in a small scalar form, [`KernelOp`], that another executor (a
//! native compiler, a shader generator) can translate one instruction at a time without knowing
//! the bytecode. Each [`KernelInstruction`] is one instruction of the function, in order, with its
//! [`Opcode`], whose documentation defines its exact semantics, and its source location for
//! traps. Registers become typed [`Slot`]s; branch targets are instruction indexes, and block
//! arguments are [`Transfer`]s that run in order on the taken edge.

mod batch;
mod lower;
#[cfg(test)]
mod tests;

use alloc::vec::Vec;
use core::fmt;

use crate::opcode::Opcode;
use crate::program::{Pc, SpanId, ValueType};
use crate::value::FuncId;
use crate::verifier::VerifiedProgram;
use crate::vm::Trap;

pub use batch::KernelScratch;

/// The scalar types a kernel computes with.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum ScalarType {
    /// Boolean.
    Bool,
    /// Signed 32-bit integer.
    I32,
    /// Unsigned 32-bit integer.
    U32,
    /// Signed 64-bit integer.
    I64,
    /// Unsigned 64-bit integer.
    U64,
    /// IEEE 754 32-bit float.
    F32,
    /// IEEE 754 64-bit float.
    F64,
}

impl ScalarType {
    /// This type as a program's value type.
    #[must_use]
    pub const fn value_type(self) -> ValueType {
        match self {
            Self::Bool => ValueType::Bool,
            Self::I32 => ValueType::I32,
            Self::U32 => ValueType::U32,
            Self::I64 => ValueType::I64,
            Self::U64 => ValueType::U64,
            Self::F32 => ValueType::F32,
            Self::F64 => ValueType::F64,
        }
    }

    /// The scalar type of a value type, if it is one.
    #[must_use]
    pub const fn of(ty: ValueType) -> Option<Self> {
        Some(match ty {
            ValueType::Bool => Self::Bool,
            ValueType::I32 => Self::I32,
            ValueType::U32 => Self::U32,
            ValueType::I64 => Self::I64,
            ValueType::U64 => Self::U64,
            ValueType::F32 => Self::F32,
            ValueType::F64 => Self::F64,
            _ => return None,
        })
    }

    /// The storage bank this type's slots index.
    #[must_use]
    pub const fn bank(self) -> Bank {
        match self {
            Self::Bool => Bank::Bool,
            Self::I64 => Bank::I64,
            Self::U64 => Bank::U64,
            Self::F64 => Bank::F64,
            Self::I32 | Self::U32 | Self::F32 => Bank::W32,
        }
    }
}

impl fmt::Display for ScalarType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Bool => "bool",
            Self::I32 => "i32",
            Self::U32 => "u32",
            Self::I64 => "i64",
            Self::U64 => "u64",
            Self::F32 => "f32",
            Self::F64 => "f64",
        })
    }
}

/// Storage for slots: one index space per bank.
///
/// `i32`, `u32` and `f32` slots share the 32-bit bank, as they share the VM's 32-bit register
/// bank: an executor that keeps a slot in one representation must convert by bits where an
/// instruction reads it as another.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum Bank {
    /// `bool` slots.
    Bool,
    /// `i64` slots.
    I64,
    /// `u64` slots.
    U64,
    /// `f64` slots.
    F64,
    /// `i32`, `u32` and `f32` slots, stored as 32 bits.
    W32,
}

/// A kernel register: a typed index into one [`Bank`].
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct Slot {
    ty: ScalarType,
    index: u32,
}

impl Slot {
    /// The type this slot holds where it is read or written.
    #[must_use]
    pub const fn ty(self) -> ScalarType {
        self.ty
    }

    /// The slot's index in [`Self::bank`], below [`Kernel::slot_count`] for that bank.
    #[must_use]
    pub const fn index(self) -> u32 {
        self.index
    }

    /// The bank this slot indexes.
    #[must_use]
    pub const fn bank(self) -> Bank {
        self.ty.bank()
    }
}

/// A scalar value.
///
/// Floats compare by their bits, so `Scalar::F32(f32::NAN) == Scalar::F32(f32::NAN)` and
/// `Scalar::F32(0.0) != Scalar::F32(-0.0)`.
#[derive(Copy, Clone, Debug)]
pub enum Scalar {
    /// A `bool`.
    Bool(bool),
    /// An `i32`.
    I32(i32),
    /// A `u32`.
    U32(u32),
    /// An `i64`.
    I64(i64),
    /// A `u64`.
    U64(u64),
    /// An `f32`.
    F32(f32),
    /// An `f64`.
    F64(f64),
}

impl Scalar {
    /// The value's type.
    #[must_use]
    pub const fn ty(self) -> ScalarType {
        match self {
            Self::Bool(_) => ScalarType::Bool,
            Self::I32(_) => ScalarType::I32,
            Self::U32(_) => ScalarType::U32,
            Self::I64(_) => ScalarType::I64,
            Self::U64(_) => ScalarType::U64,
            Self::F32(_) => ScalarType::F32,
            Self::F64(_) => ScalarType::F64,
        }
    }

    /// The value's bits, zero-extended to 64: `0` or `1` for a `bool`, two's complement for the
    /// signed integers and IEEE 754 for the floats.
    #[must_use]
    pub const fn to_bits(self) -> u64 {
        match self {
            Self::Bool(b) => b as u64,
            Self::I32(x) => x.cast_unsigned() as u64,
            Self::U32(x) => x as u64,
            Self::I64(x) => x.cast_unsigned(),
            Self::U64(x) => x,
            Self::F32(x) => x.to_bits() as u64,
            Self::F64(x) => x.to_bits(),
        }
    }
}

impl PartialEq for Scalar {
    fn eq(&self, other: &Self) -> bool {
        self.ty() == other.ty() && self.to_bits() == other.to_bits()
    }
}

impl Eq for Scalar {}

/// A one-operand operation, typed by its operand.
///
/// Every float operation computes what the opcode of the same name defines, through
/// [`crate::math`] where that differs from the hardware's answer.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum UnaryOp {
    /// Float negation (flips the sign bit).
    Neg,
    /// Float absolute value.
    Abs,
    /// Float rounding toward negative infinity.
    Floor,
    /// Float rounding toward positive infinity.
    Ceil,
    /// Float rounding toward zero.
    Trunc,
    /// Float rounding to nearest, ties to even.
    Nearest,
    /// Float rounding to nearest, ties away from zero.
    RoundHalfAway,
    /// Float square root.
    Sqrt,
    /// Float `e^x`.
    Exp,
    /// Float natural logarithm.
    Ln,
    /// Float sine.
    Sin,
    /// Float cosine.
    Cos,
    /// Boolean negation.
    Not,
    /// Unsigned leading zero count.
    Clz,
    /// Unsigned trailing zero count.
    Ctz,
    /// Unsigned set bit count.
    Popcnt,
}

/// A two-operand operation, typed by its operands.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum BinaryOp {
    /// Addition; integers wrap.
    Add,
    /// Subtraction; integers wrap.
    Sub,
    /// Multiplication; integers wrap.
    Mul,
    /// Division; integer division truncates and traps on a zero divisor or signed overflow.
    Div,
    /// Remainder; integer remainder truncates and traps as division does.
    Rem,
    /// Bitwise or boolean and.
    And,
    /// Bitwise or boolean or.
    Or,
    /// Bitwise or boolean exclusive or.
    Xor,
    /// Left shift by the second operand modulo the bit width.
    Shl,
    /// Right shift by the second operand modulo the bit width: arithmetic for signed integers,
    /// logical for unsigned.
    Shr,
    /// Left rotation by the second operand modulo the bit width.
    Rotl,
    /// Right rotation by the second operand modulo the bit width.
    Rotr,
    /// Float minimum that propagates NaN.
    Min,
    /// Float maximum that propagates NaN.
    Max,
    /// Float minimum that prefers a number to NaN.
    MinNum,
    /// Float maximum that prefers a number to NaN.
    MaxNum,
    /// Float with the first operand's magnitude and the second's sign.
    CopySign,
    /// Float power.
    Pow,
    /// Float `atan2(y, x)`, with `y` the first operand.
    Atan2,
}

/// A comparison, typed by its operands; its result is a `bool`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum CompareOp {
    /// Equal.
    Eq,
    /// Not equal.
    Ne,
    /// Less than.
    Lt,
    /// Greater than.
    Gt,
    /// Less than or equal.
    Le,
    /// Greater than or equal.
    Ge,
}

/// How a conversion from the operand's type to the destination's type treats values the
/// destination cannot hold.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ConvertOp {
    /// The same value: exactly where the destination holds it, rounded to nearest (ties to
    /// even) for a float destination, and a trap where an integer destination cannot hold it
    /// (a float source is truncated toward zero first).
    Value,
    /// Integer to integer, keeping the low bits.
    Wrap,
    /// Float to integer, truncated toward zero and clamped to the destination's range, with NaN
    /// as zero.
    Saturate,
    /// The same bits, between a float and the unsigned integer of its width.
    Bits,
}

/// An instruction of a kernel's scalar form.
///
/// Operand types are their slots' types; for each operation, the instruction's [`Opcode`] defines
/// the exact result.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum KernelOp {
    /// Does nothing.
    Nop,
    /// `dst = value`.
    Const {
        /// Destination.
        dst: Slot,
        /// Value, of the destination's type.
        value: Scalar,
    },
    /// `dst = src`.
    Mov {
        /// Destination.
        dst: Slot,
        /// Source, of the destination's type.
        src: Slot,
    },
    /// `dst = op(a)`.
    Unary {
        /// Operation.
        op: UnaryOp,
        /// Destination, of the operand's type.
        dst: Slot,
        /// Operand.
        a: Slot,
    },
    /// `dst = op(a, b)`.
    Binary {
        /// Operation.
        op: BinaryOp,
        /// Destination, of the operands' type.
        dst: Slot,
        /// First operand.
        a: Slot,
        /// Second operand, of the first's type.
        b: Slot,
    },
    /// `dst = a op b` wrapped, and `overflow` = whether the exact result did not fit.
    Overflowing {
        /// [`BinaryOp::Add`], [`BinaryOp::Sub`] or [`BinaryOp::Mul`].
        op: BinaryOp,
        /// Destination for the wrapped result, of the operands' integer type.
        dst: Slot,
        /// `bool` destination for the overflow flag.
        overflow: Slot,
        /// First operand.
        a: Slot,
        /// Second operand.
        b: Slot,
    },
    /// `dst = a op b`, a `bool`.
    Compare {
        /// Comparison.
        op: CompareOp,
        /// `bool` destination.
        dst: Slot,
        /// First operand.
        a: Slot,
        /// Second operand, of the first's type.
        b: Slot,
    },
    /// `dst = a` converted to the destination's type.
    Convert {
        /// How out-of-range values convert.
        op: ConvertOp,
        /// Destination.
        dst: Slot,
        /// Operand.
        a: Slot,
    },
    /// `dst = a` converted to the destination's integer type without trapping, and
    /// `flag` = whether the conversion lost information: overflow for an integer source (the
    /// result wraps), inexactness for a float source.
    ConvertChecked {
        /// Destination.
        dst: Slot,
        /// `bool` destination for the flag.
        flag: Slot,
        /// Operand.
        a: Slot,
    },
    /// `dst = clamp(a, lo, hi)` for floats; traps when the bounds are NaN or out of order.
    Clamp {
        /// Destination.
        dst: Slot,
        /// Value.
        a: Slot,
        /// Lower bound.
        lo: Slot,
        /// Upper bound.
        hi: Slot,
    },
    /// `dst = if cond { a } else { b }`.
    Select {
        /// Destination.
        dst: Slot,
        /// `bool` condition.
        cond: Slot,
        /// Value when true.
        a: Slot,
        /// Value when false.
        b: Slot,
    },
    /// Traps with [`Trap::TrapCode`].
    Trap {
        /// The trap code.
        code: u32,
    },
    /// Continues along `if_true` or `if_false`.
    Br {
        /// `bool` condition.
        cond: Slot,
        /// Edge taken when the condition holds.
        if_true: Edge,
        /// Edge taken otherwise.
        if_false: Edge,
    },
    /// Continues along `edge`.
    Jmp {
        /// The edge.
        edge: Edge,
    },
    /// Returns the values of [`Kernel::slots`] for `values`, in result order.
    Ret {
        /// The returned slots.
        values: SlotList,
    },
}

/// A control-flow edge: the instruction it continues at and the block arguments it transfers.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct Edge {
    target: u32,
    transfers: SlotRange,
}

impl Edge {
    /// The index in [`Kernel::instructions`] this edge continues at.
    #[must_use]
    pub const fn target(self) -> usize {
        self.target as usize
    }

    /// Whether the edge transfers no block arguments.
    #[must_use]
    pub const fn is_plain(self) -> bool {
        self.transfers.len == 0
    }
}

/// A block argument transfer: `dst = src`.
///
/// An edge's transfers run in order. They are already scheduled so that running them one after
/// another has the simultaneous effect block arguments have.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct Transfer {
    /// Destination.
    pub dst: Slot,
    /// Source, of the destination's type.
    pub src: Slot,
}

/// A list of slots, read with [`Kernel::slots`].
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct SlotList(SlotRange);

impl SlotList {
    /// The number of slots.
    #[must_use]
    pub const fn len(self) -> usize {
        self.0.len as usize
    }

    /// Whether the list is empty.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0.len == 0
    }
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
struct SlotRange {
    start: u32,
    len: u32,
}

impl SlotRange {
    fn range(self) -> core::ops::Range<usize> {
        self.start as usize..self.start as usize + self.len as usize
    }
}

/// One instruction of a kernel, with where it came from.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct KernelInstruction {
    op: KernelOp,
    opcode: Opcode,
    pc: Pc,
    span_id: Option<SpanId>,
}

impl KernelInstruction {
    /// What the instruction does.
    #[must_use]
    pub const fn op(&self) -> &KernelOp {
        &self.op
    }

    /// The bytecode instruction it is.
    #[must_use]
    pub const fn opcode(&self) -> Opcode {
        self.opcode
    }

    /// Its position in the function's bytecode, which its traps report.
    #[must_use]
    pub const fn pc(&self) -> Pc {
        self.pc
    }

    /// The frontend's span for it, which its traps report.
    #[must_use]
    pub const fn span_id(&self) -> Option<SpanId> {
        self.span_id
    }

    /// Whether it ends a block: it continues elsewhere, returns or traps.
    #[must_use]
    pub const fn is_terminator(&self) -> bool {
        matches!(
            self.op,
            KernelOp::Br { .. }
                | KernelOp::Jmp { .. }
                | KernelOp::Ret { .. }
                | KernelOp::Trap { .. }
        )
    }
}

/// A verified pure scalar function, ready to run over many rows.
#[derive(Clone, Debug)]
pub struct Kernel {
    func: FuncId,
    params: Vec<Slot>,
    results: Vec<ScalarType>,
    instructions: Vec<KernelInstruction>,
    slots: Vec<Slot>,
    transfers: Vec<Transfer>,
    /// Slots per bank, by `Bank as usize`.
    slot_counts: [u32; 5],
    /// For each instruction, the index of the terminator that ends its block.
    block_end: Vec<u32>,
}

impl Kernel {
    /// Prepares function `func` of `program` as a kernel.
    ///
    /// # Errors
    ///
    /// [`KernelError`] says why the function is not a kernel.
    pub fn new(program: &VerifiedProgram, func: FuncId) -> Result<Self, KernelError> {
        lower::lower(program, func)
    }

    /// The function this kernel is.
    #[must_use]
    pub const fn func(&self) -> FuncId {
        self.func
    }

    /// The slots that receive the parameters, in parameter order.
    #[must_use]
    pub fn params(&self) -> &[Slot] {
        &self.params
    }

    /// The result types, in result order.
    #[must_use]
    pub fn result_types(&self) -> &[ScalarType] {
        &self.results
    }

    /// The function's instructions, in bytecode order; the first is where it starts.
    #[must_use]
    pub fn instructions(&self) -> &[KernelInstruction] {
        &self.instructions
    }

    /// The slots of a list.
    ///
    /// `list` must come from this kernel's instructions: another kernel's list names unrelated
    /// slots, or panics if it reaches past them.
    #[must_use]
    pub fn slots(&self, list: SlotList) -> &[Slot] {
        &self.slots[list.0.range()]
    }

    /// The transfers of an edge, in the order they run.
    ///
    /// `edge` must come from this kernel's instructions, as for [`Self::slots`].
    #[must_use]
    pub fn transfers(&self, edge: Edge) -> &[Transfer] {
        &self.transfers[edge.transfers.range()]
    }

    /// The number of slots in `bank`.
    #[must_use]
    pub const fn slot_count(&self, bank: Bank) -> u32 {
        self.slot_counts[bank as usize]
    }

    /// Evaluates the kernel for every row: row `i` takes its parameters from row `i` of
    /// `inputs` and writes its results to row `i` of `outputs`.
    ///
    /// `inputs` has one column per parameter and `outputs` one per result, of the same types.
    /// Every [`Column`] other than [`Column::Uniform`] and every output has the same number of
    /// rows. Each row may execute at most `fuel` instructions. `scratch` holds the working
    /// state; reuse it to run without allocating.
    ///
    /// Rows run 64 at a time, and once one traps, the rows above it in its 64 stop. Rows that
    /// branch apart run in turn, so a row above may still run up to its fuel before a lower
    /// row reaches its trap: a run that traps does no more work than running every row of its
    /// 64 would.
    ///
    /// # Errors
    ///
    /// [`KernelRunError`] for columns that do not fit the kernel, or the lowest-numbered row's
    /// trap.
    pub fn run(
        &self,
        inputs: &[Column<'_>],
        outputs: &mut [ColumnMut<'_>],
        fuel: u64,
        scratch: &mut KernelScratch,
    ) -> Result<(), KernelRunError> {
        let rows = self.check_columns(inputs, outputs)?;
        batch::run(self, inputs, outputs, rows, fuel, scratch)
    }

    /// Checks that columns fit this kernel as [`Self::run`] requires, returning the row count.
    ///
    /// Another executor of the kernel checks its columns with this.
    ///
    /// # Errors
    ///
    /// The [`KernelRunError`] that describes the first misfit.
    pub fn check_columns(
        &self,
        inputs: &[Column<'_>],
        outputs: &[ColumnMut<'_>],
    ) -> Result<usize, KernelRunError> {
        if inputs.len() != self.params.len() {
            return Err(KernelRunError::InputCount {
                expected: self.params.len(),
                actual: inputs.len(),
            });
        }
        if outputs.len() != self.results.len() {
            return Err(KernelRunError::OutputCount {
                expected: self.results.len(),
                actual: outputs.len(),
            });
        }
        let mut rows = None;
        let mut agree = |len: usize, column: ColumnRef| match rows {
            None => {
                rows = Some(len);
                Ok(())
            }
            Some(rows) if rows == len => Ok(()),
            Some(rows) => Err(KernelRunError::RowCount {
                column,
                expected: rows,
                actual: len,
            }),
        };
        for (index, (column, slot)) in inputs.iter().zip(&self.params).enumerate() {
            if column.ty() != slot.ty {
                return Err(KernelRunError::InputType {
                    index,
                    expected: slot.ty,
                    actual: column.ty(),
                });
            }
            if let Some(len) = column.rows() {
                agree(len, ColumnRef::Input(index))?;
            }
        }
        for (index, (column, &ty)) in outputs.iter().zip(&self.results).enumerate() {
            if column.ty() != ty {
                return Err(KernelRunError::OutputType {
                    index,
                    expected: ty,
                    actual: column.ty(),
                });
            }
            agree(column.len(), ColumnRef::Output(index))?;
        }
        Ok(rows.unwrap_or(1))
    }
}

/// A column of inputs: one value per row, or one value for every row.
#[derive(Copy, Clone, Debug)]
pub enum Column<'a> {
    /// `bool` values.
    Bool(&'a [bool]),
    /// `i32` values.
    I32(&'a [i32]),
    /// `u32` values.
    U32(&'a [u32]),
    /// `i64` values.
    I64(&'a [i64]),
    /// `u64` values.
    U64(&'a [u64]),
    /// `f32` values.
    F32(&'a [f32]),
    /// `f64` values.
    F64(&'a [f64]),
    /// The same value for every row.
    Uniform(Scalar),
}

impl Column<'_> {
    /// The column's type.
    #[must_use]
    pub const fn ty(&self) -> ScalarType {
        match self {
            Self::Bool(_) => ScalarType::Bool,
            Self::I32(_) => ScalarType::I32,
            Self::U32(_) => ScalarType::U32,
            Self::I64(_) => ScalarType::I64,
            Self::U64(_) => ScalarType::U64,
            Self::F32(_) => ScalarType::F32,
            Self::F64(_) => ScalarType::F64,
            Self::Uniform(value) => value.ty(),
        }
    }

    /// The number of rows, or `None` for a uniform column.
    #[must_use]
    pub const fn rows(&self) -> Option<usize> {
        Some(match self {
            Self::Bool(v) => v.len(),
            Self::I32(v) => v.len(),
            Self::U32(v) => v.len(),
            Self::I64(v) => v.len(),
            Self::U64(v) => v.len(),
            Self::F32(v) => v.len(),
            Self::F64(v) => v.len(),
            Self::Uniform(_) => return None,
        })
    }
}

/// A column of outputs: one value per row.
#[derive(Debug)]
pub enum ColumnMut<'a> {
    /// `bool` values.
    Bool(&'a mut [bool]),
    /// `i32` values.
    I32(&'a mut [i32]),
    /// `u32` values.
    U32(&'a mut [u32]),
    /// `i64` values.
    I64(&'a mut [i64]),
    /// `u64` values.
    U64(&'a mut [u64]),
    /// `f32` values.
    F32(&'a mut [f32]),
    /// `f64` values.
    F64(&'a mut [f64]),
}

impl ColumnMut<'_> {
    /// The column's type.
    #[must_use]
    pub const fn ty(&self) -> ScalarType {
        match self {
            Self::Bool(_) => ScalarType::Bool,
            Self::I32(_) => ScalarType::I32,
            Self::U32(_) => ScalarType::U32,
            Self::I64(_) => ScalarType::I64,
            Self::U64(_) => ScalarType::U64,
            Self::F32(_) => ScalarType::F32,
            Self::F64(_) => ScalarType::F64,
        }
    }

    /// The number of rows.
    #[must_use]
    pub const fn len(&self) -> usize {
        match self {
            Self::Bool(v) => v.len(),
            Self::I32(v) => v.len(),
            Self::U32(v) => v.len(),
            Self::I64(v) => v.len(),
            Self::U64(v) => v.len(),
            Self::F32(v) => v.len(),
            Self::F64(v) => v.len(),
        }
    }

    /// Whether the column has no rows.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Why a function is not a kernel.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum KernelError {
    /// The program has no such function.
    UnknownFunction {
        /// The function asked for.
        func: FuncId,
    },
    /// A parameter is not a scalar.
    Param {
        /// The parameter's position.
        index: usize,
        /// Its type.
        ty: ValueType,
    },
    /// A result is not a scalar.
    Result {
        /// The result's position.
        index: usize,
        /// Its type.
        ty: ValueType,
    },
    /// The function checks value contracts at its boundary.
    Contracts,
    /// An instruction does work other than scalar computation.
    Instruction {
        /// Its index among the function's instructions.
        index: usize,
        /// Its position in the bytecode.
        pc: Pc,
        /// What it is.
        opcode: Opcode,
    },
}

impl fmt::Display for KernelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownFunction { func } => write!(f, "no function {func}"),
            Self::Param { index, ty } => write!(f, "parameter {index} is {ty:?}, not a scalar"),
            Self::Result { index, ty } => write!(f, "result {index} is {ty:?}, not a scalar"),
            Self::Contracts => f.write_str("the function checks value contracts"),
            Self::Instruction { pc, opcode, .. } => {
                write!(f, "`{}` at pc {pc} is not scalar work", opcode.mnemonic())
            }
        }
    }
}

impl core::error::Error for KernelError {}

/// A column named in a [`KernelRunError`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ColumnRef {
    /// The input column at this position.
    Input(usize),
    /// The output column at this position.
    Output(usize),
}

/// Why [`Kernel::run`] stopped.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum KernelRunError {
    /// The number of input columns is not the number of parameters.
    InputCount {
        /// Parameters.
        expected: usize,
        /// Columns given.
        actual: usize,
    },
    /// The number of output columns is not the number of results.
    OutputCount {
        /// Results.
        expected: usize,
        /// Columns given.
        actual: usize,
    },
    /// An input column's type is not its parameter's.
    InputType {
        /// The column's position.
        index: usize,
        /// The parameter's type.
        expected: ScalarType,
        /// The column's type.
        actual: ScalarType,
    },
    /// An output column's type is not its result's.
    OutputType {
        /// The column's position.
        index: usize,
        /// The result's type.
        expected: ScalarType,
        /// The column's type.
        actual: ScalarType,
    },
    /// A column's length differs from an earlier column's.
    RowCount {
        /// The column.
        column: ColumnRef,
        /// The earlier columns' length.
        expected: usize,
        /// This column's length.
        actual: usize,
    },
    /// A row trapped.
    Trap(KernelTrap),
}

impl fmt::Display for KernelRunError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InputCount { expected, actual } => {
                write!(f, "{actual} input columns for {expected} parameters")
            }
            Self::OutputCount { expected, actual } => {
                write!(f, "{actual} output columns for {expected} results")
            }
            Self::InputType {
                index,
                expected,
                actual,
            } => write!(f, "input column {index} is {actual}, not {expected}"),
            Self::OutputType {
                index,
                expected,
                actual,
            } => write!(f, "output column {index} is {actual}, not {expected}"),
            Self::RowCount {
                column,
                expected,
                actual,
            } => {
                let (kind, index) = match column {
                    ColumnRef::Input(i) => ("input", i),
                    ColumnRef::Output(i) => ("output", i),
                };
                write!(f, "{kind} column {index} has {actual} rows, not {expected}")
            }
            Self::Trap(trap) => fmt::Display::fmt(trap, f),
        }
    }
}

impl core::error::Error for KernelRunError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Trap(trap) => Some(&trap.trap),
            _ => None,
        }
    }
}

impl From<KernelTrap> for KernelRunError {
    fn from(trap: KernelTrap) -> Self {
        Self::Trap(trap)
    }
}

/// A row's trap: what [`crate::vm::TrapInfo`] reports for a run of that row.
#[derive(Clone, Debug)]
pub struct KernelTrap {
    /// The row.
    pub row: usize,
    /// The trapping instruction's position in the bytecode.
    pub pc: Pc,
    /// The frontend's span for that instruction.
    pub span_id: Option<SpanId>,
    /// The trap.
    pub trap: Trap,
}

impl fmt::Display for KernelTrap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.span_id {
            Some(span) => write!(
                f,
                "row {} trapped at pc={} span={span}: {}",
                self.row, self.pc, self.trap
            ),
            None => write!(
                f,
                "row {} trapped at pc={}: {}",
                self.row, self.pc, self.trap
            ),
        }
    }
}
