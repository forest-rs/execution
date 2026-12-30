// Copyright 2026 the Execution Tape Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Module container and (draft) binary encoding/decoding.
//!
//! This module focuses on the *portable container format*; it does not validate control-flow or
//! type semantics. That is the job of a verifier layer (v1 ticket `et-2ef3`; see
//! [`verifier`]).

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;

use core::num::{NonZeroU32, NonZeroU64};

use crate::contract::{Contract, ContractId, ContractKinds, ContractTable, ContractTableBuilder};
use crate::format::{DecodeError, Reader, Resource, Writer};
use crate::host::{HostSig, SigHash, sig_hash};
use crate::value::{Decimal, FuncId};

#[cfg(doc)]
use crate::verifier;

/// The `execution_tape` binary format version supported by this crate (draft).
pub const VERSION_MAJOR: u16 = 0;
/// The `execution_tape` binary format version supported by this crate (draft).
pub const VERSION_MINOR: u16 = 7;

const MAGIC: &[u8; 8] = b"EXTAPE\0\0";

/// A host-call symbol table entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostSymbol {
    /// UTF-8 symbol string (typically namespace-qualified).
    pub symbol: String,
}

/// A host-call symbol table entry stored in a compact representation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SymbolEntry {
    /// UTF-8 symbol bytes (range into [`Module::symbol_data`]).
    pub bytes: ByteRange,
}

/// A constant-pool literal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Const {
    /// `()`.
    Unit,
    /// Boolean literal.
    Bool(bool),
    /// `i64` literal.
    I64(i64),
    /// `u64` literal.
    U64(u64),
    /// `f64` literal (IEEE 754 bits are serialized as little-endian).
    F64(u64),
    /// Exact decimal literal, preserving its scale.
    Decimal(Decimal),
    /// Raw byte string.
    Bytes(Vec<u8>),
    /// UTF-8 string.
    Str(String),
}

/// A `(pc_delta, span_id)` mapping entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpanEntry {
    /// Delta from previous `pc` (or from 0 for the first entry).
    pub pc_delta: u64,
    /// Mapping starting here, or `None` to clear a previous mapping.
    pub span_id: Option<SpanId>,
}

/// Stable, non-zero span identifier.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SpanId(pub NonZeroU64);

impl SpanId {
    /// Creates a span id from a non-zero integer, as a constant or literal.
    ///
    /// Span ids are non-zero so that `Option<SpanId>` costs nothing over `SpanId`. Use
    /// [`SpanId::try_from`] for an id that may be zero, such as one read from external input.
    ///
    /// ```
    /// # use execution_tape::module::SpanId;
    /// const ENTRY: SpanId = SpanId::new(17);
    /// assert_eq!(ENTRY.get(), 17);
    /// assert_eq!(SpanId::try_from(17), Ok(ENTRY));
    /// ```
    ///
    /// # Panics
    ///
    /// Panics if `id` is zero; in a constant, that is a compile-time error.
    #[must_use]
    #[track_caller]
    pub const fn new(id: u64) -> Self {
        match NonZeroU64::new(id) {
            Some(id) => Self(id),
            None => panic!("span ids are non-zero"),
        }
    }

    /// Returns the underlying integer id.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0.get()
    }
}

impl core::fmt::Display for SpanId {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.0.fmt(f)
    }
}

impl TryFrom<u64> for SpanId {
    type Error = DecodeError;

    fn try_from(value: u64) -> Result<Self, Self::Error> {
        NonZeroU64::new(value)
            .map(Self)
            .ok_or(DecodeError::OutOfBounds)
    }
}

/// Symbol table identifier (index into [`Module::symbols`]).
///
/// This is a non-zero index: symbol index `0` is reserved (and encoded as an empty symbol) and is
/// never referenced by a [`SymbolId`]. This lets `Option<SymbolId>` use the niche optimization.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SymbolId(pub NonZeroU32);

impl SymbolId {
    /// Returns the underlying symbol-table index.
    #[must_use]
    pub fn index(self) -> u32 {
        self.0.get()
    }
}

/// Constant pool identifier (index into [`Module::const_pool`]).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct ConstId(pub u32);

/// Host signature identifier (index into [`Module::host_sigs`]).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct HostSigId(pub u32);

/// Call signature identifier (index into [`Module::call_sigs`]).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct CallSigId(pub u32);

/// Exception tag identifier (index into [`Module::tags`]).
///
/// A tag is a nominal, module-local identity. Two tags with equal payload contracts remain
/// different exceptions; compare tags by identity, never by their payload signature.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TagId(pub u32);

/// Link identifier (index into [`Module::links`]).
///
/// A link is a call target that each installed unit of the program owns and the embedding can
/// repoint with [`crate::vm::Vm::relink`]; `call.link` calls whatever the calling unit's link
/// names at that moment.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LinkId(pub u32);

/// Function-local protected region identifier (index into the function's
/// [`Function::regions`] range).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RegionId(pub u32);

/// A function-local register: an index into the function's register declarations.
///
/// Every API that names a register takes or returns a `Reg`: [`crate::asm::Asm`] operands,
/// verifier errors, disassembly, recordings and frame inspection. A register count stays an
/// integer. The newtype keeps registers apart from the immediates, indices and constants they
/// sit beside, so a swapped `const_i32(7, dst)` does not compile. Write `Reg(1)` for r1 and read
/// the index with `.0`; no integer converts to a `Reg` implicitly.
///
/// ```compile_fail,E0308
/// # use execution_tape::asm::{Asm, Reg};
/// let mut asm = Asm::new();
/// asm.const_i32(7, Reg(1)); // Swapped operands no longer compile.
/// ```
///
/// ```compile_fail,E0308
/// # use execution_tape::asm::Asm;
/// let mut asm = Asm::new();
/// asm.mov(2, 1); // A register is a `Reg`, never a bare integer.
/// ```
///
/// ```
/// # use execution_tape::asm::{Asm, Reg};
/// let mut asm = Asm::new();
/// asm.const_i32(Reg(1), 7).mov(Reg(2), Reg(1));
/// assert_eq!(Reg(2).to_string(), "r2");
/// ```
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Reg(pub u32);

impl Reg {
    /// The effect token register, r0.
    ///
    /// Every function declares r0 as `Unit`, initialized at entry. Calls, host calls, `resume`,
    /// `suspend`, `ret` and `throw` thread it as their effect operands, and the verifier rejects
    /// any other register there. Name it `Reg::EFFECT` where it means the effect token, and
    /// `Reg(0)` only where it is just the lowest register index.
    ///
    /// ```
    /// # use execution_tape::asm::{Asm, Reg};
    /// let mut body = Asm::new();
    /// body.ret(Reg::EFFECT, &[]);
    /// assert_eq!(Reg::EFFECT, Reg(0));
    /// assert_eq!(Reg::EFFECT.to_string(), "r0");
    /// ```
    pub const EFFECT: Self = Self(0);
}

impl From<Reg> for u32 {
    fn from(register: Reg) -> Self {
        register.0
    }
}

impl core::fmt::Display for Reg {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "r{}", self.0)
    }
}

/// A bytecode position: the byte offset of an instruction boundary within one function.
///
/// Instructions, jump and handler targets, labels, region runs, traps, traces and verifier
/// diagnostics all name code positions with `Pc`. A position may also be the function's
/// bytecode length, the end of its last instruction. Offsets and deltas that are not positions,
/// such as [`SpanEntry::pc_delta`], stay integers. `Pc` displays as its bare offset, so
/// `format!("pc {pc}")` reads `pc 12`.
///
/// ```compile_fail,E0308
/// # use execution_tape::asm::ModuleBuilder;
/// # use execution_tape::value::FuncId;
/// let program = ModuleBuilder::new().build();
/// program.label_name(FuncId(0), 4); // A position is a `Pc`, never a bare integer.
/// ```
///
/// ```compile_fail,E0308
/// # use execution_tape::asm::ModuleBuilder;
/// # use execution_tape::module::Pc;
/// let program = ModuleBuilder::new().build();
/// program.label_name(0, Pc(4)); // A function is a `FuncId`.
/// ```
///
/// ```
/// # use execution_tape::asm::ModuleBuilder;
/// # use execution_tape::module::Pc;
/// # use execution_tape::value::FuncId;
/// let program = ModuleBuilder::new().build();
/// assert_eq!(program.label_name(FuncId(0), Pc(4)), None);
/// assert_eq!(format!("function #{}, pc {}", FuncId(0), Pc(4)), "function #0, pc 4");
/// ```
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Pc(pub u32);

impl From<Pc> for u32 {
    fn from(pc: Pc) -> Self {
        pc.0
    }
}

/// Listings and code locations write a pc in hexadecimal, at least four digits wide:
/// `format!("{:04x}", Pc(28)) == "001c"`.
impl core::fmt::LowerHex for Pc {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        core::fmt::LowerHex::fmt(&self.0, f)
    }
}

impl core::fmt::UpperHex for Pc {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        core::fmt::UpperHex::fmt(&self.0, f)
    }
}

/// Implements `Display` as the bare index for module-local ids, so `format!("tag {tag}")`
/// reads the same as it did for the raw integer.
macro_rules! display_index {
    ($($id:ty),* $(,)?) => {
        $(
            impl core::fmt::Display for $id {
                fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                    self.0.fmt(f)
                }
            }
        )*
    };
}

display_index!(
    Pc,
    ConstId,
    HostSigId,
    CallSigId,
    TagId,
    LinkId,
    RegionId,
    TypeId,
    FieldNameId,
    ElemTypeId,
);

/// One handler clause of a protected region. Clauses are tried in order.
///
/// Targets are byte offsets of block headers in the same function. A tag clause's target
/// declares one parameter per payload value; a catch-all target declares none. The `*Ref`
/// clauses additionally bind the exception itself to one final `Exn` parameter, so the handler
/// can rethrow it with `throw_ref`.
///
/// [`Self::On`] clauses handle suspensions rather than exceptions: they apply only to a
/// `resume` or `resume_throw` the region protects, and receive the tag's payload followed by
/// the suspended continuation.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum CatchClause {
    /// Catches exactly one tag, binding its payload to the target's block parameters.
    Tag {
        /// Caught tag.
        tag: TagId,
        /// Handler block header.
        target: Pc,
    },
    /// Catches every exception, binding nothing.
    All {
        /// Handler block header.
        target: Pc,
    },
    /// Catches exactly one tag, binding its payload and then the exception reference.
    TagRef {
        /// Caught tag.
        tag: TagId,
        /// Handler block header.
        target: Pc,
    },
    /// Catches every exception, binding only the exception reference.
    AllRef {
        /// Handler block header.
        target: Pc,
    },
    /// Handles a suspension to `tag` from a continuation run by the protected `resume`.
    ///
    /// The target declares one parameter per payload value and one final `Cont` parameter
    /// receiving the suspended continuation. Exceptions never select this clause.
    On {
        /// Handled tag.
        tag: TagId,
        /// Handler block header.
        target: Pc,
    },
}

impl CatchClause {
    /// Handler block header.
    #[must_use]
    pub fn target(self) -> Pc {
        match self {
            Self::Tag { target, .. }
            | Self::All { target }
            | Self::TagRef { target, .. }
            | Self::AllRef { target }
            | Self::On { target, .. } => target,
        }
    }

    /// Caught or handled tag, or `None` for a catch-all clause.
    #[must_use]
    pub fn tag(self) -> Option<TagId> {
        match self {
            Self::Tag { tag, .. } | Self::TagRef { tag, .. } | Self::On { tag, .. } => Some(tag),
            Self::All { .. } | Self::AllRef { .. } => None,
        }
    }

    /// Whether this clause handles suspensions rather than exceptions.
    #[must_use]
    pub fn handles_suspension(self) -> bool {
        matches!(self, Self::On { .. })
    }

    /// Whether the handler's last parameter receives the exception reference.
    #[must_use]
    pub fn binds_exception(self) -> bool {
        matches!(self, Self::TagRef { .. } | Self::AllRef { .. })
    }

    /// Whether this clause catches an exception raised with `tag`.
    #[must_use]
    pub fn catches(self, tag: TagId) -> bool {
        !self.handles_suspension() && self.tag().is_none_or(|caught| caught == tag)
    }
}

/// A protected region: its enclosing region and its ordered handler clauses.
///
/// An exception raised in a region that no clause catches continues to the parent region,
/// then to the calling activation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegionEntry {
    /// Enclosing region; it must be an earlier region of the same function.
    pub parent: Option<RegionId>,
    /// Clause range (into [`Module::catch_clauses`]).
    pub clauses: ByteRange,
}

/// A byte range of instructions whose innermost protected region is `region`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct RegionRun {
    /// First covered instruction.
    pub start_pc: Pc,
    /// End of the covered range: the next instruction boundary or the bytecode length.
    pub end_pc: Pc,
    /// Innermost region for these instructions.
    pub region: RegionId,
}

/// An input protected region used by [`crate::asm::ModuleBuilder`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegionDef {
    /// Enclosing region of the same function.
    pub parent: Option<RegionId>,
    /// Handler clauses in match order.
    pub clauses: Vec<CatchClause>,
}

/// A byte range (offset/length) into a per-program arena buffer.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ByteRange {
    /// Start offset in bytes.
    pub offset: u32,
    /// Length in bytes.
    pub len: u32,
}

impl ByteRange {
    pub(crate) fn end(self) -> Result<u32, DecodeError> {
        self.offset
            .checked_add(self.len)
            .ok_or(DecodeError::OutOfBounds)
    }
}

/// Function metadata and bytecode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Function {
    /// Number of value arguments (excluding effect token; effect is threaded separately by bytecode).
    pub arg_count: u32,
    /// Number of value returns.
    pub ret_count: u32,
    /// Total virtual registers used by the function.
    pub reg_count: u32,
    /// Register kind IDs range (into [`Module::register_type_ids`]).
    /// Its length must equal `reg_count`.
    pub register_types: ByteRange,
    /// Raw bytecode stream range (into [`Module::bytecode_data`]).
    pub bytecode: ByteRange,
    /// Span mapping table range (into [`Module::spans`]).
    pub spans: ByteRange,
    /// Argument contracts range (into [`Module::contract_ids`]).
    pub arg_types: ByteRange,
    /// Result contracts range (into [`Module::contract_ids`]).
    pub ret_types: ByteRange,
    /// Optional argument name ids range (into [`Module::value_name_ids`]).
    ///
    /// Entries are symbol table indices (so `0` means “no name”).
    ///
    /// If this range is empty, no argument names are present for the function.
    pub arg_name_ids: ByteRange,
    /// Optional return name ids range (into [`Module::value_name_ids`]).
    ///
    /// Entries are symbol table indices (so `0` means “no name”).
    ///
    /// If this range is empty, no return names are present for the function.
    pub ret_name_ids: ByteRange,
    /// Protected regions range (into [`Module::regions`]); empty for unprotected code.
    pub regions: ByteRange,
    /// Region runs range (into [`Module::region_runs`]), sorted by `start_pc`.
    pub region_runs: ByteRange,
}

impl Function {
    /// Borrows this function's protected regions, indexed by [`RegionId`].
    pub fn regions<'a>(&self, program: &'a Module) -> Result<&'a [RegionEntry], DecodeError> {
        slice_range(&program.regions, self.regions)
    }

    /// Borrows this function's region runs, sorted by start offset.
    pub fn region_runs<'a>(&self, program: &'a Module) -> Result<&'a [RegionRun], DecodeError> {
        slice_range(&program.region_runs, self.region_runs)
    }

    /// Returns one declared register kind without expanding or scanning the ledger.
    pub fn register_type(&self, program: &Module, reg: Reg) -> Result<ValueType, DecodeError> {
        let Reg(reg) = reg;
        if reg >= self.reg_count || self.register_types.len != self.reg_count {
            return Err(DecodeError::OutOfBounds);
        }
        let index = self
            .register_types
            .offset
            .checked_add(reg)
            .ok_or(DecodeError::OutOfBounds)?;
        let id = *program
            .register_type_ids
            .get(index as usize)
            .ok_or(DecodeError::OutOfBounds)?;
        program
            .value_types
            .get(id as usize)
            .copied()
            .ok_or(DecodeError::OutOfBounds)
    }

    pub(crate) fn register_type_ids<'a>(
        &self,
        program: &'a Module,
    ) -> Result<&'a [u32], DecodeError> {
        let ids = slice_range(&program.register_type_ids, self.register_types)?;
        if ids.len() != self.reg_count as usize {
            return Err(DecodeError::OutOfBounds);
        }
        Ok(ids)
    }

    // Only for a Module whose metadata has already been validated and is still borrowed.
    pub(crate) fn verified_register_types<'a>(&self, program: &'a Module) -> RegisterTypes<'a> {
        RegisterTypes {
            ids: self
                .register_type_ids(program)
                .expect("verified register kind range"),
            types: &program.value_types,
        }
    }

    /// Borrows this function's declared register kinds, including the effect token at r0.
    pub fn register_types<'a>(
        &self,
        program: &'a Module,
    ) -> Result<RegisterTypes<'a>, DecodeError> {
        let ids = self.register_type_ids(program)?;
        if ids
            .iter()
            .any(|&id| id as usize >= program.value_types.len())
        {
            return Err(DecodeError::OutOfBounds);
        }
        Ok(RegisterTypes {
            ids,
            types: &program.value_types,
        })
    }

    /// Returns this function's argument types slice from `program`.
    #[inline]
    pub fn arg_types<'a>(&self, program: &'a Module) -> Result<ContractKinds<'a>, DecodeError> {
        program.function_arg_types(self)
    }

    /// Returns this function's return types slice from `program`.
    #[inline]
    pub fn ret_types<'a>(&self, program: &'a Module) -> Result<ContractKinds<'a>, DecodeError> {
        program.function_ret_types(self)
    }

    /// Borrows the authoritative argument contracts, excluding the effect token.
    pub fn arg_contracts<'a>(&self, program: &'a Module) -> Result<&'a [ContractId], DecodeError> {
        program.function_contracts(self.arg_types)
    }

    /// Borrows the authoritative result contracts.
    pub fn ret_contracts<'a>(&self, program: &'a Module) -> Result<&'a [ContractId], DecodeError> {
        program.function_contracts(self.ret_types)
    }

    /// Returns this function's bytecode stream from `program`.
    #[inline]
    pub fn bytecode<'a>(&self, program: &'a Module) -> Result<&'a [u8], DecodeError> {
        program.function_bytecode(self)
    }

    /// Returns this function's span table entries from `program`.
    #[inline]
    pub fn spans<'a>(&self, program: &'a Module) -> Result<&'a [SpanEntry], DecodeError> {
        program.function_spans(self)
    }
}

/// Borrowed declared register kinds in virtual-register order.
///
/// The view reads the shared type pool without expanding it. Equality, hashing and debug output
/// describe these registers only, independent of unrelated entries in the backing program.
#[derive(Clone, Copy)]
pub struct RegisterTypes<'a> {
    ids: &'a [u32],
    types: &'a [ValueType],
}

impl<'a> RegisterTypes<'a> {
    /// Number of declared registers, including r0.
    #[must_use]
    pub fn len(self) -> usize {
        self.ids.len()
    }

    /// Whether there are no declarations.
    #[must_use]
    pub fn is_empty(self) -> bool {
        self.ids.is_empty()
    }

    /// Returns the declared kind of a register, or `None` when it is out of range.
    #[must_use]
    pub fn get(self, reg: Reg) -> Option<ValueType> {
        self.ids
            .get(reg.0 as usize)
            .map(|&id| self.types[id as usize])
    }

    /// Iterates kinds in virtual-register order.
    pub fn iter(self) -> impl DoubleEndedIterator<Item = ValueType> + ExactSizeIterator + 'a {
        self.ids.iter().map(move |&id| self.types[id as usize])
    }
}

impl core::fmt::Debug for RegisterTypes<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}
impl PartialEq for RegisterTypes<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.iter().eq(other.iter())
    }
}
impl Eq for RegisterTypes<'_> {}
impl core::hash::Hash for RegisterTypes<'_> {
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        core::hash::Hash::hash(&self.len(), state);
        for ty in self.iter() {
            core::hash::Hash::hash(&ty, state);
        }
    }
}

fn slice_range<T>(data: &[T], range: ByteRange) -> Result<&[T], DecodeError> {
    let end = range.end()? as usize;
    data.get(range.offset as usize..end)
        .ok_or(DecodeError::OutOfBounds)
}

/// An input function definition used to construct a [`Module`] with packed arenas.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FunctionDef {
    /// Argument types (excluding the implicit effect token).
    pub arg_types: Vec<ValueType>,
    /// Return types.
    pub ret_types: Vec<ValueType>,
    /// Declared kind of every register, including r0 (`Unit`) and the argument prefix.
    pub register_types: Vec<ValueType>,
    /// Raw bytecode stream.
    pub bytecode: Vec<u8>,
    /// Span mapping table entries.
    pub spans: Vec<SpanEntry>,
}

/// Internal function input after shorthand signatures have been resolved once.
#[derive(Clone, Debug)]
pub(crate) struct GuestFunctionDef {
    pub(crate) args: Vec<ContractId>,
    pub(crate) rets: Vec<ContractId>,
    pub(crate) register_types: Vec<ValueType>,
    pub(crate) bytecode: Vec<u8>,
    pub(crate) spans: Vec<SpanEntry>,
    pub(crate) regions: Vec<RegionDef>,
    pub(crate) region_runs: Vec<RegionRun>,
}

/// An input host signature definition used to construct a [`Module`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostSigDef {
    /// Host symbol id.
    pub symbol: SymbolId,
    /// Argument types.
    pub args: Vec<ValueType>,
    /// Return types.
    pub rets: Vec<ValueType>,
}

/// An editable portable module. Use [`crate::asm::ModuleBuilder`] to construct one
/// and [`crate::verifier::verify_module_owned`] before installing it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Module {
    /// Symbol table (host-call symbols and optional debug metadata names).
    pub symbols: Vec<SymbolEntry>,
    /// Packed UTF-8 symbol data.
    pub symbol_data: String,
    /// Constant pool.
    pub const_pool: Vec<ConstEntry>,
    /// Packed blob arena for byte constants and fixed-width decimal records.
    pub const_bytes_data: Vec<u8>,
    /// Packed UTF-8 string arena for constant strings.
    pub const_str_data: String,
    /// Module-owned call-signature table.
    pub call_sigs: Vec<CallSigEntry>,
    /// Module-owned exception tags, indexed by [`TagId`].
    pub tags: Vec<TagEntry>,
    /// Tags imported rather than defined, in increasing order.
    ///
    /// Installing the program binds each to the VM tag defined under its name; every other tag
    /// becomes a new tag of the installed unit.
    pub tag_imports: Vec<TagId>,
    /// Relinkable call targets, indexed by [`LinkId`].
    ///
    /// Each unit owns its targets, initialized from local functions and guest bindings.
    pub links: Vec<LinkEntry>,
    /// Packed protected regions; functions reference slices by [`Function::regions`].
    pub regions: Vec<RegionEntry>,
    /// Packed handler clauses; regions reference slices by [`RegionEntry::clauses`].
    pub catch_clauses: Vec<CatchClause>,
    /// Packed region runs; functions reference slices by [`Function::region_runs`].
    pub region_runs: Vec<RegionRun>,
    /// Host signature table.
    pub host_sigs: Vec<HostSigEntry>,
    /// Type table (struct layouts and well-known ids).
    pub types: TypeTable,
    /// Immutable compositional value contracts used by guest signatures.
    pub contracts: ContractTable,
    /// Packed guest signature contract IDs. Argument/result ranges index this arena.
    pub contract_ids: Vec<ContractId>,
    /// Packed ABI-kind arena for host/call signatures and shared register kinds.
    pub value_types: Vec<ValueType>,
    /// Packed register kind IDs, indexing [`Self::value_types`].
    /// Each function owns a range in register order; equal kinds share a type entry.
    pub register_type_ids: Vec<u32>,
    /// Packed optional value-name arena for function signatures.
    ///
    /// `None` marks an unnamed value; the encoding stores it as symbol index `0`. Function
    /// signatures store ranges into this arena for argument/return names.
    pub value_name_ids: Vec<Option<SymbolId>>,
    /// Packed bytecode arena; functions reference slices by [`ByteRange`].
    pub bytecode_data: Vec<u8>,
    /// Packed span arena; functions reference slices by [`ByteRange`] interpreted as a span-entry range.
    pub spans: Vec<SpanEntry>,
    /// Module functions.
    pub functions: Vec<Function>,
    /// Explicit default function. Installation never invokes it.
    pub entry: Option<FuncId>,
    /// Public function names in deterministic UTF-8 order, independent of debug names.
    pub exports: BTreeMap<String, FuncId>,
    /// Named immutable bytes. Each value indexes a byte constant in this module.
    pub data: BTreeMap<String, ConstId>,
    /// Optional program name.
    pub module_name: Option<SymbolId>,
    /// Sparse global debug names. Names do not allocate or initialize globals.
    pub global_names: BTreeMap<u32, SymbolId>,
    /// Optional function-name entries.
    ///
    /// Frontends may emit these for debugging, profiling, and diagnostics. These are not required
    /// for execution.
    pub function_names: Vec<FunctionNameEntry>,
    /// Optional label-name entries (per-function pc -> name).
    ///
    /// Frontends may emit these for debugging, profiling, and diagnostics. These are not required
    /// for execution.
    pub labels: Vec<LabelNameEntry>,
}

/// A function-name entry.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct FunctionNameEntry {
    /// Named function.
    pub func: FuncId,
    /// Symbol id naming the function.
    pub name: SymbolId,
}

/// A label-name entry (per-function pc -> name).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct LabelNameEntry {
    /// Function containing the label.
    pub func: FuncId,
    /// Labelled instruction boundary.
    pub pc: Pc,
    /// Symbol id naming the label.
    pub name: SymbolId,
}

/// A constant-pool entry stored in a compact representation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConstEntry {
    /// `()`.
    Unit,
    /// Boolean literal.
    Bool(bool),
    /// `i64` literal.
    I64(i64),
    /// `u64` literal.
    U64(u64),
    /// `f64` literal (IEEE 754 bits are serialized as little-endian).
    F64(u64),
    /// Packed decimal literal (17 bytes in [`Module::const_bytes_data`]).
    /// Use [`Module::const_decimal`] to read its value.
    Decimal(ByteRange),
    /// Raw byte string (range into [`Module::const_bytes_data`]).
    Bytes(ByteRange),
    /// UTF-8 string (range into [`Module::const_str_data`]).
    Str(ByteRange),
}

/// Type id index into [`TypeTable::structs`].
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct TypeId(pub u32);

/// Field-name id index into [`TypeTable::field_name_ranges`].
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct FieldNameId(pub u32);

/// Element type id index into [`TypeTable::array_elems`].
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct ElemTypeId(pub u32);

/// A stable identifier for a host-provided object type.
///
/// The embedder defines the meaning and registry of these ids.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HostTypeId(pub u64);

/// A value kind used in signatures, register declarations and aggregate layouts.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ValueType {
    /// `()`.
    Unit,
    /// Boolean.
    Bool,
    /// Signed 64-bit integer.
    I64,
    /// Unsigned 64-bit integer.
    U64,
    /// IEEE 754 64-bit float.
    F64,
    /// Decimal (`i128` mantissa, per-value `u8` scale).
    Decimal,
    /// Bytes.
    Bytes,
    /// UTF-8 string.
    Str,
    /// Host object with a stable host-defined type id.
    Obj(HostTypeId),
    /// Aggregate handle.
    Agg,
    /// Function reference.
    Func,
    /// Closure reference.
    Closure,
    /// A caught exception: its tag, payload and original throw site.
    ///
    /// Exception references live only in guest registers and guest-to-guest signatures. They
    /// cannot appear in host signatures, turn entry signatures, tag payloads or aggregates,
    /// and they have no [`crate::value::Value`] representation.
    Exn,
    /// Signed 32-bit integer.
    I32,
    /// Unsigned 32-bit integer.
    U32,
    /// IEEE 754 32-bit float.
    F32,
    /// A one-shot continuation: suspended or unstarted guest control.
    ///
    /// Like [`Self::Exn`], continuations live only in guest registers and guest-to-guest
    /// signatures, and have no [`crate::value::Value`] representation.
    Cont,
}

impl ValueType {
    /// Whether a value of this type is complete without the VM's heaps: a scalar, a host
    /// object or a function reference, never `Unit`. Globals and host object fields hold only
    /// these, so the VM keeps nothing alive for them.
    #[must_use]
    pub const fn is_inline(self) -> bool {
        matches!(
            self,
            Self::Bool
                | Self::I64
                | Self::U64
                | Self::F64
                | Self::Decimal
                | Self::I32
                | Self::U32
                | Self::F32
                | Self::Obj(_)
                | Self::Func
        )
    }
}

/// A host-call signature table entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostSigEntry {
    /// Host symbol id.
    pub symbol: SymbolId,
    /// Stable signature hash (must match the canonical hash for `args`/`rets`).
    pub sig_hash: SigHash,
    /// Argument types.
    pub args: ByteRange,
    /// Return types.
    pub rets: ByteRange,
}

/// An exact compositional indirect-call signature.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallSigEntry {
    /// Argument contracts range into `Module::contract_ids`.
    pub args: ByteRange,
    /// Result contracts range into `Module::contract_ids`.
    pub rets: ByteRange,
}

/// A nominal tag: the contracts of the payload it carries and of the values that resume it.
///
/// `throw` and `suspend` both raise tags. Only a suspension can be resumed, so an exception
/// ignores [`Self::results`], which is empty for a tag declared without results.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TagEntry {
    /// Tag name; unique within the program and used by diagnostics and tooling.
    pub name: SymbolId,
    /// Payload contracts range into `Module::contract_ids`, in payload order.
    pub payload: ByteRange,
    /// Contracts of the values a handler resumes a suspension with, into
    /// `Module::contract_ids`.
    pub results: ByteRange,
}

/// A relinkable call target with a local default or a required guest binding.
///
/// `call.link` sites are verified against [`Self::call_sig`] alone, so the embedding can repoint
/// an installed unit's link at any function with that signature, in any unit, without
/// verifying the callers again.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct LinkEntry {
    /// Link name; unique within the program and used by diagnostics and tooling.
    pub name: SymbolId,
    /// The signature callers use and every target must match exactly.
    pub call_sig: CallSigId,
    /// The initial local function, or `None` for a required, unguarded guest import.
    pub target: Option<FuncId>,
    /// Present when the link is guarded: called with `call.link.guard`, which calls the target
    /// only when its keys match the link's guard.
    pub guard: Option<LinkGuardEntry>,
}

/// The most keys a guarded link compares.
pub const MAX_GUARD_KEYS: usize = 4;

/// What makes a link guarded, an inline cache for a dynamic send.
///
/// `call.link.guard` passes `key_count` `u64` keys beside the link's arguments, such as the classes of
/// the receiver and the other arguments a generic function dispatches on. When the unit's guard
/// for the link holds the same keys, the call goes to the link's target; otherwise it goes to
/// `fallback`, which also receives the link's index and the keys, so the embedding can select a
/// method and fill the guard with
/// [`PendingHostCall::relink_guarded`](crate::vm::PendingHostCall::relink_guarded).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct LinkGuardEntry {
    /// How many keys each call passes: `1..=`[`MAX_GUARD_KEYS`].
    pub key_count: u32,
    /// The function of this program a call whose keys miss the guard calls. It takes a `u64`
    /// link index, then `key_count` `u64` keys, then the link's arguments, and returns the link's
    /// results.
    pub fallback: FuncId,
}

/// An input struct type definition used to construct a [`TypeTable`].
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StructTypeDef {
    /// Field names in stable order.
    pub field_names: Vec<String>,
    /// Field types in the same order as `field_names`.
    pub field_types: Vec<ValueType>,
}

/// An input program type table used to construct a [`Module`].
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct TypeTableDef {
    /// Struct definitions. [`TypeId`] is the index into this vector.
    pub structs: Vec<StructTypeDef>,
    /// Array element definitions. [`ElemTypeId`] is the index into this vector.
    pub array_elems: Vec<ValueType>,
}

/// A packed struct type definition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StructType {
    /// Field name ids (range into [`TypeTable::field_name_ids`]).
    pub field_name_ids: ByteRange,
    /// Field types (range into [`TypeTable::field_types`]).
    pub field_types: ByteRange,
}

/// A program type table.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct TypeTable {
    /// UTF-8 interned field name bytes.
    pub name_data: Vec<u8>,
    /// Interned field name ranges (indexed by [`FieldNameId`], each range is into `name_data`).
    pub field_name_ranges: Vec<ByteRange>,
    /// Packed per-field field name ids.
    pub field_name_ids: Vec<FieldNameId>,
    /// Packed struct field types.
    pub field_types: Vec<ValueType>,
    /// Struct definitions. [`TypeId`] is the index into this vector.
    pub structs: Vec<StructType>,
    /// Array element definitions. [`ElemTypeId`] is the index into this vector.
    pub array_elems: Vec<ValueType>,
}

fn intern_field(
    map: &mut BTreeMap<String, FieldNameId>,
    arena: &mut Vec<u8>,
    interned_ranges: &mut Vec<ByteRange>,
    s: &str,
) -> FieldNameId {
    if let Some(&id) = map.get(s) {
        return id;
    }
    let offset = u32::try_from(arena.len()).unwrap_or(u32::MAX);
    arena.extend_from_slice(s.as_bytes());
    let len = u32::try_from(s.len()).unwrap_or(u32::MAX);
    let id = FieldNameId(u32::try_from(interned_ranges.len()).unwrap_or(u32::MAX));
    interned_ranges.push(ByteRange { offset, len });
    map.insert(String::from(s), id);
    id
}

impl TypeTable {
    fn pack(def: TypeTableDef) -> Self {
        let mut name_data: Vec<u8> = Vec::new();
        let mut field_name_ranges: Vec<ByteRange> = Vec::new();
        let mut field_name_ids: Vec<FieldNameId> = Vec::new();
        let mut field_types: Vec<ValueType> = Vec::new();
        let mut structs: Vec<StructType> = Vec::with_capacity(def.structs.len());
        let mut interned_field_names: BTreeMap<String, FieldNameId> = BTreeMap::new();

        for st in def.structs {
            let field_count = core::cmp::min(st.field_names.len(), st.field_types.len());
            debug_assert_eq!(
                st.field_names.len(),
                st.field_types.len(),
                "StructTypeDef field_names/field_types length mismatch"
            );

            let names_off = u32::try_from(field_name_ids.len()).unwrap_or(u32::MAX);
            for n in st.field_names.iter().take(field_count) {
                let id = intern_field(
                    &mut interned_field_names,
                    &mut name_data,
                    &mut field_name_ranges,
                    n,
                );
                field_name_ids.push(id);
            }
            let names_len = u32::try_from(field_count).unwrap_or(u32::MAX);

            let types_off = u32::try_from(field_types.len()).unwrap_or(u32::MAX);
            field_types.extend_from_slice(&st.field_types[..field_count]);
            let types_len = u32::try_from(field_count).unwrap_or(u32::MAX);

            structs.push(StructType {
                field_name_ids: ByteRange {
                    offset: names_off,
                    len: names_len,
                },
                field_types: ByteRange {
                    offset: types_off,
                    len: types_len,
                },
            });
        }

        Self {
            name_data,
            field_name_ranges,
            field_name_ids,
            field_types,
            structs,
            array_elems: def.array_elems,
        }
    }

    /// Returns the UTF-8 bytes for an interned field name id.
    pub fn field_name_bytes(&self, id: FieldNameId) -> Option<&[u8]> {
        let idx = usize::try_from(id.0).ok()?;
        let name = self.field_name_ranges.get(idx)?;
        let start = name.offset as usize;
        let end = name.end().ok()? as usize;
        self.name_data.get(start..end)
    }

    /// Returns the UTF-8 string slice for an interned field name id.
    pub fn field_name_str(&self, id: FieldNameId) -> Option<&str> {
        core::str::from_utf8(self.field_name_bytes(id)?).ok()
    }

    /// Returns the field-name ids for a packed struct definition.
    pub fn struct_field_name_ids(&self, st: &StructType) -> Result<&[FieldNameId], DecodeError> {
        let start = st.field_name_ids.offset as usize;
        let end = st.field_name_ids.end()? as usize;
        self.field_name_ids
            .get(start..end)
            .ok_or(DecodeError::OutOfBounds)
    }

    /// Returns the field types for a packed struct definition.
    pub fn struct_field_types(&self, st: &StructType) -> Result<&[ValueType], DecodeError> {
        let start = st.field_types.offset as usize;
        let end = st.field_types.end()? as usize;
        self.field_types
            .get(start..end)
            .ok_or(DecodeError::OutOfBounds)
    }
}

impl Module {
    /// Constructs a program by packing function bytecode and span entries into per-program arenas.
    ///
    /// This keeps the in-memory representation compact (no `Vec<Vec<_>>` or per-function allocations)
    /// while preserving a simple per-function interface via [`FunctionDef`].
    ///
    /// # Panics
    ///
    /// Panics if the total register declaration count exceeds the format's u32 address space.
    #[must_use]
    pub fn new(
        symbols: Vec<HostSymbol>,
        const_pool: Vec<Const>,
        host_sigs: Vec<HostSigDef>,
        types: TypeTableDef,
        functions: Vec<FunctionDef>,
    ) -> Self {
        let mut contracts = ContractTableBuilder::default();
        let functions = functions
            .into_iter()
            .map(|function| {
                let mut resolve = |kinds: Vec<ValueType>| {
                    kinds
                        .into_iter()
                        .map(|kind| {
                            contracts
                                .intern(Contract::Kind(kind))
                                .expect("contract address space")
                        })
                        .collect()
                };
                GuestFunctionDef {
                    args: resolve(function.arg_types),
                    rets: resolve(function.ret_types),
                    register_types: function.register_types,
                    bytecode: function.bytecode,
                    spans: function.spans,
                    regions: Vec::new(),
                    region_runs: Vec::new(),
                }
            })
            .collect();
        Self::new_with_contracts(symbols, const_pool, host_sigs, types, functions, contracts)
    }

    pub(crate) fn new_with_contracts(
        symbols: Vec<HostSymbol>,
        const_pool: Vec<Const>,
        host_sigs: Vec<HostSigDef>,
        types: TypeTableDef,
        mut functions: Vec<GuestFunctionDef>,
        contracts: ContractTableBuilder,
    ) -> Self {
        // Reserve symbol zero so SymbolId can be non-zero.
        let mut symbol_data = String::new();
        let mut packed_symbols: Vec<SymbolEntry> = Vec::with_capacity(symbols.len() + 1);
        packed_symbols.push(SymbolEntry {
            bytes: ByteRange { offset: 0, len: 0 },
        });
        for s in symbols {
            let offset = u32::try_from(symbol_data.len()).unwrap_or(u32::MAX);
            let len = u32::try_from(s.symbol.len()).unwrap_or(u32::MAX);
            symbol_data.push_str(&s.symbol);
            packed_symbols.push(SymbolEntry {
                bytes: ByteRange { offset, len },
            });
        }

        let mut const_bytes_data: Vec<u8> = Vec::new();
        let mut const_str_data: String = String::new();
        let mut packed_consts: Vec<ConstEntry> = Vec::with_capacity(const_pool.len());
        for c in &const_pool {
            match c {
                Const::Unit => packed_consts.push(ConstEntry::Unit),
                Const::Bool(v) => packed_consts.push(ConstEntry::Bool(*v)),
                Const::I64(v) => packed_consts.push(ConstEntry::I64(*v)),
                Const::U64(v) => packed_consts.push(ConstEntry::U64(*v)),
                Const::F64(bits) => packed_consts.push(ConstEntry::F64(*bits)),
                Const::Decimal(value) => {
                    let offset = u32::try_from(const_bytes_data.len()).unwrap_or(u32::MAX);
                    const_bytes_data.extend_from_slice(&value.packed());
                    packed_consts.push(ConstEntry::Decimal(ByteRange { offset, len: 17 }));
                }
                Const::Bytes(b) => {
                    let offset = u32::try_from(const_bytes_data.len()).unwrap_or(u32::MAX);
                    const_bytes_data.extend_from_slice(b);
                    let len = u32::try_from(b.len()).unwrap_or(u32::MAX);
                    packed_consts.push(ConstEntry::Bytes(ByteRange { offset, len }));
                }
                Const::Str(s) => {
                    let offset = u32::try_from(const_str_data.len()).unwrap_or(u32::MAX);
                    let len = u32::try_from(s.len()).unwrap_or(u32::MAX);
                    const_str_data.push_str(s);
                    packed_consts.push(ConstEntry::Str(ByteRange { offset, len }));
                }
            }
        }

        let types = TypeTable::pack(types);

        let mut bytecode_data: Vec<u8> = Vec::new();
        let mut spans: Vec<SpanEntry> = Vec::new();
        let mut value_types: Vec<ValueType> = Vec::new();
        let mut contract_ids = Vec::new();
        let mut packed_functions: Vec<Function> = Vec::with_capacity(functions.len());
        let mut packed_host_sigs: Vec<HostSigEntry> = Vec::with_capacity(host_sigs.len());

        for hs in host_sigs {
            let args_off = u32::try_from(value_types.len()).unwrap_or(u32::MAX);
            value_types.extend_from_slice(&hs.args);
            let args_len = u32::try_from(hs.args.len()).unwrap_or(u32::MAX);
            let rets_off = u32::try_from(value_types.len()).unwrap_or(u32::MAX);
            value_types.extend_from_slice(&hs.rets);
            let rets_len = u32::try_from(hs.rets.len()).unwrap_or(u32::MAX);

            let sig = HostSig {
                args: hs.args,
                rets: hs.rets,
            };
            packed_host_sigs.push(HostSigEntry {
                symbol: hs.symbol,
                sig_hash: sig_hash(&sig),
                args: ByteRange {
                    offset: args_off,
                    len: args_len,
                },
                rets: ByteRange {
                    offset: rets_off,
                    len: rets_len,
                },
            });
        }

        for f in &mut functions {
            // Drop each consumed payload as it is packed. Keep only declarations for interning
            // after signature ranges have been assigned in deterministic function order.
            let source_bytecode = core::mem::take(&mut f.bytecode);
            let source_spans = core::mem::take(&mut f.spans);
            let source_args = core::mem::take(&mut f.args);
            let source_rets = core::mem::take(&mut f.rets);
            let byte_off = u32::try_from(bytecode_data.len()).unwrap_or(u32::MAX);
            bytecode_data.extend_from_slice(&source_bytecode);
            let byte_len = u32::try_from(source_bytecode.len()).unwrap_or(u32::MAX);

            let span_off = u32::try_from(spans.len()).unwrap_or(u32::MAX);
            spans.extend_from_slice(&source_spans);
            let span_len = u32::try_from(source_spans.len()).unwrap_or(u32::MAX);

            let arg_off = u32::try_from(contract_ids.len()).unwrap_or(u32::MAX);
            let arg_len = u32::try_from(source_args.len()).unwrap_or(u32::MAX);
            contract_ids.extend_from_slice(&source_args);
            let ret_off = u32::try_from(contract_ids.len()).unwrap_or(u32::MAX);
            let ret_len = u32::try_from(source_rets.len()).unwrap_or(u32::MAX);
            contract_ids.extend_from_slice(&source_rets);

            packed_functions.push(Function {
                arg_count: u32::try_from(source_args.len()).unwrap_or(u32::MAX),
                ret_count: u32::try_from(source_rets.len()).unwrap_or(u32::MAX),
                reg_count: u32::try_from(f.register_types.len()).unwrap_or(u32::MAX),
                register_types: ByteRange { offset: 0, len: 0 },
                bytecode: ByteRange {
                    offset: byte_off,
                    len: byte_len,
                },
                spans: ByteRange {
                    offset: span_off,
                    len: span_len,
                },
                arg_types: ByteRange {
                    offset: arg_off,
                    len: arg_len,
                },
                ret_types: ByteRange {
                    offset: ret_off,
                    len: ret_len,
                },
                arg_name_ids: ByteRange { offset: 0, len: 0 },
                ret_name_ids: ByteRange { offset: 0, len: 0 },
                regions: ByteRange { offset: 0, len: 0 },
                region_runs: ByteRange { offset: 0, len: 0 },
            });
        }

        let register_count = functions
            .iter()
            .try_fold(0_usize, |count, function| {
                count
                    .checked_add(function.register_types.len())
                    .filter(|&total| u32::try_from(total).is_ok())
            })
            .expect("register declaration table exceeds u32 addressing");
        let mut register_type_ids = Vec::with_capacity(register_count);
        let mut interner = TypeInterner::new(&value_types);
        for (function, definition) in packed_functions.iter_mut().zip(functions) {
            function.register_types.offset =
                u32::try_from(register_type_ids.len()).unwrap_or(u32::MAX);
            function.register_types.len = function.reg_count;
            for &ty in &definition.register_types {
                register_type_ids.push(interner.intern(&mut value_types, ty).unwrap_or(u32::MAX));
            }
        }

        Self {
            symbols: packed_symbols,
            symbol_data,
            const_pool: packed_consts,
            const_bytes_data,
            const_str_data,
            call_sigs: Vec::new(),
            tags: Vec::new(),
            tag_imports: Vec::new(),
            links: Vec::new(),
            regions: Vec::new(),
            catch_clauses: Vec::new(),
            region_runs: Vec::new(),
            host_sigs: packed_host_sigs,
            contracts: contracts.finish(),
            contract_ids,
            types,
            value_types,
            register_type_ids,
            value_name_ids: Vec::new(),
            bytecode_data,
            spans,
            functions: packed_functions,
            entry: None,
            exports: BTreeMap::new(),
            data: BTreeMap::new(),
            global_names: BTreeMap::new(),
            module_name: None,
            function_names: Vec::new(),
            labels: Vec::new(),
        }
    }

    /// Returns an optional global debug name without reading runtime state.
    #[must_use]
    pub fn global_name(&self, index: u32) -> Option<&str> {
        self.symbol_str(*self.global_names.get(&index)?).ok()
    }

    /// Removes module, function, parameter, result, label and global name associations.
    /// Keeps interface names, type fields and spans. Interned strings remain in the
    /// symbol pool, so this is not a way to redact sensitive data. Regenerate any
    /// source sidecar after changing the module.
    pub fn strip_debug_names(&mut self) {
        self.module_name = None;
        self.function_names.clear();
        self.global_names.clear();
        self.labels.clear();
        self.value_name_ids.clear();
        for function in &mut self.functions {
            function.arg_name_ids = ByteRange { offset: 0, len: 0 };
            function.ret_name_ids = ByteRange { offset: 0, len: 0 };
        }
    }

    /// Returns the program name, if present.
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        self.module_name.and_then(|id| self.symbol_str(id).ok())
    }

    /// Returns the function name for `func`, if present.
    #[must_use]
    pub fn function_name(&self, func: FuncId) -> Option<&str> {
        self.function_names
            .iter()
            .find(|e| e.func == func)
            .and_then(|e| self.symbol_str(e.name).ok())
    }

    /// Returns the label name for `func` at `pc`, if present.
    #[must_use]
    pub fn label_name(&self, func: FuncId, pc: Pc) -> Option<&str> {
        self.labels
            .iter()
            .find(|e| e.func == func && e.pc == pc)
            .and_then(|e| self.symbol_str(e.name).ok())
    }

    /// Returns the function input name for `func` and `arg`, if present.
    #[must_use]
    pub fn function_input_name(&self, func: FuncId, arg: u32) -> Option<&str> {
        let f = self.functions.get(func.0 as usize)?;
        if arg >= f.arg_count {
            return None;
        }
        let ids = self.function_arg_name_ids(f).ok()?;
        self.symbol_str((*ids.get(arg as usize)?)?).ok()
    }

    /// Returns the function output name for `func` and `ret`, if present.
    #[must_use]
    pub fn function_output_name(&self, func: FuncId, ret: u32) -> Option<&str> {
        let f = self.functions.get(func.0 as usize)?;
        if ret >= f.ret_count {
            return None;
        }
        let ids = self.function_ret_name_ids(f).ok()?;
        self.symbol_str((*ids.get(ret as usize)?)?).ok()
    }

    /// Returns the argument names for `func`, `None` for an unnamed argument.
    pub fn function_arg_name_ids(
        &self,
        func: &Function,
    ) -> Result<&[Option<SymbolId>], DecodeError> {
        let start = func.arg_name_ids.offset as usize;
        let end = func.arg_name_ids.end()? as usize;
        self.value_name_ids
            .get(start..end)
            .ok_or(DecodeError::OutOfBounds)
    }

    /// Returns the return names for `func`, `None` for an unnamed return.
    pub fn function_ret_name_ids(
        &self,
        func: &Function,
    ) -> Result<&[Option<SymbolId>], DecodeError> {
        let start = func.ret_name_ids.offset as usize;
        let end = func.ret_name_ids.end()? as usize;
        self.value_name_ids
            .get(start..end)
            .ok_or(DecodeError::OutOfBounds)
    }

    /// Returns a host-call symbol string for `id`.
    pub fn symbol_str(&self, id: SymbolId) -> Result<&str, DecodeError> {
        let e = self
            .symbols
            .get(id.index() as usize)
            .ok_or(DecodeError::OutOfBounds)?;
        let start = usize::try_from(e.bytes.offset).map_err(|_| DecodeError::OutOfBounds)?;
        let end = usize::try_from(e.bytes.end()?).map_err(|_| DecodeError::OutOfBounds)?;
        self.symbol_data
            .get(start..end)
            .ok_or(DecodeError::InvalidUtf8)
    }

    /// Returns an exact decimal literal from the packed constant pool.
    ///
    /// Rejects a non-decimal id, a malformed record length, or an out-of-bounds range.
    pub fn const_decimal(&self, id: ConstId) -> Result<Decimal, DecodeError> {
        let Some(ConstEntry::Decimal(range)) = self.const_pool.get(id.0 as usize) else {
            return Err(DecodeError::OutOfBounds);
        };
        packed_decimal(&self.const_bytes_data, *range)
    }

    /// Returns a byte slice for a [`ConstEntry::Bytes`] constant.
    pub fn const_bytes(&self, id: ConstId) -> Result<&[u8], DecodeError> {
        let Some(ConstEntry::Bytes(r)) = self.const_pool.get(id.0 as usize) else {
            return Err(DecodeError::OutOfBounds);
        };
        let start = usize::try_from(r.offset).map_err(|_| DecodeError::OutOfBounds)?;
        let end = usize::try_from(r.end()?).map_err(|_| DecodeError::OutOfBounds)?;
        self.const_bytes_data
            .get(start..end)
            .ok_or(DecodeError::OutOfBounds)
    }

    /// Returns a UTF-8 string slice for a [`ConstEntry::Str`] constant.
    pub fn const_str(&self, id: ConstId) -> Result<&str, DecodeError> {
        let Some(ConstEntry::Str(r)) = self.const_pool.get(id.0 as usize) else {
            return Err(DecodeError::OutOfBounds);
        };
        let start = usize::try_from(r.offset).map_err(|_| DecodeError::OutOfBounds)?;
        let end = usize::try_from(r.end()?).map_err(|_| DecodeError::OutOfBounds)?;
        self.const_str_data
            .get(start..end)
            .ok_or(DecodeError::InvalidUtf8)
    }

    /// Projects guest argument contracts to their ABI kinds without allocation.
    pub fn function_arg_types(&self, func: &Function) -> Result<ContractKinds<'_>, DecodeError> {
        Ok(self
            .contracts
            .kinds(self.function_contracts(func.arg_types)?))
    }

    /// Projects guest result contracts to their ABI kinds without allocation.
    pub fn function_ret_types(&self, func: &Function) -> Result<ContractKinds<'_>, DecodeError> {
        Ok(self
            .contracts
            .kinds(self.function_contracts(func.ret_types)?))
    }

    pub(crate) fn function_contracts(
        &self,
        range: ByteRange,
    ) -> Result<&[ContractId], DecodeError> {
        let ids = slice_range(&self.contract_ids, range)?;
        if ids.iter().any(|&id| self.contracts.get(id).is_none()) {
            return Err(DecodeError::OutOfBounds);
        }
        Ok(ids)
    }

    // Only while borrowing a program whose metadata has already been verified.
    pub(crate) fn verified_contracts(&self, range: ByteRange) -> &[ContractId] {
        slice_range(&self.contract_ids, range).expect("verified contract range")
    }

    /// Returns the host signature entry for `id`.
    pub fn host_sig(&self, id: HostSigId) -> Option<&HostSigEntry> {
        self.host_sigs.get(id.0 as usize)
    }

    /// Returns the function definition for `func`, or `None` for an unknown id.
    ///
    /// The definition holds ranges into this program; [`Function::bytecode`] and
    /// [`Function::spans`] resolve them. A [`verifier::VerifiedModule`] offers the same lookup,
    /// with verified accessors, as [`verifier::VerifiedModule::function`].
    ///
    /// ```
    /// # use execution_tape::asm::{Asm, FunctionSig, ModuleBuilder, Reg};
    /// # use execution_tape::value::FuncId;
    /// let mut builder = ModuleBuilder::new();
    /// let mut body = Asm::new();
    /// body.ret(Reg::EFFECT, &[]);
    /// let sig = FunctionSig { arg_types: vec![], ret_types: vec![] };
    /// let id = builder.push_function_checked(body, sig).unwrap();
    /// let program = builder.build();
    ///
    /// let function = program.function(id).unwrap();
    /// assert!(!function.bytecode(&program).unwrap().is_empty());
    /// assert!(program.function(FuncId(1)).is_none());
    /// ```
    #[must_use]
    pub fn function(&self, func: FuncId) -> Option<&Function> {
        self.functions.get(func.0 as usize)
    }

    /// Returns the call signature entry for `id`.
    pub fn call_sig(&self, id: CallSigId) -> Option<&CallSigEntry> {
        self.call_sigs.get(id.0 as usize)
    }

    /// Returns the exception tag entry for `id`.
    pub fn tag(&self, id: TagId) -> Option<&TagEntry> {
        self.tags.get(id.0 as usize)
    }

    /// Borrows an exception tag's payload contracts, in payload order.
    pub fn tag_payload_contracts(&self, entry: &TagEntry) -> Result<&[ContractId], DecodeError> {
        self.function_contracts(entry.payload)
    }

    /// Projects an exception tag's payload to storage kinds without allocation.
    pub fn tag_payload(&self, entry: &TagEntry) -> Result<ContractKinds<'_>, DecodeError> {
        Ok(self.contracts.kinds(self.tag_payload_contracts(entry)?))
    }

    /// Borrows the contracts of the values that resume a suspension to a tag.
    pub fn tag_result_contracts(&self, entry: &TagEntry) -> Result<&[ContractId], DecodeError> {
        self.function_contracts(entry.results)
    }

    /// Projects a tag's resumption values to storage kinds without allocation.
    pub fn tag_results(&self, entry: &TagEntry) -> Result<ContractKinds<'_>, DecodeError> {
        Ok(self.contracts.kinds(self.tag_result_contracts(entry)?))
    }

    /// Borrows a protected region's handler clauses, in match order.
    pub fn region_clauses(&self, region: &RegionEntry) -> Result<&[CatchClause], DecodeError> {
        slice_range(&self.catch_clauses, region.clauses)
    }

    /// Appends `regions` and `runs` to `function`, replacing its protection.
    ///
    /// Empty protection is stored as empty ranges at offset zero, matching decoding.
    pub(crate) fn set_protection(
        &mut self,
        function: usize,
        regions: Vec<RegionDef>,
        runs: Vec<RegionRun>,
    ) {
        let mut range = ByteRange { offset: 0, len: 0 };
        if !regions.is_empty() {
            range.offset = u32::try_from(self.regions.len()).unwrap_or(u32::MAX);
            range.len = u32::try_from(regions.len()).unwrap_or(u32::MAX);
            for region in regions {
                let offset = u32::try_from(self.catch_clauses.len()).unwrap_or(u32::MAX);
                let len = u32::try_from(region.clauses.len()).unwrap_or(u32::MAX);
                self.catch_clauses.extend(region.clauses);
                self.regions.push(RegionEntry {
                    parent: region.parent,
                    clauses: ByteRange { offset, len },
                });
            }
        }
        let mut run_range = ByteRange { offset: 0, len: 0 };
        if !runs.is_empty() {
            run_range.offset = u32::try_from(self.region_runs.len()).unwrap_or(u32::MAX);
            run_range.len = u32::try_from(runs.len()).unwrap_or(u32::MAX);
            self.region_runs.extend(runs);
        }
        self.functions[function].regions = range;
        self.functions[function].region_runs = run_range;
    }

    /// Returns the link entry for `id`.
    #[must_use]
    pub fn link(&self, id: LinkId) -> Option<&LinkEntry> {
        self.links.get(id.0 as usize)
    }

    /// Returns the name of link `id`, if both the link and its symbol exist.
    #[must_use]
    pub fn link_name(&self, id: LinkId) -> Option<&str> {
        self.symbol_str(self.link(id)?.name).ok()
    }

    /// Returns the link named `name`. Verified programs have at most one.
    #[must_use]
    pub fn link_by_name(&self, name: &str) -> Option<LinkId> {
        (0..self.links.len())
            .map(|index| LinkId(u32::try_from(index).unwrap_or(u32::MAX)))
            .find(|&link| self.link_name(link) == Some(name))
    }

    /// Returns the name of exception tag `id`, if both the tag and its symbol exist.
    pub fn tag_name(&self, id: TagId) -> Option<&str> {
        self.symbol_str(self.tag(id)?.name).ok()
    }

    /// Borrows indirect-call argument contracts.
    pub fn call_sig_arg_contracts(
        &self,
        entry: &CallSigEntry,
    ) -> Result<&[ContractId], DecodeError> {
        self.function_contracts(entry.args)
    }
    /// Borrows indirect-call result contracts.
    pub fn call_sig_ret_contracts(
        &self,
        entry: &CallSigEntry,
    ) -> Result<&[ContractId], DecodeError> {
        self.function_contracts(entry.rets)
    }
    /// Projects indirect-call arguments to storage kinds without allocation.
    pub fn call_sig_args(&self, entry: &CallSigEntry) -> Result<ContractKinds<'_>, DecodeError> {
        Ok(self.contracts.kinds(self.call_sig_arg_contracts(entry)?))
    }
    /// Projects indirect-call results to storage kinds without allocation.
    pub fn call_sig_rets(&self, entry: &CallSigEntry) -> Result<ContractKinds<'_>, DecodeError> {
        Ok(self.contracts.kinds(self.call_sig_ret_contracts(entry)?))
    }
    /// Computes an ABI-kind diagnostic hash; it does not prove rich contract equality.
    pub fn call_sig_hash(&self, entry: &CallSigEntry) -> Result<SigHash, DecodeError> {
        Ok(crate::host::sig_hash_iter(
            self.call_sig_args(entry)?.iter(),
            self.call_sig_rets(entry)?.iter(),
        ))
    }

    /// Returns the host signature argument types for `entry`.
    pub fn host_sig_args(&self, entry: &HostSigEntry) -> Result<&[ValueType], DecodeError> {
        let start = entry.args.offset as usize;
        let end = entry.args.end()? as usize;
        self.value_types
            .get(start..end)
            .ok_or(DecodeError::OutOfBounds)
    }

    /// Returns the host signature return types for `entry`.
    pub fn host_sig_rets(&self, entry: &HostSigEntry) -> Result<&[ValueType], DecodeError> {
        let start = entry.rets.offset as usize;
        let end = entry.rets.end()? as usize;
        self.value_types
            .get(start..end)
            .ok_or(DecodeError::OutOfBounds)
    }

    /// Returns the raw bytecode slice for `func`.
    pub fn function_bytecode(&self, func: &Function) -> Result<&[u8], DecodeError> {
        let start = usize::try_from(func.bytecode.offset).map_err(|_| DecodeError::OutOfBounds)?;
        let end = usize::try_from(func.bytecode.end()?).map_err(|_| DecodeError::OutOfBounds)?;
        self.bytecode_data
            .get(start..end)
            .ok_or(DecodeError::OutOfBounds)
    }

    /// Returns the span entries for `func`.
    pub fn function_spans(&self, func: &Function) -> Result<&[SpanEntry], DecodeError> {
        let start = usize::try_from(func.spans.offset).map_err(|_| DecodeError::OutOfBounds)?;
        let end = usize::try_from(func.spans.end()?).map_err(|_| DecodeError::OutOfBounds)?;
        self.spans.get(start..end).ok_or(DecodeError::OutOfBounds)
    }

    /// Writes the portable container. Invalid arena references and unrepresentable
    /// fields return an error. Semantic checks belong to verification.
    pub fn encode(&self) -> Result<Vec<u8>, crate::format::EncodeError> {
        // v1 draft container format:
        //
        // header:
        // - magic [8]
        // - major u16le
        // - minor u16le
        //
        // sections (tagged):
        // - u8 tag, uleb len, payload[len]
        //
        // Tags:
        // 1 = symbols
        // 2 = const_pool
        // 3 = types
        // 4 = function_table
        // 5 = bytecode_blobs
        // 6 = span_tables
        // 7 = function_sigs
        // 8 = host_sigs
        // 10 = call_sigs (optional)
        // 11 = retired argument-shape metadata; 12 = compositional contracts (mandatory)
        // 13 = exception tags (optional)
        // 14 = protected regions (optional)
        // 15 = tag imports (optional)
        // 16 = tag results (optional)
        // 17 = links (optional)
        // 18 = link guards (optional)
        // 19 = default entry and function exports (optional)
        // 20 = named byte constants (optional)
        let mut w = Writer::new();
        w.write_bytes(MAGIC);
        w.write_u16_le(VERSION_MAJOR);
        w.write_u16_le(VERSION_MINOR);

        // symbols section
        {
            let mut payload = Writer::new();
            payload.write_uleb128_u64(self.symbols.len() as u64);
            let bytes = &self.symbol_data;
            for s in &self.symbols {
                let start = s.bytes.offset as usize;
                let end = s.bytes.end()? as usize;
                let b = bytes.get(start..end).ok_or(DecodeError::OutOfBounds)?;
                payload.write_uleb128_u64(b.len() as u64);
                payload.write_bytes(b.as_bytes());
            }
            write_section(&mut w, SectionTag::Symbols, payload.as_slice());
        }

        // const pool section
        {
            let mut payload = Writer::new();
            payload.write_uleb128_u64(self.const_pool.len() as u64);
            for c in &self.const_pool {
                encode_const(
                    &mut payload,
                    c,
                    &self.const_bytes_data,
                    &self.const_str_data,
                )?;
            }
            write_section(&mut w, SectionTag::ConstPool, payload.as_slice());
        }

        // types section
        {
            let mut payload = Writer::new();
            encode_types(&mut payload, &self.types)?;
            write_section(&mut w, SectionTag::Types, payload.as_slice());
        }

        // bytecode blobs section (one per function for now).
        {
            let mut payload = Writer::new();
            payload.write_uleb128_u64(self.functions.len() as u64);
            for f in &self.functions {
                let bytecode = self.function_bytecode(f)?;
                payload.write_uleb128_u64(bytecode.len() as u64);
                payload.write_bytes(bytecode);
            }
            write_section(&mut w, SectionTag::BytecodeBlobs, payload.as_slice());
        }

        // span tables section (one per function for now).
        {
            let mut payload = Writer::new();
            payload.write_uleb128_u64(self.functions.len() as u64);
            for f in &self.functions {
                let spans = self.function_spans(f)?;
                payload.write_uleb128_u64(spans.len() as u64);
                for s in spans {
                    payload.write_uleb128_u64(s.pc_delta);
                    payload.write_uleb128_u64(s.span_id.map_or(0, SpanId::get));
                }
            }
            write_section(&mut w, SectionTag::SpanTables, payload.as_slice());
        }

        // function table section
        {
            let mut payload = Writer::new();
            payload.write_uleb128_u64(self.functions.len() as u64);
            for (i, f) in self.functions.iter().enumerate() {
                payload.write_uleb128_u32(f.arg_count);
                payload.write_uleb128_u32(f.ret_count);
                payload.write_uleb128_u32(f.reg_count);
                let types = f.register_types(self)?;
                for ty in types.iter() {
                    encode_value_type(&mut payload, ty);
                }
                payload.write_uleb128_u64(i as u64); // bytecode index
                payload.write_uleb128_u64(i as u64); // span table index
            }
            write_section(&mut w, SectionTag::FunctionTable, payload.as_slice());
        }

        {
            let mut payload = Writer::new();
            encode_contracts(&mut payload, &self.contracts);
            write_section(&mut w, SectionTag::Contracts, payload.as_slice());
        }

        // function signatures section (typed, mandatory)
        {
            let mut payload = Writer::new();
            payload.write_uleb128_u64(self.functions.len() as u64);
            for f in &self.functions {
                let arg_types = f.arg_contracts(self)?;
                payload.write_uleb128_u64(arg_types.len() as u64);
                for &t in arg_types {
                    payload.write_uleb128_u32(t.0);
                }
                let arg_names = self.function_arg_name_ids(f)?;
                if arg_names.is_empty() || arg_names.len() != arg_types.len() {
                    payload.write_u8(0);
                } else {
                    payload.write_u8(1);
                    for &name in arg_names {
                        payload.write_uleb128_u32(name.map_or(0, SymbolId::index));
                    }
                }
                let ret_types = f.ret_contracts(self)?;
                payload.write_uleb128_u64(ret_types.len() as u64);
                for &t in ret_types {
                    payload.write_uleb128_u32(t.0);
                }
                let ret_names = self.function_ret_name_ids(f)?;
                if ret_names.is_empty() || ret_names.len() != ret_types.len() {
                    payload.write_u8(0);
                } else {
                    payload.write_u8(1);
                    for &name in ret_names {
                        payload.write_uleb128_u32(name.map_or(0, SymbolId::index));
                    }
                }
            }
            write_section(&mut w, SectionTag::FunctionSigs, payload.as_slice());
        }

        // host signature table section (typed, mandatory; may be empty)
        {
            let mut payload = Writer::new();
            payload.write_uleb128_u64(self.host_sigs.len() as u64);
            for hs in &self.host_sigs {
                payload.write_uleb128_u32(hs.symbol.index());
                payload.write_u64_le(hs.sig_hash.0);
                let args = self.host_sig_args(hs)?;
                payload.write_uleb128_u64(args.len() as u64);
                for &t in args {
                    encode_value_type(&mut payload, t);
                }
                let rets = self.host_sig_rets(hs)?;
                payload.write_uleb128_u64(rets.len() as u64);
                for &t in rets {
                    encode_value_type(&mut payload, t);
                }
            }
            write_section(&mut w, SectionTag::HostSigs, payload.as_slice());
        }

        // call signature table section (typed, optional; omitted when empty)
        if !self.call_sigs.is_empty() {
            let mut payload = Writer::new();
            payload.write_uleb128_u64(self.call_sigs.len() as u64);
            for cs in &self.call_sigs {
                let args = self.call_sig_arg_contracts(cs)?;
                payload.write_uleb128_u64(args.len() as u64);
                for &t in args {
                    payload.write_uleb128_u32(t.0);
                }
                let rets = self.call_sig_ret_contracts(cs)?;
                payload.write_uleb128_u64(rets.len() as u64);
                for &t in rets {
                    payload.write_uleb128_u32(t.0);
                }
            }
            write_section(&mut w, SectionTag::CallSigs, payload.as_slice());
        }

        // exception tag table section (optional; omitted when empty)
        if !self.tags.is_empty() {
            let mut payload = Writer::new();
            payload.write_uleb128_u64(self.tags.len() as u64);
            for tag in &self.tags {
                payload.write_uleb128_u32(tag.name.index());
                let contracts = self.tag_payload_contracts(tag)?;
                payload.write_uleb128_u64(contracts.len() as u64);
                for &t in contracts {
                    payload.write_uleb128_u32(t.0);
                }
            }
            write_section(&mut w, SectionTag::Tags, payload.as_slice());
        }

        // tag result section (optional; omitted when no tag resumes with values)
        if self.tags.iter().any(|tag| tag.results.len != 0) {
            let mut payload = Writer::new();
            let resumable: Vec<_> = self
                .tags
                .iter()
                .enumerate()
                .filter(|(_, tag)| tag.results.len != 0)
                .collect();
            payload.write_uleb128_u64(resumable.len() as u64);
            for (index, tag) in resumable {
                payload.write_uleb128_u64(index as u64);
                let contracts = self.tag_result_contracts(tag)?;
                payload.write_uleb128_u64(contracts.len() as u64);
                for &t in contracts {
                    payload.write_uleb128_u32(t.0);
                }
            }
            write_section(&mut w, SectionTag::TagResults, payload.as_slice());
        }

        // protected region section (optional; functions without protection are omitted)
        if self
            .functions
            .iter()
            .any(|f| f.regions.len != 0 || f.region_runs.len != 0)
        {
            let mut payload = Writer::new();
            let protected: Vec<_> = self
                .functions
                .iter()
                .enumerate()
                .filter(|(_, f)| f.regions.len != 0 || f.region_runs.len != 0)
                .collect();
            payload.write_uleb128_u64(protected.len() as u64);
            for (func, f) in protected {
                payload.write_uleb128_u64(func as u64);
                let regions = f.regions(self)?;
                payload.write_uleb128_u64(regions.len() as u64);
                for region in regions {
                    let parent = match region.parent {
                        None => 0,
                        Some(id) => {
                            id.0.checked_add(1)
                                .ok_or(crate::format::EncodeError::RegionParent)?
                        }
                    };
                    payload.write_uleb128_u32(parent);
                    let clauses = self.region_clauses(region)?;
                    payload.write_uleb128_u64(clauses.len() as u64);
                    for clause in clauses {
                        let kind = match *clause {
                            CatchClause::Tag { .. } => 0,
                            CatchClause::All { .. } => 1,
                            CatchClause::TagRef { .. } => 2,
                            CatchClause::AllRef { .. } => 3,
                            CatchClause::On { .. } => 4,
                        };
                        payload.write_u8(kind);
                        if let Some(tag) = clause.tag() {
                            payload.write_uleb128_u32(tag.0);
                        }
                        payload.write_uleb128_u32(clause.target().0);
                    }
                }
                let runs = f.region_runs(self)?;
                payload.write_uleb128_u64(runs.len() as u64);
                for run in runs {
                    payload.write_uleb128_u32(run.start_pc.0);
                    payload.write_uleb128_u32(run.end_pc.0);
                    payload.write_uleb128_u32(run.region.0);
                }
            }
            write_section(&mut w, SectionTag::Regions, payload.as_slice());
        }

        // tag import section (optional; omitted when every tag is defined by this program)
        if !self.tag_imports.is_empty() {
            let mut payload = Writer::new();
            payload.write_uleb128_u64(self.tag_imports.len() as u64);
            for tag in &self.tag_imports {
                payload.write_uleb128_u32(tag.0);
            }
            write_section(&mut w, SectionTag::TagImports, payload.as_slice());
        }

        // link section (optional; omitted when the program declares no links)
        if !self.links.is_empty() {
            let mut payload = Writer::new();
            payload.write_uleb128_u64(self.links.len() as u64);
            for link in &self.links {
                payload.write_uleb128_u32(link.name.index());
                payload.write_uleb128_u32(link.call_sig.0);
                payload.write_uleb128_u64(link.target.map_or(0, |f| u64::from(f.0) + 1));
            }
            write_section(&mut w, SectionTag::Links, payload.as_slice());
        }

        // link guard section (optional; omitted when no link is guarded)
        if self.links.iter().any(|link| link.guard.is_some()) {
            let mut payload = Writer::new();
            let guarded = self
                .links
                .iter()
                .enumerate()
                .filter_map(|(index, link)| Some((index, link.guard?)));
            payload.write_uleb128_u64(guarded.clone().count() as u64);
            for (index, guard) in guarded {
                payload
                    .write_uleb128_u32(u32::try_from(index).map_err(|_| DecodeError::OutOfBounds)?);
                payload.write_uleb128_u32(guard.key_count);
                payload.write_uleb128_u32(guard.fallback.0);
            }
            write_section(&mut w, SectionTag::LinkGuards, payload.as_slice());
        }

        if self.entry.is_some() || !self.exports.is_empty() {
            let mut payload = Writer::new();
            payload.write_u8(u8::from(self.entry.is_some()));
            if let Some(entry) = self.entry {
                payload.write_uleb128_u32(entry.0);
            }
            write_index(&mut payload, &self.exports, |id| id.0);
            write_section(&mut w, SectionTag::Exports, payload.as_slice());
        }

        if !self.data.is_empty() {
            let mut payload = Writer::new();
            write_index(&mut payload, &self.data, |id| id.0);
            write_section(&mut w, SectionTag::Data, payload.as_slice());
        }

        if self.module_name.is_some()
            || !self.function_names.is_empty()
            || !self.labels.is_empty()
            || !self.global_names.is_empty()
        {
            let mut payload = Writer::new();

            match self.module_name {
                None => payload.write_u8(0),
                Some(name) => {
                    payload.write_u8(1);
                    payload.write_uleb128_u32(name.index());
                }
            }

            let mut function_names = self.function_names.clone();
            function_names.sort_by(|a, b| {
                a.func
                    .cmp(&b.func)
                    .then_with(|| a.name.index().cmp(&b.name.index()))
            });
            payload.write_uleb128_u64(function_names.len() as u64);
            for e in &function_names {
                payload.write_uleb128_u32(e.func.0);
                payload.write_uleb128_u32(e.name.index());
            }

            let mut labels = self.labels.clone();
            labels.sort_by(|a, b| {
                a.func
                    .cmp(&b.func)
                    .then_with(|| a.pc.cmp(&b.pc))
                    .then_with(|| a.name.index().cmp(&b.name.index()))
            });
            payload.write_uleb128_u64(labels.len() as u64);
            for e in &labels {
                payload.write_uleb128_u32(e.func.0);
                payload.write_uleb128_u32(e.pc.0);
                payload.write_uleb128_u32(e.name.index());
            }

            payload.write_uleb128_u64(self.global_names.len() as u64);
            for (&index, name) in &self.global_names {
                payload.write_uleb128_u32(index);
                payload.write_uleb128_u32(name.index());
            }
            write_section(&mut w, SectionTag::Names, payload.as_slice());
        }

        Ok(w.into_vec())
    }

    /// Decodes a draft v1 container-format program from `bytes`.
    pub fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
        Self::decode_with_limits(bytes, DecodeLimits::default())
    }

    /// Decodes with explicit input and collection budgets. Limits are inclusive.
    /// Use finite limits for external artifacts and configure verification separately.
    pub fn decode_with_limits(bytes: &[u8], limits: DecodeLimits) -> Result<Self, DecodeError> {
        check_count(bytes.len(), limits.max_bytes, Resource::EncodedBytes)?;
        let mut r = Reader::new(bytes);
        let magic = r.read_bytes(MAGIC.len())?;
        if magic != MAGIC {
            return Err(DecodeError::BadMagic);
        }

        let major = r.read_u16_le()?;
        let minor = r.read_u16_le()?;
        if major != VERSION_MAJOR {
            return Err(DecodeError::UnsupportedVersion { major, minor });
        }
        if minor != VERSION_MINOR {
            return Err(DecodeError::UnsupportedVersion { major, minor });
        }

        decode_current(bytes, r, &mut DecodeBudget { limits, entries: 0 })
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum SectionTag {
    Symbols = 1,
    ConstPool = 2,
    Types = 3,
    FunctionTable = 4,
    BytecodeBlobs = 5,
    SpanTables = 6,
    FunctionSigs = 7,
    HostSigs = 8,
    Names = 9,
    CallSigs = 10,
    Contracts = 12,
    Tags = 13,
    Regions = 14,
    TagImports = 15,
    TagResults = 16,
    Links = 17,
    LinkGuards = 18,
    Exports = 19,
    Data = 20,
}

impl SectionTag {
    fn from_u8_opt(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Symbols),
            2 => Some(Self::ConstPool),
            3 => Some(Self::Types),
            4 => Some(Self::FunctionTable),
            5 => Some(Self::BytecodeBlobs),
            6 => Some(Self::SpanTables),
            7 => Some(Self::FunctionSigs),
            8 => Some(Self::HostSigs),
            9 => Some(Self::Names),
            10 => Some(Self::CallSigs),
            12 => Some(Self::Contracts),
            13 => Some(Self::Tags),
            14 => Some(Self::Regions),
            15 => Some(Self::TagImports),
            16 => Some(Self::TagResults),
            17 => Some(Self::Links),
            18 => Some(Self::LinkGuards),
            19 => Some(Self::Exports),
            20 => Some(Self::Data),
            _ => None,
        }
    }
}

fn write_section(w: &mut Writer, tag: SectionTag, payload: &[u8]) {
    w.write_u8(tag as u8);
    w.write_uleb128_u64(payload.len() as u64);
    w.write_bytes(payload);
}

#[derive(Clone, Debug, Default)]
struct NamesDef {
    global_names: BTreeMap<u32, SymbolId>,
    module_name: Option<SymbolId>,
    function_names: Vec<FunctionNameEntry>,
    labels: Vec<LabelNameEntry>,
}

fn decode_names(payload: &[u8], budget: &mut DecodeBudget) -> Result<NamesDef, DecodeError> {
    let mut r = Reader::new(payload);
    let has_module_name = r.read_u8()?;
    let module_name = if has_module_name == 0 {
        None
    } else if has_module_name == 1 {
        Some(SymbolId(r.read_uleb128_u32_nz()?))
    } else {
        return Err(DecodeError::OutOfBounds);
    };

    let n_funcs = budget.count(&mut r)?;
    let mut function_names = Vec::with_capacity(n_funcs);
    for _ in 0..n_funcs {
        let func = r.read_uleb128_u32()?;
        let name = r.read_uleb128_u32_nz()?;
        function_names.push(FunctionNameEntry {
            func: FuncId(func),
            name: SymbolId(name),
        });
    }

    let n_labels = budget.count(&mut r)?;
    let mut labels = Vec::with_capacity(n_labels);
    for _ in 0..n_labels {
        let func = r.read_uleb128_u32()?;
        let pc = r.read_uleb128_u32()?;
        let name = r.read_uleb128_u32_nz()?;
        labels.push(LabelNameEntry {
            func: FuncId(func),
            pc: Pc(pc),
            name: SymbolId(name),
        });
    }

    let mut global_names = BTreeMap::new();
    for _ in 0..budget.count(&mut r)? {
        let index = r.read_uleb128_u32()?;
        if index >= crate::verifier::MAX_GLOBALS
            || global_names
                .last_key_value()
                .is_some_and(|(&prior, _)| prior >= index)
        {
            return Err(DecodeError::OutOfBounds);
        }
        global_names.insert(index, SymbolId(r.read_uleb128_u32_nz()?));
    }
    if r.remaining() != 0 {
        return Err(DecodeError::OutOfBounds);
    }

    Ok(NamesDef {
        global_names,
        module_name,
        function_names,
        labels,
    })
}

fn decode_symbols(
    payload: &[u8],
    budget: &mut DecodeBudget,
) -> Result<(Vec<SymbolEntry>, String), DecodeError> {
    let mut r = Reader::new(payload);
    let n = budget.count(&mut r)?;
    let mut symbols: Vec<SymbolEntry> = Vec::with_capacity(n);
    let mut symbol_data: String = String::new();
    for _ in 0..n {
        let len = read_usize(&mut r)?;
        let s = r.read_str(len)?;
        let offset = u32::try_from(symbol_data.len()).map_err(|_| DecodeError::OutOfBounds)?;
        let len = u32::try_from(s.len()).map_err(|_| DecodeError::OutOfBounds)?;
        symbol_data.push_str(s);
        symbols.push(SymbolEntry {
            bytes: ByteRange { offset, len },
        });
    }
    // Symbol index 0 is reserved so `SymbolId` can be non-zero. We encode it as an empty string so
    // it cannot accidentally collide with a real symbol.
    if symbols.is_empty() || symbols[0].bytes.len != 0 {
        return Err(DecodeError::OutOfBounds);
    }
    Ok((symbols, symbol_data))
}

fn decode_current(
    bytes: &[u8],
    mut r: Reader<'_>,
    budget: &mut DecodeBudget,
) -> Result<Module, DecodeError> {
    let mut symbols: Vec<SymbolEntry> = Vec::new();
    let mut symbol_data: String = String::new();
    let mut const_pool: Vec<ConstEntry> = Vec::new();
    let mut const_bytes_data: Vec<u8> = Vec::new();
    let mut const_str_data: String = String::new();
    let mut call_sig_defs: Vec<DecodedCallSig> = Vec::new();
    let mut tag_defs: Vec<DecodedTag> = Vec::new();
    let mut region_defs: Vec<DecodedProtection> = Vec::new();
    let mut host_sig_defs: Vec<(SymbolId, SigHash, Vec<ValueType>, Vec<ValueType>)> = Vec::new();
    let mut types: TypeTableDef = TypeTableDef::default();
    let mut function_table: Vec<FunctionTableEntry<'_>> = Vec::new();
    let mut function_sig_defs: Vec<DecodedFunctionSig> = Vec::new();
    let mut contract_table: Option<(ContractTable, Vec<ContractId>)> = None;
    let mut bytecode_data = Vec::new();
    let mut bytecode_ranges = Vec::new();
    let mut spans = Vec::new();
    let mut span_ranges = Vec::new();
    let mut names: NamesDef = NamesDef::default();

    let mut saw_symbols = false;
    let mut saw_const_pool = false;
    let mut saw_call_sigs = false;
    let mut saw_tags = false;
    let mut saw_regions = false;
    let mut tag_imports: Option<Vec<TagId>> = None;
    let mut tag_results: Option<Vec<DecodedTagResults>> = None;
    let mut data = None;
    let mut exports = None;
    let mut entry = None;
    let mut links: Option<Vec<LinkEntry>> = None;
    let mut link_guards: Option<Vec<(usize, LinkGuardEntry)>> = None;
    let mut saw_host_sigs = false;
    let mut saw_types = false;
    let mut saw_function_table = false;
    let mut saw_function_sigs = false;
    let mut saw_bytecode_blobs = false;
    let mut saw_span_tables = false;
    let mut saw_names = false;

    while r.offset() < bytes.len() {
        let tag = SectionTag::from_u8_opt(r.read_u8()?);
        let len = read_usize(&mut r)?;
        let payload = r.read_bytes(len)?;
        match tag {
            Some(SectionTag::Symbols) => {
                if saw_symbols {
                    return Err(DecodeError::DuplicateSection);
                }
                saw_symbols = true;
                (symbols, symbol_data) = decode_symbols(payload, budget)?;
            }
            Some(SectionTag::ConstPool) => {
                if saw_const_pool {
                    return Err(DecodeError::DuplicateSection);
                }
                saw_const_pool = true;
                const_pool =
                    decode_const_pool(payload, budget, &mut const_bytes_data, &mut const_str_data)?;
            }
            Some(SectionTag::Types) => {
                if saw_types {
                    return Err(DecodeError::DuplicateSection);
                }
                saw_types = true;
                types = decode_types(payload, budget)?;
            }
            Some(SectionTag::FunctionSigs) => {
                if saw_function_sigs {
                    return Err(DecodeError::DuplicateSection);
                }
                saw_function_sigs = true;
                function_sig_defs = decode_function_sigs(payload, budget)?;
            }
            Some(SectionTag::FunctionTable) => {
                if saw_function_table {
                    return Err(DecodeError::DuplicateSection);
                }
                saw_function_table = true;
                function_table = decode_function_table(payload, budget)?;
            }
            Some(SectionTag::BytecodeBlobs) => {
                if saw_bytecode_blobs {
                    return Err(DecodeError::DuplicateSection);
                }
                saw_bytecode_blobs = true;
                (bytecode_data, bytecode_ranges) = decode_bytecode_blobs(payload, budget)?;
            }
            Some(SectionTag::SpanTables) => {
                if saw_span_tables {
                    return Err(DecodeError::DuplicateSection);
                }
                saw_span_tables = true;
                (spans, span_ranges) = decode_span_tables(payload, budget)?;
            }
            Some(SectionTag::HostSigs) => {
                if saw_host_sigs {
                    return Err(DecodeError::DuplicateSection);
                }
                saw_host_sigs = true;
                host_sig_defs = decode_host_sigs(payload, budget)?;
            }
            Some(SectionTag::CallSigs) => {
                if saw_call_sigs {
                    return Err(DecodeError::DuplicateSection);
                }
                saw_call_sigs = true;
                call_sig_defs = decode_call_sigs(payload, budget)?;
            }
            Some(SectionTag::Tags) => {
                if saw_tags {
                    return Err(DecodeError::DuplicateSection);
                }
                saw_tags = true;
                tag_defs = decode_tags(payload, budget)?;
            }
            Some(SectionTag::TagImports) => {
                if tag_imports.is_some() {
                    return Err(DecodeError::DuplicateSection);
                }
                tag_imports = Some(decode_tag_imports(payload, budget)?);
            }
            Some(SectionTag::TagResults) => {
                if tag_results.is_some() {
                    return Err(DecodeError::DuplicateSection);
                }
                tag_results = Some(decode_tag_results(payload, budget)?);
            }
            Some(SectionTag::Data) => {
                if data.is_some() {
                    return Err(DecodeError::DuplicateSection);
                }
                let index = read_index(budget, Reader::new(payload), ConstId)?;
                if index.is_empty() {
                    return Err(DecodeError::OutOfBounds);
                }
                data = Some(index);
            }
            Some(SectionTag::Exports) => {
                if exports.is_some() {
                    return Err(DecodeError::DuplicateSection);
                }
                let mut reader = Reader::new(payload);
                entry = match reader.read_u8()? {
                    0 => None,
                    1 => Some(FuncId(reader.read_uleb128_u32()?)),
                    _ => return Err(DecodeError::OutOfBounds),
                };
                let index = read_index(budget, reader, FuncId)?;
                if entry.is_none() && index.is_empty() {
                    return Err(DecodeError::OutOfBounds);
                }
                exports = Some(index);
            }
            Some(SectionTag::Links) => {
                if links.is_some() {
                    return Err(DecodeError::DuplicateSection);
                }
                links = Some(decode_links(payload, budget)?);
            }
            Some(SectionTag::LinkGuards) => {
                if link_guards.is_some() {
                    return Err(DecodeError::DuplicateSection);
                }
                link_guards = Some(decode_link_guards(payload, budget)?);
            }
            Some(SectionTag::Regions) => {
                if saw_regions {
                    return Err(DecodeError::DuplicateSection);
                }
                saw_regions = true;
                region_defs = decode_regions(payload, budget)?;
            }
            Some(SectionTag::Contracts) => {
                if contract_table.is_some() {
                    return Err(DecodeError::DuplicateSection);
                }
                contract_table = Some(decode_contracts(payload, budget)?);
            }
            Some(SectionTag::Names) => {
                if saw_names {
                    return Err(DecodeError::DuplicateSection);
                }
                saw_names = true;
                names = decode_names(payload, budget)?;
            }
            None => {
                // Forward-compat: skip unknown section tags.
            }
        }
    }

    if !saw_symbols {
        return Err(DecodeError::MissingSection {
            tag: SectionTag::Symbols as u8,
        });
    }
    if !saw_const_pool {
        return Err(DecodeError::MissingSection {
            tag: SectionTag::ConstPool as u8,
        });
    }
    if !saw_types {
        return Err(DecodeError::MissingSection {
            tag: SectionTag::Types as u8,
        });
    }
    if !saw_function_sigs {
        return Err(DecodeError::MissingSection {
            tag: SectionTag::FunctionSigs as u8,
        });
    }
    if !saw_function_table {
        return Err(DecodeError::MissingSection {
            tag: SectionTag::FunctionTable as u8,
        });
    }
    if !saw_bytecode_blobs {
        return Err(DecodeError::MissingSection {
            tag: SectionTag::BytecodeBlobs as u8,
        });
    }
    if !saw_span_tables {
        return Err(DecodeError::MissingSection {
            tag: SectionTag::SpanTables as u8,
        });
    }
    if !saw_host_sigs {
        return Err(DecodeError::MissingSection {
            tag: SectionTag::HostSigs as u8,
        });
    }

    let (contracts, contract_remap) = contract_table.ok_or(DecodeError::MissingSection {
        tag: SectionTag::Contracts as u8,
    })?;
    let mut contract_ids = Vec::new();

    // Pack value types in builder order — host sigs, then functions, then call
    // sigs (appended after the function loop) — so `decode(p.encode()) == p`
    // holds for builder-produced programs. See `ModuleBuilder::build`.
    let mut value_types: Vec<ValueType> = Vec::new();
    let mut value_name_ids: Vec<Option<SymbolId>> = Vec::new();
    let mut host_sigs: Vec<HostSigEntry> = Vec::with_capacity(host_sig_defs.len());
    for (symbol, sig_hash, args, rets) in host_sig_defs {
        let args_off = u32::try_from(value_types.len()).map_err(|_| DecodeError::OutOfBounds)?;
        value_types.extend_from_slice(&args);
        let args_len = u32::try_from(args.len()).map_err(|_| DecodeError::OutOfBounds)?;
        let rets_off = u32::try_from(value_types.len()).map_err(|_| DecodeError::OutOfBounds)?;
        value_types.extend_from_slice(&rets);
        let rets_len = u32::try_from(rets.len()).map_err(|_| DecodeError::OutOfBounds)?;
        host_sigs.push(HostSigEntry {
            symbol,
            sig_hash,
            args: ByteRange {
                offset: args_off,
                len: args_len,
            },
            rets: ByteRange {
                offset: rets_off,
                len: rets_len,
            },
        });
    }

    let mut functions = Vec::with_capacity(function_table.len());
    if function_sig_defs.len() != function_table.len() {
        return Err(DecodeError::OutOfBounds);
    }
    for (entry, (arg_types, ret_types, arg_names, ret_names)) in
        function_table.iter().zip(function_sig_defs)
    {
        let bc = *bytecode_ranges
            .get(usize::try_from(entry.bytecode_index).map_err(|_| DecodeError::OutOfBounds)?)
            .ok_or(DecodeError::OutOfBounds)?;
        let sp = *span_ranges
            .get(usize::try_from(entry.span_index).map_err(|_| DecodeError::OutOfBounds)?)
            .ok_or(DecodeError::OutOfBounds)?;

        let arg_off = u32::try_from(contract_ids.len()).map_err(|_| DecodeError::OutOfBounds)?;
        for id in &arg_types {
            contract_ids.push(
                *contract_remap
                    .get(id.0 as usize)
                    .ok_or(DecodeError::OutOfBounds)?,
            );
        }
        let arg_len = u32::try_from(arg_types.len()).map_err(|_| DecodeError::OutOfBounds)?;
        let ret_off = u32::try_from(contract_ids.len()).map_err(|_| DecodeError::OutOfBounds)?;
        for id in &ret_types {
            contract_ids.push(
                *contract_remap
                    .get(id.0 as usize)
                    .ok_or(DecodeError::OutOfBounds)?,
            );
        }
        let ret_len = u32::try_from(ret_types.len()).map_err(|_| DecodeError::OutOfBounds)?;

        let arg_name_range = if arg_names.is_empty() {
            ByteRange { offset: 0, len: 0 }
        } else {
            if arg_names.len() != arg_types.len() {
                return Err(DecodeError::OutOfBounds);
            }
            let offset =
                u32::try_from(value_name_ids.len()).map_err(|_| DecodeError::OutOfBounds)?;
            value_name_ids.extend_from_slice(&arg_names);
            let len = u32::try_from(arg_names.len()).map_err(|_| DecodeError::OutOfBounds)?;
            ByteRange { offset, len }
        };

        let ret_name_range = if ret_names.is_empty() {
            ByteRange { offset: 0, len: 0 }
        } else {
            if ret_names.len() != ret_types.len() {
                return Err(DecodeError::OutOfBounds);
            }
            let offset =
                u32::try_from(value_name_ids.len()).map_err(|_| DecodeError::OutOfBounds)?;
            value_name_ids.extend_from_slice(&ret_names);
            let len = u32::try_from(ret_names.len()).map_err(|_| DecodeError::OutOfBounds)?;
            ByteRange { offset, len }
        };

        functions.push(Function {
            arg_count: entry.arg_count,
            ret_count: entry.ret_count,
            reg_count: entry.reg_count,
            register_types: ByteRange { offset: 0, len: 0 },
            bytecode: bc,
            spans: sp,
            arg_types: ByteRange {
                offset: arg_off,
                len: arg_len,
            },
            ret_types: ByteRange {
                offset: ret_off,
                len: ret_len,
            },
            arg_name_ids: arg_name_range,
            ret_name_ids: ret_name_range,
            regions: ByteRange { offset: 0, len: 0 },
            region_runs: ByteRange { offset: 0, len: 0 },
        });
    }

    // Counts have already been bounded by their encoded payloads while scanning the table.
    let register_count = function_table
        .iter()
        .try_fold(0_usize, |count, function| {
            count
                .checked_add(function.reg_count as usize)
                .filter(|&total| u32::try_from(total).is_ok())
        })
        .ok_or(DecodeError::OutOfBounds)?;
    let mut register_type_ids = Vec::with_capacity(register_count);
    let mut interner = TypeInterner::new(&value_types);
    for (function, entry) in functions.iter_mut().zip(&function_table) {
        function.register_types.offset =
            u32::try_from(register_type_ids.len()).map_err(|_| DecodeError::OutOfBounds)?;
        function.register_types.len = entry.reg_count;
        let mut reader = Reader::new(entry.register_types);
        for _ in 0..entry.reg_count {
            let ty = decode_value_type(&mut reader)?;
            register_type_ids.push(interner.intern(&mut value_types, ty)?);
        }
    }

    // Call sigs packed last, matching the builder (see the note above).
    let mut call_sigs: Vec<CallSigEntry> = Vec::with_capacity(call_sig_defs.len());
    for (args, rets) in call_sig_defs {
        let args_off = u32::try_from(contract_ids.len()).map_err(|_| DecodeError::OutOfBounds)?;
        for id in &args {
            contract_ids.push(
                *contract_remap
                    .get(id.0 as usize)
                    .ok_or(DecodeError::OutOfBounds)?,
            );
        }
        let args_len = u32::try_from(args.len()).map_err(|_| DecodeError::OutOfBounds)?;
        let rets_off = u32::try_from(contract_ids.len()).map_err(|_| DecodeError::OutOfBounds)?;
        for id in &rets {
            contract_ids.push(
                *contract_remap
                    .get(id.0 as usize)
                    .ok_or(DecodeError::OutOfBounds)?,
            );
        }
        let rets_len = u32::try_from(rets.len()).map_err(|_| DecodeError::OutOfBounds)?;
        call_sigs.push(CallSigEntry {
            args: ByteRange {
                offset: args_off,
                len: args_len,
            },
            rets: ByteRange {
                offset: rets_off,
                len: rets_len,
            },
        });
    }

    // Tags are packed after call sigs, matching the builder.
    // Each tag's result contracts follow its payload contracts.
    let mut tag_results = tag_results.unwrap_or_default().into_iter().peekable();
    let mut tags: Vec<TagEntry> = Vec::with_capacity(tag_defs.len());
    for (index, (name, payload)) in tag_defs.into_iter().enumerate() {
        if symbols.get(name.index() as usize).is_none() {
            return Err(DecodeError::OutOfBounds);
        }
        let results = tag_results
            .next_if(|(tag, _)| tag.0 as usize == index)
            .map(|(_, results)| results)
            .unwrap_or_default();
        let mut pack = |ids: &[ContractId]| -> Result<ByteRange, DecodeError> {
            let offset = u32::try_from(contract_ids.len()).map_err(|_| DecodeError::OutOfBounds)?;
            for id in ids {
                contract_ids.push(
                    *contract_remap
                        .get(id.0 as usize)
                        .ok_or(DecodeError::OutOfBounds)?,
                );
            }
            let len = u32::try_from(ids.len()).map_err(|_| DecodeError::OutOfBounds)?;
            Ok(ByteRange { offset, len })
        };
        let payload = pack(&payload)?;
        let results = pack(&results)?;
        tags.push(TagEntry {
            name,
            payload,
            results,
        });
    }
    if tag_results.next().is_some() {
        // A result entry names a tag the program does not declare.
        return Err(DecodeError::OutOfBounds);
    }

    let mut regions = Vec::new();
    let mut catch_clauses = Vec::new();
    let mut region_runs = Vec::new();
    let mut previous: Option<u32> = None;
    for (func, defs, runs) in region_defs {
        if previous.is_some_and(|previous| func <= previous) {
            return Err(DecodeError::OutOfBounds);
        }
        previous = Some(func);
        let function = functions
            .get_mut(func as usize)
            .ok_or(DecodeError::OutOfBounds)?;
        if !defs.is_empty() {
            function.regions = ByteRange {
                offset: u32::try_from(regions.len()).map_err(|_| DecodeError::OutOfBounds)?,
                len: u32::try_from(defs.len()).map_err(|_| DecodeError::OutOfBounds)?,
            };
            for def in defs {
                let offset =
                    u32::try_from(catch_clauses.len()).map_err(|_| DecodeError::OutOfBounds)?;
                let len = u32::try_from(def.clauses.len()).map_err(|_| DecodeError::OutOfBounds)?;
                catch_clauses.extend(def.clauses);
                regions.push(RegionEntry {
                    parent: def.parent,
                    clauses: ByteRange { offset, len },
                });
            }
        }
        if !runs.is_empty() {
            function.region_runs = ByteRange {
                offset: u32::try_from(region_runs.len()).map_err(|_| DecodeError::OutOfBounds)?,
                len: u32::try_from(runs.len()).map_err(|_| DecodeError::OutOfBounds)?,
            };
            region_runs.extend(runs);
        }
    }

    // Validate optional name metadata.
    if let Some(name) = names.module_name
        && symbols.get(name.index() as usize).is_none()
    {
        return Err(DecodeError::OutOfBounds);
    }
    if names
        .global_names
        .values()
        .any(|name| name.index() as usize >= symbols.len())
    {
        return Err(DecodeError::OutOfBounds);
    }
    for e in &names.function_names {
        if usize::try_from(e.func.0)
            .ok()
            .and_then(|i| functions.get(i))
            .is_none()
        {
            return Err(DecodeError::OutOfBounds);
        }
        if symbols.get(e.name.index() as usize).is_none() {
            return Err(DecodeError::OutOfBounds);
        }
    }
    for e in &names.labels {
        let Some(func) = usize::try_from(e.func.0)
            .ok()
            .and_then(|i| functions.get(i))
        else {
            return Err(DecodeError::OutOfBounds);
        };
        if e.pc > Pc(func.bytecode.len) {
            return Err(DecodeError::OutOfBounds);
        }
        if symbols.get(e.name.index() as usize).is_none() {
            return Err(DecodeError::OutOfBounds);
        }
    }

    for f in &functions {
        for range in [f.arg_name_ids, f.ret_name_ids] {
            if range.len == 0 {
                continue;
            }
            let start = range.offset as usize;
            let end = range.end()? as usize;
            let slice = value_name_ids
                .get(start..end)
                .ok_or(DecodeError::OutOfBounds)?;
            for &v in slice {
                let Some(v) = v else {
                    continue;
                };
                let sym_ix = usize::try_from(v.index()).map_err(|_| DecodeError::OutOfBounds)?;
                if symbols.get(sym_ix).is_none() {
                    return Err(DecodeError::OutOfBounds);
                }
            }
        }
    }

    let mut links = links.unwrap_or_default();
    for (index, guard) in link_guards.unwrap_or_default() {
        links.get_mut(index).ok_or(DecodeError::OutOfBounds)?.guard = Some(guard);
    }

    Ok(Module {
        symbols,
        symbol_data,
        const_pool,
        const_bytes_data,
        const_str_data,
        call_sigs,
        tags,
        tag_imports: tag_imports.unwrap_or_default(),
        links,
        regions,
        catch_clauses,
        region_runs,
        host_sigs,
        contracts,
        contract_ids,
        types: TypeTable::pack(types),
        value_types,
        register_type_ids,
        value_name_ids,
        bytecode_data,
        spans,
        functions,
        entry,
        exports: exports.unwrap_or_default(),
        data: data.unwrap_or_default(),
        global_names: names.global_names,
        module_name: names.module_name,
        function_names: names.function_names,
        labels: names.labels,
    })
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(u8)]
enum ConstTag {
    Unit = 0,
    Bool = 1,
    I64 = 2,
    U64 = 3,
    F64 = 4,
    Decimal = 5,
    Bytes = 6,
    Str = 7,
}

impl ConstTag {
    fn from_u8(v: u8) -> Result<Self, DecodeError> {
        match v {
            0 => Ok(Self::Unit),
            1 => Ok(Self::Bool),
            2 => Ok(Self::I64),
            3 => Ok(Self::U64),
            4 => Ok(Self::F64),
            5 => Ok(Self::Decimal),
            6 => Ok(Self::Bytes),
            7 => Ok(Self::Str),
            _ => Err(DecodeError::OutOfBounds),
        }
    }
}

fn packed_decimal(bytes: &[u8], range: ByteRange) -> Result<Decimal, DecodeError> {
    let end = range.end()? as usize;
    let bytes = bytes
        .get(range.offset as usize..end)
        .ok_or(DecodeError::OutOfBounds)?;
    Decimal::from_packed(bytes).ok_or(DecodeError::OutOfBounds)
}

fn encode_const(
    w: &mut Writer,
    c: &ConstEntry,
    const_bytes: &[u8],
    const_str: &str,
) -> Result<(), DecodeError> {
    match c {
        ConstEntry::Unit => w.write_u8(ConstTag::Unit as u8),
        ConstEntry::Bool(v) => {
            w.write_u8(ConstTag::Bool as u8);
            w.write_u8(u8::from(*v));
        }
        ConstEntry::I64(v) => {
            w.write_u8(ConstTag::I64 as u8);
            w.write_sleb128_i64(*v);
        }
        ConstEntry::U64(v) => {
            w.write_u8(ConstTag::U64 as u8);
            w.write_uleb128_u64(*v);
        }
        ConstEntry::F64(bits) => {
            w.write_u8(ConstTag::F64 as u8);
            w.write_u64_le(*bits);
        }
        ConstEntry::Decimal(range) => {
            let value = packed_decimal(const_bytes, *range)?;
            w.write_u8(ConstTag::Decimal as u8);
            w.write_sleb128_i128(value.mantissa());
            w.write_u8(value.scale());
        }
        ConstEntry::Bytes(r) => {
            w.write_u8(ConstTag::Bytes as u8);
            let start = r.offset as usize;
            let end = r.end()? as usize;
            let b = const_bytes
                .get(start..end)
                .ok_or(DecodeError::OutOfBounds)?;
            w.write_uleb128_u64(b.len() as u64);
            w.write_bytes(b);
        }
        ConstEntry::Str(r) => {
            w.write_u8(ConstTag::Str as u8);
            let start = r.offset as usize;
            let end = r.end()? as usize;
            let b = const_str.get(start..end).ok_or(DecodeError::InvalidUtf8)?;
            w.write_uleb128_u64(b.len() as u64);
            w.write_bytes(b.as_bytes());
        }
    }
    Ok(())
}

fn decode_const_pool(
    payload: &[u8],
    budget: &mut DecodeBudget,
    const_bytes: &mut Vec<u8>,
    const_str: &mut String,
) -> Result<Vec<ConstEntry>, DecodeError> {
    let mut r = Reader::new(payload);
    let n = budget.count(&mut r)?;
    check_count(n, budget.limits.max_constants, Resource::Constants)?;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let tag = ConstTag::from_u8(r.read_u8()?)?;
        let c = match tag {
            ConstTag::Unit => ConstEntry::Unit,
            ConstTag::Bool => ConstEntry::Bool(r.read_u8()? != 0),
            ConstTag::I64 => ConstEntry::I64(r.read_sleb128_i64()?),
            ConstTag::U64 => ConstEntry::U64(r.read_uleb128_u64()?),
            ConstTag::F64 => ConstEntry::F64(r.read_u64_le()?),
            ConstTag::Decimal => {
                let value = Decimal::new(r.read_sleb128_i128()?, r.read_u8()?);
                let offset =
                    u32::try_from(const_bytes.len()).map_err(|_| DecodeError::OutOfBounds)?;
                const_bytes.extend_from_slice(&value.packed());
                ConstEntry::Decimal(ByteRange { offset, len: 17 })
            }
            ConstTag::Bytes => {
                let len = read_usize(&mut r)?;
                let bytes = r.read_bytes(len)?;
                let offset =
                    u32::try_from(const_bytes.len()).map_err(|_| DecodeError::OutOfBounds)?;
                const_bytes.extend_from_slice(bytes);
                let len = u32::try_from(bytes.len()).map_err(|_| DecodeError::OutOfBounds)?;
                ConstEntry::Bytes(ByteRange { offset, len })
            }
            ConstTag::Str => {
                let len = read_usize(&mut r)?;
                let s = r.read_str(len)?;
                let offset =
                    u32::try_from(const_str.len()).map_err(|_| DecodeError::OutOfBounds)?;
                let len = u32::try_from(s.len()).map_err(|_| DecodeError::OutOfBounds)?;
                const_str.push_str(s);
                ConstEntry::Str(ByteRange { offset, len })
            }
        };
        out.push(c);
    }
    Ok(out)
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(u8)]
enum ValueTypeTag {
    Unit = 0,
    Bool = 1,
    I64 = 2,
    U64 = 3,
    F64 = 4,
    Decimal = 5,
    Bytes = 6,
    Str = 7,
    Obj = 8,
    Agg = 9,
    Func = 10,
    Closure = 11,
    Exn = 12,
    I32 = 13,
    U32 = 14,
    F32 = 15,
    Cont = 16,
}

impl ValueTypeTag {
    fn from_u8(v: u8) -> Result<Self, DecodeError> {
        match v {
            0 => Ok(Self::Unit),
            1 => Ok(Self::Bool),
            2 => Ok(Self::I64),
            3 => Ok(Self::U64),
            4 => Ok(Self::F64),
            5 => Ok(Self::Decimal),
            6 => Ok(Self::Bytes),
            7 => Ok(Self::Str),
            8 => Ok(Self::Obj),
            9 => Ok(Self::Agg),
            10 => Ok(Self::Func),
            11 => Ok(Self::Closure),
            12 => Ok(Self::Exn),
            13 => Ok(Self::I32),
            14 => Ok(Self::U32),
            15 => Ok(Self::F32),
            16 => Ok(Self::Cont),
            _ => Err(DecodeError::OutOfBounds),
        }
    }
}

// Temporary construction index. Frozen programs retain only IDs and the type pool.
struct TypeInterner {
    scalar: [Option<u32>; 17],
    objects: BTreeMap<u64, u32>,
}
impl TypeInterner {
    fn new(types: &[ValueType]) -> Self {
        let mut index = Self {
            scalar: [None; 17],
            objects: BTreeMap::new(),
        };
        for (id, &ty) in types.iter().enumerate() {
            let id = u32::try_from(id).unwrap_or(u32::MAX);
            match ty {
                ValueType::Obj(host) => {
                    index.objects.entry(host.0).or_insert(id);
                }
                _ => {
                    index.scalar[Self::tag(ty)].get_or_insert(id);
                }
            }
        }
        index
    }
    fn tag(ty: ValueType) -> usize {
        match ty {
            ValueType::Unit => 0,
            ValueType::Bool => 1,
            ValueType::I64 => 2,
            ValueType::U64 => 3,
            ValueType::F64 => 4,
            ValueType::Decimal => 5,
            ValueType::Bytes => 6,
            ValueType::Str => 7,
            ValueType::Obj(_) => 8,
            ValueType::Agg => 9,
            ValueType::Func => 10,
            ValueType::Closure => 11,
            ValueType::Exn => 12,
            ValueType::I32 => 13,
            ValueType::U32 => 14,
            ValueType::F32 => 15,
            ValueType::Cont => 16,
        }
    }
    fn intern(&mut self, types: &mut Vec<ValueType>, ty: ValueType) -> Result<u32, DecodeError> {
        let slot = match ty {
            ValueType::Obj(host) => self.objects.get(&host.0).copied(),
            _ => self.scalar[Self::tag(ty)],
        };
        if let Some(id) = slot {
            return Ok(id);
        }
        let id = u32::try_from(types.len()).map_err(|_| DecodeError::OutOfBounds)?;
        types.push(ty);
        match ty {
            ValueType::Obj(host) => {
                self.objects.insert(host.0, id);
            }
            _ => self.scalar[Self::tag(ty)] = Some(id),
        }
        Ok(id)
    }
}

fn encode_value_type(w: &mut Writer, t: ValueType) {
    write_value_type(w.bytes_mut(), t);
}

pub(crate) fn write_value_type(out: &mut Vec<u8>, t: ValueType) {
    let tag = match t {
        ValueType::Unit => ValueTypeTag::Unit,
        ValueType::Bool => ValueTypeTag::Bool,
        ValueType::I64 => ValueTypeTag::I64,
        ValueType::U64 => ValueTypeTag::U64,
        ValueType::F64 => ValueTypeTag::F64,
        ValueType::Decimal => ValueTypeTag::Decimal,
        ValueType::Bytes => ValueTypeTag::Bytes,
        ValueType::Str => ValueTypeTag::Str,
        ValueType::Obj(_) => ValueTypeTag::Obj,
        ValueType::Agg => ValueTypeTag::Agg,
        ValueType::Func => ValueTypeTag::Func,
        ValueType::Closure => ValueTypeTag::Closure,
        ValueType::Exn => ValueTypeTag::Exn,
        ValueType::I32 => ValueTypeTag::I32,
        ValueType::U32 => ValueTypeTag::U32,
        ValueType::F32 => ValueTypeTag::F32,
        ValueType::Cont => ValueTypeTag::Cont,
    };
    out.push(tag as u8);
    if let ValueType::Obj(host_type) = t {
        out.extend_from_slice(&host_type.0.to_le_bytes());
    }
}

pub(crate) fn decode_value_type(r: &mut Reader<'_>) -> Result<ValueType, DecodeError> {
    let tag = ValueTypeTag::from_u8(r.read_u8()?)?;
    Ok(match tag {
        ValueTypeTag::Unit => ValueType::Unit,
        ValueTypeTag::Bool => ValueType::Bool,
        ValueTypeTag::I64 => ValueType::I64,
        ValueTypeTag::U64 => ValueType::U64,
        ValueTypeTag::F64 => ValueType::F64,
        ValueTypeTag::Decimal => ValueType::Decimal,
        ValueTypeTag::Bytes => ValueType::Bytes,
        ValueTypeTag::Str => ValueType::Str,
        ValueTypeTag::Obj => ValueType::Obj(HostTypeId(r.read_u64_le()?)),
        ValueTypeTag::Agg => ValueType::Agg,
        ValueTypeTag::Func => ValueType::Func,
        ValueTypeTag::Closure => ValueType::Closure,
        ValueTypeTag::Exn => ValueType::Exn,
        ValueTypeTag::I32 => ValueType::I32,
        ValueTypeTag::U32 => ValueType::U32,
        ValueTypeTag::F32 => ValueType::F32,
        ValueTypeTag::Cont => ValueType::Cont,
    })
}

fn encode_types(w: &mut Writer, t: &TypeTable) -> Result<(), DecodeError> {
    w.write_uleb128_u64(t.field_name_ranges.len() as u64);
    for name in &t.field_name_ranges {
        let start = name.offset as usize;
        let end = name.end()? as usize;
        let b = t
            .name_data
            .get(start..end)
            .ok_or(DecodeError::OutOfBounds)?;
        w.write_uleb128_u64(b.len() as u64);
        w.write_bytes(b);
    }

    w.write_uleb128_u64(t.structs.len() as u64);
    for s in &t.structs {
        let field_count = s.field_name_ids.len as usize;
        w.write_uleb128_u64(field_count as u64);
        let names = t.struct_field_name_ids(s)?;

        let types = t.struct_field_types(s)?;
        if names.len() != types.len() {
            return Err(DecodeError::OutOfBounds);
        }
        for (name_id, ty) in names.iter().zip(types.iter()) {
            w.write_uleb128_u32(name_id.0);
            encode_value_type(w, *ty);
        }
    }
    w.write_uleb128_u64(t.array_elems.len() as u64);
    for ty in &t.array_elems {
        encode_value_type(w, *ty);
    }
    Ok(())
}

fn decode_types(payload: &[u8], budget: &mut DecodeBudget) -> Result<TypeTableDef, DecodeError> {
    let mut r = Reader::new(payload);
    let field_name_count = budget.count(&mut r)?;
    let mut interned_field_names = Vec::with_capacity(field_name_count);
    for _ in 0..field_name_count {
        let len = read_usize(&mut r)?;
        interned_field_names.push(String::from(r.read_str(len)?));
    }

    let struct_count = budget.count(&mut r)?;
    let mut structs = Vec::with_capacity(struct_count);
    for _ in 0..struct_count {
        let field_count = budget.count(&mut r)?;
        let mut field_names = Vec::with_capacity(field_count);
        let mut field_types = Vec::with_capacity(field_count);
        for _ in 0..field_count {
            let field_name_id = read_usize(&mut r)?;
            let field_name = interned_field_names
                .get(field_name_id)
                .ok_or(DecodeError::OutOfBounds)?;
            field_names.push(field_name.clone());
            field_types.push(decode_value_type(&mut r)?);
        }
        structs.push(StructTypeDef {
            field_names,
            field_types,
        });
    }
    let elem_count = budget.count(&mut r)?;
    let mut array_elems = Vec::with_capacity(elem_count);
    for _ in 0..elem_count {
        array_elems.push(decode_value_type(&mut r)?);
    }
    Ok(TypeTableDef {
        structs,
        array_elems,
    })
}

type DecodedFunctionSig = (
    Vec<ContractId>,
    Vec<ContractId>,
    Vec<Option<SymbolId>>,
    Vec<Option<SymbolId>>,
);
type DecodedHostSig = (SymbolId, SigHash, Vec<ValueType>, Vec<ValueType>);
type DecodedCallSig = (Vec<ContractId>, Vec<ContractId>);
type DecodedTag = (SymbolId, Vec<ContractId>);
type DecodedTagResults = (TagId, Vec<ContractId>);
type DecodedProtection = (u32, Vec<RegionDef>, Vec<RegionRun>);

fn decode_function_sigs(
    payload: &[u8],
    budget: &mut DecodeBudget,
) -> Result<Vec<DecodedFunctionSig>, DecodeError> {
    let mut r = Reader::new(payload);
    let n = budget.count(&mut r)?;
    check_count(n, budget.limits.max_functions, Resource::Functions)?;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let argc = budget.count(&mut r)?;
        let mut args = Vec::with_capacity(argc);
        for _ in 0..argc {
            args.push(ContractId(r.read_uleb128_u32()?));
        }
        let has_arg_names = r.read_u8()?;
        let arg_names = if has_arg_names == 0 {
            Vec::new()
        } else if has_arg_names == 1 {
            budget.charge(argc)?;
            if argc > r.remaining() {
                return Err(DecodeError::UnexpectedEof);
            }
            let mut names = Vec::with_capacity(argc);
            for _ in 0..argc {
                names.push(NonZeroU32::new(r.read_uleb128_u32()?).map(SymbolId));
            }
            names
        } else {
            return Err(DecodeError::OutOfBounds);
        };
        let retc = budget.count(&mut r)?;
        let mut rets = Vec::with_capacity(retc);
        for _ in 0..retc {
            rets.push(ContractId(r.read_uleb128_u32()?));
        }
        let has_ret_names = r.read_u8()?;
        let ret_names = if has_ret_names == 0 {
            Vec::new()
        } else if has_ret_names == 1 {
            budget.charge(retc)?;
            if retc > r.remaining() {
                return Err(DecodeError::UnexpectedEof);
            }
            let mut names = Vec::with_capacity(retc);
            for _ in 0..retc {
                names.push(NonZeroU32::new(r.read_uleb128_u32()?).map(SymbolId));
            }
            names
        } else {
            return Err(DecodeError::OutOfBounds);
        };
        out.push((args, rets, arg_names, ret_names));
    }
    Ok(out)
}

fn decode_host_sigs(
    payload: &[u8],
    budget: &mut DecodeBudget,
) -> Result<Vec<DecodedHostSig>, DecodeError> {
    let mut r = Reader::new(payload);
    let n = budget.count(&mut r)?;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let symbol = SymbolId(r.read_uleb128_u32_nz()?);
        let sig_hash = SigHash(r.read_u64_le()?);
        let argc = budget.count(&mut r)?;
        let mut args = Vec::with_capacity(argc);
        for _ in 0..argc {
            args.push(decode_value_type(&mut r)?);
        }
        let retc = budget.count(&mut r)?;
        let mut rets = Vec::with_capacity(retc);
        for _ in 0..retc {
            rets.push(decode_value_type(&mut r)?);
        }
        out.push((symbol, sig_hash, args, rets));
    }
    Ok(out)
}

fn decode_call_sigs(
    payload: &[u8],
    budget: &mut DecodeBudget,
) -> Result<Vec<DecodedCallSig>, DecodeError> {
    let mut r = Reader::new(payload);
    let n = budget.count(&mut r)?;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let argc = budget.count(&mut r)?;
        let mut args = Vec::with_capacity(argc);
        for _ in 0..argc {
            args.push(ContractId(r.read_uleb128_u32()?));
        }
        let retc = budget.count(&mut r)?;
        let mut rets = Vec::with_capacity(retc);
        for _ in 0..retc {
            rets.push(ContractId(r.read_uleb128_u32()?));
        }
        out.push((args, rets));
    }
    if r.remaining() != 0 {
        return Err(DecodeError::OutOfBounds);
    }
    Ok(out)
}

fn decode_tags(payload: &[u8], budget: &mut DecodeBudget) -> Result<Vec<DecodedTag>, DecodeError> {
    let mut r = Reader::new(payload);
    let n = budget.count(&mut r)?;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let name = SymbolId(r.read_uleb128_u32_nz()?);
        let count = budget.count(&mut r)?;
        let mut contracts = Vec::with_capacity(count);
        for _ in 0..count {
            contracts.push(ContractId(r.read_uleb128_u32()?));
        }
        out.push((name, contracts));
    }
    if r.remaining() != 0 {
        return Err(DecodeError::OutOfBounds);
    }
    Ok(out)
}

fn write_index<T>(w: &mut Writer, index: &BTreeMap<String, T>, id: impl Fn(&T) -> u32) {
    w.write_uleb128_u64(index.len() as u64);
    for (name, value) in index {
        w.write_uleb128_u64(name.len() as u64);
        w.write_bytes(name.as_bytes());
        w.write_uleb128_u32(id(value));
    }
}

fn read_index<T>(
    budget: &mut DecodeBudget,
    mut r: Reader<'_>,
    id: impl Fn(u32) -> T,
) -> Result<BTreeMap<String, T>, DecodeError> {
    let mut index: BTreeMap<String, T> = BTreeMap::new();
    for _ in 0..budget.count(&mut r)? {
        let len = read_usize(&mut r)?;
        let name = r.read_str(len)?;
        if name.is_empty()
            || index
                .last_key_value()
                .is_some_and(|(last, _)| last.as_str() >= name)
        {
            return Err(DecodeError::InvalidNameOrder);
        }
        index.insert(name.into(), id(r.read_uleb128_u32()?));
    }
    if r.remaining() != 0 {
        return Err(DecodeError::OutOfBounds);
    }
    Ok(index)
}

fn decode_links(payload: &[u8], budget: &mut DecodeBudget) -> Result<Vec<LinkEntry>, DecodeError> {
    let mut r = Reader::new(payload);
    let n = budget.count(&mut r)?;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let name = SymbolId(r.read_uleb128_u32_nz()?);
        let call_sig = CallSigId(r.read_uleb128_u32()?);
        let target = match r.read_uleb128_u64()? {
            0 => None,
            n => Some(FuncId(
                u32::try_from(n - 1).map_err(|_| DecodeError::OutOfBounds)?,
            )),
        };
        out.push(LinkEntry {
            name,
            call_sig,
            target,
            guard: None,
        });
    }
    if r.remaining() != 0 {
        return Err(DecodeError::OutOfBounds);
    }
    Ok(out)
}

/// Decodes guards by link index, in strictly increasing link order.
fn decode_link_guards(
    payload: &[u8],
    budget: &mut DecodeBudget,
) -> Result<Vec<(usize, LinkGuardEntry)>, DecodeError> {
    let mut r = Reader::new(payload);
    let n = budget.count(&mut r)?;
    let mut out: Vec<(usize, LinkGuardEntry)> = Vec::with_capacity(n);
    for _ in 0..n {
        let index = r.read_uleb128_u32()? as usize;
        if out.last().is_some_and(|&(last, _)| last >= index) {
            return Err(DecodeError::OutOfBounds);
        }
        let key_count = r.read_uleb128_u32()?;
        let fallback = FuncId(r.read_uleb128_u32()?);
        out.push((
            index,
            LinkGuardEntry {
                key_count,
                fallback,
            },
        ));
    }
    if r.remaining() != 0 {
        return Err(DecodeError::OutOfBounds);
    }
    Ok(out)
}

fn decode_tag_imports(
    payload: &[u8],
    budget: &mut DecodeBudget,
) -> Result<Vec<TagId>, DecodeError> {
    let mut r = Reader::new(payload);
    let n = budget.count(&mut r)?;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        out.push(TagId(r.read_uleb128_u32()?));
    }
    if r.remaining() != 0 {
        return Err(DecodeError::OutOfBounds);
    }
    Ok(out)
}

/// Decodes result contracts for strictly increasing tag IDs; tags absent here have none.
///
/// An entry with no results is rejected: the encoder omits such tags, so every program has one
/// encoding.
fn decode_tag_results(
    payload: &[u8],
    budget: &mut DecodeBudget,
) -> Result<Vec<DecodedTagResults>, DecodeError> {
    let mut r = Reader::new(payload);
    let n = budget.count(&mut r)?;
    let mut out: Vec<DecodedTagResults> = Vec::with_capacity(n);
    for _ in 0..n {
        let tag = TagId(r.read_uleb128_u32()?);
        if out.last().is_some_and(|(previous, _)| previous.0 >= tag.0) {
            return Err(DecodeError::OutOfBounds);
        }
        let count = budget.count(&mut r)?;
        if count == 0 {
            return Err(DecodeError::OutOfBounds);
        }
        let mut contracts = Vec::with_capacity(count);
        for _ in 0..count {
            contracts.push(ContractId(r.read_uleb128_u32()?));
        }
        out.push((tag, contracts));
    }
    if r.remaining() != 0 {
        return Err(DecodeError::OutOfBounds);
    }
    Ok(out)
}

fn decode_regions(
    payload: &[u8],
    budget: &mut DecodeBudget,
) -> Result<Vec<DecodedProtection>, DecodeError> {
    let mut r = Reader::new(payload);
    let n = budget.count(&mut r)?;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let func = r.read_uleb128_u32()?;
        let region_count = budget.count(&mut r)?;
        let mut regions = Vec::with_capacity(region_count);
        for _ in 0..region_count {
            let parent = r.read_uleb128_u32()?.checked_sub(1).map(RegionId);
            let clause_count = budget.count(&mut r)?;
            let mut clauses = Vec::with_capacity(clause_count);
            for _ in 0..clause_count {
                clauses.push(match r.read_u8()? {
                    0 => CatchClause::Tag {
                        tag: TagId(r.read_uleb128_u32()?),
                        target: Pc(r.read_uleb128_u32()?),
                    },
                    1 => CatchClause::All {
                        target: Pc(r.read_uleb128_u32()?),
                    },
                    2 => CatchClause::TagRef {
                        tag: TagId(r.read_uleb128_u32()?),
                        target: Pc(r.read_uleb128_u32()?),
                    },
                    3 => CatchClause::AllRef {
                        target: Pc(r.read_uleb128_u32()?),
                    },
                    4 => CatchClause::On {
                        tag: TagId(r.read_uleb128_u32()?),
                        target: Pc(r.read_uleb128_u32()?),
                    },
                    _ => return Err(DecodeError::OutOfBounds),
                });
            }
            regions.push(RegionDef { parent, clauses });
        }
        let run_count = budget.count(&mut r)?;
        let mut runs = Vec::with_capacity(run_count);
        for _ in 0..run_count {
            runs.push(RegionRun {
                start_pc: Pc(r.read_uleb128_u32()?),
                end_pc: Pc(r.read_uleb128_u32()?),
                region: RegionId(r.read_uleb128_u32()?),
            });
        }
        out.push((func, regions, runs));
    }
    if r.remaining() != 0 {
        return Err(DecodeError::OutOfBounds);
    }
    Ok(out)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FunctionTableEntry<'a> {
    arg_count: u32,
    ret_count: u32,
    reg_count: u32,
    bytecode_index: u64,
    span_index: u64,
    register_types: &'a [u8],
}

fn decode_function_table<'a>(
    payload: &'a [u8],
    budget: &mut DecodeBudget,
) -> Result<Vec<FunctionTableEntry<'a>>, DecodeError> {
    let mut r = Reader::new(payload);
    let n = budget.count(&mut r)?;
    check_count(n, budget.limits.max_functions, Resource::Functions)?;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let arg_count = r.read_uleb128_u32()?;
        let ret_count = r.read_uleb128_u32()?;
        let reg_count = r.read_uleb128_u32()?;
        check_count(
            reg_count as usize,
            budget.limits.max_regs_per_function as usize,
            Resource::Registers,
        )?;
        budget.charge(reg_count as usize)?;
        // Every kind requires at least one byte. Reject hostile counts before iterating.
        if reg_count as usize > payload.len().saturating_sub(r.offset()) {
            return Err(DecodeError::OutOfBounds);
        }
        let start = r.offset();
        for _ in 0..reg_count {
            decode_value_type(&mut r)?;
        }
        let register_types = &payload[start..r.offset()];
        let bytecode_index = r.read_uleb128_u64()?;
        let span_index = r.read_uleb128_u64()?;
        out.push(FunctionTableEntry {
            arg_count,
            ret_count,
            reg_count,
            bytecode_index,
            span_index,
            register_types,
        });
    }
    if r.offset() != payload.len() {
        return Err(DecodeError::OutOfBounds);
    }
    Ok(out)
}

// Decode directly into the final arenas. Ranges stay indexed by encoded blob order so
// function tables can share blobs or refer to them in any order.
fn decode_bytecode_blobs(
    payload: &[u8],
    budget: &mut DecodeBudget,
) -> Result<(Vec<u8>, Vec<ByteRange>), DecodeError> {
    let mut r = Reader::new(payload);
    let n = budget.count(&mut r)?;
    let mut data = Vec::new();
    let mut ranges = Vec::with_capacity(n);
    for _ in 0..n {
        let len = read_usize(&mut r)?;
        let bytes = r.read_bytes(len)?;
        let offset = u32::try_from(data.len()).map_err(|_| DecodeError::OutOfBounds)?;
        let len = u32::try_from(len).map_err(|_| DecodeError::OutOfBounds)?;
        data.extend_from_slice(bytes);
        ranges.push(ByteRange { offset, len });
    }
    Ok((data, ranges))
}

fn decode_span_tables(
    payload: &[u8],
    budget: &mut DecodeBudget,
) -> Result<(Vec<SpanEntry>, Vec<ByteRange>), DecodeError> {
    let mut r = Reader::new(payload);
    let n = budget.count(&mut r)?;
    let mut spans = Vec::new();
    let mut ranges = Vec::with_capacity(n);
    for _ in 0..n {
        let span_count = budget.count(&mut r)?;
        let offset = u32::try_from(spans.len()).map_err(|_| DecodeError::OutOfBounds)?;
        let len = u32::try_from(span_count).map_err(|_| DecodeError::OutOfBounds)?;
        spans.reserve(span_count);
        for _ in 0..span_count {
            spans.push(SpanEntry {
                pc_delta: r.read_uleb128_u64()?,
                span_id: NonZeroU64::new(r.read_uleb128_u64()?).map(SpanId),
            });
        }
        ranges.push(ByteRange { offset, len });
    }
    Ok((spans, ranges))
}

/// Limits on serialized input and expanded table counts. Defaults preserve
/// unrestricted loading. These are logical sizes, not allocator byte limits.
///
/// ```
/// use execution_tape::{module::DecodeLimits, verifier::VerifyConfig};
///
/// const UPLOAD: DecodeLimits = DecodeLimits::bounded().with_max_bytes(2 * 1024 * 1024);
/// const VERIFY: VerifyConfig = VerifyConfig::bounded().with_max_work(4_000_000);
/// assert_eq!(UPLOAD.max_regs_per_function, VERIFY.max_regs_per_function);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct DecodeLimits {
    /// Maximum serialized length, including unknown sections and data.
    pub max_bytes: usize,
    /// Combined count of all length-prefixed tables (including nested
    /// signatures, fields and span records), register declarations and name slots.
    pub max_entries: usize,
    /// Maximum length of either function table.
    pub max_functions: usize,
    /// Maximum number of constant literals.
    pub max_constants: usize,
    /// Maximum declared register count per function.
    pub max_regs_per_function: u32,
}

impl DecodeLimits {
    /// Finite starting point for small uploaded modules. Pair with
    /// [`crate::verifier::VerifyConfig::bounded`] and tune for the workload.
    /// Counts logical sizes, without guaranteeing a resident memory limit.
    #[must_use]
    pub const fn bounded() -> Self {
        Self {
            max_bytes: 16 * 1024 * 1024,
            max_entries: 1_000_000,
            max_functions: 16_384,
            max_constants: 65_536,
            max_regs_per_function: 4096,
        }
    }

    /// Sets the limit on serialized input bytes.
    #[must_use]
    pub const fn with_max_bytes(mut self, limit: usize) -> Self {
        self.max_bytes = limit;
        self
    }

    /// Sets the limit on combined table entries, including nested declarations.
    #[must_use]
    pub const fn with_max_entries(mut self, limit: usize) -> Self {
        self.max_entries = limit;
        self
    }

    /// Sets the limit on functions in each function table.
    #[must_use]
    pub const fn with_max_functions(mut self, limit: usize) -> Self {
        self.max_functions = limit;
        self
    }

    /// Sets the limit on constant literals.
    #[must_use]
    pub const fn with_max_constants(mut self, limit: usize) -> Self {
        self.max_constants = limit;
        self
    }

    /// Sets the limit on declared registers per function.
    #[must_use]
    pub const fn with_max_regs_per_function(mut self, limit: u32) -> Self {
        self.max_regs_per_function = limit;
        self
    }
}

impl Default for DecodeLimits {
    fn default() -> Self {
        Self {
            max_bytes: usize::MAX,
            max_entries: usize::MAX,
            max_functions: usize::MAX,
            max_constants: usize::MAX,
            max_regs_per_function: u32::MAX,
        }
    }
}

fn check_count(count: usize, limit: usize, resource: Resource) -> Result<(), DecodeError> {
    if count > limit {
        Err(DecodeError::Limit { resource, limit })
    } else {
        Ok(())
    }
}

#[derive(Default)]
struct DecodeBudget {
    limits: DecodeLimits,
    entries: usize,
}

impl DecodeBudget {
    fn charge(&mut self, n: usize) -> Result<(), DecodeError> {
        self.entries = self
            .entries
            .checked_add(n)
            .ok_or(DecodeError::OutOfBounds)?;
        check_count(self.entries, self.limits.max_entries, Resource::Entries)
    }
    fn count(&mut self, r: &mut Reader<'_>) -> Result<usize, DecodeError> {
        let count = read_count(r)?;
        self.charge(count)?;
        Ok(count)
    }
}

// Every counted entry consumes at least one byte. Reject impossible counts before reserving
// storage, so a short malformed section cannot request an arbitrary allocation.
fn read_count(r: &mut Reader<'_>) -> Result<usize, DecodeError> {
    let count = read_usize(r)?;
    if count > r.remaining() {
        return Err(DecodeError::UnexpectedEof);
    }
    Ok(count)
}

fn read_usize(r: &mut Reader<'_>) -> Result<usize, DecodeError> {
    let v = r.read_uleb128_u64()?;
    usize::try_from(v).map_err(|_| DecodeError::OutOfBounds)
}

fn encode_contracts(w: &mut Writer, table: &ContractTable) {
    w.write_uleb128_u64(table.len() as u64);
    for (_, contract) in table.iter() {
        match contract {
            Contract::Kind(kind) => {
                w.write_u8(0);
                encode_value_type(w, kind);
            }
            Contract::Tuple(members) => {
                w.write_u8(1);
                w.write_uleb128_u64(members.len() as u64);
                for member in members {
                    match member {
                        None => w.write_u8(0),
                        Some(id) => {
                            w.write_u8(1);
                            w.write_uleb128_u32(id.0);
                        }
                    }
                }
            }
            Contract::Struct { type_id, fields } => {
                w.write_u8(2);
                w.write_uleb128_u32(type_id.0);
                w.write_uleb128_u64(fields.len() as u64);
                for id in fields {
                    w.write_uleb128_u32(id.0);
                }
            }
            Contract::Function { args, rets } | Contract::Closure { args, rets } => {
                w.write_u8(if matches!(contract, Contract::Function { .. }) {
                    4
                } else {
                    5
                });
                for values in [args, rets] {
                    w.write_uleb128_u64(values.len() as u64);
                    for id in values {
                        w.write_uleb128_u32(id.0);
                    }
                }
            }
            Contract::Array {
                elem_type_id,
                element,
            } => {
                w.write_u8(3);
                w.write_uleb128_u32(elem_type_id.0);
                w.write_uleb128_u32(element.0);
            }
        }
    }
}

fn decode_contracts(
    payload: &[u8],
    budget: &mut DecodeBudget,
) -> Result<(ContractTable, Vec<ContractId>), DecodeError> {
    let mut r = Reader::new(payload);
    let count = budget.count(&mut r)?;
    let mut builder = ContractTableBuilder::default();
    let mut remap = Vec::with_capacity(count);
    let mut tuples = Vec::new();
    let mut fields = Vec::new();
    let mut results = Vec::new();
    for _ in 0..count {
        tuples.clear();
        fields.clear();
        results.clear();
        let tag = r.read_u8()?;
        let contract = match tag {
            0 => Contract::Kind(decode_value_type(&mut r)?),
            1 => {
                let count = budget.count(&mut r)?;
                tuples.reserve(count);
                for _ in 0..count {
                    tuples.push(match r.read_u8()? {
                        0 => None,
                        1 => Some(
                            *remap
                                .get(r.read_uleb128_u32()? as usize)
                                .ok_or(DecodeError::OutOfBounds)?,
                        ),
                        _ => return Err(DecodeError::OutOfBounds),
                    });
                }
                Contract::Tuple(&tuples)
            }
            2 => {
                let type_id = TypeId(r.read_uleb128_u32()?);
                let count = budget.count(&mut r)?;
                fields.reserve(count);
                for _ in 0..count {
                    fields.push(
                        *remap
                            .get(r.read_uleb128_u32()? as usize)
                            .ok_or(DecodeError::OutOfBounds)?,
                    );
                }
                Contract::Struct {
                    type_id,
                    fields: &fields,
                }
            }
            4 | 5 => {
                for values in [&mut fields, &mut results] {
                    let count = budget.count(&mut r)?;
                    values.reserve(count);
                    for _ in 0..count {
                        values.push(
                            *remap
                                .get(r.read_uleb128_u32()? as usize)
                                .ok_or(DecodeError::OutOfBounds)?,
                        );
                    }
                }
                if tag == 4 {
                    Contract::Function {
                        args: &fields,
                        rets: &results,
                    }
                } else {
                    Contract::Closure {
                        args: &fields,
                        rets: &results,
                    }
                }
            }
            3 => Contract::Array {
                elem_type_id: ElemTypeId(r.read_uleb128_u32()?),
                element: *remap
                    .get(r.read_uleb128_u32()? as usize)
                    .ok_or(DecodeError::OutOfBounds)?,
            },
            _ => return Err(DecodeError::OutOfBounds),
        };
        remap.push(
            builder
                .intern(contract)
                .map_err(|_| DecodeError::OutOfBounds)?,
        );
    }
    if r.remaining() != 0 {
        return Err(DecodeError::OutOfBounds);
    }
    Ok((builder.finish(), remap))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn sid(v: u64) -> SpanId {
        SpanId::new(v)
    }

    #[test]
    fn sparse_global_names_require_order_and_valid_indices() {
        for bytes in [
            &[0, 0, 0, 2, 1, 1, 1, 2][..],
            &[0, 0, 0, 2, 2, 1, 1, 2],
            &[0, 0, 0, 1, 0x80, 0x80, 4, 1],
        ] {
            assert!(decode_names(bytes, &mut DecodeBudget::default()).is_err());
        }
    }

    #[test]
    fn optional_parameter_names_consume_entry_budget() {
        // One signature, one argument and result, both with name slots.
        let payload = [1, 1, 0, 1, 0, 1, 0, 1, 0];
        let mut budget = DecodeBudget::default();
        budget.limits.max_entries = 5;
        decode_function_sigs(&payload, &mut budget).unwrap();
        assert_eq!(budget.entries, 5);
        budget.entries = 0;
        budget.limits.max_entries = 4;
        assert!(matches!(
            decode_function_sigs(&payload, &mut budget),
            Err(DecodeError::Limit {
                resource: Resource::Entries,
                limit: 4
            })
        ));
    }

    #[test]
    fn name_indices_reject_ambiguous_encodings_and_impossible_counts() {
        let decode =
            |bytes: &[u8]| read_index(&mut DecodeBudget::default(), Reader::new(bytes), FuncId);
        for bytes in [
            &[1, 0, 0][..],
            &[2, 1, b'a', 0, 1, b'a', 1],
            &[2, 1, b'b', 0, 1, b'a', 1],
        ] {
            assert_eq!(decode(bytes), Err(DecodeError::InvalidNameOrder));
        }
        assert_eq!(decode(&[0, 1]), Err(DecodeError::OutOfBounds));
        assert_eq!(
            decode(&[0xff, 0xff, 0xff, 0xff, 0x0f]),
            Err(DecodeError::UnexpectedEof)
        );
    }

    #[test]
    fn span_id_new_agrees_with_try_from() {
        const LITERAL: SpanId = SpanId::new(17);
        assert_eq!(LITERAL.get(), 17);
        assert_eq!(SpanId::try_from(17), Ok(LITERAL));
        assert_eq!(SpanId::new(u64::MAX).get(), u64::MAX);
        assert_eq!(SpanId::try_from(0), Err(DecodeError::OutOfBounds));
    }

    #[test]
    #[should_panic(expected = "span ids are non-zero")]
    fn span_id_new_rejects_zero() {
        let _ = SpanId::new(core::hint::black_box(0));
    }

    #[test]
    fn effect_register_is_r0() {
        assert_eq!(Reg::EFFECT, Reg(0));
        assert_eq!(u32::from(Reg::EFFECT), 0);
    }

    #[test]
    fn function_looks_up_definitions_by_id() {
        use crate::asm::{Asm, FunctionSig, ModuleBuilder};
        let sig = || FunctionSig {
            arg_types: vec![],
            ret_types: vec![],
        };
        let mut builder = ModuleBuilder::new();
        let mut first = Asm::new();
        first.ret(Reg::EFFECT, &[]);
        let first = builder.push_function_checked(first, sig()).unwrap();
        let mut second = Asm::new();
        second.span(sid(9)).ret(Reg::EFFECT, &[]);
        let second = builder.push_function_checked(second, sig()).unwrap();
        let program = builder.build();

        assert_eq!(program.function(first), Some(&program.functions[0]));
        assert_eq!(program.function(second), Some(&program.functions[1]));
        assert_eq!(program.function(FuncId(2)), None);
        let spans = program.function(second).unwrap().spans(&program).unwrap();
        assert_eq!(
            spans.iter().map(|e| e.span_id).collect::<Vec<_>>(),
            [Some(sid(9))]
        );
    }

    fn add_call_sig(p: &mut Module, args: &[ValueType], rets: &[ValueType]) -> CallSigId {
        let mut table = ContractTableBuilder::new();
        for (id, contract) in p.contracts.iter() {
            assert_eq!(table.intern(contract).unwrap(), id);
        }
        let args: Vec<_> = args
            .iter()
            .map(|&kind| table.intern(Contract::Kind(kind)).unwrap())
            .collect();
        let rets: Vec<_> = rets
            .iter()
            .map(|&kind| table.intern(Contract::Kind(kind)).unwrap())
            .collect();
        p.contracts = table.finish();
        let args_off = u32::try_from(p.contract_ids.len()).expect("verified address space");
        p.contract_ids.extend_from_slice(&args);
        let rets_off = u32::try_from(p.contract_ids.len()).expect("verified address space");
        p.contract_ids.extend_from_slice(&rets);
        let id = u32::try_from(p.call_sigs.len()).expect("verified address space");
        p.call_sigs.push(CallSigEntry {
            args: ByteRange {
                offset: args_off,
                len: u32::try_from(args.len()).expect("verified address space"),
            },
            rets: ByteRange {
                offset: rets_off,
                len: u32::try_from(rets.len()).expect("verified address space"),
            },
        });
        CallSigId(id)
    }

    fn section_tags(bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut r = Reader::new(&bytes[12..]);
        while r.offset() < bytes.len() - 12 {
            out.push(r.read_u8().unwrap());
            let len = read_usize(&mut r).unwrap();
            let _ = r.read_bytes(len).unwrap();
        }
        out
    }

    #[test]
    fn decode_preserves_shared_and_reordered_blob_references() {
        let original = Module::new(
            vec![],
            vec![],
            vec![],
            TypeTableDef::default(),
            (0_u8..4)
                .map(|i| FunctionDef {
                    arg_types: vec![],
                    ret_types: vec![],
                    register_types: vec![ValueType::Unit],
                    bytecode: vec![i; usize::from(i)],
                    spans: if i == 0 {
                        vec![]
                    } else {
                        vec![SpanEntry {
                            pc_delta: 0,
                            span_id: Some(sid(u64::from(i))),
                        }]
                    },
                })
                .collect(),
        );
        let encoded = original.encode().unwrap();
        let mut reader = Reader::new(&encoded[12..]);
        let mut sections = Vec::new();
        while reader.remaining() != 0 {
            let tag = SectionTag::from_u8_opt(reader.read_u8().unwrap()).unwrap();
            let len = read_usize(&mut reader).unwrap();
            sections.push((tag, reader.read_bytes(len).unwrap()));
        }

        let mut table = Writer::new();
        table.write_uleb128_u64(4);
        let references = [(2, 1), (0, 0), (2, 1), (1, 2)];
        for (bytecode, spans) in references {
            table.write_uleb128_u32(0); // arguments
            table.write_uleb128_u32(0); // returns
            table.write_uleb128_u32(1); // registers
            encode_value_type(&mut table, ValueType::Unit);
            table.write_uleb128_u64(bytecode);
            table.write_uleb128_u64(spans);
        }
        let mut reordered = Writer::new();
        reordered.write_bytes(&encoded[..12]);
        for (tag, payload) in sections.into_iter().rev() {
            let payload = if matches!(tag, SectionTag::FunctionTable) {
                table.as_slice()
            } else {
                payload
            };
            write_section(&mut reordered, tag, payload);
        }

        let mut expected = original.clone();
        for (func, (bytecode, spans)) in expected.functions.iter_mut().zip(references) {
            func.bytecode = original.functions[usize::try_from(bytecode).unwrap()].bytecode;
            func.spans = original.functions[usize::try_from(spans).unwrap()].spans;
        }
        // Includes shared and empty entries, and retains the unreferenced fourth blobs.
        assert_eq!(Module::decode(reordered.as_slice()).unwrap(), expected);
    }

    #[test]
    fn program_roundtrips() {
        let p = Module::new(
            vec![
                HostSymbol {
                    symbol: "mesh.make_cube".into(),
                },
                HostSymbol {
                    symbol: "price.lookup".into(),
                },
            ],
            vec![
                Const::Unit,
                Const::Bool(true),
                Const::I64(-123),
                Const::U64(456),
                Const::F64(1.25_f64.to_bits()),
                Const::Decimal(Decimal::new(999, 2)),
                Const::Bytes(vec![0, 1, 2, 3]),
                Const::Str("hello".into()),
            ],
            vec![],
            TypeTableDef {
                structs: vec![StructTypeDef {
                    field_names: vec!["x".into(), "y".into()],
                    field_types: vec![ValueType::I64, ValueType::I64],
                }],
                array_elems: vec![ValueType::U64],
            },
            vec![
                FunctionDef {
                    arg_types: vec![ValueType::I64, ValueType::Bool],
                    ret_types: vec![ValueType::U64],
                    register_types: vec![
                        ValueType::Unit,
                        ValueType::I64,
                        ValueType::Bool,
                        ValueType::Unit,
                        ValueType::Unit,
                        ValueType::Unit,
                        ValueType::Unit,
                        ValueType::Unit,
                    ],
                    bytecode: vec![1, 2, 3],
                    spans: vec![SpanEntry {
                        pc_delta: 0,
                        span_id: Some(sid(123)),
                    }],
                },
                FunctionDef {
                    arg_types: vec![],
                    ret_types: vec![],
                    register_types: vec![ValueType::Unit],
                    bytecode: vec![0xff; 32],
                    spans: vec![SpanEntry {
                        pc_delta: 5,
                        span_id: Some(sid(9999)),
                    }],
                },
            ],
        );

        let bytes = p.encode().unwrap();
        let back = Module::decode(&bytes).unwrap();
        assert_eq!(back, p);
    }

    #[test]
    fn program_roundtrips_compositional_guest_contracts() {
        use crate::asm::{Asm, FunctionAbi, ModuleBuilder, Reg};
        let mut builder = ModuleBuilder::new();
        let integer = builder.contract(Contract::Kind(ValueType::I64)).unwrap();
        let tuple = builder
            .contract(Contract::Tuple(&[Some(integer), None]))
            .unwrap();
        let mut asm = Asm::new();
        asm.set_register_types(vec![ValueType::Unit, ValueType::Agg]);
        asm.ret(Reg::EFFECT, &[Reg(1)]);
        builder
            .push_function_checked(
                asm,
                FunctionAbi {
                    args: vec![tuple.into()],
                    rets: vec![tuple.into()],
                },
            )
            .unwrap();
        let p = builder.build_checked().unwrap();
        let bytes = p.encode().unwrap();
        let decoded = Module::decode(&bytes).unwrap();
        assert_eq!(p, decoded);
        assert_eq!(
            decoded.contracts.get(tuple),
            Some(Contract::Tuple(&[Some(integer), None]))
        );
    }

    #[test]
    fn program_roundtrips_with_function_input_and_output_names() {
        let mut p = Module::new(
            vec![
                HostSymbol {
                    symbol: "mesh.make_cube".into(),
                },
                HostSymbol {
                    symbol: "price.lookup".into(),
                },
                HostSymbol {
                    symbol: "arg".into(),
                },
                HostSymbol {
                    symbol: "out".into(),
                },
            ],
            vec![],
            vec![],
            TypeTableDef::default(),
            vec![FunctionDef {
                arg_types: vec![ValueType::U64],
                ret_types: vec![ValueType::U64],
                register_types: vec![ValueType::Unit, ValueType::U64],
                bytecode: vec![1, 2, 3],
                spans: vec![SpanEntry {
                    pc_delta: 0,
                    span_id: Some(sid(123)),
                }],
            }],
        );
        p.value_name_ids = vec![
            NonZeroU32::new(3).map(SymbolId),
            NonZeroU32::new(4).map(SymbolId),
        ];
        p.functions[0].arg_name_ids = ByteRange { offset: 0, len: 1 };
        p.functions[0].ret_name_ids = ByteRange { offset: 1, len: 1 };

        let bytes = p.encode().unwrap();
        let back = Module::decode(&bytes).unwrap();
        assert_eq!(back, p);
    }

    #[test]
    fn type_table_interns_duplicate_field_names_across_structs() {
        let types = TypeTable::pack(TypeTableDef {
            structs: vec![
                StructTypeDef {
                    field_names: vec!["x".into(), "y".into()],
                    field_types: vec![ValueType::I64, ValueType::U64],
                },
                StructTypeDef {
                    field_names: vec!["y".into(), "x".into()],
                    field_types: vec![ValueType::U64, ValueType::I64],
                },
            ],
            array_elems: vec![],
        });

        assert_eq!(types.field_name_ranges.len(), 2);
        assert_eq!(types.field_name_ids.len(), 4);
        assert_eq!(types.name_data.len(), 2);

        let names0 = types.struct_field_name_ids(&types.structs[0]).unwrap();
        let names1 = types.struct_field_name_ids(&types.structs[1]).unwrap();
        assert_eq!(names0.len(), 2);
        assert_eq!(names1.len(), 2);
        assert_eq!(names0[0], names1[1]);
        assert_eq!(names0[1], names1[0]);
        assert_eq!(types.field_name_str(names0[0]), Some("x"));
        assert_eq!(types.field_name_str(names0[1]), Some("y"));
    }

    #[test]
    fn program_roundtrips_with_repeated_field_names_across_structs() {
        let p = Module::new(
            vec![],
            vec![],
            vec![],
            TypeTableDef {
                structs: vec![
                    StructTypeDef {
                        field_names: vec!["id".into(), "value".into(), "id".into()],
                        field_types: vec![ValueType::I64, ValueType::U64, ValueType::I64],
                    },
                    StructTypeDef {
                        field_names: vec!["value".into(), "meta".into(), "id".into()],
                        field_types: vec![ValueType::U64, ValueType::Bool, ValueType::I64],
                    },
                ],
                array_elems: vec![ValueType::I64],
            },
            vec![],
        );

        let bytes = p.encode().unwrap();
        let back = Module::decode(&bytes).unwrap();
        assert_eq!(back, p);
    }

    #[test]
    fn call_sigs_section_is_omitted_when_empty() {
        let p = Module::new(
            vec![HostSymbol { symbol: "x".into() }],
            vec![],
            vec![],
            TypeTableDef::default(),
            vec![],
        );
        let tags = section_tags(&p.encode().unwrap());
        assert!(!tags.contains(&(SectionTag::CallSigs as u8)));
    }

    #[test]
    fn program_roundtrips_with_call_sigs() {
        let mut p = Module::new(
            vec![HostSymbol { symbol: "x".into() }],
            vec![],
            vec![],
            TypeTableDef::default(),
            vec![],
        );
        add_call_sig(
            &mut p,
            &[ValueType::I64, ValueType::Bool],
            &[ValueType::U64],
        );
        add_call_sig(
            &mut p,
            &[ValueType::Agg],
            &[ValueType::Unit, ValueType::Obj(HostTypeId(7))],
        );

        let bytes = p.encode().unwrap();
        let tags = section_tags(&bytes);
        assert!(tags.contains(&(SectionTag::CallSigs as u8)));

        let back = Module::decode(&bytes).unwrap();
        assert_eq!(back, p);
    }

    #[test]
    fn call_sig_hash_is_stable_for_same_signature() {
        let mut p = Module::new(
            vec![HostSymbol { symbol: "x".into() }],
            vec![],
            vec![],
            TypeTableDef::default(),
            vec![],
        );
        let a = add_call_sig(
            &mut p,
            &[ValueType::I64, ValueType::Bool],
            &[ValueType::U64],
        );
        let b = add_call_sig(
            &mut p,
            &[ValueType::I64, ValueType::Bool],
            &[ValueType::U64],
        );

        let hash_a = p.call_sig_hash(p.call_sig(a).unwrap()).unwrap();
        let hash_b = p.call_sig_hash(p.call_sig(b).unwrap()).unwrap();
        assert_eq!(hash_a, hash_b);
        assert_eq!(
            hash_a,
            crate::host::sig_hash_slices(&[ValueType::I64, ValueType::Bool], &[ValueType::U64])
        );
    }

    #[test]
    fn decode_types_rejects_out_of_range_field_name_id() {
        let mut p = Writer::new();
        p.write_uleb128_u64(1); // field_name_count
        p.write_uleb128_u64(1); // field_name[0].len
        p.write_bytes(b"a");
        p.write_uleb128_u64(1); // struct_count
        p.write_uleb128_u64(1); // field_count
        p.write_uleb128_u64(1); // field_name_id (OOB; valid is only 0)
        encode_value_type(&mut p, ValueType::I64);
        p.write_uleb128_u64(0); // array elem_count
        assert_eq!(
            decode_types(p.as_slice(), &mut DecodeBudget::default()),
            Err(DecodeError::OutOfBounds)
        );
    }

    #[test]
    fn tag_result_entries_are_canonical() {
        // count 1: tag 0 with no results, which the encoder never writes.
        assert!(decode_tag_results(&[1, 0, 0], &mut DecodeBudget::default()).is_err());
        // Tags must be strictly increasing.
        assert!(decode_tag_results(&[2, 1, 1, 0, 0, 1, 0], &mut DecodeBudget::default()).is_err());
        assert_eq!(
            decode_tag_results(&[1, 0, 1, 7], &mut DecodeBudget::default()).unwrap(),
            vec![(TagId(0), vec![ContractId(7)])]
        );
    }

    #[test]
    fn value_type_closure_tag_roundtrips() {
        let mut w = Writer::new();
        encode_value_type(&mut w, ValueType::Closure);
        let mut r = Reader::new(w.as_slice());
        assert_eq!(decode_value_type(&mut r).unwrap(), ValueType::Closure);
    }

    #[test]
    fn module_names_roundtrip() {
        let mut p = Module::new(
            vec![
                HostSymbol {
                    symbol: "my_program".into(),
                },
                HostSymbol {
                    symbol: "main".into(),
                },
                HostSymbol {
                    symbol: "entry".into(),
                },
            ],
            vec![],
            vec![],
            TypeTableDef::default(),
            vec![FunctionDef {
                arg_types: vec![],
                ret_types: vec![],
                register_types: vec![ValueType::Unit],
                bytecode: vec![0x51, 0x00, 0x00], // ret r0, []
                spans: vec![],
            }],
        );
        p.module_name = Some(SymbolId(NonZeroU32::new(1).unwrap()));
        p.function_names = vec![FunctionNameEntry {
            func: FuncId(0),
            name: SymbolId(NonZeroU32::new(2).unwrap()),
        }];
        p.labels = vec![LabelNameEntry {
            func: FuncId(0),
            pc: Pc(0),
            name: SymbolId(NonZeroU32::new(3).unwrap()),
        }];

        let bytes = p.encode().unwrap();
        let back = Module::decode(&bytes).unwrap();
        assert_eq!(back, p);

        assert_eq!(back.name(), Some("my_program"));
        assert_eq!(back.function_name(FuncId(0)), Some("main"));
        assert_eq!(back.label_name(FuncId(0), Pc(0)), Some("entry"));
    }

    #[test]
    fn unknown_section_is_skipped() {
        let p = Module::new(
            vec![HostSymbol { symbol: "x".into() }],
            vec![],
            vec![],
            TypeTableDef::default(),
            vec![],
        );
        let mut bytes = p.encode().unwrap();

        // Append an unknown section tag 0xFE with a 3-byte payload.
        bytes.push(0xFE);
        bytes.push(3); // uleb128(3)
        bytes.extend_from_slice(&[9, 9, 9]);

        let back = Module::decode(&bytes).unwrap();
        assert_eq!(back, p);
    }

    #[test]
    fn duplicate_section_is_rejected() {
        let p = Module::new(
            vec![HostSymbol { symbol: "x".into() }],
            vec![],
            vec![],
            TypeTableDef::default(),
            vec![],
        );

        let mut bytes = p.encode().unwrap();
        let dup = bytes[12..].to_vec(); // duplicate first section onwards
        bytes.extend_from_slice(&dup);

        assert_eq!(Module::decode(&bytes), Err(DecodeError::DuplicateSection));
    }

    #[test]
    fn missing_function_table_is_rejected() {
        let p = Module::new(
            vec![HostSymbol { symbol: "x".into() }],
            vec![],
            vec![],
            TypeTableDef::default(),
            vec![],
        );

        let bytes = p.encode().unwrap();
        let bytes = strip_section(&bytes, SectionTag::FunctionTable as u8);
        assert_eq!(
            Module::decode(&bytes),
            Err(DecodeError::MissingSection {
                tag: SectionTag::FunctionTable as u8
            })
        );
    }

    #[test]
    fn bad_function_table_index_is_rejected() {
        // Manually build a program where the function table points at a non-existent bytecode blob.
        let mut w = Writer::new();
        w.write_bytes(MAGIC);
        w.write_u16_le(VERSION_MAJOR);
        w.write_u16_le(VERSION_MINOR);

        // symbols
        {
            let mut p = Writer::new();
            p.write_uleb128_u64(0);
            write_section(&mut w, SectionTag::Symbols, p.as_slice());
        }
        // const pool
        {
            let mut p = Writer::new();
            p.write_uleb128_u64(0);
            write_section(&mut w, SectionTag::ConstPool, p.as_slice());
        }
        // types
        {
            let mut p = Writer::new();
            encode_types(&mut p, &TypeTable::default()).unwrap();
            write_section(&mut w, SectionTag::Types, p.as_slice());
        }
        // bytecode blobs: 1 blob
        {
            let mut p = Writer::new();
            p.write_uleb128_u64(1);
            p.write_uleb128_u64(1);
            p.write_bytes(&[0]);
            write_section(&mut w, SectionTag::BytecodeBlobs, p.as_slice());
        }
        // span tables: 1 table
        {
            let mut p = Writer::new();
            p.write_uleb128_u64(1);
            p.write_uleb128_u64(0);
            write_section(&mut w, SectionTag::SpanTables, p.as_slice());
        }
        // function table: 1 entry, bytecode_index=1 (OOB)
        {
            let mut p = Writer::new();
            p.write_uleb128_u64(1);
            p.write_uleb128_u64(0);
            p.write_uleb128_u64(0);
            p.write_uleb128_u64(0);
            p.write_uleb128_u64(1);
            p.write_uleb128_u64(0);
            write_section(&mut w, SectionTag::FunctionTable, p.as_slice());
        }
        // function signatures: 1 entry
        {
            let mut p = Writer::new();
            p.write_uleb128_u64(1);
            p.write_uleb128_u64(0); // argc
            p.write_u8(0); // has_arg_names
            p.write_uleb128_u64(0); // retc
            p.write_u8(0); // has_ret_names
            write_section(&mut w, SectionTag::FunctionSigs, p.as_slice());
        }
        // host signatures: empty
        {
            let mut p = Writer::new();
            p.write_uleb128_u64(0);
            write_section(&mut w, SectionTag::HostSigs, p.as_slice());
        }

        assert_eq!(Module::decode(w.as_slice()), Err(DecodeError::OutOfBounds));
    }

    fn strip_section(bytes: &[u8], tag_to_strip: u8) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&bytes[..12]);

        let sections = &bytes[12..];
        let mut r = Reader::new(sections);
        while r.offset() < sections.len() {
            let tag = r.read_u8().unwrap();
            let len = read_usize(&mut r).unwrap();
            let payload = r.read_bytes(len).unwrap();
            if tag != tag_to_strip {
                out.push(tag);
                let mut w = Writer::new();
                w.write_uleb128_u64(len as u64);
                out.extend_from_slice(w.as_slice());
                out.extend_from_slice(payload);
            }
        }
        out
    }
}
