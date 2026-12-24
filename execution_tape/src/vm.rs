// Copyright 2026 the Execution Tape Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Interpreter for `execution_tape` bytecode (draft).
//!
//! The VM executes programs with explicit limits (fuel, call depth, host calls).
//!
//! The VM executes [`VerifiedProgram`]s only.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use crate::aggregates::{AggError, AggHeap, CheckError, ContractScratch};
use crate::arena::{BytesHandle, PayloadSource, StrHandle, ValueArena, ValueSources};
use crate::contract::{Contract, ContractPosition, ContractViolation};
use crate::decimal::{self, DecimalError};
use crate::float;
use crate::host::{AccessSink, Host, HostContext, HostError, ValueRef};
use crate::math;
use crate::num32;
use crate::program::ValueType;
use crate::program::{ConstEntry, Function, Program};
use crate::program::{Pc, SpanId};
use crate::program_memory::{Checkpoint, ProgramMemory};
use crate::trace::{
    HostCallOutcome, ScopeKind, TraceLocation, TraceMask, TraceOutcome, TraceSink, ValueEvent,
};
use crate::typed::{
    AggReg, BoolReg, BytesReg, ClosureReg, ContReg, DecimalReg, ExecFunc, ExecInstr, ExnReg,
    F32Reg, F64Reg, FuncReg, GuestTarget, I32Reg, I64Reg, ObjReg, StrReg, U32Reg, U64Reg, VReg,
    VRegSlice,
};
use crate::value::{
    AggHandle, Closure, Decimal, FuncId, FuncRef, Obj, ObjHandle, TagRef, UnitId, Value,
};
use crate::verifier::VerifiedProgram;

#[cfg(test)]
mod aggregate_tests;
mod budget;
mod collection;
pub use collection::{CollectError, CollectionReport, HeapStats, Retention};
mod continuation;
mod continuations;
use budget::Budget;
pub(crate) use continuations::ContRef;
mod exceptions;
pub(crate) use exceptions::Exception;
mod exec;
mod frames;
pub use exceptions::UncaughtException;
use exec::Exec;
use frames::Frames;
mod host_call;
mod inspection;
mod turn;
use inspection::ExecutionControl;
pub use inspection::{
    ActivationId, ComputationInspection, ObjectRoot, ObjectRootOrigin, PausedFrame, RegisterValue,
    StackId,
};
mod observations;
mod roots;
pub use roots::{RootError, RootedValues};
mod saved;
pub use saved::{ComputationError, ComputationId};
mod units;
mod work;
pub use turn::{
    Arguments, Callee, PendingHostCall, PendingSuspension, RequestError, RequestId, RunStatus,
    Turn, TurnOptions, TurnOutcome,
};
pub use units::{
    GuardKeys, GuardedLink, InstallError, LinkGuard, LinkMismatch, RelinkError, StoreEvent,
    TagError, Units,
};
pub(crate) use units::{Unit, UnitTable};
pub use work::ExecutionWork;
#[cfg(test)]
mod payload_tests;

/// Execution limits for a VM run.
#[derive(Clone, Debug)]
pub struct Limits {
    /// Instruction budget. Each instruction costs 1 by default; host calls may charge extra.
    pub fuel: u64,
    /// Maximum call depth (frames) of one computation, counting the frames its unresumed
    /// continuations hold.
    ///
    /// A call that would pass it traps with [`Trap::CallDepthExceeded`], or throws
    /// [`Self::call_depth_exception`]'s tag when that is set.
    pub max_call_depth: usize,
    /// Maximum frames the VM's computations hold together: the running one's and every saved
    /// computation's (65,536 by default).
    ///
    /// Saved computations keep their frames resident; a call that would pass this traps with
    /// [`Trap::FrameLimitExceeded`], whichever computation makes it.
    pub max_frames: usize,
    /// Maximum computations the VM keeps saved at once (4,096 by default).
    ///
    /// [`Turn::finish`] beyond it hands the turn back, and [`Vm::spawn`] traps with
    /// [`Trap::SavedComputationLimitExceeded`].
    pub max_saved_computations: usize,
    /// Maximum host calls.
    pub max_host_calls: u64,
    /// Maximum aggregate contract work per run: visited value/contract pairs and child edges.
    /// Separate from guest instruction fuel; shared subgraphs reuse successful proofs.
    pub max_contract_work: u64,
    /// Maximum aggregate construction/import work per run (1,000,000 by default).
    ///
    /// Each tuple, struct, or array construction charges one node plus its immediate field
    /// count before allocating field storage or materializing payloads. Repeated fields charge
    /// separately; nested aggregate handles cost one field without traversing their contents.
    /// Empty aggregates cost one. Owned callable entry imports charge the same units before
    /// copying their captures. `HostContext` constructors share this counter, charging before
    /// adopting their owned field vectors; arbitrary native allocations remain outside it.
    /// Work accumulates across entry preparation, guest calls and staged host construction.
    ///
    /// This bounds logical construction work, not live heap bytes. Existing input/retained
    /// aggregates, host allocations, graph imports, frame storage, preparation, and capture
    /// are outside this counter. Payload copies have their separate `max_payload_work` charge.
    /// Set `u64::MAX` for the maximum supported budget.
    pub max_aggregate_work: u64,
    /// Maximum logical byte/string work per run (64 MiB by default).
    ///
    /// Charges copied bytes for concatenation, slicing, string-to-bytes conversion, and each
    /// owned payload materialization (including aggregate fields and root returns). Equal-length
    /// comparisons charge one operand's byte length even if they differ early; unequal lengths
    /// cost zero. Bytes-to-string conversion charges twice its input length for copying and
    /// UTF-8 validation, before either operation. Direct successful host return slots containing
    /// bytes/strings charge their lengths before adoption, after all return kinds are validated.
    ///
    /// Owned callable entry imports also charge copied capture payloads. Moved arguments cost zero.
    /// Borrowed arguments/constants/projections and guest-call transfers cost zero.
    /// Staged `HostContext` fields charge immediate bytes/string payloads before adoption,
    /// including construction later discarded. This is not a heap or RSS limit: aggregate slots,
    /// frames, retained results, arbitrary host allocations/effects, preparation, capture, and graph-adapter
    /// imports are outside this budget. Set `u64::MAX` for the maximum supported budget.
    pub max_payload_work: u64,
    /// What a guest call that would pass [`Self::max_call_depth`] throws instead of trapping,
    /// so the guest can handle running out of stack; `None` (the default) traps.
    pub call_depth_exception: Option<CallDepthException>,
}

/// A tag a guest call throws, instead of trapping with [`Trap::CallDepthExceeded`], when it
/// would make its computation deeper than [`Limits::max_call_depth`], and the frames the
/// computation may then use to handle it.
///
/// The call pushes no frame: it throws `tag`, with no payload, at the call instruction, as
/// `throw` would there. A `call`, `call_indirect`, `call_link` or `cont_new` throws; a host
/// callback or entry into the guest traps as before. From the throw on, the computation may
/// hold up to `max_call_depth + headroom` frames, room for the handlers the exception runs,
/// and a call past that traps with [`Trap::CallDepthExceeded`]. The tag is not thrown again
/// until a catch takes the headroom back: a catch of another exception that lands with the
/// computation holding fewer than `max_call_depth` frames, or a catch of this tag that lands
/// at least `headroom` frames under it, so that a catcher just under the limit still leaves
/// its handlers the headroom. A handler that recurses without end traps rather than throwing
/// forever.
///
/// The headroom belongs to the turn: each turn starts without it, so a saved computation
/// resumed in a later turn while it holds more than `max_call_depth` frames throws again at
/// its first call.
///
/// `tag` must be a tag of the VM with no payload; a call that would throw any other traps
/// with [`Trap::UnknownTag`] or [`Trap::ArityMismatch`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CallDepthException {
    /// The tag the call throws.
    pub tag: TagRef,
    /// Frames the computation may hold beyond [`Limits::max_call_depth`] after the throw.
    pub headroom: usize,
}

/// Logical aggregate and byte/string work, separate from instruction fuel and contract checks.
///
/// Captured environments and their payloads are admitted before allocation, then charged
/// against the same limits as guest work. Ordinary borrowed entry arguments spend zero here.
/// Entry observations report the preparation debit; [`Turn::data_work`] includes guest
/// work as well. Recorders preserve the debit so replay cannot replenish remaining budgets.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DataWork {
    /// Copied aggregate nodes plus their immediate fields.
    pub aggregate: u64,
    /// Copied byte/string payload bytes.
    pub payload: u64,
}

impl DataWork {
    pub(crate) fn check(self, limits: &Limits) -> Result<(), Trap> {
        if self.aggregate > limits.max_aggregate_work {
            return Err(Trap::AggregateWorkExceeded {
                limit: limits.max_aggregate_work,
                used: 0,
                requested: self.aggregate,
            });
        }
        if self.payload > limits.max_payload_work {
            return Err(Trap::PayloadWorkExceeded {
                limit: limits.max_payload_work,
                used: 0,
                requested: self.payload,
            });
        }
        Ok(())
    }
}

/// The work one turn may do, which [`TurnOptions::allowance`] sets in place of the VM's
/// [`Limits`] for that turn.
///
/// Fuel, host calls and contract, aggregate and payload work each restart from it in every turn;
/// frame and saved-computation limits stay the VM's. Start from [`Limits::allowance`] and set the
/// fields to change; it may grow fields for further kinds of work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Allowance {
    /// Instruction budget ([`Limits::fuel`]).
    pub fuel: u64,
    /// Host calls ([`Limits::max_host_calls`]).
    pub host_calls: u64,
    /// Contract work ([`Limits::max_contract_work`]).
    pub contract_work: u64,
    /// Aggregate construction and import work ([`Limits::max_aggregate_work`]).
    pub aggregate_work: u64,
    /// Byte and string payload work ([`Limits::max_payload_work`]).
    pub payload_work: u64,
}

impl Limits {
    /// The work these limits allow one turn, which a turn gets unless its options set another.
    #[must_use]
    pub fn allowance(&self) -> Allowance {
        Allowance {
            fuel: self.fuel,
            host_calls: self.max_host_calls,
            contract_work: self.max_contract_work,
            aggregate_work: self.max_aggregate_work,
            payload_work: self.max_payload_work,
        }
    }

    /// These limits with `allowance` in place of their work limits.
    fn with_allowance(&self, allowance: Allowance) -> Self {
        Self {
            fuel: allowance.fuel,
            max_host_calls: allowance.host_calls,
            max_contract_work: allowance.contract_work,
            max_aggregate_work: allowance.aggregate_work,
            max_payload_work: allowance.payload_work,
            ..self.clone()
        }
    }
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            fuel: 1_000_000,
            max_call_depth: 256,
            max_frames: 65_536,
            max_saved_computations: 4_096,
            max_host_calls: 1_000_000,
            max_contract_work: 1_000_000,
            max_aggregate_work: 1_000_000,
            max_payload_work: 64 * 1024 * 1024,
            call_depth_exception: None,
        }
    }
}

/// A runtime trap.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum Trap {
    /// Fuel limit exceeded.
    FuelExceeded,
    /// Call depth limit exceeded.
    CallDepthExceeded,
    /// A call would make the VM's computations hold more than [`Limits::max_frames`] frames
    /// together.
    FrameLimitExceeded {
        /// The configured limit.
        limit: usize,
        /// Frames held when the call was refused: this computation's and saved ones'.
        resident: usize,
    },
    /// The VM already keeps [`Limits::max_saved_computations`] computations saved.
    SavedComputationLimitExceeded {
        /// The configured limit.
        limit: usize,
    },
    /// Host call count limit exceeded.
    HostCallLimitExceeded,
    /// Guest aggregate construction would exceed the run's node-and-field work budget.
    AggregateWorkExceeded {
        /// Configured node-and-field work limit.
        limit: u64,
        /// Successfully charged work before this rejected construction.
        used: u64,
        /// Additional nodes and fields requested; rejected work is not charged.
        requested: u64,
    },
    /// An aggregate's node-and-field work cannot be represented.
    AggregateSizeOverflow,
    /// A payload operation would exceed the run's logical byte/string work budget.
    PayloadWorkExceeded {
        /// Configured logical byte limit.
        limit: u64,
        /// Successfully charged work before this rejected operation.
        used: u64,
        /// Additional logical bytes requested; rejected work is not charged.
        requested: u64,
    },
    /// A payload size or logical work calculation cannot be represented.
    PayloadSizeOverflow,
    /// Attempted to access an invalid `pc` / instruction boundary.
    InvalidPc,
    /// A function reference names a unit this VM did not install.
    UnknownUnit {
        /// The unknown unit.
        unit: UnitId,
    },
    /// A retained callable was started in a unit installed from a different program.
    UnitProgramMismatch {
        /// The selected unit.
        unit: UnitId,
    },
    /// A register was out of bounds.
    RegOutOfBounds,
    /// A constant pool index was out of bounds.
    ConstOutOfBounds,
    /// Type mismatch (dynamic execution of invalid or unverified bytecode).
    TypeMismatch {
        /// Expected value type.
        expected: ValueType,
        /// Actual value type.
        actual: ValueType,
    },
    /// An indirect target has the right storage kinds but different compositional contracts.
    CallableSignatureMismatch {
        /// Expected indirect signature, local to the calling unit's program.
        signature: crate::program::CallSigId,
        /// Selected guest function, which may belong to another unit.
        function: FuncRef,
    },
    /// Aggregate heap error.
    AggError(AggError),
    /// A concrete argument or result violates a compositional guest contract.
    ContractMismatch {
        /// Function whose signature is being checked, which may belong to another unit.
        function: FuncRef,
        /// Argument or result position.
        position: ContractPosition,
        /// Nested expected/observed disagreement.
        error: ContractViolation,
    },
    /// The run exhausted its aggregate contract validation work budget.
    ContractWorkExceeded {
        /// Function whose boundary was being validated, which may belong to another unit.
        function: FuncRef,
        /// Argument or result whose validation exhausted the budget.
        position: ContractPosition,
        /// Configured work limit for this run.
        limit: u64,
    },
    /// A type id immediate was out of bounds.
    TypeIdOutOfBounds,
    /// An element type id immediate was out of bounds.
    ElemTypeIdOutOfBounds,
    /// Immediate/provided arity mismatch.
    ArityMismatch,
    /// Host call failed.
    HostCallFailed {
        /// Host-call symbol.
        symbol: Box<str>,
        /// Signature hash carried by the host signature entry.
        sig_hash: crate::host::SigHash,
        /// Error returned by the host.
        error: HostError,
    },
    /// Host returned the wrong number of values.
    HostReturnArityMismatch {
        /// Expected number of return values.
        expected: u32,
        /// Actual number of return values, capped at `u32::MAX` for external replies.
        actual: u32,
    },
    /// A host delivery was started but abandoned before producing a complete outcome.
    /// This includes panic unwinding, including a host panicking inside a synchronous call
    /// while a turn drives it, and a polled asynchronous producer that was dropped or forgotten.
    /// Its external effects are unknown and cannot safely be retried. An answer to a yielded
    /// suspension that an observer's panic interrupted ends the same way.
    HostCallAbandoned,
    /// Integer cast overflow (e.g. `u64_to_i64` out of range).
    IntCastOverflow,
    /// A decimal did not have the scale an operation requires (`dec_to_i64`/`dec_to_u64` need scale 0).
    DecimalScaleMismatch,
    /// Decimal arithmetic overflowed (`mantissa` or `scale`).
    DecimalOverflow,
    /// Integer divide-by-zero.
    DivByZero,
    /// Signed integer division overflowed (`i64::MIN / -1`).
    IntDivOverflow,
    /// Float to int conversion encountered NaN or infinity.
    FloatToIntInvalid,
    /// `f32.clamp` or `f64.clamp` bounds were not ordered: `lo <= hi` was false, because
    /// `lo > hi` or a bound was NaN.
    ClampBoundsInvalid,
    /// `obj.key` read an object the host has no key for: [`Host::object_key`] returned
    /// `None`.
    NoObjectKey {
        /// The object.
        object: Obj,
    },
    /// `obj.convert` read an object the host cannot convert to the destination's host type:
    /// [`Host::convert_object`] returned `None`, or an object of another host type.
    NoObjectConversion {
        /// The object.
        object: Obj,
        /// The destination's host type.
        to: crate::program::HostTypeId,
        /// The host's answer: `None`, or an object of another host type.
        converted: Option<Obj>,
    },
    /// `obj.bytes_len`, `obj.bytes_get`, `obj.utf8_next` or `obj.utf8_prev` read an object the
    /// host exposes no bytes for:
    /// [`Host::object_bytes`] returned `None`.
    NoObjectBytes {
        /// The object.
        object: Obj,
    },

    /// `obj.field` read a field the host object has not, or `obj.set_field` stored into one
    /// the host refused: [`Host::object_field`] returned `None`, or [`Host::set_object_field`]
    /// returned `false`.
    NoObjectField {
        /// The object.
        object: Obj,
        /// The field.
        field: u32,
    },
    /// `global.get` read a global this computation has stored nothing in.
    GlobalUnset {
        /// The global's index.
        index: u32,
    },

    /// Index out of bounds (bytes/string ops).
    IndexOutOfBounds,
    /// String slice indices were not on UTF-8 character boundaries.
    StrNotCharBoundary,
    /// Invalid UTF-8 (runtime conversion).
    InvalidUtf8,
    /// Explicit trap instruction.
    TrapCode(u32),
    /// A host raised a tag that this VM never issued.
    UnknownTag {
        /// Requested tag.
        tag: TagRef,
    },
    /// An exception reference would cross the turn boundary.
    ///
    /// Entry functions, guest callbacks and the embedding exchange [`Value`]s, which cannot hold
    /// an exception reference. A callee whose signature contains `Exn` cannot be entered from
    /// outside the guest.
    ExceptionBoundary,
    /// A continuation reference would cross the turn boundary.
    ///
    /// Like exception references, continuations have no [`Value`] representation; a callee
    /// whose signature contains `Cont` cannot be entered from outside the guest.
    ContinuationBoundary,
    /// A continuation was resumed or bound after it was already consumed.
    ///
    /// Continuations are one-shot: `resume`, `resume_throw` and `cont.bind` consume theirs, and
    /// a suspension creates a new one. Every copy of a consumed reference is stale.
    ContinuationConsumed,
    /// A continuation's type differs from the call signature of the instruction consuming it.
    ///
    /// A continuation is typed by the values that resume it and the values it finally returns,
    /// compared with the signature's arguments and results after canonicalization.
    ContinuationSignatureMismatch {
        /// Expected signature, local to the consuming unit's program.
        signature: crate::program::CallSigId,
    },
    /// `suspend` found no `on` clause for its tag on any `resume` that encloses it.
    UnhandledSuspension {
        /// The suspended VM tag.
        tag: TagRef,
    },
    /// A suspension would capture a pending host request and the guest callback it entered.
    ///
    /// Continuations hold guest activations only; a host request cannot be suspended inside one.
    SuspensionAcrossHost {
        /// The suspended VM tag.
        tag: TagRef,
    },
    /// A guest exception escaped every activation of the turn.
    ///
    /// This is a guest-raised outcome rather than a VM failure. Its payload survives the
    /// turn's rollback as a detached snapshot.
    Uncaught(Box<UncaughtException>),
}

impl fmt::Display for Trap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FuelExceeded => write!(f, "fuel limit exceeded"),
            Self::CallDepthExceeded => write!(f, "call depth limit exceeded"),
            Self::FrameLimitExceeded { limit, resident } => write!(
                f,
                "frame limit exceeded: {resident} frames held of {limit} (Limits::max_frames)"
            ),
            Self::SavedComputationLimitExceeded { limit } => write!(
                f,
                "{limit} computations already saved (Limits::max_saved_computations)"
            ),
            Self::HostCallLimitExceeded => write!(f, "host call limit exceeded"),
            Self::AggregateWorkExceeded {
                limit,
                used,
                requested,
            } => write!(
                f,
                "aggregate work limit exceeded: {used} of {limit} nodes and fields used; construction requires {requested} more; increase Limits::max_aggregate_work or reduce aggregate construction"
            ),
            Self::AggregateSizeOverflow => {
                write!(f, "aggregate size or work calculation overflowed")
            }
            Self::PayloadWorkExceeded {
                limit,
                used,
                requested,
            } => write!(
                f,
                "payload work limit exceeded: {used} of {limit} logical bytes used; operation requires {requested} more; increase Limits::max_payload_work or reduce payload work"
            ),
            Self::PayloadSizeOverflow => write!(f, "payload size or work calculation overflowed"),
            Self::InvalidPc => write!(f, "invalid pc"),
            Self::UnknownUnit { unit } => write!(f, "unit #{} is not installed in this VM", unit.0),
            Self::UnitProgramMismatch { unit } => {
                write!(f, "unit #{} does not run this callable's program", unit.0)
            }
            Self::RegOutOfBounds => write!(f, "register out of bounds"),
            Self::ConstOutOfBounds => write!(f, "constant out of bounds"),
            Self::TypeMismatch { expected, actual } => {
                write!(f, "type mismatch (expected {expected:?}, got {actual:?})")
            }
            Self::CallableSignatureMismatch {
                signature,
                function,
            } => write!(
                f,
                "function #{} of unit #{} does not match indirect signature #{}",
                function.func.0, function.unit.0, signature.0
            ),
            Self::AggError(e) => write!(f, "aggregate error: {e}"),
            Self::ContractMismatch {
                function,
                position,
                error,
            } => {
                write!(f, "function #{} of unit #{}: ", function.func.0, function.unit.0)?;
                error.fmt_at(f, *position)
            }
            Self::ContractWorkExceeded {
                function,
                position,
                limit,
            } => write!(
                f,
                "aggregate contract work limit {limit} exceeded in function #{} of unit #{} at {position}",
                function.func.0,
                function.unit.0
            ),
            Self::TypeIdOutOfBounds => write!(f, "type id out of bounds"),
            Self::ElemTypeIdOutOfBounds => write!(f, "elem type id out of bounds"),
            Self::ArityMismatch => write!(f, "arity mismatch"),
            Self::HostCallFailed {
                symbol,
                sig_hash,
                error,
            } => write!(
                f,
                "host call failed: host_call={symbol} sig_hash={}: {error}",
                sig_hash.0
            ),
            Self::HostReturnArityMismatch { expected, actual } => {
                write!(
                    f,
                    "host return arity mismatch (expected {expected}, got {actual})"
                )
            }
            Self::HostCallAbandoned => f.write_str("host call delivery was abandoned; discard the computation rather than retrying its effects"),
            Self::IntCastOverflow => write!(f, "int cast overflow"),
            Self::DecimalScaleMismatch => write!(f, "decimal scale mismatch"),
            Self::DecimalOverflow => write!(f, "decimal overflow"),
            Self::DivByZero => write!(f, "divide by zero"),
            Self::IntDivOverflow => write!(f, "integer division overflow"),
            Self::FloatToIntInvalid => write!(f, "float to int invalid"),
            Self::ClampBoundsInvalid => write!(f, "clamp bounds invalid"),
            Self::NoObjectField { object, field } => write!(
                f,
                "the host has no field {field} for object {:#x} of host type {:#x}",
                object.handle.0, object.host_type.0
            ),
            Self::GlobalUnset { index } => {
                write!(f, "global {index} holds no value in this computation")
            }
            Self::NoObjectKey { object } => write!(
                f,
                "the host has no key for object {:#x} of host type {:#x}",
                object.handle.0, object.host_type.0
            ),
            Self::NoObjectConversion {
                object,
                to,
                converted,
            } => {
                write!(
                    f,
                    "the host cannot convert object {:#x} of host type {:#x} to host type {:#x}",
                    object.handle.0, object.host_type.0, to.0
                )?;
                if let Some(converted) = converted {
                    write!(
                        f,
                        ": it answered with host type {:#x}",
                        converted.host_type.0
                    )?;
                }
                Ok(())
            }
            Self::NoObjectBytes { object } => write!(
                f,
                "the host has no bytes for object {:#x} of host type {:#x}",
                object.handle.0, object.host_type.0
            ),
            Self::IndexOutOfBounds => write!(f, "index out of bounds"),
            Self::StrNotCharBoundary => write!(f, "string slice not on char boundary"),
            Self::InvalidUtf8 => write!(f, "invalid utf-8"),
            Self::TrapCode(code) => write!(f, "trap({code})"),
            Self::UnknownTag { tag } => {
                write!(f, "host raised tag#{}, which this VM never issued", tag.0)
            }
            Self::ExceptionBoundary => f.write_str(
                "exception references cannot cross the entry boundary",
            ),
            Self::ContinuationBoundary => f.write_str(
                "continuation references cannot cross the entry boundary",
            ),
            Self::ContinuationConsumed => f.write_str("continuation was already consumed"),
            Self::ContinuationSignatureMismatch { signature } => write!(
                f,
                "continuation type does not match call_sig {}",
                signature.0
            ),
            Self::UnhandledSuspension { tag } => {
                write!(f, "no handler for suspension to tag#{}", tag.0)
            }
            Self::SuspensionAcrossHost { tag } => write!(
                f,
                "suspension to tag#{} would capture a pending host request",
                tag.0
            ),
            Self::Uncaught(exception) => exception.fmt(f),
        }
    }
}

impl core::error::Error for Trap {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::HostCallFailed { error, .. } => Some(error),
            Self::AggError(error) => Some(error),
            Self::ContractMismatch { error, .. } => Some(error),
            _ => None,
        }
    }
}

/// A trap annotated with location information.
#[derive(Clone, Debug)]
pub struct TrapInfo {
    /// Installed unit whose program contains [`Self::func`].
    pub unit: UnitId,
    /// Function id.
    pub func: FuncId,
    /// Instruction boundary within the function.
    pub pc: Pc,
    /// The frontend's span for the instruction at [`Self::pc`], from the function's span table.
    ///
    /// This is the id the frontend marked with [`Asm::span`](crate::asm::Asm::span) before
    /// emitting that instruction, so a frontend maps a trap back to its source by this id alone.
    /// `None` when the function has no span marked at or before `pc`, or when the trap has no
    /// instruction (an unknown unit).
    pub span_id: Option<SpanId>,
    /// Trap kind.
    pub trap: Trap,
}

impl fmt::Display for TrapInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.span_id {
            Some(span) => write!(
                f,
                "trap at u{}:f{} pc={} span={span}: {}",
                self.unit.0, self.func.0, self.pc, self.trap
            ),
            None => write!(
                f,
                "trap at u{}:f{} pc={}: {}",
                self.unit.0, self.func.0, self.pc, self.trap
            ),
        }
    }
}

impl core::error::Error for TrapInfo {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        Some(&self.trap)
    }
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
struct RegBase {
    /// Base offset for the `bool` register bank.
    bools: usize,
    /// Base offset for the `i64` register bank.
    i64s: usize,
    /// Base offset for the `u64` register bank.
    u64s: usize,
    /// Base offset for the `f64` register bank.
    f64s: usize,
    /// Base offset for the 32-bit (`i32`, `u32`, `f32`) register bank.
    w32s: usize,
    /// Base offset for the `Decimal` register bank.
    decimals: usize,
    /// Base offset for the bytes-handle register bank.
    bytes: usize,
    /// Base offset for the string-handle register bank.
    strs: usize,
    /// Base offset for the host object register bank.
    objs: usize,
    /// Base offset for the aggregate-handle register bank.
    aggs: usize,
    /// Base offset for the function id register bank.
    funcs: usize,
    /// Base offset for the closure register bank.
    closures: usize,
    /// Base offset for the exception reference register bank.
    exns: usize,
    /// Base offset for the continuation register bank.
    conts: usize,
}

#[derive(Clone, Debug)]
struct Frame {
    /// Installed unit whose program this activation runs. It never changes.
    unit: UnitId,
    /// Current function id.
    func: FuncId,
    /// Current program counter (byte offset).
    pc: u32,
    /// Current instruction index within the verified instruction list.
    instr_ix: usize,
    /// Base offsets into each register bank for this frame's registers.
    base: RegBase,
    /// Return continuation for this frame.
    ///
    /// This is `None` for the entry frame and embedding callback roots.
    ///
    /// Design note: we intentionally keep this metadata compact and avoid storing duplicated
    /// caller frame state (`func`, `base`, `pc`, `instr_ix`) because the caller frame remains on
    /// stack while the callee executes.
    return_to: Option<ReturnTo>,
}

#[derive(Copy, Clone, Debug)]
struct ReturnTo {
    /// Destination return-register slice declared by the caller's `call` or `resume`.
    dst_rets: VRegSlice,
    /// Whether this frame is the root of a resumed continuation.
    ///
    /// Its caller waits at `resume` or `resume_throw`, whose `on` clauses handle suspensions
    /// from this frame and above. A return is an ordinary return to that caller.
    resumed: bool,
}

#[derive(Debug, Default)]
struct Registers {
    /// Arena backing bytes/strings and other out-of-line temporaries.
    arena: ValueArena,

    // Split register file by class (SoA).
    /// Boolean registers.
    bools: Vec<bool>,
    /// `i64` registers.
    i64s: Vec<i64>,
    /// `u64` registers.
    u64s: Vec<u64>,
    /// `f64` registers.
    f64s: Vec<f64>,
    /// 32-bit registers: `i32`, `u32` and `f32` values, stored as bits.
    w32s: Vec<u32>,
    /// Decimal registers.
    decimals: Vec<Decimal>,
    /// Bytes registers (handles into `arena`).
    bytes: Vec<BytesHandle>,
    /// String registers (handles into `arena`).
    strs: Vec<StrHandle>,
    /// Host object registers.
    objs: Vec<Obj>,
    /// Aggregate registers (handles into the aggregate heap).
    aggs: Vec<AggHandle>,
    /// Function registers.
    funcs: Vec<FuncRef>,
    /// Closure registers.
    closures: Vec<Closure>,
    /// The entry unit, which locates traps before the root frame exists.
    unit: UnitId,
    /// Exception reference registers; `None` only before initialization.
    exns: Vec<Option<Arc<Exception>>>,
    /// Exceptions raised so far in this turn; also the next raise's ordinal.
    raised: usize,
    /// Continuation registers, naming entries of [`Self::continuations`].
    conts: Vec<ContRef>,
    /// Suspended and unstarted continuations of this turn.
    continuations: continuations::Continuations,

    /// Call stack.
    frames: Frames,

    /// The values `global.set` stored, by unit and then index; inline values only, which
    /// hold nothing in the VM's heaps.
    globals: Vec<Vec<Option<Value>>>,
}

impl Registers {
    /// Drops the payloads a finished run computed, so an idle VM holds none of them.
    ///
    /// That includes continuations it abandoned, whose segments may hold exceptions, and the
    /// globals it stored, which belong to the finished computation. Frames and
    /// register banks keep their contents until the next run clears them; they hold only handles
    /// and scalars. Every buffer keeps its capacity for the next run.
    fn release_payloads(&mut self) {
        self.arena.clear();
        self.exns.clear();
        self.continuations.clear();
        self.clear_globals();
    }

    /// Bytes of buffer capacity held, excluding payloads.
    fn retained_bytes(&self) -> usize {
        capacity_bytes(&self.bools)
            + capacity_bytes(&self.i64s)
            + capacity_bytes(&self.u64s)
            + capacity_bytes(&self.f64s)
            + capacity_bytes(&self.w32s)
            + capacity_bytes(&self.decimals)
            + capacity_bytes(&self.bytes)
            + capacity_bytes(&self.strs)
            + capacity_bytes(&self.objs)
            + capacity_bytes(&self.aggs)
            + capacity_bytes(&self.funcs)
            + capacity_bytes(&self.closures)
            + capacity_bytes(&self.exns)
            + capacity_bytes(&self.conts)
            + self.frames.retained_bytes()
            + self.arena.retained_bytes()
            + self.continuations.retained_bytes()
            + capacity_bytes(&self.globals)
            + self.globals.iter().map(capacity_bytes).sum::<usize>()
    }

    fn clear(&mut self) {
        self.frames.clear();
        self.bools.clear();
        self.i64s.clear();
        self.u64s.clear();
        self.f64s.clear();
        self.w32s.clear();
        self.decimals.clear();
        self.bytes.clear();
        self.strs.clear();
        self.objs.clear();
        self.aggs.clear();
        self.funcs.clear();
        self.closures.clear();
        self.exns.clear();
        self.conts.clear();
        self.continuations.clear();
        self.raised = 0;
        self.arena.clear();
        self.clear_globals();
    }

    /// The value `global.set` stored in `unit`'s global `index`, if any.
    #[inline]
    fn global(&self, unit: UnitId, index: u32) -> Option<&Value> {
        self.globals
            .get(unit.0 as usize)?
            .get(index as usize)?
            .as_ref()
    }

    /// Stores `value` in `unit`'s global `index`, below `count`, the unit's program's
    /// [`VerifiedProgram::global_count`]. The unit's globals are sized to `count` at its first
    /// store, so a program pays for the globals it names, as for its registers.
    fn set_global(&mut self, unit: UnitId, index: u32, count: u32, value: Value) {
        let unit = unit.0 as usize;
        if self.globals.len() <= unit {
            self.globals.resize_with(unit + 1, Vec::new);
        }
        let globals = &mut self.globals[unit];
        if globals.is_empty() {
            globals.resize(count as usize, None);
        }
        globals[index as usize] = Some(value);
    }

    /// Unsets every global, keeping the storage for the next computation.
    fn clear_globals(&mut self) {
        for globals in &mut self.globals {
            globals.clear();
        }
    }

    /// The value in `src`, which the verifier proved holds an inline value
    /// ([`ValueType::is_inline`]).
    fn read_inline_value(&self, base: RegBase, src: VReg) -> Value {
        match src {
            VReg::Bool(r) => Value::Bool(self.read_bool(base, r)),
            VReg::I64(r) => Value::I64(self.read_i64(base, r)),
            VReg::U64(r) => Value::U64(self.read_u64(base, r)),
            VReg::F64(r) => Value::F64(self.read_f64(base, r)),
            VReg::I32(r) => Value::I32(self.read_i32(base, r)),
            VReg::U32(r) => Value::U32(self.read_u32(base, r)),
            VReg::F32(r) => Value::F32(self.read_f32(base, r)),
            VReg::Decimal(r) => Value::Decimal(self.read_decimal(base, r)),
            VReg::Obj(r) => Value::Obj(self.read_obj(base, r)),
            VReg::Func(r) => Value::Func(self.read_func(base, r)),
            VReg::Unit
            | VReg::Bytes(_)
            | VReg::Str(_)
            | VReg::Agg(_)
            | VReg::Closure(_)
            | VReg::Exn(_)
            | VReg::Cont(_) => unreachable!("the verifier admits only inline registers"),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct ReturnSite {
    location: TraceLocation,
    span: Option<u64>,
}

enum Progress {
    Suspended,
    AwaitingHost,
    /// A suspension reached the root and waits for the embedding to handle it.
    AwaitingHandler,
    Returned(ReturnSite),
}

/// A simple register VM.
pub struct Vm<H: Host> {
    host: H,
    limits: Limits,

    /// Installed code. Append-only: frames and values name units by index.
    units: UnitTable,

    /// Retained aggregates and temporary allocations from the active run.
    memory: ProgramMemory,

    /// Value groups the embedding registered as collection roots.
    roots: roots::RootTable,

    /// Computations saved between leases.
    saved: saved::Store,

    /// Execution state between runs; `None` while a run or turn has it on loan.
    exec: Option<Box<Exec>>,
    /// The run or turn that has the execution state, if any.
    lease: Option<exec::Lease>,
    /// Identities handed to resumable stacks so far.
    stacks: u64,
    /// This VM's identity, which activation IDs and registered groups carry so another VM's
    /// cannot be mistaken for its own.
    identity: Arc<()>,
    /// A number no other VM in this process had, which computation, stack and request IDs
    /// carry. Unlike an address, it is never reused after the VM is dropped.
    number: u64,
}

/// Numbers a new VM; no two VMs in a process get the same number.
fn next_vm_number() -> u64 {
    use core::sync::atomic::Ordering;
    #[cfg(target_has_atomic = "64")]
    {
        static NEXT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(1);
        NEXT.fetch_add(1, Ordering::Relaxed)
    }
    // Without 64-bit atomics, numbers repeat only after `usize::MAX` VMs.
    #[cfg(not(target_has_atomic = "64"))]
    {
        static NEXT: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(1);
        NEXT.fetch_add(1, Ordering::Relaxed) as u64
    }
}

impl<H: Host> fmt::Debug for Vm<H> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Vm")
            .field("limits", &self.limits)
            .finish_non_exhaustive()
    }
}

/// Per-run trace state; scope storage allocates only when scope tracing is enabled.
///
/// Keeping this out of the VM's lent execution state avoids storing borrowed trace state in the
/// long-lived register file while still flattening VM hot-loop tracing code.
struct TraceCtx<'a> {
    mask: TraceMask,
    sink: Option<&'a mut (dyn TraceSink + 'a)>,
    scopes: Vec<(ScopeKind, usize)>,
    pending: Option<TraceLocation>,
}

impl<'a> TraceCtx<'a> {
    #[inline]
    fn new(mask: TraceMask, sink: Option<&'a mut dyn TraceSink>) -> Self {
        Self::with_observer(mask, sink)
    }

    fn with_observer(mask: TraceMask, sink: Option<&'a mut (dyn TraceSink + 'a)>) -> Self {
        Self {
            mask,
            sink,
            scopes: Vec::new(),
            pending: None,
        }
    }

    #[inline(always)]
    fn enabled(&self, mask: TraceMask) -> bool {
        self.mask.contains(mask) && self.sink.is_some()
    }

    #[inline]
    fn active(&self) -> bool {
        self.enabled(TraceMask::INSTR)
            || self.enabled(TraceMask::CALL)
            || self.enabled(TraceMask::HOST)
            || self.enabled(TraceMask::VALUES)
            || self.enabled(TraceMask::REGISTERS)
    }

    #[inline]
    fn run_start(&mut self, program: &Program, entry: FuncRef, arg_count: usize) {
        if self.mask != TraceMask::NONE
            && let Some(sink) = self.sink.as_mut()
        {
            sink.run_mask(program, self.mask);
        }
        if self.enabled(TraceMask::RUN)
            && let Some(t) = self.sink.as_mut()
        {
            let t: &mut dyn TraceSink = &mut **t;
            t.run_start(program, entry, arg_count);
        }
    }

    #[inline]
    fn run_end(&mut self, program: &Program, outcome: TraceOutcome<'_>) {
        if self.enabled(TraceMask::RUN)
            && let Some(t) = self.sink.as_mut()
        {
            let t: &mut dyn TraceSink = &mut **t;
            t.run_end(program, outcome);
        }
    }

    #[inline]
    fn values<'event>(&mut self, program: &Program, event: impl FnOnce() -> ValueEvent<'event>) {
        if self.enabled(TraceMask::VALUES)
            && let Some(sink) = self.sink.as_mut()
        {
            sink.values(program, event());
        }
    }

    #[inline]
    fn instr_if_enabled(
        &mut self,
        program: &Program,
        location: TraceLocation,
        next_pc: u32,
        span_id: Option<u64>,
        opcode: u16,
    ) {
        if self.enabled(TraceMask::INSTR)
            && let Some(t) = self.sink.as_mut()
        {
            let t: &mut dyn TraceSink = &mut **t;
            self.pending = Some(location);
            t.instr(
                program,
                location,
                Pc(next_pc),
                span_id_at_boundary(span_id),
                opcode,
            );
        }
    }

    #[inline]
    fn call_scope_enter_if_enabled(
        &mut self,
        program: &Program,
        depth: usize,
        location: TraceLocation,
        span_id: Option<u64>,
        caller: Option<TraceLocation>,
    ) {
        if self.enabled(TraceMask::CALL)
            && let Some(t) = self.sink.as_mut()
        {
            let t: &mut dyn TraceSink = &mut **t;
            let func = FuncRef::new(location.unit, location.func);
            self.scopes
                .push((ScopeKind::CallFrame { func, caller }, depth));
            t.scope_enter(
                program,
                ScopeKind::CallFrame { func, caller },
                depth,
                location,
                span_id_at_boundary(span_id),
            );
        }
    }

    #[inline]
    fn call_scope_exit_if_enabled(
        &mut self,
        program: &Program,
        depth: usize,
        location: TraceLocation,
        span_id: Option<u64>,
    ) {
        if self.enabled(TraceMask::CALL)
            && let Some(t) = self.sink.as_mut()
        {
            let t: &mut dyn TraceSink = &mut **t;
            let (kind, _) = self.scopes.pop().expect("entered call frame");
            t.scope_exit(
                program,
                kind,
                depth,
                location,
                span_id_at_boundary(span_id),
                TraceOutcome::Ok,
            );
        }
    }

    #[inline]
    fn host_scope_enter_if_enabled(
        &mut self,
        program: &Program,
        host_sig: crate::program::HostSigId,
        symbol: crate::program::SymbolId,
        sig_hash: crate::host::SigHash,
        depth: usize,
        location: TraceLocation,
        span_id: Option<u64>,
    ) {
        if self.enabled(TraceMask::HOST)
            && let Some(t) = self.sink.as_mut()
        {
            let t: &mut dyn TraceSink = &mut **t;
            self.scopes.push((
                ScopeKind::HostCall {
                    host_sig,
                    symbol,
                    sig_hash,
                },
                depth,
            ));
            t.scope_enter(
                program,
                ScopeKind::HostCall {
                    host_sig,
                    symbol,
                    sig_hash,
                },
                depth,
                location,
                span_id_at_boundary(span_id),
            );
        }
    }

    #[inline]
    fn host_scope_exit_if_enabled(
        &mut self,
        program: &Program,
        host_sig: crate::program::HostSigId,
        symbol: crate::program::SymbolId,
        sig_hash: crate::host::SigHash,
        depth: usize,
        location: TraceLocation,
        span_id: Option<u64>,
    ) {
        if self.enabled(TraceMask::HOST)
            && let Some(t) = self.sink.as_mut()
        {
            let t: &mut dyn TraceSink = &mut **t;
            self.scopes.pop();
            t.scope_exit(
                program,
                ScopeKind::HostCall {
                    host_sig,
                    symbol,
                    sig_hash,
                },
                depth,
                location,
                span_id_at_boundary(span_id),
                TraceOutcome::Ok,
            );
        }
    }
    fn instr_end(
        &mut self,
        program: &Program,
        next: Option<TraceLocation>,
        outcome: TraceOutcome<'_>,
    ) {
        if let Some(location) = self.pending.take()
            && let Some(sink) = self.sink.as_mut()
        {
            sink.instr_end(program, location, next, outcome);
        }
    }

    fn unwind(
        &mut self,
        units: &UnitTable,
        location: TraceLocation,
        span_id: Option<u64>,
        outcome: TraceOutcome<'_>,
    ) {
        // A call (including a tail call at the root) may have crossed units. The
        // location and its program must agree even when closing an ancestor scope.
        let program = units.unit(location.unit).program.program();
        // A host failure/cancellation closes the host scope before its instruction attempt.
        if matches!(self.scopes.last(), Some((ScopeKind::HostCall { .. }, _))) {
            let (kind, depth) = self.scopes.pop().expect("open host scope");
            if let Some(sink) = self.sink.as_mut() {
                sink.scope_exit(
                    program,
                    kind,
                    depth,
                    location,
                    span_id_at_boundary(span_id),
                    outcome,
                );
            }
        }
        self.instr_end(program, None, outcome);
        while let Some((kind, depth)) = self.scopes.pop() {
            if let Some(sink) = self.sink.as_mut() {
                sink.scope_exit(
                    program,
                    kind,
                    depth,
                    location,
                    span_id_at_boundary(span_id),
                    outcome,
                );
            }
        }
    }

    fn cancel(&mut self, units: &UnitTable, location: TraceLocation, span_id: Option<u64>) {
        self.unwind(units, location, span_id, TraceOutcome::Cancelled);
    }

    /// Stops observing a computation that keeps running, leaving what is open open.
    ///
    /// The sink leaves first, so that `release` is its last event even if it panics and the
    /// computation is cancelled instead.
    fn release(&mut self, program: &Program) {
        let sink = self.sink.take();
        self.scopes.clear();
        self.pending = None;
        if self.mask != TraceMask::NONE
            && let Some(sink) = sink
        {
            sink.release(program);
        }
    }

    /// Joins a computation that is already running, as if this observer had watched it from
    /// its entry: adopts what its subscription would have open now and reports it.
    ///
    /// Frames' call scopes are open unless the computation waits at a yielded suspension, which
    /// closed them; a waiting host request adds its host scope and its outstanding instruction
    /// attempt. Guest callbacks waiting below the request are not supported here: the caller
    /// refuses to attach observers to them.
    fn attach(
        &mut self,
        units: &UnitTable,
        entry: FuncRef,
        ctx: &Registers,
        control: &ExecutionControl,
    ) {
        if self.mask == TraceMask::NONE || self.sink.is_none() {
            return;
        }
        let mut open = Vec::new();
        if control.pending_suspension.is_none() && self.enabled(TraceMask::CALL) {
            for (index, frame) in ctx.frames.iter().enumerate() {
                // Where the frame's scope was entered: its function's first instruction.
                let body = units
                    .unit(frame.unit)
                    .program
                    .verified(frame.func)
                    .expect("active verified function");
                open.push(crate::trace::OpenScope {
                    program: units.unit(frame.unit).program.program(),
                    kind: ScopeKind::CallFrame {
                        func: FuncRef::new(frame.unit, frame.func),
                        caller: control.caller(index),
                    },
                    depth: index + 1,
                    location: TraceLocation {
                        unit: frame.unit,
                        func: frame.func,
                        pc: Pc(body.pc_at_ix(0).unwrap_or(0)),
                    },
                    span_id: body.span_at_ix(0),
                });
            }
        }
        let waiting = control.pending_host;
        if let Some(pending) = waiting
            && self.enabled(TraceMask::HOST)
        {
            open.push(crate::trace::OpenScope {
                program: units.unit(pending.location.unit).program.program(),
                kind: ScopeKind::HostCall {
                    host_sig: pending.import,
                    symbol: pending.symbol,
                    sig_hash: pending.signature,
                },
                depth: pending.depth,
                location: pending.location,
                span_id: span_id_at_boundary(pending.span),
            });
        }
        let attempt = waiting
            .filter(|_| self.enabled(TraceMask::INSTR))
            .map(|pending| pending.location);
        self.scopes = open.iter().map(|scope| (scope.kind, scope.depth)).collect();
        self.pending = attempt;
        let program = units.unit(entry.unit).program.program();
        let mask = self.mask;
        let sink = self.sink.as_mut().expect("checked above");
        sink.run_mask(program, mask);
        sink.attach(
            program,
            crate::trace::Attachment {
                entry,
                scopes: &open,
                attempt,
            },
        );
    }

    #[inline]
    fn finish(&mut self, units: &UnitTable, outcome: TraceOutcome<'_>) {
        if let TraceOutcome::Trap(error) = outcome {
            self.unwind(
                units,
                TraceLocation {
                    unit: error.unit,
                    func: error.func,
                    pc: error.pc,
                },
                error.span_id.map(SpanId::get),
                outcome,
            );
        }
        debug_assert!(
            self.pending.is_none(),
            "every instruction attempt must complete"
        );
        debug_assert!(self.scopes.is_empty(), "every entered scope must close");
    }
}

/// Runs one instruction's `read` on `object`'s bytes, borrowed from `host`
/// ([`Host::object_bytes`]), after reporting the host's answer to value observers.
///
/// The slice is borrowed only while `read` runs. `None` means the host has no bytes for the
/// object. `read` answers a small value rather than a [`Trap`], which keeps the hot path's
/// returns in registers.
#[inline(always)]
fn read_object_bytes<H: Host, P: TracePolicy, R>(
    host: &H,
    trace: &mut TraceCtx<'_>,
    program: &Program,
    location: TraceLocation,
    object: Obj,
    read: impl FnOnce(&[u8]) -> R,
) -> Option<R> {
    host.object_bytes(object, |bytes| {
        P::values(trace, program, || ValueEvent::ObjectBytes {
            location,
            object,
            bytes,
        });
        bytes.map(read)
    })
}

trait TracePolicy {
    type RegisterState: Default;

    #[inline(always)]
    fn values_enabled(_trace: &TraceCtx<'_>) -> bool {
        false
    }

    #[inline(always)]
    fn registers(
        _register_state: &mut Self::RegisterState,
        _trace: &mut TraceCtx<'_>,
        _program: &Program,
        _ctx: &Registers,
        _location: TraceLocation,
        _base: RegBase,
        _sources: ValueSources<'_>,
        _phase: crate::trace::RegisterPhase,
    ) {
    }
    #[inline(always)]
    fn values<'a>(
        _trace: &mut TraceCtx<'_>,
        _program: &Program,
        _event: impl FnOnce() -> ValueEvent<'a>,
    ) {
    }

    #[inline(always)]
    fn instr_end(_trace: &mut TraceCtx<'_>, _program: &Program, _next: Option<TraceLocation>) {}

    fn instr(
        trace: &mut TraceCtx<'_>,
        program: &Program,
        location: TraceLocation,
        next_pc: u32,
        span_id: Option<u64>,
        opcode: u16,
    );

    fn call_scope_enter(
        trace: &mut TraceCtx<'_>,
        program: &Program,
        depth: usize,
        location: TraceLocation,
        span_id: Option<u64>,
        caller: Option<TraceLocation>,
    );

    fn call_scope_exit(
        trace: &mut TraceCtx<'_>,
        program: &Program,
        depth: usize,
        location: TraceLocation,
        span_id: Option<u64>,
    );

    fn host_scope_enter(
        trace: &mut TraceCtx<'_>,
        program: &Program,
        host_sig: crate::program::HostSigId,
        symbol: crate::program::SymbolId,
        sig_hash: crate::host::SigHash,
        depth: usize,
        location: TraceLocation,
        span_id: Option<u64>,
    );

    fn host_scope_exit(
        trace: &mut TraceCtx<'_>,
        program: &Program,
        host_sig: crate::program::HostSigId,
        symbol: crate::program::SymbolId,
        sig_hash: crate::host::SigHash,
        depth: usize,
        location: TraceLocation,
        span_id: Option<u64>,
    );
}

struct NoTracePolicy;
struct WithTracePolicy;

impl TracePolicy for NoTracePolicy {
    type RegisterState = ();

    #[inline(always)]
    fn instr(
        _trace: &mut TraceCtx<'_>,
        _program: &Program,
        _location: TraceLocation,
        _next_pc: u32,
        _span_id: Option<u64>,
        _opcode: u16,
    ) {
    }

    #[inline(always)]
    fn call_scope_enter(
        _trace: &mut TraceCtx<'_>,
        _program: &Program,
        _depth: usize,
        _location: TraceLocation,
        _span_id: Option<u64>,
        _caller: Option<TraceLocation>,
    ) {
    }

    #[inline(always)]
    fn call_scope_exit(
        _trace: &mut TraceCtx<'_>,
        _program: &Program,
        _depth: usize,
        _location: TraceLocation,
        _span_id: Option<u64>,
    ) {
    }

    #[inline(always)]
    fn host_scope_enter(
        _trace: &mut TraceCtx<'_>,
        _program: &Program,
        _host_sig: crate::program::HostSigId,
        _symbol: crate::program::SymbolId,
        _sig_hash: crate::host::SigHash,
        _depth: usize,
        _location: TraceLocation,
        _span_id: Option<u64>,
    ) {
    }

    #[inline(always)]
    fn host_scope_exit(
        _trace: &mut TraceCtx<'_>,
        _program: &Program,
        _host_sig: crate::program::HostSigId,
        _symbol: crate::program::SymbolId,
        _sig_hash: crate::host::SigHash,
        _depth: usize,
        _location: TraceLocation,
        _span_id: Option<u64>,
    ) {
    }
}

impl TracePolicy for WithTracePolicy {
    type RegisterState = observations::RegisterState;

    #[inline(always)]
    fn values_enabled(trace: &TraceCtx<'_>) -> bool {
        trace.enabled(TraceMask::VALUES)
    }

    #[inline(always)]
    fn registers(
        register_state: &mut Self::RegisterState,
        trace: &mut TraceCtx<'_>,
        program: &Program,
        ctx: &Registers,
        location: TraceLocation,
        base: RegBase,
        sources: ValueSources<'_>,
        phase: crate::trace::RegisterPhase,
    ) {
        observations::emit(
            register_state,
            trace,
            program,
            ctx,
            location,
            base,
            sources,
            phase,
        );
    }
    #[inline(always)]
    fn values<'a>(
        trace: &mut TraceCtx<'_>,
        program: &Program,
        event: impl FnOnce() -> ValueEvent<'a>,
    ) {
        trace.values(program, event);
    }

    #[inline(always)]
    fn instr_end(trace: &mut TraceCtx<'_>, program: &Program, next: Option<TraceLocation>) {
        trace.instr_end(program, next, TraceOutcome::Ok);
    }

    #[inline(always)]
    fn instr(
        trace: &mut TraceCtx<'_>,
        program: &Program,
        location: TraceLocation,
        next_pc: u32,
        span_id: Option<u64>,
        opcode: u16,
    ) {
        trace.instr_if_enabled(program, location, next_pc, span_id, opcode);
    }

    #[inline(always)]
    fn call_scope_enter(
        trace: &mut TraceCtx<'_>,
        program: &Program,
        depth: usize,
        location: TraceLocation,
        span_id: Option<u64>,
        caller: Option<TraceLocation>,
    ) {
        trace.call_scope_enter_if_enabled(program, depth, location, span_id, caller);
    }

    #[inline(always)]
    fn call_scope_exit(
        trace: &mut TraceCtx<'_>,
        program: &Program,
        depth: usize,
        location: TraceLocation,
        span_id: Option<u64>,
    ) {
        trace.call_scope_exit_if_enabled(program, depth, location, span_id);
    }

    #[inline(always)]
    fn host_scope_enter(
        trace: &mut TraceCtx<'_>,
        program: &Program,
        host_sig: crate::program::HostSigId,
        symbol: crate::program::SymbolId,
        sig_hash: crate::host::SigHash,
        depth: usize,
        location: TraceLocation,
        span_id: Option<u64>,
    ) {
        trace.host_scope_enter_if_enabled(
            program, host_sig, symbol, sig_hash, depth, location, span_id,
        );
    }

    #[inline(always)]
    fn host_scope_exit(
        trace: &mut TraceCtx<'_>,
        program: &Program,
        host_sig: crate::program::HostSigId,
        symbol: crate::program::SymbolId,
        sig_hash: crate::host::SigHash,
        depth: usize,
        location: TraceLocation,
        span_id: Option<u64>,
    ) {
        trace.host_scope_exit_if_enabled(
            program, host_sig, symbol, sig_hash, depth, location, span_id,
        );
    }
}

impl<H: Host> Vm<H> {
    /// Creates a new VM with `host` and `limits`.
    #[must_use]
    pub fn new(host: H, limits: Limits) -> Self {
        let identity = Arc::new(());
        let number = next_vm_number();
        Self {
            host,
            limits,
            units: UnitTable::default(),
            memory: ProgramMemory::new(),
            roots: roots::RootTable::default(),
            saved: saved::Store::new(number),
            exec: None,
            lease: None,
            stacks: 0,
            identity,
            number,
        }
    }

    /// Executes the installed function `entry` with `args` as value arguments.
    ///
    /// Install the program first with [`Self::install`]; `entry` names a function in that unit.
    ///
    /// Convention:
    /// - `r0` is the effect token (initialized to `Unit` at entry).
    /// - value args are placed in `r1..=rN` where `N = entry.arg_count`.
    ///
    /// Tracing is controlled by `trace_mask`; pass `None` for `trace` to disable tracing.
    ///
    /// Even for verified bytecode, host calls are a trust boundary, so the VM validates host ABI
    /// conformance (return arity and return types) at runtime.
    ///
    /// An incorrect entry argument count traps with [`Trap::ArityMismatch`]. An unknown entry
    /// function traps with [`Trap::InvalidPc`], and a unit this VM did not install traps with
    /// [`Trap::UnknownUnit`] before any observation.
    ///
    /// Only new aggregates reachable from returned values survive a successful run. Traps
    /// discard all aggregates allocated during the run. Previously retained values stay valid
    /// until an explicit [`Self::collect`]; register them with [`Self::root`] to keep them.
    /// Host argument handles are borrowed for the call; use [`HostContext::retain`] for durable
    /// host state. A returned dangling aggregate or closure environment traps at `ret`.
    pub fn run(
        &mut self,
        entry: FuncRef,
        args: &[Value],
        trace_mask: TraceMask,
        trace: Option<&mut dyn TraceSink>,
    ) -> Result<Vec<Value>, TrapInfo> {
        let mut outputs = Vec::new();
        self.run_into(entry, args, &mut outputs, trace_mask, trace, None)?;
        Ok(outputs)
    }

    /// Executes an installed function, appending its returns to `outputs`.
    ///
    /// This is [`Self::run`] for embeddings that run often: it allocates nothing of its own and
    /// takes resource accesses too. Clear `outputs` before calling to replace previous results
    /// while keeping its capacity. A trap preserves its original contents. Successful calls
    /// append in signature order; aggregate handles remain valid in this VM's heap until an
    /// explicit [`Self::collect`]. The VM keeps its register file and other execution state
    /// between runs, so repeated runs reuse their buffers. Entry validation follows
    /// [`Self::run`]'s rules.
    pub fn run_into(
        &mut self,
        entry: FuncRef,
        args: &[Value],
        outputs: &mut Vec<Value>,
        trace_mask: TraceMask,
        trace: Option<&mut dyn TraceSink>,
        access: Option<&mut dyn AccessSink>,
    ) -> Result<(), TrapInfo> {
        let program = Arc::clone(self.entry_program(entry.unit)?);
        let program = &*program;
        let unit = entry.unit;
        let entry = entry.func;
        self.settle();
        let checkpoint = self.memory.checkpoint();
        let mut exec = self.lend(checkpoint);
        exec.fill();
        let Exec {
            ctx,
            control,
            budget,
        } = &mut *exec;
        budget.reset(&self.limits);
        budget.limit_frames(self.saved.resident_frames());
        control.start_run();
        let original_len = outputs.len();
        let program_ref = program.program();
        let mut trace = TraceCtx::new(trace_mask, trace);
        trace.run_start(program_ref, FuncRef::new(unit, entry), args.len());

        // Keep two interpreter-loop instantiations: one no-trace fast path and one trace-capable
        // path with per-mask checks, instead of specializing every trace-mask combination.
        let trace_active = trace.active();

        let result = if trace_active {
            trace.values(program_ref, || ValueEvent::Entry {
                entry: FuncRef::new(unit, entry),
                args,
                aggregates: self.memory.aggs(),
                limits: &self.limits,
                resident_frames: self.saved.resident_frames(),
                yields_suspensions: false,
                work: DataWork::default(),
                units: self.units(),
            });
            self.run_body::<WithTracePolicy>(
                ctx, budget, control, program, unit, entry, args, outputs, checkpoint, &mut trace,
                access,
            )
        } else {
            self.run_body::<NoTracePolicy>(
                ctx, budget, control, program, unit, entry, args, outputs, checkpoint, &mut trace,
                access,
            )
        };

        let outcome = match &result {
            Ok(_) => TraceOutcome::Ok,
            Err(e) => TraceOutcome::Trap(e),
        };
        if result.is_err() {
            budget.frames -= ctx.held_frames();
            budget.contract_scratch.clear_proofs();
            self.memory.rollback(checkpoint);
            outputs.truncate(original_len);
        }
        // The run's outcome is settled; an observer that panics below cannot undo it.
        ctx.release_payloads();
        self.restore(exec);
        trace.finish(&self.units, outcome);
        trace.run_end(program_ref, outcome);

        result
    }

    /// The program of an entry unit, or the trap for a unit this VM did not install.
    fn entry_program(&self, unit: UnitId) -> Result<&Arc<VerifiedProgram>, TrapInfo> {
        self.units
            .get(unit)
            .map(|unit| &unit.program)
            .ok_or(TrapInfo {
                unit,
                func: FuncId(0),
                pc: Pc(0),
                span_id: None,
                trap: Trap::UnknownUnit { unit },
            })
    }

    #[inline]
    fn run_body<P: TracePolicy>(
        &mut self,
        ctx: &mut Registers,
        budget: &mut Budget,
        control: &mut ExecutionControl,
        program: &VerifiedProgram,
        unit: UnitId,
        entry: FuncId,
        args: &[Value],
        outputs: &mut Vec<Value>,
        checkpoint: Checkpoint,
        trace: &mut TraceCtx<'_>,
        access: Option<&mut dyn AccessSink>,
    ) -> Result<(), TrapInfo> {
        self.initialize_run::<P>(ctx, budget, program, unit, entry, args, trace)?;
        let mut register_state = P::RegisterState::default();
        let first_output = outputs.len();
        let progress = self.execute_loop::<P, false>(
            ctx,
            budget,
            entry,
            args,
            outputs,
            trace,
            access,
            &mut register_state,
            control,
        )?;
        let Progress::Returned(site) = progress else {
            unreachable!("synchronous execution cannot suspend");
        };
        self.commit_return::<P>(
            ctx,
            budget,
            checkpoint,
            &mut outputs[first_output..],
            trace,
            site,
        )
    }

    #[inline]
    fn initialize_run<P: TracePolicy>(
        &mut self,
        ctx: &mut Registers,
        budget: &mut Budget,
        program: &VerifiedProgram,
        unit: UnitId,
        entry: FuncId,
        args: &[Value],
        trace: &mut TraceCtx<'_>,
    ) -> Result<(), TrapInfo> {
        let program_ref = program.program();
        ctx.clear();
        ctx.unit = unit;

        let entry_vf = program
            .verified(entry)
            .ok_or_else(|| ctx.trap(entry, 0, None, Trap::InvalidPc))?;
        validate_entry_args(entry_vf, args).map_err(|t| ctx.trap(entry, 0, None, t))?;
        budget
            .admit_frame()
            .map_err(|trap| ctx.trap(entry, 0, entry_vf.span_at_ix(0).map(|id| id.get()), trap))?;
        let entry_base = ctx.alloc_frame(entry_vf);
        ctx.init_args(entry_base, entry_vf, args)
            .map_err(|t| ctx.trap(entry, 0, None, t))?;
        self.check_arg_contracts(ctx, budget, unit, entry, entry_vf, entry_base)
            .map_err(|t| ctx.trap(entry, 0, entry_vf.span_at_ix(0).map(|id| id.get()), t))?;
        budget.frames += 1;
        ctx.frames.push(Frame {
            unit,
            func: entry,
            pc: entry_vf.pc_at_ix(0).unwrap_or(0),
            instr_ix: 0,
            base: entry_base,
            return_to: None,
        });

        P::call_scope_enter(
            trace,
            program_ref,
            ctx.frames.len(),
            TraceLocation {
                unit,
                func: entry,
                pc: Pc(entry_vf.pc_at_ix(0).unwrap_or(0)),
            },
            entry_vf.span_at_ix(0).map(|id| id.get()),
            None,
        );

        Ok(())
    }

    fn execute_loop<P: TracePolicy, const YIELD: bool>(
        &mut self,
        ctx: &mut Registers,
        budget: &mut Budget,
        entry: FuncId,
        args: &[Value],
        outputs: &mut Vec<Value>,
        trace: &mut TraceCtx<'_>,
        mut access: Option<&mut dyn AccessSink>,
        register_state: &mut P::RegisterState,
        control: &mut ExecutionControl,
    ) -> Result<Progress, TrapInfo> {
        let root_args = args;
        let output_start = outputs.len();
        // The program of the unit the top frame runs. Frames of different units interleave on
        // one stack; the program is reloaded only when control crosses into another unit.
        let Some(top) = ctx.frames.last() else {
            return Err(ctx.trap(entry, 0, None, Trap::InvalidPc));
        };
        let mut loaded_unit = top.unit;
        let mut current: &Unit = self.units.unit(loaded_unit);
        let mut program: &VerifiedProgram = &current.program;

        // The top frame's index, unit, function, register base and verified body, kept between
        // instructions and looked up again only when the frame stack's epoch moves: a frame
        // keeps its unit, function and base for its whole life, so only a call, return, unwind,
        // continuation switch or callback, each of which moves the epoch, can change them.
        macro_rules! top_frame {
            () => {{
                let Some(top) = ctx.frames.last() else {
                    return Err(ctx.trap(entry, 0, None, Trap::InvalidPc));
                };
                if top.unit != loaded_unit {
                    loaded_unit = top.unit;
                    current = self.units.unit(loaded_unit);
                    program = &current.program;
                }
                let Some(vf) = program.verified(top.func) else {
                    let (func, pc) = (top.func, top.pc);
                    let span_id = ctx.span_at(program.program(), func, pc);
                    return Err(ctx.trap(func, pc, span_id, Trap::InvalidPc));
                };
                (
                    ctx.frames.epoch(),
                    ctx.frames.len() - 1,
                    top.unit,
                    top.func,
                    top.base,
                    vf,
                )
            }};
        }
        let (mut epoch, mut frame_index, mut unit_id, mut func_id, mut base, mut vf) = top_frame!();

        loop {
            if YIELD {
                if control.remaining == 0 {
                    return Ok(Progress::Suspended);
                }
                control.remaining -= 1;
            }
            if epoch != ctx.frames.epoch() {
                (epoch, frame_index, unit_id, func_id, base, vf) = top_frame!();
            }
            debug_assert!(
                ctx.frames.len() == frame_index + 1
                    && ctx.frames[frame_index].unit == unit_id
                    && ctx.frames[frame_index].func == func_id
                    && ctx.frames[frame_index].base == base
                    && loaded_unit == unit_id
                    && program
                        .verified(func_id)
                        .is_some_and(|body| core::ptr::eq(body, vf)),
                "the kept top frame is the frame stack's top"
            );
            let program_ref = program.program();
            if budget.fuel == 0 {
                return Err(ctx.trap(
                    ctx.cur_func(),
                    ctx.cur_pc(),
                    ctx.cur_span(program_ref),
                    Trap::FuelExceeded,
                ));
            }
            budget.fuel -= 1;

            let (pc, instr_ix) = {
                let f = &ctx.frames[frame_index];
                (f.pc, f.instr_ix)
            };

            // Keep span ids as plain `u64` in the dispatch loop: carrying `SpanId`/`NonZeroU64`
            // through this hot path caused measurable regressions in branch-heavy benchmarks.
            // The verifier/program pipeline still enforces non-zero span ids via `SpanId`.
            let span_id = vf.span_at_ix(instr_ix).map(|id| id.get());
            let (instr, actual_pc, next_pc) = vf.fetch_at_ix(instr_ix).ok_or_else(|| {
                let trap_span = span_id.or_else(|| ctx.span_at(program_ref, func_id, pc));
                ctx.trap(func_id, pc, trap_span, Trap::InvalidPc)
            })?;
            debug_assert_eq!(
                pc, actual_pc,
                "frame pc must match verified instruction offset"
            );
            let next_instr_ix = instr_ix.saturating_add(1);

            // Source bytes remain authoritative for reporting. Untraced dispatch can eliminate
            // this non-panicking lookup; prepared instructions keep source offset/end instead of
            // duplicating the opcode and growing every instruction record.
            let opcode = program_ref
                .functions
                .get(func_id.0 as usize)
                .and_then(|f| {
                    program_ref
                        .bytecode_data
                        .get(f.bytecode.offset as usize + pc as usize..)
                })
                .and_then(crate::opcode::code_at)
                .unwrap_or_default();
            P::instr(
                trace,
                program_ref,
                TraceLocation {
                    unit: unit_id,
                    func: func_id,
                    pc: Pc(pc),
                },
                next_pc,
                span_id,
                opcode,
            );

            // Default fallthrough: advance to the next decoded instruction.
            ctx.frames.set_position(frame_index, next_pc, next_instr_ix);

            let sources = ValueSources::new(&self.units, args, self.memory.aggs())
                .with_current(unit_id, program_ref);
            P::registers(
                register_state,
                trace,
                program_ref,
                ctx,
                TraceLocation {
                    unit: unit_id,
                    func: func_id,
                    pc: Pc(pc),
                },
                base,
                sources,
                crate::trace::RegisterPhase::Inputs,
            );
            match instr {
                ExecInstr::Nop => {}
                ExecInstr::Trap { code } => {
                    return Err(ctx.trap(func_id, pc, span_id, Trap::TrapCode(*code)));
                }
                ExecInstr::Throw { tag, args } => {
                    self.raise::<P>(
                        ctx,
                        budget,
                        program,
                        unit_id,
                        *tag,
                        vf.vregs(*args),
                        base,
                        sources,
                        trace,
                        control,
                        TraceLocation {
                            unit: unit_id,
                            func: func_id,
                            pc: Pc(pc),
                        },
                        span_id,
                    )?;
                    // The handler's instruction attempt starts on the next iteration.
                    continue;
                }
                ExecInstr::ThrowRef { exn } => {
                    let exception = ctx
                        .read_exn(base, *exn)
                        .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                    self.rethrow::<P>(
                        ctx,
                        budget,
                        program,
                        exception,
                        trace,
                        control,
                        TraceLocation {
                            unit: unit_id,
                            func: func_id,
                            pc: Pc(pc),
                        },
                        span_id,
                    )?;
                    continue;
                }
                ExecInstr::ContNewFunc {
                    dst,
                    call_sig,
                    func,
                } => {
                    let target = ctx.read_func(base, *func);
                    let cont = self.cont_new(ctx, budget, unit_id, *call_sig, target, None);
                    match cont {
                        Ok(cont) => ctx.write_cont(base, *dst, cont),
                        Err(trap) => {
                            self.refuse_call::<P>(
                                ctx,
                                budget,
                                program,
                                trap,
                                trace,
                                control,
                                TraceLocation {
                                    unit: unit_id,
                                    func: func_id,
                                    pc: Pc(pc),
                                },
                                span_id,
                            )?;
                            continue;
                        }
                    }
                }
                ExecInstr::ContNewClosure {
                    dst,
                    call_sig,
                    func,
                } => {
                    let closure = ctx.read_closure(base, *func);
                    let cont = self.cont_new(
                        ctx,
                        budget,
                        unit_id,
                        *call_sig,
                        closure.func,
                        Some(closure.env),
                    );
                    match cont {
                        Ok(cont) => ctx.write_cont(base, *dst, cont),
                        Err(trap) => {
                            self.refuse_call::<P>(
                                ctx,
                                budget,
                                program,
                                trap,
                                trace,
                                control,
                                TraceLocation {
                                    unit: unit_id,
                                    func: func_id,
                                    pc: Pc(pc),
                                },
                                span_id,
                            )?;
                            continue;
                        }
                    }
                }
                ExecInstr::ContBind {
                    dst,
                    from_sig,
                    to_sig,
                    cont,
                    args,
                } => {
                    let cont = ctx.read_cont(base, *cont);
                    let bound = self
                        .cont_bind(
                            ctx,
                            budget,
                            TraceLocation {
                                unit: unit_id,
                                func: func_id,
                                pc: Pc(pc),
                            },
                            (*from_sig, *to_sig),
                            cont,
                            base,
                            vf.vregs(*args),
                        )
                        .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                    ctx.write_cont(base, *dst, bound);
                }
                ExecInstr::ContDrop { cont } => {
                    let cont = ctx.read_cont(base, *cont);
                    ctx.drop_continuation(budget, cont)
                        .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                }
                ExecInstr::Resume {
                    call_sig,
                    cont,
                    args,
                    rets,
                } => {
                    let location = TraceLocation {
                        unit: unit_id,
                        func: func_id,
                        pc: Pc(pc),
                    };
                    let cont = ctx.read_cont(base, *cont);
                    self.resume_continuation::<P, YIELD>(
                        ctx,
                        budget,
                        trace,
                        control,
                        location,
                        *call_sig,
                        cont,
                        Some(vf.vregs(*args)),
                        *rets,
                    )
                    .map_err(|trap| TrapInfo {
                        unit: unit_id,
                        func: func_id,
                        pc: Pc(pc),
                        span_id: span_id_at_boundary(span_id),
                        trap,
                    })?;
                }
                ExecInstr::ResumeThrow {
                    call_sig,
                    cont,
                    tag,
                    args,
                    rets,
                } => {
                    let location = TraceLocation {
                        unit: unit_id,
                        func: func_id,
                        pc: Pc(pc),
                    };
                    let cont = ctx.read_cont(base, *cont);
                    self.resume_continuation::<P, YIELD>(
                        ctx, budget, trace, control, location, *call_sig, cont, None, *rets,
                    )
                    .map_err(|trap| TrapInfo {
                        unit: unit_id,
                        func: func_id,
                        pc: Pc(pc),
                        span_id: span_id_at_boundary(span_id),
                        trap,
                    })?;
                    // The exception starts at the continuation's suspension point, or here when
                    // it never started; this unit still names the tag and holds the payload.
                    let at = ctx.raising_location(&self.units);
                    let raising = &self.units.unit(at.unit).program;
                    let at_span = ctx.span_at(raising.program(), at.func, at.pc.0);
                    self.raise::<P>(
                        ctx,
                        budget,
                        raising,
                        unit_id,
                        *tag,
                        vf.vregs(*args),
                        base,
                        sources,
                        trace,
                        control,
                        at,
                        at_span,
                    )?;
                    continue;
                }
                ExecInstr::Suspend { tag, args, rets } => {
                    let handled = self
                        .suspend::<P>(
                            ctx,
                            budget,
                            trace,
                            control,
                            sources,
                            TraceLocation {
                                unit: unit_id,
                                func: func_id,
                                pc: Pc(pc),
                            },
                            span_id,
                            *tag,
                            *args,
                            *rets,
                        )
                        .map_err(|trap| ctx.trap(func_id, pc, span_id, trap))?;
                    if handled.is_none() {
                        // Only resumable turns opt into yielding suspensions.
                        debug_assert!(YIELD, "synchronous execution cannot yield a suspension");
                        return Ok(Progress::AwaitingHandler);
                    }
                    // The handler's instruction attempt starts on the next iteration.
                    continue;
                }

                ExecInstr::MovBool { dst, src } => {
                    let v = ctx.read_bool(base, *src);
                    ctx.write_bool(base, *dst, v);
                }
                ExecInstr::MovI64 { dst, src } => {
                    let v = ctx.read_i64(base, *src);
                    ctx.write_i64(base, *dst, v);
                }
                ExecInstr::MovU64 { dst, src } => {
                    let v = ctx.read_u64(base, *src);
                    ctx.write_u64(base, *dst, v);
                }
                ExecInstr::MovF64 { dst, src } => {
                    let v = ctx.read_f64(base, *src);
                    ctx.write_f64(base, *dst, v);
                }
                ExecInstr::MovI32 { dst, src } => {
                    let v = ctx.read_i32(base, *src);
                    ctx.write_i32(base, *dst, v);
                }
                ExecInstr::MovU32 { dst, src } => {
                    let v = ctx.read_u32(base, *src);
                    ctx.write_u32(base, *dst, v);
                }
                ExecInstr::MovF32 { dst, src } => {
                    let v = ctx.read_f32(base, *src);
                    ctx.write_f32(base, *dst, v);
                }
                ExecInstr::MovDecimal { dst, src } => {
                    let v = ctx.read_decimal(base, *src);
                    ctx.write_decimal(base, *dst, v);
                }
                ExecInstr::MovBytes { dst, src } => {
                    let v = ctx.read_bytes_handle(base, *src);
                    ctx.write_bytes_handle(base, *dst, v);
                }
                ExecInstr::MovStr { dst, src } => {
                    let v = ctx.read_str_handle(base, *src);
                    ctx.write_str_handle(base, *dst, v);
                }
                ExecInstr::MovObj { dst, src } => {
                    let v = ctx.read_obj(base, *src);
                    ctx.write_obj(base, *dst, v);
                }
                ExecInstr::MovAgg { dst, src } => {
                    let v = ctx.read_agg_handle(base, *src);
                    ctx.write_agg_handle(base, *dst, v);
                }
                ExecInstr::MovFunc { dst, src } => {
                    let v = ctx.read_func(base, *src);
                    ctx.write_func(base, *dst, v);
                }
                ExecInstr::MovClosure { dst, src } => {
                    let v = ctx.read_closure(base, *src);
                    ctx.write_closure(base, *dst, v);
                }
                ExecInstr::MovExn { dst, src } => {
                    let v = ctx
                        .read_exn(base, *src)
                        .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                    ctx.write_exn(base, *dst, v);
                }

                ExecInstr::ConstBool { dst, imm } => {
                    ctx.write_bool(base, *dst, *imm);
                }
                ExecInstr::ConstI64 { dst, imm } => {
                    ctx.write_i64(base, *dst, *imm);
                }
                ExecInstr::ConstU64 { dst, imm } => {
                    ctx.write_u64(base, *dst, *imm);
                }
                ExecInstr::ConstF64 { dst, bits } => {
                    ctx.write_f64(base, *dst, f64::from_bits(*bits));
                }
                ExecInstr::ConstDecimal { dst, value } => {
                    ctx.write_decimal(base, *dst, *value);
                }
                ExecInstr::ConstFunc { dst, func_id } => {
                    ctx.write_func(base, *dst, FuncRef::new(unit_id, *func_id));
                }

                ExecInstr::ConstPoolBool { dst, idx } => {
                    let ConstEntry::Bool(b) = program_ref
                        .const_pool
                        .get(idx.0 as usize)
                        .ok_or_else(|| ctx.trap(func_id, pc, span_id, Trap::ConstOutOfBounds))?
                    else {
                        return Err(ctx.trap(func_id, pc, span_id, Trap::InvalidPc));
                    };
                    ctx.write_bool(base, *dst, *b);
                }
                ExecInstr::ConstPoolI64 { dst, idx } => {
                    let ConstEntry::I64(i) = program_ref
                        .const_pool
                        .get(idx.0 as usize)
                        .ok_or_else(|| ctx.trap(func_id, pc, span_id, Trap::ConstOutOfBounds))?
                    else {
                        return Err(ctx.trap(func_id, pc, span_id, Trap::InvalidPc));
                    };
                    ctx.write_i64(base, *dst, *i);
                }
                ExecInstr::ConstPoolU64 { dst, idx } => {
                    let ConstEntry::U64(u) = program_ref
                        .const_pool
                        .get(idx.0 as usize)
                        .ok_or_else(|| ctx.trap(func_id, pc, span_id, Trap::ConstOutOfBounds))?
                    else {
                        return Err(ctx.trap(func_id, pc, span_id, Trap::InvalidPc));
                    };
                    ctx.write_u64(base, *dst, *u);
                }
                ExecInstr::ConstPoolF64 { dst, idx } => {
                    let ConstEntry::F64(bits) = program_ref
                        .const_pool
                        .get(idx.0 as usize)
                        .ok_or_else(|| ctx.trap(func_id, pc, span_id, Trap::ConstOutOfBounds))?
                    else {
                        return Err(ctx.trap(func_id, pc, span_id, Trap::InvalidPc));
                    };
                    ctx.write_f64(base, *dst, f64::from_bits(*bits));
                }
                ExecInstr::ConstPoolBytes { dst, idx } => {
                    let h = ctx
                        .arena
                        .borrow_bytes(PayloadSource::Constant(unit_id, *idx));
                    ctx.write_bytes_handle(base, *dst, h);
                }
                ExecInstr::ConstPoolStr { dst, idx } => {
                    let h = ctx.arena.borrow_str(PayloadSource::Constant(unit_id, *idx));
                    ctx.write_str_handle(base, *dst, h);
                }

                ExecInstr::DecAdd { dst, a, b } => {
                    let out = decimal::add(ctx.read_decimal(base, *a), ctx.read_decimal(base, *b))
                        .ok_or_else(|| ctx.trap(func_id, pc, span_id, Trap::DecimalOverflow))?;
                    ctx.write_decimal(base, *dst, out);
                }
                ExecInstr::DecSub { dst, a, b } => {
                    let out = decimal::sub(ctx.read_decimal(base, *a), ctx.read_decimal(base, *b))
                        .ok_or_else(|| ctx.trap(func_id, pc, span_id, Trap::DecimalOverflow))?;
                    ctx.write_decimal(base, *dst, out);
                }
                ExecInstr::DecMul { dst, a, b } => {
                    let da = ctx.read_decimal(base, *a);
                    let db = ctx.read_decimal(base, *b);
                    let mantissa = da
                        .mantissa()
                        .checked_mul(db.mantissa())
                        .ok_or_else(|| ctx.trap(func_id, pc, span_id, Trap::DecimalOverflow))?;
                    let scale_u16 = u16::from(da.scale()) + u16::from(db.scale());
                    let scale = u8::try_from(scale_u16)
                        .map_err(|_| ctx.trap(func_id, pc, span_id, Trap::DecimalOverflow))?;
                    ctx.write_decimal(base, *dst, Decimal::new(mantissa, scale));
                }
                ExecInstr::DecDiv {
                    dst,
                    a,
                    b,
                    scale,
                    rounding,
                } => {
                    let scale = u8::try_from(ctx.read_u64(base, *scale))
                        .map_err(|_| ctx.trap(func_id, pc, span_id, Trap::DecimalOverflow))?;
                    let da = ctx.read_decimal(base, *a);
                    let db = ctx.read_decimal(base, *b);
                    let trap = |ctx: &Registers, error| {
                        let trap = match error {
                            DecimalError::Overflow => Trap::DecimalOverflow,
                            DecimalError::DivisionByZero => Trap::DivByZero,
                        };
                        ctx.trap(func_id, pc, span_id, trap)
                    };
                    let division =
                        decimal::Division::new(da, db, scale).map_err(|error| trap(ctx, error))?;
                    // Long division beyond 128 bits costs one more fuel per bit step.
                    let steps = u64::from(division.steps());
                    if budget.fuel < steps {
                        return Err(ctx.trap(func_id, pc, span_id, Trap::FuelExceeded));
                    }
                    budget.fuel -= steps;
                    let out = division
                        .round(*rounding)
                        .map_err(|error| trap(ctx, error))?;
                    ctx.write_decimal(base, *dst, out);
                }
                ExecInstr::DecRescale {
                    dst,
                    a,
                    scale,
                    rounding,
                } => {
                    let scale = u8::try_from(ctx.read_u64(base, *scale))
                        .map_err(|_| ctx.trap(func_id, pc, span_id, Trap::DecimalOverflow))?;
                    let out = decimal::rescale(ctx.read_decimal(base, *a), scale, *rounding)
                        .ok_or_else(|| ctx.trap(func_id, pc, span_id, Trap::DecimalOverflow))?;
                    ctx.write_decimal(base, *dst, out);
                }
                ExecInstr::DecScale { dst, a } => {
                    let scale = ctx.read_decimal(base, *a).scale();
                    ctx.write_u64(base, *dst, u64::from(scale));
                }
                ExecInstr::DecCmp { dst, a, b } => {
                    let order =
                        decimal::cmp(ctx.read_decimal(base, *a), ctx.read_decimal(base, *b));
                    ctx.write_i64(base, *dst, order as i64);
                }

                ExecInstr::F64Add { dst, a, b } => {
                    ctx.write_f64(base, *dst, ctx.read_f64(base, *a) + ctx.read_f64(base, *b));
                }
                ExecInstr::F64Sub { dst, a, b } => {
                    ctx.write_f64(base, *dst, ctx.read_f64(base, *a) - ctx.read_f64(base, *b));
                }
                ExecInstr::F64Mul { dst, a, b } => {
                    ctx.write_f64(base, *dst, ctx.read_f64(base, *a) * ctx.read_f64(base, *b));
                }
                ExecInstr::F64Div { dst, a, b } => {
                    ctx.write_f64(base, *dst, ctx.read_f64(base, *a) / ctx.read_f64(base, *b));
                }
                ExecInstr::F64Neg { dst, a } => {
                    ctx.write_f64(base, *dst, -ctx.read_f64(base, *a));
                }
                ExecInstr::F64Abs { dst, a } => {
                    ctx.write_f64(base, *dst, math::abs_f64(ctx.read_f64(base, *a)));
                }
                ExecInstr::F64Floor { dst, a } => {
                    ctx.write_f64(base, *dst, math::floor_f64(ctx.read_f64(base, *a)));
                }
                ExecInstr::F64Ceil { dst, a } => {
                    ctx.write_f64(base, *dst, math::ceil_f64(ctx.read_f64(base, *a)));
                }
                ExecInstr::F64Trunc { dst, a } => {
                    ctx.write_f64(base, *dst, math::trunc_f64(ctx.read_f64(base, *a)));
                }
                ExecInstr::F64Nearest { dst, a } => {
                    ctx.write_f64(
                        base,
                        *dst,
                        math::round_half_even_f64(ctx.read_f64(base, *a)),
                    );
                }
                ExecInstr::F64Sqrt { dst, a } => {
                    ctx.write_f64(base, *dst, math::sqrt_f64(ctx.read_f64(base, *a)));
                }
                ExecInstr::F64RoundHalfAway { dst, a } => {
                    ctx.write_f64(
                        base,
                        *dst,
                        math::round_half_away_f64(ctx.read_f64(base, *a)),
                    );
                }
                ExecInstr::F64Clamp { dst, a, lo, hi } => {
                    let out = math::clamp_f64(
                        ctx.read_f64(base, *a),
                        ctx.read_f64(base, *lo),
                        ctx.read_f64(base, *hi),
                    )
                    .ok_or_else(|| ctx.trap(func_id, pc, span_id, Trap::ClampBoundsInvalid))?;
                    ctx.write_f64(base, *dst, out);
                }
                ExecInstr::F64Pow { dst, a, b } => {
                    let out = math::pow_f64(ctx.read_f64(base, *a), ctx.read_f64(base, *b));
                    ctx.write_f64(base, *dst, out);
                }
                ExecInstr::F64Exp { dst, a } => {
                    ctx.write_f64(base, *dst, math::exp_f64(ctx.read_f64(base, *a)));
                }
                ExecInstr::F64Ln { dst, a } => {
                    ctx.write_f64(base, *dst, math::ln_f64(ctx.read_f64(base, *a)));
                }
                ExecInstr::F64Sin { dst, a } => {
                    ctx.write_f64(base, *dst, math::sin_f64(ctx.read_f64(base, *a)));
                }
                ExecInstr::F64Cos { dst, a } => {
                    ctx.write_f64(base, *dst, math::cos_f64(ctx.read_f64(base, *a)));
                }
                ExecInstr::F64Atan2 { dst, y, x } => {
                    let out = math::atan2_f64(ctx.read_f64(base, *y), ctx.read_f64(base, *x));
                    ctx.write_f64(base, *dst, out);
                }
                ExecInstr::F64CopySign { dst, a, b } => {
                    let out = math::copysign_f64(ctx.read_f64(base, *a), ctx.read_f64(base, *b));
                    ctx.write_f64(base, *dst, out);
                }
                ExecInstr::F64Min { dst, a, b } => {
                    let out = math::min_f64(ctx.read_f64(base, *a), ctx.read_f64(base, *b));
                    ctx.write_f64(base, *dst, out);
                }
                ExecInstr::F64Max { dst, a, b } => {
                    let out = math::max_f64(ctx.read_f64(base, *a), ctx.read_f64(base, *b));
                    ctx.write_f64(base, *dst, out);
                }
                ExecInstr::F64MinNum { dst, a, b } => {
                    let out = math::min_num_f64(ctx.read_f64(base, *a), ctx.read_f64(base, *b));
                    ctx.write_f64(base, *dst, out);
                }
                ExecInstr::F64MaxNum { dst, a, b } => {
                    let out = math::max_num_f64(ctx.read_f64(base, *a), ctx.read_f64(base, *b));
                    ctx.write_f64(base, *dst, out);
                }
                ExecInstr::F64Rem { dst, a, b } => {
                    let out = math::rem_f64(ctx.read_f64(base, *a), ctx.read_f64(base, *b));
                    ctx.write_f64(base, *dst, out);
                }
                ExecInstr::F64ToBits { dst, a } => {
                    ctx.write_u64(base, *dst, ctx.read_f64(base, *a).to_bits());
                }
                ExecInstr::F64FromBits { dst, a } => {
                    ctx.write_f64(base, *dst, f64::from_bits(ctx.read_u64(base, *a)));
                }

                ExecInstr::I64Add { dst, a, b } => {
                    ctx.write_i64(
                        base,
                        *dst,
                        ctx.read_i64(base, *a).wrapping_add(ctx.read_i64(base, *b)),
                    );
                }
                ExecInstr::I64Sub { dst, a, b } => {
                    ctx.write_i64(
                        base,
                        *dst,
                        ctx.read_i64(base, *a).wrapping_sub(ctx.read_i64(base, *b)),
                    );
                }
                ExecInstr::I64Mul { dst, a, b } => {
                    ctx.write_i64(
                        base,
                        *dst,
                        ctx.read_i64(base, *a).wrapping_mul(ctx.read_i64(base, *b)),
                    );
                }
                ExecInstr::I64AddOvf {
                    dst,
                    overflow,
                    a,
                    b,
                } => {
                    let (value, overflowed) = ctx
                        .read_i64(base, *a)
                        .overflowing_add(ctx.read_i64(base, *b));
                    ctx.write_i64(base, *dst, value);
                    ctx.write_bool(base, *overflow, overflowed);
                }
                ExecInstr::I64SubOvf {
                    dst,
                    overflow,
                    a,
                    b,
                } => {
                    let (value, overflowed) = ctx
                        .read_i64(base, *a)
                        .overflowing_sub(ctx.read_i64(base, *b));
                    ctx.write_i64(base, *dst, value);
                    ctx.write_bool(base, *overflow, overflowed);
                }
                ExecInstr::I64MulOvf {
                    dst,
                    overflow,
                    a,
                    b,
                } => {
                    let (value, overflowed) = ctx
                        .read_i64(base, *a)
                        .overflowing_mul(ctx.read_i64(base, *b));
                    ctx.write_i64(base, *dst, value);
                    ctx.write_bool(base, *overflow, overflowed);
                }
                ExecInstr::I64And { dst, a, b } => {
                    ctx.write_i64(base, *dst, ctx.read_i64(base, *a) & ctx.read_i64(base, *b));
                }
                ExecInstr::I64Or { dst, a, b } => {
                    ctx.write_i64(base, *dst, ctx.read_i64(base, *a) | ctx.read_i64(base, *b));
                }
                ExecInstr::I64Xor { dst, a, b } => {
                    ctx.write_i64(base, *dst, ctx.read_i64(base, *a) ^ ctx.read_i64(base, *b));
                }
                ExecInstr::I64Shl { dst, a, b } => {
                    let sh = (ctx.read_i64(base, *b) as u64 & 63) as u32;
                    ctx.write_i64(base, *dst, ctx.read_i64(base, *a) << sh);
                }
                ExecInstr::I64Shr { dst, a, b } => {
                    let sh = (ctx.read_i64(base, *b) as u64 & 63) as u32;
                    ctx.write_i64(base, *dst, ctx.read_i64(base, *a) >> sh);
                }

                ExecInstr::U64Add { dst, a, b } => {
                    ctx.write_u64(
                        base,
                        *dst,
                        ctx.read_u64(base, *a).wrapping_add(ctx.read_u64(base, *b)),
                    );
                }
                ExecInstr::U64Sub { dst, a, b } => {
                    ctx.write_u64(
                        base,
                        *dst,
                        ctx.read_u64(base, *a).wrapping_sub(ctx.read_u64(base, *b)),
                    );
                }
                ExecInstr::U64Mul { dst, a, b } => {
                    ctx.write_u64(
                        base,
                        *dst,
                        ctx.read_u64(base, *a).wrapping_mul(ctx.read_u64(base, *b)),
                    );
                }
                ExecInstr::U64AddOvf {
                    dst,
                    overflow,
                    a,
                    b,
                } => {
                    let (value, overflowed) = ctx
                        .read_u64(base, *a)
                        .overflowing_add(ctx.read_u64(base, *b));
                    ctx.write_u64(base, *dst, value);
                    ctx.write_bool(base, *overflow, overflowed);
                }
                ExecInstr::U64SubOvf {
                    dst,
                    overflow,
                    a,
                    b,
                } => {
                    let (value, overflowed) = ctx
                        .read_u64(base, *a)
                        .overflowing_sub(ctx.read_u64(base, *b));
                    ctx.write_u64(base, *dst, value);
                    ctx.write_bool(base, *overflow, overflowed);
                }
                ExecInstr::U64MulOvf {
                    dst,
                    overflow,
                    a,
                    b,
                } => {
                    let (value, overflowed) = ctx
                        .read_u64(base, *a)
                        .overflowing_mul(ctx.read_u64(base, *b));
                    ctx.write_u64(base, *dst, value);
                    ctx.write_bool(base, *overflow, overflowed);
                }
                ExecInstr::U64And { dst, a, b } => {
                    ctx.write_u64(base, *dst, ctx.read_u64(base, *a) & ctx.read_u64(base, *b));
                }
                ExecInstr::U64Or { dst, a, b } => {
                    ctx.write_u64(base, *dst, ctx.read_u64(base, *a) | ctx.read_u64(base, *b));
                }
                ExecInstr::U64Xor { dst, a, b } => {
                    ctx.write_u64(base, *dst, ctx.read_u64(base, *a) ^ ctx.read_u64(base, *b));
                }
                ExecInstr::U64Shl { dst, a, b } => {
                    let sh = (ctx.read_u64(base, *b) & 63) as u32;
                    ctx.write_u64(base, *dst, ctx.read_u64(base, *a) << sh);
                }
                ExecInstr::U64Shr { dst, a, b } => {
                    let sh = (ctx.read_u64(base, *b) & 63) as u32;
                    ctx.write_u64(base, *dst, ctx.read_u64(base, *a) >> sh);
                }
                ExecInstr::U64Clz { dst, a } => {
                    let n = ctx.read_u64(base, *a).leading_zeros();
                    ctx.write_u64(base, *dst, u64::from(n));
                }
                ExecInstr::U64Ctz { dst, a } => {
                    let n = ctx.read_u64(base, *a).trailing_zeros();
                    ctx.write_u64(base, *dst, u64::from(n));
                }
                ExecInstr::U64Popcnt { dst, a } => {
                    let n = ctx.read_u64(base, *a).count_ones();
                    ctx.write_u64(base, *dst, u64::from(n));
                }
                ExecInstr::U64Rotl { dst, a, b } => {
                    let sh = (ctx.read_u64(base, *b) & 63) as u32;
                    ctx.write_u64(base, *dst, ctx.read_u64(base, *a).rotate_left(sh));
                }
                ExecInstr::U64Rotr { dst, a, b } => {
                    let sh = (ctx.read_u64(base, *b) & 63) as u32;
                    ctx.write_u64(base, *dst, ctx.read_u64(base, *a).rotate_right(sh));
                }
                ExecInstr::ObjKey { dst, obj } => {
                    let object = ctx.read_obj(base, *obj);
                    let key = self.host.object_key(object);
                    P::values(trace, program_ref, || ValueEvent::ObjectKey {
                        location: TraceLocation {
                            unit: unit_id,
                            func: func_id,
                            pc: Pc(pc),
                        },
                        object,
                        key,
                    });
                    let key = key.ok_or_else(|| {
                        ctx.trap(func_id, pc, span_id, Trap::NoObjectKey { object })
                    })?;
                    ctx.write_u64(base, *dst, key);
                }
                ExecInstr::ObjConvert { dst, obj, to } => {
                    let object = ctx.read_obj(base, *obj);
                    let converted = self.host.convert_object(object, *to);
                    P::values(trace, program_ref, || ValueEvent::ObjectConversion {
                        location: TraceLocation {
                            unit: unit_id,
                            func: func_id,
                            pc: Pc(pc),
                        },
                        object,
                        to: *to,
                        converted,
                    });
                    // The destination register holds only objects of its declared host type.
                    let Some(result) = converted.filter(|result| result.host_type == *to) else {
                        return Err(ctx.trap(
                            func_id,
                            pc,
                            span_id,
                            Trap::NoObjectConversion {
                                object,
                                to: *to,
                                converted,
                            },
                        ));
                    };
                    ctx.write_obj(base, *dst, result);
                }
                ExecInstr::ObjEq { dst, a, b } => {
                    let same = ctx.read_obj(base, *a) == ctx.read_obj(base, *b);
                    ctx.write_bool(base, *dst, same);
                }
                ExecInstr::ObjBytesLen { dst, obj } => {
                    let object = ctx.read_obj(base, *obj);
                    let len = read_object_bytes::<H, P, _>(
                        &self.host,
                        trace,
                        program_ref,
                        TraceLocation {
                            unit: unit_id,
                            func: func_id,
                            pc: Pc(pc),
                        },
                        object,
                        |bytes| u64::try_from(bytes.len()).unwrap_or(u64::MAX),
                    )
                    .ok_or_else(|| {
                        ctx.trap(func_id, pc, span_id, Trap::NoObjectBytes { object })
                    })?;
                    ctx.write_u64(base, *dst, len);
                }
                ExecInstr::ObjBytesGet { dst, obj, index } => {
                    let object = ctx.read_obj(base, *obj);
                    let index = usize::try_from(ctx.read_u64(base, *index)).unwrap_or(usize::MAX);
                    let byte = read_object_bytes::<H, P, _>(
                        &self.host,
                        trace,
                        program_ref,
                        TraceLocation {
                            unit: unit_id,
                            func: func_id,
                            pc: Pc(pc),
                        },
                        object,
                        |bytes| bytes.get(index).copied(),
                    )
                    .ok_or_else(|| ctx.trap(func_id, pc, span_id, Trap::NoObjectBytes { object }))?
                    .ok_or_else(|| ctx.trap(func_id, pc, span_id, Trap::IndexOutOfBounds))?;
                    ctx.write_u64(base, *dst, u64::from(byte));
                }
                ExecInstr::ObjUtf8Next {
                    scalar,
                    next,
                    missing,
                    obj,
                    pos,
                }
                | ExecInstr::ObjUtf8Prev {
                    scalar,
                    prev: next,
                    missing,
                    obj,
                    pos,
                } => {
                    let object = ctx.read_obj(base, *obj);
                    let at = ctx.read_u64(base, *pos);
                    let forward = matches!(instr, ExecInstr::ObjUtf8Next { .. });
                    let decoded = read_object_bytes::<H, P, _>(
                        &self.host,
                        trace,
                        program_ref,
                        TraceLocation {
                            unit: unit_id,
                            func: func_id,
                            pc: Pc(pc),
                        },
                        object,
                        |bytes| {
                            if forward {
                                crate::utf8::next(bytes, at)
                            } else {
                                crate::utf8::prev(bytes, at)
                            }
                        },
                    )
                    .ok_or_else(|| {
                        ctx.trap(func_id, pc, span_id, Trap::NoObjectBytes { object })
                    })?;
                    let (decoded_scalar, moved) = decoded.unwrap_or((u32::MAX, at));
                    ctx.write_u32(base, *scalar, decoded_scalar);
                    ctx.write_u64(base, *next, moved);
                    ctx.write_bool(base, *missing, decoded.is_none());
                }
                ExecInstr::ObjField {
                    dst,
                    obj,
                    field,
                    ty,
                } => {
                    let object = ctx.read_obj(base, *obj);
                    let value = self.host.object_field(object, *field);
                    if let Some(sink) = access.as_deref_mut() {
                        sink.read(crate::host::ResourceKeyRef::ObjectField {
                            object,
                            field: *field,
                        });
                    }
                    P::values(trace, program_ref, || ValueEvent::ObjectField {
                        location: TraceLocation {
                            unit: unit_id,
                            func: func_id,
                            pc: Pc(pc),
                        },
                        object,
                        field: *field,
                        value: value.as_ref(),
                    });
                    let Some(value) = value else {
                        return Err(ctx.trap(
                            func_id,
                            pc,
                            span_id,
                            Trap::NoObjectField {
                                object,
                                field: *field,
                            },
                        ));
                    };
                    // The register holds only values of its declared type, host type included,
                    // and inline ones, which the host may not have kept to.
                    if let Err(trap) = value.check_type(*ty) {
                        return Err(ctx.trap(func_id, pc, span_id, trap));
                    }
                    ctx.write_inline_value(base, *dst, &value)
                        .map_err(|trap| ctx.trap(func_id, pc, span_id, trap))?;
                }
                ExecInstr::ObjSetField { obj, field, src } => {
                    let object = ctx.read_obj(base, *obj);
                    let value = ctx.read_inline_value(base, *src);
                    let accepted = self.host.set_object_field(object, *field, value.clone());
                    if accepted && let Some(sink) = access.as_deref_mut() {
                        sink.write(crate::host::ResourceKeyRef::ObjectField {
                            object,
                            field: *field,
                        });
                    }
                    P::values(trace, program_ref, || ValueEvent::ObjectFieldSet {
                        location: TraceLocation {
                            unit: unit_id,
                            func: func_id,
                            pc: Pc(pc),
                        },
                        object,
                        field: *field,
                        value: &value,
                        accepted,
                    });
                    if !accepted {
                        return Err(ctx.trap(
                            func_id,
                            pc,
                            span_id,
                            Trap::NoObjectField {
                                object,
                                field: *field,
                            },
                        ));
                    }
                }
                ExecInstr::GlobalHas { dst, index } => {
                    let set = ctx.global(unit_id, *index).is_some();
                    ctx.write_bool(base, *dst, set);
                }
                ExecInstr::GlobalGet { dst, index, ty } => {
                    let Some(value) = ctx.global(unit_id, *index).cloned() else {
                        return Err(ctx.trap(
                            func_id,
                            pc,
                            span_id,
                            Trap::GlobalUnset { index: *index },
                        ));
                    };
                    if let Err(trap) = value.check_type(*ty) {
                        return Err(ctx.trap(func_id, pc, span_id, trap));
                    }
                    ctx.write_inline_value(base, *dst, &value)
                        .map_err(|trap| ctx.trap(func_id, pc, span_id, trap))?;
                }
                ExecInstr::GlobalSet { index, src } => {
                    let value = ctx.read_inline_value(base, *src);
                    ctx.set_global(unit_id, *index, program.global_count(), value);
                }
                ExecInstr::ConstI32 { dst, imm } => {
                    ctx.write_i32(base, *dst, *imm);
                }
                ExecInstr::ConstU32 { dst, imm } => {
                    ctx.write_u32(base, *dst, *imm);
                }
                ExecInstr::ConstF32 { dst, bits } => {
                    ctx.write_f32(base, *dst, f32::from_bits(*bits));
                }
                ExecInstr::I32Add { dst, a, b } => {
                    let a = ctx.read_i32(base, *a);
                    let b = ctx.read_i32(base, *b);
                    let out = a.wrapping_add(b);
                    ctx.write_i32(base, *dst, out);
                }
                ExecInstr::I32Sub { dst, a, b } => {
                    let a = ctx.read_i32(base, *a);
                    let b = ctx.read_i32(base, *b);
                    let out = a.wrapping_sub(b);
                    ctx.write_i32(base, *dst, out);
                }
                ExecInstr::I32Mul { dst, a, b } => {
                    let a = ctx.read_i32(base, *a);
                    let b = ctx.read_i32(base, *b);
                    let out = a.wrapping_mul(b);
                    ctx.write_i32(base, *dst, out);
                }
                ExecInstr::I32Div { dst, a, b } => {
                    let a = ctx.read_i32(base, *a);
                    let b = ctx.read_i32(base, *b);
                    if b == 0 {
                        return Err(ctx.trap(func_id, pc, span_id, Trap::DivByZero));
                    }
                    if a == i32::MIN && b == -1 {
                        return Err(ctx.trap(func_id, pc, span_id, Trap::IntDivOverflow));
                    }
                    let out = a / b;
                    ctx.write_i32(base, *dst, out);
                }
                ExecInstr::I32Rem { dst, a, b } => {
                    let a = ctx.read_i32(base, *a);
                    let b = ctx.read_i32(base, *b);
                    if b == 0 {
                        return Err(ctx.trap(func_id, pc, span_id, Trap::DivByZero));
                    }
                    if a == i32::MIN && b == -1 {
                        return Err(ctx.trap(func_id, pc, span_id, Trap::IntDivOverflow));
                    }
                    let out = a % b;
                    ctx.write_i32(base, *dst, out);
                }
                ExecInstr::I32AddOvf {
                    dst,
                    overflow,
                    a,
                    b,
                } => {
                    let a = ctx.read_i32(base, *a);
                    let b = ctx.read_i32(base, *b);
                    let (value, flag) = a.overflowing_add(b);
                    ctx.write_i32(base, *dst, value);
                    ctx.write_bool(base, *overflow, flag);
                }
                ExecInstr::I32SubOvf {
                    dst,
                    overflow,
                    a,
                    b,
                } => {
                    let a = ctx.read_i32(base, *a);
                    let b = ctx.read_i32(base, *b);
                    let (value, flag) = a.overflowing_sub(b);
                    ctx.write_i32(base, *dst, value);
                    ctx.write_bool(base, *overflow, flag);
                }
                ExecInstr::I32MulOvf {
                    dst,
                    overflow,
                    a,
                    b,
                } => {
                    let a = ctx.read_i32(base, *a);
                    let b = ctx.read_i32(base, *b);
                    let (value, flag) = a.overflowing_mul(b);
                    ctx.write_i32(base, *dst, value);
                    ctx.write_bool(base, *overflow, flag);
                }
                ExecInstr::I32And { dst, a, b } => {
                    let a = ctx.read_i32(base, *a);
                    let b = ctx.read_i32(base, *b);
                    let out = a & b;
                    ctx.write_i32(base, *dst, out);
                }
                ExecInstr::I32Or { dst, a, b } => {
                    let a = ctx.read_i32(base, *a);
                    let b = ctx.read_i32(base, *b);
                    let out = a | b;
                    ctx.write_i32(base, *dst, out);
                }
                ExecInstr::I32Xor { dst, a, b } => {
                    let a = ctx.read_i32(base, *a);
                    let b = ctx.read_i32(base, *b);
                    let out = a ^ b;
                    ctx.write_i32(base, *dst, out);
                }
                ExecInstr::I32Shl { dst, a, b } => {
                    let a = ctx.read_i32(base, *a);
                    let b = ctx.read_i32(base, *b);
                    let out = a << (b.cast_unsigned() & 31);
                    ctx.write_i32(base, *dst, out);
                }
                ExecInstr::I32Shr { dst, a, b } => {
                    let a = ctx.read_i32(base, *a);
                    let b = ctx.read_i32(base, *b);
                    let out = a >> (b.cast_unsigned() & 31);
                    ctx.write_i32(base, *dst, out);
                }
                ExecInstr::I32Eq { dst, a, b } => {
                    let a = ctx.read_i32(base, *a);
                    let b = ctx.read_i32(base, *b);
                    let out = a == b;
                    ctx.write_bool(base, *dst, out);
                }
                ExecInstr::I32Lt { dst, a, b } => {
                    let a = ctx.read_i32(base, *a);
                    let b = ctx.read_i32(base, *b);
                    let out = a < b;
                    ctx.write_bool(base, *dst, out);
                }
                ExecInstr::I32Gt { dst, a, b } => {
                    let a = ctx.read_i32(base, *a);
                    let b = ctx.read_i32(base, *b);
                    let out = a > b;
                    ctx.write_bool(base, *dst, out);
                }
                ExecInstr::I32Le { dst, a, b } => {
                    let a = ctx.read_i32(base, *a);
                    let b = ctx.read_i32(base, *b);
                    let out = a <= b;
                    ctx.write_bool(base, *dst, out);
                }
                ExecInstr::I32Ge { dst, a, b } => {
                    let a = ctx.read_i32(base, *a);
                    let b = ctx.read_i32(base, *b);
                    let out = a >= b;
                    ctx.write_bool(base, *dst, out);
                }
                ExecInstr::U32Add { dst, a, b } => {
                    let a = ctx.read_u32(base, *a);
                    let b = ctx.read_u32(base, *b);
                    let out = a.wrapping_add(b);
                    ctx.write_u32(base, *dst, out);
                }
                ExecInstr::U32Sub { dst, a, b } => {
                    let a = ctx.read_u32(base, *a);
                    let b = ctx.read_u32(base, *b);
                    let out = a.wrapping_sub(b);
                    ctx.write_u32(base, *dst, out);
                }
                ExecInstr::U32Mul { dst, a, b } => {
                    let a = ctx.read_u32(base, *a);
                    let b = ctx.read_u32(base, *b);
                    let out = a.wrapping_mul(b);
                    ctx.write_u32(base, *dst, out);
                }
                ExecInstr::U32Div { dst, a, b } => {
                    let a = ctx.read_u32(base, *a);
                    let b = ctx.read_u32(base, *b);
                    if b == 0 {
                        return Err(ctx.trap(func_id, pc, span_id, Trap::DivByZero));
                    }
                    let out = a / b;
                    ctx.write_u32(base, *dst, out);
                }
                ExecInstr::U32Rem { dst, a, b } => {
                    let a = ctx.read_u32(base, *a);
                    let b = ctx.read_u32(base, *b);
                    if b == 0 {
                        return Err(ctx.trap(func_id, pc, span_id, Trap::DivByZero));
                    }
                    let out = a % b;
                    ctx.write_u32(base, *dst, out);
                }
                ExecInstr::U32AddOvf {
                    dst,
                    overflow,
                    a,
                    b,
                } => {
                    let a = ctx.read_u32(base, *a);
                    let b = ctx.read_u32(base, *b);
                    let (value, flag) = a.overflowing_add(b);
                    ctx.write_u32(base, *dst, value);
                    ctx.write_bool(base, *overflow, flag);
                }
                ExecInstr::U32SubOvf {
                    dst,
                    overflow,
                    a,
                    b,
                } => {
                    let a = ctx.read_u32(base, *a);
                    let b = ctx.read_u32(base, *b);
                    let (value, flag) = a.overflowing_sub(b);
                    ctx.write_u32(base, *dst, value);
                    ctx.write_bool(base, *overflow, flag);
                }
                ExecInstr::U32MulOvf {
                    dst,
                    overflow,
                    a,
                    b,
                } => {
                    let a = ctx.read_u32(base, *a);
                    let b = ctx.read_u32(base, *b);
                    let (value, flag) = a.overflowing_mul(b);
                    ctx.write_u32(base, *dst, value);
                    ctx.write_bool(base, *overflow, flag);
                }
                ExecInstr::U32And { dst, a, b } => {
                    let a = ctx.read_u32(base, *a);
                    let b = ctx.read_u32(base, *b);
                    let out = a & b;
                    ctx.write_u32(base, *dst, out);
                }
                ExecInstr::U32Or { dst, a, b } => {
                    let a = ctx.read_u32(base, *a);
                    let b = ctx.read_u32(base, *b);
                    let out = a | b;
                    ctx.write_u32(base, *dst, out);
                }
                ExecInstr::U32Xor { dst, a, b } => {
                    let a = ctx.read_u32(base, *a);
                    let b = ctx.read_u32(base, *b);
                    let out = a ^ b;
                    ctx.write_u32(base, *dst, out);
                }
                ExecInstr::U32Shl { dst, a, b } => {
                    let a = ctx.read_u32(base, *a);
                    let b = ctx.read_u32(base, *b);
                    let out = a << (b & 31);
                    ctx.write_u32(base, *dst, out);
                }
                ExecInstr::U32Shr { dst, a, b } => {
                    let a = ctx.read_u32(base, *a);
                    let b = ctx.read_u32(base, *b);
                    let out = a >> (b & 31);
                    ctx.write_u32(base, *dst, out);
                }
                ExecInstr::U32Clz { dst, a } => {
                    let a = ctx.read_u32(base, *a);
                    let out = a.leading_zeros();
                    ctx.write_u32(base, *dst, out);
                }
                ExecInstr::U32Ctz { dst, a } => {
                    let a = ctx.read_u32(base, *a);
                    let out = a.trailing_zeros();
                    ctx.write_u32(base, *dst, out);
                }
                ExecInstr::U32Popcnt { dst, a } => {
                    let a = ctx.read_u32(base, *a);
                    let out = a.count_ones();
                    ctx.write_u32(base, *dst, out);
                }
                ExecInstr::U32Rotl { dst, a, b } => {
                    let a = ctx.read_u32(base, *a);
                    let b = ctx.read_u32(base, *b);
                    let out = a.rotate_left(b & 31);
                    ctx.write_u32(base, *dst, out);
                }
                ExecInstr::U32Rotr { dst, a, b } => {
                    let a = ctx.read_u32(base, *a);
                    let b = ctx.read_u32(base, *b);
                    let out = a.rotate_right(b & 31);
                    ctx.write_u32(base, *dst, out);
                }
                ExecInstr::U32Eq { dst, a, b } => {
                    let a = ctx.read_u32(base, *a);
                    let b = ctx.read_u32(base, *b);
                    let out = a == b;
                    ctx.write_bool(base, *dst, out);
                }
                ExecInstr::U32Lt { dst, a, b } => {
                    let a = ctx.read_u32(base, *a);
                    let b = ctx.read_u32(base, *b);
                    let out = a < b;
                    ctx.write_bool(base, *dst, out);
                }
                ExecInstr::U32Gt { dst, a, b } => {
                    let a = ctx.read_u32(base, *a);
                    let b = ctx.read_u32(base, *b);
                    let out = a > b;
                    ctx.write_bool(base, *dst, out);
                }
                ExecInstr::U32Le { dst, a, b } => {
                    let a = ctx.read_u32(base, *a);
                    let b = ctx.read_u32(base, *b);
                    let out = a <= b;
                    ctx.write_bool(base, *dst, out);
                }
                ExecInstr::U32Ge { dst, a, b } => {
                    let a = ctx.read_u32(base, *a);
                    let b = ctx.read_u32(base, *b);
                    let out = a >= b;
                    ctx.write_bool(base, *dst, out);
                }
                ExecInstr::F32Add { dst, a, b } => {
                    let a = ctx.read_f32(base, *a);
                    let b = ctx.read_f32(base, *b);
                    let out = a + b;
                    ctx.write_f32(base, *dst, out);
                }
                ExecInstr::F32Sub { dst, a, b } => {
                    let a = ctx.read_f32(base, *a);
                    let b = ctx.read_f32(base, *b);
                    let out = a - b;
                    ctx.write_f32(base, *dst, out);
                }
                ExecInstr::F32Mul { dst, a, b } => {
                    let a = ctx.read_f32(base, *a);
                    let b = ctx.read_f32(base, *b);
                    let out = a * b;
                    ctx.write_f32(base, *dst, out);
                }
                ExecInstr::F32Div { dst, a, b } => {
                    let a = ctx.read_f32(base, *a);
                    let b = ctx.read_f32(base, *b);
                    let out = a / b;
                    ctx.write_f32(base, *dst, out);
                }
                ExecInstr::F32Rem { dst, a, b } => {
                    let a = ctx.read_f32(base, *a);
                    let b = ctx.read_f32(base, *b);
                    let out = math::rem_f32(a, b);
                    ctx.write_f32(base, *dst, out);
                }
                ExecInstr::F32Neg { dst, a } => {
                    let a = ctx.read_f32(base, *a);
                    let out = -a;
                    ctx.write_f32(base, *dst, out);
                }
                ExecInstr::F32Abs { dst, a } => {
                    let a = ctx.read_f32(base, *a);
                    let out = math::abs_f32(a);
                    ctx.write_f32(base, *dst, out);
                }
                ExecInstr::F32Min { dst, a, b } => {
                    let a = ctx.read_f32(base, *a);
                    let b = ctx.read_f32(base, *b);
                    let out = math::min_f32(a, b);
                    ctx.write_f32(base, *dst, out);
                }
                ExecInstr::F32Max { dst, a, b } => {
                    let a = ctx.read_f32(base, *a);
                    let b = ctx.read_f32(base, *b);
                    let out = math::max_f32(a, b);
                    ctx.write_f32(base, *dst, out);
                }
                ExecInstr::F32MinNum { dst, a, b } => {
                    let a = ctx.read_f32(base, *a);
                    let b = ctx.read_f32(base, *b);
                    let out = math::min_num_f32(a, b);
                    ctx.write_f32(base, *dst, out);
                }
                ExecInstr::F32MaxNum { dst, a, b } => {
                    let a = ctx.read_f32(base, *a);
                    let b = ctx.read_f32(base, *b);
                    let out = math::max_num_f32(a, b);
                    ctx.write_f32(base, *dst, out);
                }
                ExecInstr::F32CopySign { dst, a, b } => {
                    let a = ctx.read_f32(base, *a);
                    let b = ctx.read_f32(base, *b);
                    let out = math::copysign_f32(a, b);
                    ctx.write_f32(base, *dst, out);
                }
                ExecInstr::F32Floor { dst, a } => {
                    let a = ctx.read_f32(base, *a);
                    let out = math::floor_f32(a);
                    ctx.write_f32(base, *dst, out);
                }
                ExecInstr::F32Ceil { dst, a } => {
                    let a = ctx.read_f32(base, *a);
                    let out = math::ceil_f32(a);
                    ctx.write_f32(base, *dst, out);
                }
                ExecInstr::F32Trunc { dst, a } => {
                    let a = ctx.read_f32(base, *a);
                    let out = math::trunc_f32(a);
                    ctx.write_f32(base, *dst, out);
                }
                ExecInstr::F32Nearest { dst, a } => {
                    let a = ctx.read_f32(base, *a);
                    let out = math::round_half_even_f32(a);
                    ctx.write_f32(base, *dst, out);
                }
                ExecInstr::F32Sqrt { dst, a } => {
                    let a = ctx.read_f32(base, *a);
                    let out = math::sqrt_f32(a);
                    ctx.write_f32(base, *dst, out);
                }
                ExecInstr::F32Eq { dst, a, b } => {
                    let a = ctx.read_f32(base, *a);
                    let b = ctx.read_f32(base, *b);
                    let out = a == b;
                    ctx.write_bool(base, *dst, out);
                }
                ExecInstr::F32Ne { dst, a, b } => {
                    let a = ctx.read_f32(base, *a);
                    let b = ctx.read_f32(base, *b);
                    let out = a != b;
                    ctx.write_bool(base, *dst, out);
                }
                ExecInstr::F32Lt { dst, a, b } => {
                    let a = ctx.read_f32(base, *a);
                    let b = ctx.read_f32(base, *b);
                    let out = a < b;
                    ctx.write_bool(base, *dst, out);
                }
                ExecInstr::F32Gt { dst, a, b } => {
                    let a = ctx.read_f32(base, *a);
                    let b = ctx.read_f32(base, *b);
                    let out = a > b;
                    ctx.write_bool(base, *dst, out);
                }
                ExecInstr::F32Le { dst, a, b } => {
                    let a = ctx.read_f32(base, *a);
                    let b = ctx.read_f32(base, *b);
                    let out = a <= b;
                    ctx.write_bool(base, *dst, out);
                }
                ExecInstr::F32Ge { dst, a, b } => {
                    let a = ctx.read_f32(base, *a);
                    let b = ctx.read_f32(base, *b);
                    let out = a >= b;
                    ctx.write_bool(base, *dst, out);
                }
                ExecInstr::F32RoundHalfAway { dst, a } => {
                    let out = math::round_half_away_f32(ctx.read_f32(base, *a));
                    ctx.write_f32(base, *dst, out);
                }
                ExecInstr::F32Clamp { dst, a, lo, hi } => {
                    let out = math::clamp_f32(
                        ctx.read_f32(base, *a),
                        ctx.read_f32(base, *lo),
                        ctx.read_f32(base, *hi),
                    )
                    .ok_or_else(|| ctx.trap(func_id, pc, span_id, Trap::ClampBoundsInvalid))?;
                    ctx.write_f32(base, *dst, out);
                }
                ExecInstr::F32Pow { dst, a, b } => {
                    let out = math::pow_f32(ctx.read_f32(base, *a), ctx.read_f32(base, *b));
                    ctx.write_f32(base, *dst, out);
                }
                ExecInstr::F32Exp { dst, a } => {
                    let out = math::exp_f32(ctx.read_f32(base, *a));
                    ctx.write_f32(base, *dst, out);
                }
                ExecInstr::F32Ln { dst, a } => {
                    let out = math::ln_f32(ctx.read_f32(base, *a));
                    ctx.write_f32(base, *dst, out);
                }
                ExecInstr::F32Sin { dst, a } => {
                    let out = math::sin_f32(ctx.read_f32(base, *a));
                    ctx.write_f32(base, *dst, out);
                }
                ExecInstr::F32Cos { dst, a } => {
                    let out = math::cos_f32(ctx.read_f32(base, *a));
                    ctx.write_f32(base, *dst, out);
                }
                ExecInstr::F32Atan2 { dst, y, x } => {
                    let out = math::atan2_f32(ctx.read_f32(base, *y), ctx.read_f32(base, *x));
                    ctx.write_f32(base, *dst, out);
                }
                ExecInstr::I32ToI64 { dst, a } => {
                    let a = ctx.read_i32(base, *a);
                    let out = i64::from(a);
                    ctx.write_i64(base, *dst, out);
                }
                ExecInstr::I64ToI32 { dst, a } => {
                    let a = ctx.read_i64(base, *a);
                    let out = i32::try_from(a)
                        .map_err(|_| ctx.trap(func_id, pc, span_id, Trap::IntCastOverflow))?;
                    ctx.write_i32(base, *dst, out);
                }
                ExecInstr::I64ToI32Wrap { dst, a } => {
                    let a = ctx.read_i64(base, *a);
                    let out = num32::wrap_i32(a);
                    ctx.write_i32(base, *dst, out);
                }
                ExecInstr::U32ToU64 { dst, a } => {
                    let a = ctx.read_u32(base, *a);
                    let out = u64::from(a);
                    ctx.write_u64(base, *dst, out);
                }
                ExecInstr::U64ToU32 { dst, a } => {
                    let a = ctx.read_u64(base, *a);
                    let out = u32::try_from(a)
                        .map_err(|_| ctx.trap(func_id, pc, span_id, Trap::IntCastOverflow))?;
                    ctx.write_u32(base, *dst, out);
                }
                ExecInstr::U64ToU32Wrap { dst, a } => {
                    let a = ctx.read_u64(base, *a);
                    let out = num32::wrap_u32(a);
                    ctx.write_u32(base, *dst, out);
                }
                ExecInstr::U32ToI64 { dst, a } => {
                    let a = ctx.read_u32(base, *a);
                    let out = i64::from(a);
                    ctx.write_i64(base, *dst, out);
                }
                ExecInstr::I32ToU32 { dst, a } => {
                    let a = ctx.read_i32(base, *a);
                    let out = u32::try_from(a)
                        .map_err(|_| ctx.trap(func_id, pc, span_id, Trap::IntCastOverflow))?;
                    ctx.write_u32(base, *dst, out);
                }
                ExecInstr::U32ToI32 { dst, a } => {
                    let a = ctx.read_u32(base, *a);
                    let out = i32::try_from(a)
                        .map_err(|_| ctx.trap(func_id, pc, span_id, Trap::IntCastOverflow))?;
                    ctx.write_i32(base, *dst, out);
                }
                ExecInstr::I32ToU32Wrap { dst, a } => {
                    let a = ctx.read_i32(base, *a);
                    let out = a.cast_unsigned();
                    ctx.write_u32(base, *dst, out);
                }
                ExecInstr::U32ToI32Wrap { dst, a } => {
                    let a = ctx.read_u32(base, *a);
                    let out = a.cast_signed();
                    ctx.write_i32(base, *dst, out);
                }
                ExecInstr::I64ToU64Wrap { dst, a } => {
                    let a = ctx.read_i64(base, *a);
                    let out = a.cast_unsigned();
                    ctx.write_u64(base, *dst, out);
                }
                ExecInstr::U64ToI64Wrap { dst, a } => {
                    let a = ctx.read_u64(base, *a);
                    let out = a.cast_signed();
                    ctx.write_i64(base, *dst, out);
                }
                ExecInstr::F32ToF64 { dst, a } => {
                    let a = ctx.read_f32(base, *a);
                    let out = num32::promote(a);
                    ctx.write_f64(base, *dst, out);
                }
                ExecInstr::F64ToF32 { dst, a } => {
                    let a = ctx.read_f64(base, *a);
                    let out = num32::demote(a);
                    ctx.write_f32(base, *dst, out);
                }
                ExecInstr::F32ToBits { dst, a } => {
                    let a = ctx.read_f32(base, *a);
                    let out = a.to_bits();
                    ctx.write_u32(base, *dst, out);
                }
                ExecInstr::F32FromBits { dst, a } => {
                    let a = ctx.read_u32(base, *a);
                    let out = f32::from_bits(a);
                    ctx.write_f32(base, *dst, out);
                }
                ExecInstr::F32ToI32 { dst, a } => {
                    let a = ctx.read_f32(base, *a);
                    let out = num32::to_i32(num32::promote(a))
                        .map_err(|e| ctx.trap(func_id, pc, span_id, float_to_int_trap(e)))?;
                    ctx.write_i32(base, *dst, out);
                }
                ExecInstr::F32ToU32 { dst, a } => {
                    let a = ctx.read_f32(base, *a);
                    let out = num32::to_u32(num32::promote(a))
                        .map_err(|e| ctx.trap(func_id, pc, span_id, float_to_int_trap(e)))?;
                    ctx.write_u32(base, *dst, out);
                }
                ExecInstr::F32ToI32Sat { dst, a } => {
                    let a = ctx.read_f32(base, *a);
                    let out = num32::to_i32_sat(num32::promote(a));
                    ctx.write_i32(base, *dst, out);
                }
                ExecInstr::F32ToU32Sat { dst, a } => {
                    let a = ctx.read_f32(base, *a);
                    let out = num32::to_u32_sat(num32::promote(a));
                    ctx.write_u32(base, *dst, out);
                }
                ExecInstr::F64ToI32 { dst, a } => {
                    let a = ctx.read_f64(base, *a);
                    let out = num32::to_i32(a)
                        .map_err(|e| ctx.trap(func_id, pc, span_id, float_to_int_trap(e)))?;
                    ctx.write_i32(base, *dst, out);
                }
                ExecInstr::F64ToU32 { dst, a } => {
                    let a = ctx.read_f64(base, *a);
                    let out = num32::to_u32(a)
                        .map_err(|e| ctx.trap(func_id, pc, span_id, float_to_int_trap(e)))?;
                    ctx.write_u32(base, *dst, out);
                }
                ExecInstr::F64ToI32Sat { dst, a } => {
                    let a = ctx.read_f64(base, *a);
                    let out = num32::to_i32_sat(a);
                    ctx.write_i32(base, *dst, out);
                }
                ExecInstr::F64ToU32Sat { dst, a } => {
                    let a = ctx.read_f64(base, *a);
                    let out = num32::to_u32_sat(a);
                    ctx.write_u32(base, *dst, out);
                }
                ExecInstr::I32ToF32 { dst, a } => {
                    let a = ctx.read_i32(base, *a);
                    let out = a as f32;
                    ctx.write_f32(base, *dst, out);
                }
                ExecInstr::U32ToF32 { dst, a } => {
                    let a = ctx.read_u32(base, *a);
                    let out = a as f32;
                    ctx.write_f32(base, *dst, out);
                }
                ExecInstr::I64ToF32 { dst, a } => {
                    let a = ctx.read_i64(base, *a);
                    let out = a as f32;
                    ctx.write_f32(base, *dst, out);
                }
                ExecInstr::U64ToF32 { dst, a } => {
                    let a = ctx.read_u64(base, *a);
                    let out = a as f32;
                    ctx.write_f32(base, *dst, out);
                }
                ExecInstr::I32ToF64 { dst, a } => {
                    let a = ctx.read_i32(base, *a);
                    let out = f64::from(a);
                    ctx.write_f64(base, *dst, out);
                }
                ExecInstr::U32ToF64 { dst, a } => {
                    let a = ctx.read_u32(base, *a);
                    let out = f64::from(a);
                    ctx.write_f64(base, *dst, out);
                }
                ExecInstr::I64ToI32Ovf { dst, overflow, a } => {
                    let a = ctx.read_i64(base, *a);
                    let (out, overflow_flag) = (num32::wrap_i32(a), i32::try_from(a).is_err());
                    ctx.write_i32(base, *dst, out);
                    ctx.write_bool(base, *overflow, overflow_flag);
                }
                ExecInstr::I64ToU32Ovf { dst, overflow, a } => {
                    let a = ctx.read_i64(base, *a);
                    let (out, overflow_flag) = (
                        num32::wrap_u32(a.cast_unsigned()),
                        u32::try_from(a).is_err(),
                    );
                    ctx.write_u32(base, *dst, out);
                    ctx.write_bool(base, *overflow, overflow_flag);
                }
                ExecInstr::U64ToU32Ovf { dst, overflow, a } => {
                    let a = ctx.read_u64(base, *a);
                    let (out, overflow_flag) = (num32::wrap_u32(a), u32::try_from(a).is_err());
                    ctx.write_u32(base, *dst, out);
                    ctx.write_bool(base, *overflow, overflow_flag);
                }
                ExecInstr::I32ToU32Ovf { dst, overflow, a } => {
                    let a = ctx.read_i32(base, *a);
                    let (out, overflow_flag) = (a.cast_unsigned(), a < 0);
                    ctx.write_u32(base, *dst, out);
                    ctx.write_bool(base, *overflow, overflow_flag);
                }
                ExecInstr::U32ToI32Ovf { dst, overflow, a } => {
                    let a = ctx.read_u32(base, *a);
                    let (out, overflow_flag) = (a.cast_signed(), i32::try_from(a).is_err());
                    ctx.write_i32(base, *dst, out);
                    ctx.write_bool(base, *overflow, overflow_flag);
                }
                ExecInstr::I64ToU64Ovf { dst, overflow, a } => {
                    let a = ctx.read_i64(base, *a);
                    let (out, overflow_flag) = (a.cast_unsigned(), a < 0);
                    ctx.write_u64(base, *dst, out);
                    ctx.write_bool(base, *overflow, overflow_flag);
                }
                ExecInstr::U64ToI64Ovf { dst, overflow, a } => {
                    let a = ctx.read_u64(base, *a);
                    let (out, overflow_flag) = (a.cast_signed(), i64::try_from(a).is_err());
                    ctx.write_i64(base, *dst, out);
                    ctx.write_bool(base, *overflow, overflow_flag);
                }
                ExecInstr::F32ToI32Exact { dst, inexact, a } => {
                    let a = ctx.read_f32(base, *a);
                    let (out, inexact_flag) = num32::to_i32_exact(num32::promote(a));
                    ctx.write_i32(base, *dst, out);
                    ctx.write_bool(base, *inexact, inexact_flag);
                }
                ExecInstr::F32ToU32Exact { dst, inexact, a } => {
                    let a = ctx.read_f32(base, *a);
                    let (out, inexact_flag) = num32::to_u32_exact(num32::promote(a));
                    ctx.write_u32(base, *dst, out);
                    ctx.write_bool(base, *inexact, inexact_flag);
                }
                ExecInstr::F64ToI32Exact { dst, inexact, a } => {
                    let a = ctx.read_f64(base, *a);
                    let (out, inexact_flag) = num32::to_i32_exact(a);
                    ctx.write_i32(base, *dst, out);
                    ctx.write_bool(base, *inexact, inexact_flag);
                }
                ExecInstr::F64ToU32Exact { dst, inexact, a } => {
                    let a = ctx.read_f64(base, *a);
                    let (out, inexact_flag) = num32::to_u32_exact(a);
                    ctx.write_u32(base, *dst, out);
                    ctx.write_bool(base, *inexact, inexact_flag);
                }
                ExecInstr::F64ToI64Exact { dst, inexact, a } => {
                    let a = ctx.read_f64(base, *a);
                    let (out, inexact_flag) = float::to_i64_exact(a);
                    ctx.write_i64(base, *dst, out);
                    ctx.write_bool(base, *inexact, inexact_flag);
                }
                ExecInstr::F64ToU64Exact { dst, inexact, a } => {
                    let a = ctx.read_f64(base, *a);
                    let (out, inexact_flag) = float::to_u64_exact(a);
                    ctx.write_u64(base, *dst, out);
                    ctx.write_bool(base, *inexact, inexact_flag);
                }

                ExecInstr::I64Eq { dst, a, b } => {
                    ctx.write_bool(base, *dst, ctx.read_i64(base, *a) == ctx.read_i64(base, *b));
                }
                ExecInstr::I64Lt { dst, a, b } => {
                    ctx.write_bool(base, *dst, ctx.read_i64(base, *a) < ctx.read_i64(base, *b));
                }
                ExecInstr::I64Gt { dst, a, b } => {
                    ctx.write_bool(base, *dst, ctx.read_i64(base, *a) > ctx.read_i64(base, *b));
                }
                ExecInstr::I64Le { dst, a, b } => {
                    ctx.write_bool(base, *dst, ctx.read_i64(base, *a) <= ctx.read_i64(base, *b));
                }
                ExecInstr::I64Ge { dst, a, b } => {
                    ctx.write_bool(base, *dst, ctx.read_i64(base, *a) >= ctx.read_i64(base, *b));
                }

                ExecInstr::U64Eq { dst, a, b } => {
                    ctx.write_bool(base, *dst, ctx.read_u64(base, *a) == ctx.read_u64(base, *b));
                }
                ExecInstr::U64Lt { dst, a, b } => {
                    ctx.write_bool(base, *dst, ctx.read_u64(base, *a) < ctx.read_u64(base, *b));
                }
                ExecInstr::U64Gt { dst, a, b } => {
                    ctx.write_bool(base, *dst, ctx.read_u64(base, *a) > ctx.read_u64(base, *b));
                }
                ExecInstr::U64Le { dst, a, b } => {
                    ctx.write_bool(base, *dst, ctx.read_u64(base, *a) <= ctx.read_u64(base, *b));
                }
                ExecInstr::U64Ge { dst, a, b } => {
                    ctx.write_bool(base, *dst, ctx.read_u64(base, *a) >= ctx.read_u64(base, *b));
                }

                ExecInstr::F64Eq { dst, a, b } => {
                    ctx.write_bool(base, *dst, ctx.read_f64(base, *a) == ctx.read_f64(base, *b));
                }
                ExecInstr::F64Lt { dst, a, b } => {
                    ctx.write_bool(base, *dst, ctx.read_f64(base, *a) < ctx.read_f64(base, *b));
                }
                ExecInstr::F64Gt { dst, a, b } => {
                    ctx.write_bool(base, *dst, ctx.read_f64(base, *a) > ctx.read_f64(base, *b));
                }
                ExecInstr::F64Le { dst, a, b } => {
                    ctx.write_bool(base, *dst, ctx.read_f64(base, *a) <= ctx.read_f64(base, *b));
                }
                ExecInstr::F64Ge { dst, a, b } => {
                    ctx.write_bool(base, *dst, ctx.read_f64(base, *a) >= ctx.read_f64(base, *b));
                }
                ExecInstr::F64Ne { dst, a, b } => {
                    ctx.write_bool(base, *dst, ctx.read_f64(base, *a) != ctx.read_f64(base, *b));
                }

                ExecInstr::BoolNot { dst, a } => {
                    ctx.write_bool(base, *dst, !ctx.read_bool(base, *a));
                }
                ExecInstr::BoolAnd { dst, a, b } => {
                    ctx.write_bool(
                        base,
                        *dst,
                        ctx.read_bool(base, *a) & ctx.read_bool(base, *b),
                    );
                }
                ExecInstr::BoolOr { dst, a, b } => {
                    ctx.write_bool(
                        base,
                        *dst,
                        ctx.read_bool(base, *a) | ctx.read_bool(base, *b),
                    );
                }
                ExecInstr::BoolXor { dst, a, b } => {
                    ctx.write_bool(
                        base,
                        *dst,
                        ctx.read_bool(base, *a) ^ ctx.read_bool(base, *b),
                    );
                }

                ExecInstr::U64ToI64 { dst, a } => {
                    let u = ctx.read_u64(base, *a);
                    let i = i64::try_from(u)
                        .map_err(|_| ctx.trap(func_id, pc, span_id, Trap::IntCastOverflow))?;
                    ctx.write_i64(base, *dst, i);
                }
                ExecInstr::I64ToU64 { dst, a } => {
                    let i = ctx.read_i64(base, *a);
                    let u = u64::try_from(i)
                        .map_err(|_| ctx.trap(func_id, pc, span_id, Trap::IntCastOverflow))?;
                    ctx.write_u64(base, *dst, u);
                }

                ExecInstr::SelectBool { dst, cond, a, b } => {
                    let out = if ctx.read_bool(base, *cond) {
                        ctx.read_bool(base, *a)
                    } else {
                        ctx.read_bool(base, *b)
                    };
                    ctx.write_bool(base, *dst, out);
                }
                ExecInstr::SelectI64 { dst, cond, a, b } => {
                    let out = if ctx.read_bool(base, *cond) {
                        ctx.read_i64(base, *a)
                    } else {
                        ctx.read_i64(base, *b)
                    };
                    ctx.write_i64(base, *dst, out);
                }
                ExecInstr::SelectU64 { dst, cond, a, b } => {
                    let out = if ctx.read_bool(base, *cond) {
                        ctx.read_u64(base, *a)
                    } else {
                        ctx.read_u64(base, *b)
                    };
                    ctx.write_u64(base, *dst, out);
                }
                ExecInstr::SelectF64 { dst, cond, a, b } => {
                    let out = if ctx.read_bool(base, *cond) {
                        ctx.read_f64(base, *a)
                    } else {
                        ctx.read_f64(base, *b)
                    };
                    ctx.write_f64(base, *dst, out);
                }
                ExecInstr::SelectI32 { dst, cond, a, b } => {
                    let out = if ctx.read_bool(base, *cond) {
                        ctx.read_i32(base, *a)
                    } else {
                        ctx.read_i32(base, *b)
                    };
                    ctx.write_i32(base, *dst, out);
                }
                ExecInstr::SelectU32 { dst, cond, a, b } => {
                    let out = if ctx.read_bool(base, *cond) {
                        ctx.read_u32(base, *a)
                    } else {
                        ctx.read_u32(base, *b)
                    };
                    ctx.write_u32(base, *dst, out);
                }
                ExecInstr::SelectF32 { dst, cond, a, b } => {
                    let out = if ctx.read_bool(base, *cond) {
                        ctx.read_f32(base, *a)
                    } else {
                        ctx.read_f32(base, *b)
                    };
                    ctx.write_f32(base, *dst, out);
                }
                ExecInstr::SelectDecimal { dst, cond, a, b } => {
                    let out = if ctx.read_bool(base, *cond) {
                        ctx.read_decimal(base, *a)
                    } else {
                        ctx.read_decimal(base, *b)
                    };
                    ctx.write_decimal(base, *dst, out);
                }
                ExecInstr::SelectBytes { dst, cond, a, b } => {
                    let out = if ctx.read_bool(base, *cond) {
                        ctx.read_bytes_handle(base, *a)
                    } else {
                        ctx.read_bytes_handle(base, *b)
                    };
                    ctx.write_bytes_handle(base, *dst, out);
                }
                ExecInstr::SelectStr { dst, cond, a, b } => {
                    let out = if ctx.read_bool(base, *cond) {
                        ctx.read_str_handle(base, *a)
                    } else {
                        ctx.read_str_handle(base, *b)
                    };
                    ctx.write_str_handle(base, *dst, out);
                }
                ExecInstr::SelectObj { dst, cond, a, b } => {
                    let out = if ctx.read_bool(base, *cond) {
                        ctx.read_obj(base, *a)
                    } else {
                        ctx.read_obj(base, *b)
                    };
                    ctx.write_obj(base, *dst, out);
                }
                ExecInstr::SelectAgg { dst, cond, a, b } => {
                    let out = if ctx.read_bool(base, *cond) {
                        ctx.read_agg_handle(base, *a)
                    } else {
                        ctx.read_agg_handle(base, *b)
                    };
                    ctx.write_agg_handle(base, *dst, out);
                }
                ExecInstr::SelectFunc { dst, cond, a, b } => {
                    let out = if ctx.read_bool(base, *cond) {
                        ctx.read_func(base, *a)
                    } else {
                        ctx.read_func(base, *b)
                    };
                    ctx.write_func(base, *dst, out);
                }
                ExecInstr::SelectClosure { dst, cond, a, b } => {
                    let out = if ctx.read_bool(base, *cond) {
                        ctx.read_closure(base, *a)
                    } else {
                        ctx.read_closure(base, *b)
                    };
                    ctx.write_closure(base, *dst, out);
                }

                ExecInstr::BrTable {
                    index,
                    targets,
                    default_ix,
                } => {
                    let slot = match *index {
                        VReg::I32(r) => usize::try_from(ctx.read_i32(base, r)).ok(),
                        VReg::U32(r) => usize::try_from(ctx.read_u32(base, r)).ok(),
                        VReg::I64(r) => usize::try_from(ctx.read_i64(base, r)).ok(),
                        VReg::U64(r) => usize::try_from(ctx.read_u64(base, r)).ok(),
                        _ => unreachable!("verified integer index"),
                    };
                    let target_ix =
                        *slot.and_then(|i| targets.get(i)).unwrap_or(default_ix) as usize;
                    let target_pc = vf
                        .pc_at_ix(target_ix)
                        .ok_or_else(|| ctx.trap(func_id, pc, span_id, Trap::InvalidPc))?;
                    ctx.frames.set_position(frame_index, target_pc, target_ix);
                }
                ExecInstr::Br {
                    cond,
                    true_ix,
                    false_ix,
                    true_copies,
                    false_copies,
                } => {
                    let (target_ix_u32, copies) = if ctx.read_bool(base, *cond) {
                        (*true_ix, *true_copies)
                    } else {
                        (*false_ix, *false_copies)
                    };
                    for pair in vf.vregs(copies).as_chunks::<2>().0 {
                        ctx.copy_vreg(base, pair[1], base, pair[0])
                            .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                    }
                    let target_ix = usize::try_from(target_ix_u32)
                        .map_err(|_| ctx.trap(func_id, pc, span_id, Trap::InvalidPc))?;
                    let target_pc = vf
                        .pc_at_ix(target_ix)
                        .ok_or_else(|| ctx.trap(func_id, pc, span_id, Trap::InvalidPc))?;
                    ctx.frames.set_position(frame_index, target_pc, target_ix);
                }
                ExecInstr::Jmp { target_ix, copies } => {
                    for pair in vf.vregs(*copies).as_chunks::<2>().0 {
                        ctx.copy_vreg(base, pair[1], base, pair[0])
                            .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                    }
                    let target_ix = usize::try_from(*target_ix)
                        .map_err(|_| ctx.trap(func_id, pc, span_id, Trap::InvalidPc))?;
                    let target_pc = vf
                        .pc_at_ix(target_ix)
                        .ok_or_else(|| ctx.trap(func_id, pc, span_id, Trap::InvalidPc))?;
                    ctx.frames.set_position(frame_index, target_pc, target_ix);
                }

                ExecInstr::Call {
                    target,
                    args,
                    rets,
                    args_proved,
                } => {
                    if rets.is_some()
                        && let Err(trap) = budget.admit_frame()
                    {
                        self.refuse_call::<P>(
                            ctx,
                            budget,
                            program,
                            trap,
                            trace,
                            control,
                            TraceLocation {
                                unit: unit_id,
                                func: func_id,
                                pc: Pc(pc),
                            },
                            span_id,
                        )?;
                        continue;
                    }

                    let (target, callee_program, callee_fn, callee_vf, environment) = match *target
                    {
                        GuestTarget::Direct(id) => {
                            let body = program
                                .verified(id)
                                .ok_or_else(|| ctx.trap(func_id, pc, span_id, Trap::InvalidPc))?;
                            (
                                FuncRef::new(unit_id, id),
                                program_ref,
                                &program_ref.functions[id.0 as usize],
                                body,
                                None,
                            )
                        }
                        GuestTarget::Func(sig, reg) => {
                            let target = ctx.read_func(base, reg);
                            let (unit, function, body) =
                                indirect_target(&self.units, unit_id, sig, target, false)
                                    .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                            (target, unit.program.program(), function, body, None)
                        }
                        GuestTarget::Closure(sig, reg) => {
                            let closure = ctx.read_closure(base, reg);
                            let (unit, function, body) =
                                indirect_target(&self.units, unit_id, sig, closure.func, true)
                                    .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                            (
                                closure.func,
                                unit.program.program(),
                                function,
                                body,
                                Some(closure.env),
                            )
                        }
                    };
                    debug_assert_eq!(
                        callee_fn.bytecode.len, callee_vf.byte_len,
                        "verified byte length must match the function"
                    );

                    // Stage all arguments above the caller. This handles cycles, repeated sources
                    // and different bank layouts, and keeps the caller intact on a failed check.
                    let callee_base = ctx.alloc_frame(callee_vf);
                    let mut destinations = callee_vf.reg_layout.arg_regs.as_slice();
                    if let Some(env) = environment {
                        let Some((&VReg::Agg(dst), rest)) = destinations.split_first() else {
                            return Err(ctx.trap(func_id, pc, span_id, Trap::InvalidPc));
                        };
                        ctx.write_agg_handle(callee_base, dst, env);
                        destinations = rest;
                    }
                    let args = vf.vregs(*args);
                    if args.len() != destinations.len() {
                        return Err(ctx.trap(func_id, pc, span_id, Trap::InvalidPc));
                    }
                    for (&src, &dst) in args.iter().zip(destinations) {
                        ctx.copy_vreg(base, src, callee_base, dst)
                            .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                    }

                    if !*args_proved {
                        self.check_arg_contracts(
                            ctx,
                            budget,
                            target.unit,
                            target.func,
                            callee_vf,
                            callee_base,
                        )
                        .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                    } else if environment.is_some() {
                        self.check_environment_contract(
                            ctx,
                            budget,
                            target.unit,
                            target.func,
                            callee_vf,
                            callee_base,
                        )
                        .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                    }
                    if let Some(env) = environment {
                        // Even an unrefined environment must resolve before entering a closure body.
                        let environment_contract =
                            callee_program.verified_contracts(callee_fn.arg_types)[0];
                        if matches!(
                            callee_program.contracts.get(environment_contract),
                            Some(Contract::Kind(_))
                        ) {
                            budget
                                .contract_scratch
                                .check_value(
                                    &self.units,
                                    target.unit,
                                    self.memory.aggs(),
                                    &Value::Agg(env),
                                    environment_contract,
                                    budget.contract_limit,
                                )
                                .map_err(|error| {
                                    ctx.trap(
                                        func_id,
                                        pc,
                                        span_id,
                                        self.contract_trap(
                                            target,
                                            ContractPosition::Argument {
                                                callee: target.func,
                                                index: 0,
                                            },
                                            error,
                                            budget.contract_limit,
                                        ),
                                    )
                                })?;
                        }
                    }

                    let site = TraceLocation {
                        unit: unit_id,
                        func: func_id,
                        pc: Pc(pc),
                    };
                    let (frame_base, return_to, caller) = if let Some(dst_rets) = *rets {
                        budget.frames += 1;
                        if YIELD {
                            control.enter(site);
                        }
                        (
                            callee_base,
                            Some(ReturnTo {
                                dst_rets,
                                resumed: false,
                            }),
                            Some(site),
                        )
                    } else {
                        // The parent still waits at the original call site, including for
                        // resumed continuations. Only the top activation changes identity.
                        let caller = match trace.scopes.last() {
                            Some((ScopeKind::CallFrame { caller, .. }, _)) => *caller,
                            _ => None,
                        };
                        P::call_scope_exit(trace, program_ref, ctx.frames.len(), site, span_id);
                        if YIELD {
                            control.replace_top();
                        }
                        let previous = ctx.frames.pop().expect("current activation");
                        ctx.replace_banks(base, callee_base);
                        (base, previous.return_to, caller)
                    };
                    let entry = callee_vf.pc_at_ix(0).unwrap_or(0);
                    ctx.frames.push(Frame {
                        unit: target.unit,
                        func: target.func,
                        pc: entry,
                        instr_ix: 0,
                        base: frame_base,
                        return_to,
                    });
                    P::call_scope_enter(
                        trace,
                        callee_program,
                        ctx.frames.len(),
                        TraceLocation {
                            unit: target.unit,
                            func: target.func,
                            pc: Pc(entry),
                        },
                        callee_vf.span_at_ix(0).map(|id| id.get()),
                        caller,
                    );
                }

                ExecInstr::Ret { rets, rets_proved } => {
                    if YIELD && turn::callback::returns_to_host(control, ctx.frames.len()) {
                        turn::callback::return_to_host::<H, P>(
                            self,
                            ctx,
                            budget,
                            program,
                            root_args,
                            control,
                            trace,
                            vf,
                            vf.vregs(*rets),
                            TraceLocation {
                                unit: unit_id,
                                func: func_id,
                                pc: Pc(pc),
                            },
                            span_id,
                            base,
                        )?;
                        return Ok(Progress::AwaitingHost);
                    }
                    if ctx.frames.len() == 1 {
                        let rets = vf.vregs(*rets);
                        outputs.reserve(rets.len());
                        for &r in rets {
                            outputs.push(
                                ctx.materialize_vreg(budget, base, r, sources)
                                    .map_err(|t| ctx.trap(func_id, pc, span_id, t))?,
                            );
                        }
                        P::values(trace, program_ref, || ValueEvent::ReturnCandidate {
                            location: TraceLocation {
                                unit: unit_id,
                                func: func_id,
                                pc: Pc(pc),
                            },
                            values: &outputs[output_start..],
                            aggregates: self.memory.aggs(),
                        });
                        if !*rets_proved {
                            self.check_result_contracts(
                                ctx, budget, unit_id, func_id, vf, base, rets,
                            )
                            .map_err(|error| ctx.trap(func_id, pc, span_id, error))?;
                        }
                        return Ok(Progress::Returned(ReturnSite {
                            location: TraceLocation {
                                unit: unit_id,
                                func: func_id,
                                pc: Pc(pc),
                            },
                            span: span_id,
                        }));
                    }

                    if !*rets_proved {
                        self.check_result_contracts(
                            ctx,
                            budget,
                            unit_id,
                            func_id,
                            vf,
                            base,
                            vf.vregs(*rets),
                        )
                        .map_err(|error| ctx.trap(func_id, pc, span_id, error))?;
                    }
                    let finished = ctx
                        .frames
                        .pop()
                        .ok_or_else(|| ctx.trap(func_id, pc, span_id, Trap::InvalidPc))?;

                    budget.frames -= 1;
                    if YIELD {
                        control.leave();
                    }
                    let Some(ret) = finished.return_to else {
                        return Err(ctx.trap(func_id, pc, span_id, Trap::InvalidPc));
                    };

                    let rets = vf.vregs(*rets);

                    let caller_index = ctx.frames.len() - 1;
                    let (caller_unit, caller_func, caller_base) = {
                        let f = &ctx.frames[caller_index];
                        (f.unit, f.func, f.base)
                    };
                    // The caller may run another unit; its own program names its registers.
                    let caller_program = if caller_unit == unit_id {
                        program
                    } else {
                        &self.units.unit(caller_unit).program
                    };
                    let caller_vf = caller_program
                        .verified(caller_func)
                        .ok_or_else(|| ctx.trap(func_id, pc, span_id, Trap::InvalidPc))?;
                    let dst_rets = caller_vf.vregs(ret.dst_rets);

                    if dst_rets.len() != rets.len() {
                        return Err(ctx.trap(func_id, pc, span_id, Trap::InvalidPc));
                    }

                    for (&dst, &src) in dst_rets.iter().zip(rets.iter()) {
                        ctx.copy_vreg(base, src, caller_base, dst)
                            .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                    }

                    ctx.truncate_to(base);
                    P::call_scope_exit(
                        trace,
                        program_ref,
                        ctx.frames.len() + 1,
                        TraceLocation {
                            unit: unit_id,
                            func: func_id,
                            pc: Pc(pc),
                        },
                        span_id,
                    );
                }

                ExecInstr::HostCall {
                    host_sig,
                    args,
                    rets,
                } => {
                    if budget.host_calls >= budget.host_call_limit {
                        return Err(ctx.trap(func_id, pc, span_id, Trap::HostCallLimitExceeded));
                    }
                    budget.host_calls += 1;

                    let hs = program_ref
                        .host_sig(*host_sig)
                        .ok_or_else(|| ctx.trap(func_id, pc, span_id, Trap::ConstOutOfBounds))?;
                    let sym = program_ref
                        .symbol_str(hs.symbol)
                        .map_err(|_| ctx.trap(func_id, pc, span_id, Trap::ConstOutOfBounds))?;

                    let ret_types = program_ref
                        .host_sig_rets(hs)
                        .map_err(|_| ctx.trap(func_id, pc, span_id, Trap::ConstOutOfBounds))?;

                    let (arg_slice, ret_slice) = (*args, *rets);
                    let args = vf.vregs(*args);

                    // Inline small argument lists; larger declared ABIs use the Vec fallback.
                    const HOST_CALL_INLINE_ARGS: usize = 8;
                    let mut buf = [ValueRef::Unit; HOST_CALL_INLINE_ARGS];
                    let mut vec_fallback: Vec<ValueRef<'_>>;
                    let call_args_mut: &mut [ValueRef<'_>] = if args.len() <= HOST_CALL_INLINE_ARGS
                    {
                        &mut buf[..args.len()]
                    } else {
                        vec_fallback = vec![ValueRef::Unit; args.len()];
                        &mut vec_fallback
                    };

                    for (slot, &a) in call_args_mut.iter_mut().zip(args.iter()) {
                        *slot = read_value_ref_at(
                            &ctx.arena,
                            sources,
                            &ctx.bools,
                            &ctx.i64s,
                            &ctx.u64s,
                            &ctx.f64s,
                            &ctx.w32s,
                            &ctx.decimals,
                            &ctx.bytes,
                            &ctx.strs,
                            &ctx.objs,
                            &ctx.aggs,
                            &ctx.funcs,
                            &ctx.closures,
                            base,
                            a,
                        )
                        .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                    }

                    let call_args: &[ValueRef<'_>] = call_args_mut;

                    P::host_scope_enter(
                        trace,
                        program_ref,
                        *host_sig,
                        hs.symbol,
                        hs.sig_hash,
                        ctx.frames.len(),
                        TraceLocation {
                            unit: unit_id,
                            func: func_id,
                            pc: Pc(pc),
                        },
                        span_id,
                    );

                    // A synchronous import is answered here even when the turn yields host calls.
                    if YIELD
                        && control.yield_host_calls
                        && !self.host.is_synchronous(sym, hs.sig_hash)
                    {
                        control.pending_host = Some(host_call::PendingHost {
                            location: TraceLocation {
                                unit: unit_id,
                                func: func_id,
                                pc: Pc(pc),
                            },
                            span: span_id,
                            import: *host_sig,
                            symbol: hs.symbol,
                            signature: hs.sig_hash,
                            args: arg_slice,
                            rets: ret_slice,
                            depth: frame_index + 1,
                            admission: control.admit(),
                            abandoned: false,
                            callback_returned: false,
                        });
                        return Ok(Progress::AwaitingHost);
                    }
                    let mut inline_rets: [Value; 8] = core::array::from_fn(|_| Value::Unit);
                    let mut fallback_rets;
                    let ret_slots = if ret_types.len() <= inline_rets.len() {
                        &mut inline_rets[..ret_types.len()]
                    } else {
                        fallback_rets = vec![Value::Unit; ret_types.len()];
                        &mut fallback_rets
                    };
                    let mut host_results = budget.host_results();
                    let access_for_call = access
                        .as_mut()
                        .map(|access| &mut **access as &mut dyn AccessSink);
                    let host_ctx = HostContext::new(
                        current,
                        *host_sig,
                        self.memory.aggs(),
                        &mut host_results,
                        access_for_call,
                    );
                    if YIELD {
                        control.delivering = Some(TraceLocation {
                            unit: unit_id,
                            func: func_id,
                            pc: Pc(pc),
                        });
                    }
                    let mut host_result =
                        self.host
                            .call(sym, hs.sig_hash, call_args, ret_slots, host_ctx);
                    let work = host_results.work;
                    let created = match host_call::adopted_roots(ret_slots, &mut host_result) {
                        Some(roots) => host_results.adopt(self.memory.aggs_mut(), roots, true),
                        None => host_results.adopt(self.memory.aggs_mut(), &mut [], false),
                    };
                    budget.aggregate_work += work.aggregate;
                    budget.payload_work += work.payload;
                    if P::values_enabled(trace) {
                        let sources = ValueSources::new(&self.units, root_args, self.memory.aggs());
                        let observed_args: Vec<_> = args
                            .iter()
                            .map(|&a| {
                                read_value_ref_at(
                                    &ctx.arena,
                                    sources,
                                    &ctx.bools,
                                    &ctx.i64s,
                                    &ctx.u64s,
                                    &ctx.f64s,
                                    &ctx.w32s,
                                    &ctx.decimals,
                                    &ctx.bytes,
                                    &ctx.strs,
                                    &ctx.objs,
                                    &ctx.aggs,
                                    &ctx.funcs,
                                    &ctx.closures,
                                    base,
                                    a,
                                )
                                .expect("admitted host argument")
                            })
                            .collect();
                        P::values(trace, program_ref, || ValueEvent::HostCall {
                            location: TraceLocation {
                                unit: unit_id,
                                func: func_id,
                                pc: Pc(pc),
                            },
                            host_sig: *host_sig,
                            args: &observed_args,
                            outcome: host_call::observed(
                                &self.units,
                                unit_id,
                                ret_slots,
                                &host_result,
                            ),
                            work,
                            created: created.as_ref().ok().unwrap_or(&(0..0)),
                            aggregates: self.memory.aggs(),
                        });
                    }
                    created
                        .map_err(|error| ctx.trap(func_id, pc, span_id, Trap::AggError(error)))?;
                    if let Err(HostError::Throw(thrown)) = host_result {
                        self.raise_host::<P>(
                            ctx,
                            budget,
                            program,
                            *thrown,
                            trace,
                            control,
                            TraceLocation {
                                unit: unit_id,
                                func: func_id,
                                pc: Pc(pc),
                            },
                            span_id,
                        )?;
                        if YIELD {
                            control.delivering = None;
                        }
                        continue;
                    }
                    host_call::admit_return(
                        ctx,
                        budget,
                        host_call::HostReturnSite {
                            location: TraceLocation {
                                unit: unit_id,
                                func: func_id,
                                pc: Pc(pc),
                            },
                            span: span_id,
                            base,
                            symbol: sym,
                            signature: hs.sig_hash,
                            expected: ret_types,
                            destinations: vf.vregs(*rets),
                            aggregates: self.memory.aggs(),
                        },
                        ret_slots,
                        host_result,
                    )?;
                    if YIELD {
                        control.delivering = None;
                    }
                    P::host_scope_exit(
                        trace,
                        program_ref,
                        *host_sig,
                        hs.symbol,
                        hs.sig_hash,
                        ctx.frames.len(),
                        TraceLocation {
                            unit: unit_id,
                            func: func_id,
                            pc: Pc(pc),
                        },
                        span_id,
                    );
                }
                ExecInstr::CallLink {
                    link,
                    args,
                    rets: dst_rets,
                    args_proved,
                }
                | ExecInstr::CallLinkGuard {
                    link,
                    args,
                    rets: dst_rets,
                    args_proved,
                    ..
                } => {
                    if let Err(trap) = budget.admit_frame() {
                        self.refuse_call::<P>(
                            ctx,
                            budget,
                            program,
                            trap,
                            trace,
                            control,
                            TraceLocation {
                                unit: unit_id,
                                func: func_id,
                                pc: Pc(pc),
                            },
                            span_id,
                        )?;
                        continue;
                    }

                    // The calling unit's link names the target now. Relinking admitted only
                    // installed functions with the link's exact signature, so the target needs
                    // no signature check here; it runs its own unit's program. A guarded call
                    // whose keys miss the guard calls the link's fallback, a function of the
                    // calling unit that takes the link index and keys before the arguments.
                    let missed = match instr {
                        ExecInstr::CallLinkGuard { keys, .. } => {
                            let keys = vf.vregs(*keys);
                            let hit = match current.guard(*link) {
                                Some(LinkGuard::Keys(guard)) => {
                                    guard.as_slice().iter().zip(keys).all(|(&expected, key)| {
                                        match *key {
                                            VReg::U64(key) => ctx.read_u64(base, key) == expected,
                                            _ => false,
                                        }
                                    })
                                }
                                Some(LinkGuard::Megamorphic) => true,
                                Some(LinkGuard::Unfilled) | None => false,
                            };
                            (!hit).then_some(keys)
                        }
                        _ => None,
                    };
                    let target = match missed {
                        None => current.link(*link),
                        Some(_) => {
                            current.count_miss(*link);
                            let fallback = program
                                .program()
                                .link(*link)
                                .and_then(|entry| entry.guard)
                                .ok_or_else(|| ctx.trap(func_id, pc, span_id, Trap::InvalidPc))?
                                .fallback;
                            FuncRef::new(unit_id, fallback)
                        }
                    };
                    let callee_program = if target.unit == unit_id {
                        program
                    } else {
                        &self.units.unit(target.unit).program
                    };
                    let callee_fn = callee_program
                        .program()
                        .functions
                        .get(target.func.0 as usize)
                        .ok_or_else(|| ctx.trap(func_id, pc, span_id, Trap::InvalidPc))?;
                    let callee_vf = callee_program
                        .verified(target.func)
                        .ok_or_else(|| ctx.trap(func_id, pc, span_id, Trap::InvalidPc))?;

                    let callee_base = ctx.alloc_frame(callee_vf);
                    let args = vf.vregs(*args);
                    // A fallback's leading arguments: the link index, then the keys.
                    let prefix = missed.map_or(0, |keys| 1 + keys.len());
                    let params = &callee_vf.reg_layout.arg_regs;
                    if prefix + args.len() != params.len() {
                        return Err(ctx.trap(func_id, pc, span_id, Trap::InvalidPc));
                    }
                    if let Some(keys) = missed {
                        let VReg::U64(index) = params[0] else {
                            return Err(ctx.trap(func_id, pc, span_id, Trap::InvalidPc));
                        };
                        ctx.write_u64(callee_base, index, u64::from(link.0));
                        for (src, dst) in keys.iter().copied().zip(params[1..].iter().copied()) {
                            ctx.copy_vreg(base, src, callee_base, dst)
                                .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                        }
                    }
                    for (src, dst) in args.iter().copied().zip(params[prefix..].iter().copied()) {
                        ctx.copy_vreg(base, src, callee_base, dst)
                            .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                    }

                    if !*args_proved {
                        self.check_arg_contracts(
                            ctx,
                            budget,
                            target.unit,
                            target.func,
                            callee_vf,
                            callee_base,
                        )
                        .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                    }

                    budget.frames += 1;
                    ctx.frames.push(Frame {
                        unit: target.unit,
                        func: target.func,
                        pc: callee_vf.pc_at_ix(0).unwrap_or(0),
                        instr_ix: 0,
                        base: callee_base,
                        return_to: Some(ReturnTo {
                            dst_rets: *dst_rets,
                            resumed: false,
                        }),
                    });

                    if YIELD {
                        control.enter(TraceLocation {
                            unit: unit_id,
                            func: func_id,
                            pc: Pc(pc),
                        });
                    }
                    P::call_scope_enter(
                        trace,
                        callee_program.program(),
                        ctx.frames.len(),
                        TraceLocation {
                            unit: target.unit,
                            func: target.func,
                            pc: Pc(callee_vf.pc_at_ix(0).unwrap_or(0)),
                        },
                        callee_vf.span_at_ix(0).map(|id| id.get()),
                        Some(TraceLocation {
                            unit: unit_id,
                            func: func_id,
                            pc: Pc(pc),
                        }),
                    );

                    debug_assert_eq!(
                        callee_fn.bytecode.len, callee_vf.byte_len,
                        "verified byte_len must match decoded bytecode length"
                    );
                }
                ExecInstr::ClosureNew { dst, func, env } => {
                    let closure = Closure {
                        func: ctx.read_func(base, *func),
                        env: ctx.read_agg_handle(base, *env),
                    };
                    // The body may belong to another unit; its own program checks the capture.
                    let body_program = self
                        .units
                        .get(closure.func.unit)
                        .ok_or_else(|| {
                            ctx.trap(
                                func_id,
                                pc,
                                span_id,
                                Trap::UnknownUnit {
                                    unit: closure.func.unit,
                                },
                            )
                        })?
                        .program
                        .program();
                    let body = body_program
                        .functions
                        .get(closure.func.func.0 as usize)
                        .ok_or_else(|| ctx.trap(func_id, pc, span_id, Trap::InvalidPc))?;
                    let env_contract = *body_program
                        .verified_contracts(body.arg_types)
                        .first()
                        .ok_or_else(|| ctx.trap(func_id, pc, span_id, Trap::ArityMismatch))?;
                    if body_program.contracts.kind(env_contract) != Some(ValueType::Agg) {
                        return Err(ctx.trap(
                            func_id,
                            pc,
                            span_id,
                            Trap::TypeMismatch {
                                expected: ValueType::Agg,
                                actual: body_program.contracts.kind(env_contract).unwrap(),
                            },
                        ));
                    }
                    budget
                        .contract_scratch
                        .check_value(
                            &self.units,
                            closure.func.unit,
                            self.memory.aggs(),
                            &Value::Agg(closure.env),
                            env_contract,
                            budget.contract_limit,
                        )
                        .map_err(|error| {
                            ctx.trap(
                                func_id,
                                pc,
                                span_id,
                                self.contract_trap(
                                    closure.func,
                                    ContractPosition::Argument {
                                        callee: closure.func.func,
                                        index: 0,
                                    },
                                    error,
                                    budget.contract_limit,
                                ),
                            )
                        })?;
                    ctx.write_closure(base, *dst, closure);
                }

                ExecInstr::TupleNew { dst, values } => {
                    let values = vf.vregs(*values);
                    budget
                        .charge_aggregate(values.len())
                        .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                    let mut vals = Vec::with_capacity(values.len());
                    for &r in values {
                        vals.push(
                            ctx.materialize_vreg(budget, base, r, sources)
                                .map_err(|t| ctx.trap(func_id, pc, span_id, t))?,
                        );
                    }
                    let h =
                        self.memory.aggs_mut().tuple_new(vals).map_err(|error| {
                            ctx.trap(func_id, pc, span_id, Trap::AggError(error))
                        })?;
                    ctx.write_agg_handle(base, AggReg(dst.0), h);
                }
                ExecInstr::TupleGet { dst, tuple, index } => {
                    let h = ctx.read_agg_handle(base, AggReg(tuple.0));
                    let out = self
                        .memory
                        .aggs()
                        .tuple_get_ref(h, *index as usize)
                        .map_err(|e| ctx.trap(func_id, pc, span_id, Trap::AggError(e)))?;
                    ctx.write_borrowed_value(
                        base,
                        *dst,
                        out,
                        PayloadSource::Aggregate {
                            handle: h,
                            index: *index as usize,
                        },
                    )
                    .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                }

                ExecInstr::StructNew {
                    dst,
                    type_id,
                    values,
                } => {
                    let values = vf.vregs(*values);
                    let st = program_ref
                        .types
                        .structs
                        .get(type_id.0 as usize)
                        .ok_or_else(|| ctx.trap(func_id, pc, span_id, Trap::TypeIdOutOfBounds))?;
                    let field_types = program_ref
                        .types
                        .struct_field_types(st)
                        .map_err(|_| ctx.trap(func_id, pc, span_id, Trap::TypeIdOutOfBounds))?;
                    if field_types.len() != values.len() {
                        return Err(ctx.trap(func_id, pc, span_id, Trap::ArityMismatch));
                    }

                    budget
                        .charge_aggregate(values.len())
                        .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                    let mut vals = Vec::with_capacity(values.len());
                    for &r in values {
                        vals.push(
                            ctx.materialize_vreg(budget, base, r, sources)
                                .map_err(|t| ctx.trap(func_id, pc, span_id, t))?,
                        );
                    }
                    let shape = self
                        .units
                        .unit(unit_id)
                        .struct_shape(*type_id)
                        .ok_or_else(|| ctx.trap(func_id, pc, span_id, Trap::TypeIdOutOfBounds))?;
                    let h = self
                        .memory
                        .aggs_mut()
                        .struct_new(shape, vals)
                        .map_err(|error| ctx.trap(func_id, pc, span_id, Trap::AggError(error)))?;
                    ctx.write_agg_handle(base, AggReg(dst.0), h);
                }

                ExecInstr::StructGet {
                    dst,
                    st,
                    field_index,
                } => {
                    let h = ctx.read_agg_handle(base, AggReg(st.0));
                    let out = self
                        .memory
                        .aggs()
                        .struct_get_ref(h, *field_index as usize)
                        .map_err(|e| ctx.trap(func_id, pc, span_id, Trap::AggError(e)))?;
                    ctx.write_borrowed_value(
                        base,
                        *dst,
                        out,
                        PayloadSource::Aggregate {
                            handle: h,
                            index: *field_index as usize,
                        },
                    )
                    .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                }

                ExecInstr::ArrayNew {
                    dst,
                    elem_type_id,
                    len,
                    values,
                } => {
                    let values = vf.vregs(*values);
                    program_ref
                        .types
                        .array_elems
                        .get(elem_type_id.0 as usize)
                        .ok_or_else(|| {
                            ctx.trap(func_id, pc, span_id, Trap::ElemTypeIdOutOfBounds)
                        })?;
                    if *len as usize != values.len() {
                        return Err(ctx.trap(func_id, pc, span_id, Trap::ArityMismatch));
                    }

                    budget
                        .charge_aggregate(values.len())
                        .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                    let mut vals = Vec::with_capacity(values.len());
                    for &r in values {
                        vals.push(
                            ctx.materialize_vreg(budget, base, r, sources)
                                .map_err(|t| ctx.trap(func_id, pc, span_id, t))?,
                        );
                    }
                    let shape = self
                        .units
                        .unit(unit_id)
                        .array_shape(*elem_type_id)
                        .ok_or_else(|| {
                            ctx.trap(func_id, pc, span_id, Trap::ElemTypeIdOutOfBounds)
                        })?;
                    let h = self
                        .memory
                        .aggs_mut()
                        .array_new(shape, vals)
                        .map_err(|error| ctx.trap(func_id, pc, span_id, Trap::AggError(error)))?;
                    ctx.write_agg_handle(base, AggReg(dst.0), h);
                }

                ExecInstr::ArrayLen { dst, arr } => {
                    let h = ctx.read_agg_handle(base, AggReg(arr.0));
                    let n = self
                        .memory
                        .aggs()
                        .array_len(h)
                        .map_err(|e| ctx.trap(func_id, pc, span_id, Trap::AggError(e)))?;
                    ctx.write_u64(base, *dst, u64::try_from(n).unwrap_or(u64::MAX));
                }

                ExecInstr::ArrayGet { dst, arr, index } => {
                    let h = ctx.read_agg_handle(base, AggReg(arr.0));
                    let ix = usize::try_from(ctx.read_u64(base, *index)).unwrap_or(usize::MAX);
                    let out = self
                        .memory
                        .aggs()
                        .array_get_ref(h, ix)
                        .map_err(|e| ctx.trap(func_id, pc, span_id, Trap::AggError(e)))?;
                    ctx.write_borrowed_value(
                        base,
                        *dst,
                        out,
                        PayloadSource::Aggregate {
                            handle: h,
                            index: ix,
                        },
                    )
                    .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                }

                ExecInstr::ArrayGetImm { dst, arr, index } => {
                    let h = ctx.read_agg_handle(base, AggReg(arr.0));
                    let ix = usize::try_from(*index).unwrap_or(usize::MAX);
                    let out = self
                        .memory
                        .aggs()
                        .array_get_ref(h, ix)
                        .map_err(|e| ctx.trap(func_id, pc, span_id, Trap::AggError(e)))?;
                    ctx.write_borrowed_value(
                        base,
                        *dst,
                        out,
                        PayloadSource::Aggregate {
                            handle: h,
                            index: ix,
                        },
                    )
                    .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                }

                ExecInstr::TupleLen { dst, tuple } => {
                    let h = ctx.read_agg_handle(base, AggReg(tuple.0));
                    let n = self
                        .memory
                        .aggs()
                        .tuple_len(h)
                        .map_err(|e| ctx.trap(func_id, pc, span_id, Trap::AggError(e)))?;
                    ctx.write_u64(base, *dst, u64::try_from(n).unwrap_or(u64::MAX));
                }

                ExecInstr::StructFieldCount { dst, st } => {
                    let h = ctx.read_agg_handle(base, AggReg(st.0));
                    let n = self
                        .memory
                        .aggs()
                        .struct_field_count(h)
                        .map_err(|e| ctx.trap(func_id, pc, span_id, Trap::AggError(e)))?;
                    ctx.write_u64(base, *dst, u64::try_from(n).unwrap_or(u64::MAX));
                }

                ExecInstr::BytesLen { dst, bytes } => {
                    let b = ctx
                        .read_bytes(bytes, base, sources)
                        .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                    ctx.write_u64(base, *dst, u64::try_from(b.len()).unwrap_or(u64::MAX));
                }
                ExecInstr::StrLen { dst, s } => {
                    let s = ctx
                        .read_str(s, base, sources)
                        .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                    ctx.write_u64(base, *dst, u64::try_from(s.len()).unwrap_or(u64::MAX));
                }

                ExecInstr::I64Div { dst, a, b } => {
                    let a = ctx.read_i64(base, *a);
                    let b = ctx.read_i64(base, *b);
                    if b == 0 {
                        return Err(ctx.trap(func_id, pc, span_id, Trap::DivByZero));
                    }
                    if a == i64::MIN && b == -1 {
                        return Err(ctx.trap(func_id, pc, span_id, Trap::IntDivOverflow));
                    }
                    ctx.write_i64(base, *dst, a / b);
                }
                ExecInstr::I64Rem { dst, a, b } => {
                    let a = ctx.read_i64(base, *a);
                    let b = ctx.read_i64(base, *b);
                    if b == 0 {
                        return Err(ctx.trap(func_id, pc, span_id, Trap::DivByZero));
                    }
                    if a == i64::MIN && b == -1 {
                        return Err(ctx.trap(func_id, pc, span_id, Trap::IntDivOverflow));
                    }
                    ctx.write_i64(base, *dst, a % b);
                }
                ExecInstr::U64Div { dst, a, b } => {
                    let a = ctx.read_u64(base, *a);
                    let b = ctx.read_u64(base, *b);
                    if b == 0 {
                        return Err(ctx.trap(func_id, pc, span_id, Trap::DivByZero));
                    }
                    ctx.write_u64(base, *dst, a / b);
                }
                ExecInstr::U64Rem { dst, a, b } => {
                    let a = ctx.read_u64(base, *a);
                    let b = ctx.read_u64(base, *b);
                    if b == 0 {
                        return Err(ctx.trap(func_id, pc, span_id, Trap::DivByZero));
                    }
                    ctx.write_u64(base, *dst, a % b);
                }

                ExecInstr::I64ToF64 { dst, a } => {
                    ctx.write_f64(base, *dst, ctx.read_i64(base, *a) as f64);
                }
                ExecInstr::U64ToF64 { dst, a } => {
                    ctx.write_f64(base, *dst, ctx.read_u64(base, *a) as f64);
                }
                ExecInstr::F64ToI64 { dst, a } => {
                    let a = ctx.read_f64(base, *a);
                    let out = float::to_i64(a)
                        .map_err(|e| ctx.trap(func_id, pc, span_id, float_to_int_trap(e)))?;
                    ctx.write_i64(base, *dst, out);
                }
                ExecInstr::F64ToU64 { dst, a } => {
                    let a = ctx.read_f64(base, *a);
                    let out = float::to_u64(a)
                        .map_err(|e| ctx.trap(func_id, pc, span_id, float_to_int_trap(e)))?;
                    ctx.write_u64(base, *dst, out);
                }
                ExecInstr::F64ToI64Sat { dst, a } => {
                    ctx.write_i64(base, *dst, float::to_i64_sat(ctx.read_f64(base, *a)));
                }
                ExecInstr::F64ToU64Sat { dst, a } => {
                    ctx.write_u64(base, *dst, float::to_u64_sat(ctx.read_f64(base, *a)));
                }

                ExecInstr::DecToI64 { dst, a } => {
                    let a = ctx.read_decimal(base, *a);
                    if a.scale() != 0 {
                        return Err(ctx.trap(func_id, pc, span_id, Trap::DecimalScaleMismatch));
                    }
                    let value = i64::try_from(a.mantissa())
                        .map_err(|_| ctx.trap(func_id, pc, span_id, Trap::IntCastOverflow))?;
                    ctx.write_i64(base, *dst, value);
                }
                ExecInstr::DecToU64 { dst, a } => {
                    let a = ctx.read_decimal(base, *a);
                    if a.scale() != 0 {
                        return Err(ctx.trap(func_id, pc, span_id, Trap::DecimalScaleMismatch));
                    }
                    let value = u64::try_from(a.mantissa())
                        .map_err(|_| ctx.trap(func_id, pc, span_id, Trap::IntCastOverflow))?;
                    ctx.write_u64(base, *dst, value);
                }
                ExecInstr::I64ToDec { dst, a, scale } => {
                    let mut mantissa = i128::from(ctx.read_i64(base, *a));
                    for _ in 0..*scale {
                        mantissa = mantissa
                            .checked_mul(10)
                            .ok_or_else(|| ctx.trap(func_id, pc, span_id, Trap::DecimalOverflow))?;
                    }
                    ctx.write_decimal(base, *dst, Decimal::new(mantissa, *scale));
                }
                ExecInstr::U64ToDec { dst, a, scale } => {
                    let mut mantissa = i128::from(ctx.read_u64(base, *a));
                    for _ in 0..*scale {
                        mantissa = mantissa
                            .checked_mul(10)
                            .ok_or_else(|| ctx.trap(func_id, pc, span_id, Trap::DecimalOverflow))?;
                    }
                    ctx.write_decimal(base, *dst, Decimal::new(mantissa, *scale));
                }

                ExecInstr::BytesEq { dst, a, b } => {
                    let work = {
                        let a = ctx
                            .read_bytes(a, base, sources)
                            .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                        let b = ctx
                            .read_bytes(b, base, sources)
                            .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                        if a.len() == b.len() { a.len() } else { 0 }
                    };
                    budget
                        .charge_payload_bytes(work, 1)
                        .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                    let a = ctx
                        .read_bytes(a, base, sources)
                        .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                    let b = ctx
                        .read_bytes(b, base, sources)
                        .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                    ctx.write_bool(base, *dst, a == b);
                }
                ExecInstr::StrEq { dst, a, b } => {
                    let work = {
                        let a = ctx
                            .read_str(a, base, sources)
                            .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                        let b = ctx
                            .read_str(b, base, sources)
                            .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                        if a.len() == b.len() { a.len() } else { 0 }
                    };
                    budget
                        .charge_payload_bytes(work, 1)
                        .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                    let a = ctx
                        .read_str(a, base, sources)
                        .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                    let b = ctx
                        .read_str(b, base, sources)
                        .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                    ctx.write_bool(base, *dst, a == b);
                }
                ExecInstr::BytesConcat { dst, a, b } => {
                    let len = {
                        let a = ctx
                            .read_bytes(a, base, sources)
                            .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                        let b = ctx
                            .read_bytes(b, base, sources)
                            .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                        a.len()
                            .checked_add(b.len())
                            .filter(|&len| isize::try_from(len).is_ok())
                            .ok_or_else(|| {
                                ctx.trap(func_id, pc, span_id, Trap::PayloadSizeOverflow)
                            })?
                    };
                    budget
                        .charge_payload_bytes(len, 1)
                        .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                    let out = {
                        let a = ctx
                            .read_bytes(a, base, sources)
                            .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                        let b = ctx
                            .read_bytes(b, base, sources)
                            .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                        let mut out = Vec::with_capacity(len);
                        out.extend_from_slice(a);
                        out.extend_from_slice(b);
                        out
                    };
                    let h = ctx.arena.alloc_bytes(out);
                    ctx.write_bytes_handle(base, *dst, h);
                }
                ExecInstr::StrConcat { dst, a, b } => {
                    let len = {
                        let a = ctx
                            .read_str(a, base, sources)
                            .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                        let b = ctx
                            .read_str(b, base, sources)
                            .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                        a.len()
                            .checked_add(b.len())
                            .filter(|&len| isize::try_from(len).is_ok())
                            .ok_or_else(|| {
                                ctx.trap(func_id, pc, span_id, Trap::PayloadSizeOverflow)
                            })?
                    };
                    budget
                        .charge_payload_bytes(len, 1)
                        .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                    let out = {
                        let a = ctx
                            .read_str(a, base, sources)
                            .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                        let b = ctx
                            .read_str(b, base, sources)
                            .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                        let mut out = String::with_capacity(len);
                        out.push_str(a);
                        out.push_str(b);
                        out
                    };
                    let h = ctx.arena.alloc_str(out);
                    ctx.write_str_handle(base, *dst, h);
                }
                ExecInstr::BytesGet { dst, bytes, index } => {
                    let bytes = ctx
                        .read_bytes(bytes, base, sources)
                        .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                    let index = usize::try_from(ctx.read_u64(base, *index)).unwrap_or(usize::MAX);
                    let b = bytes
                        .get(index)
                        .ok_or_else(|| ctx.trap(func_id, pc, span_id, Trap::IndexOutOfBounds))?;
                    ctx.write_u64(base, *dst, u64::from(*b));
                }
                ExecInstr::BytesGetImm { dst, bytes, index } => {
                    let bytes = ctx
                        .read_bytes(bytes, base, sources)
                        .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                    let index = usize::try_from(*index).unwrap_or(usize::MAX);
                    let b = bytes
                        .get(index)
                        .ok_or_else(|| ctx.trap(func_id, pc, span_id, Trap::IndexOutOfBounds))?;
                    ctx.write_u64(base, *dst, u64::from(*b));
                }
                ExecInstr::BytesSlice {
                    dst,
                    bytes,
                    start,
                    end,
                } => {
                    let start = usize::try_from(ctx.read_u64(base, *start)).unwrap_or(usize::MAX);
                    let end = usize::try_from(ctx.read_u64(base, *end)).unwrap_or(usize::MAX);
                    let len = ctx
                        .read_bytes(bytes, base, sources)
                        .map_err(|t| ctx.trap(func_id, pc, span_id, t))?
                        .get(start..end)
                        .ok_or_else(|| ctx.trap(func_id, pc, span_id, Trap::IndexOutOfBounds))?
                        .len();
                    budget
                        .charge_payload_bytes(len, 1)
                        .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                    let out = ctx
                        .read_bytes(bytes, base, sources)
                        .map_err(|t| ctx.trap(func_id, pc, span_id, t))?[start..end]
                        .to_vec();
                    let h = ctx.arena.alloc_bytes(out);
                    ctx.write_bytes_handle(base, *dst, h);
                }
                ExecInstr::StrSlice { dst, s, start, end } => {
                    let start = usize::try_from(ctx.read_u64(base, *start)).unwrap_or(usize::MAX);
                    let end = usize::try_from(ctx.read_u64(base, *end)).unwrap_or(usize::MAX);
                    {
                        let s = ctx
                            .read_str(s, base, sources)
                            .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                        if start > end || end > s.len() {
                            return Err(ctx.trap(func_id, pc, span_id, Trap::IndexOutOfBounds));
                        }
                        if !s.is_char_boundary(start) || !s.is_char_boundary(end) {
                            return Err(ctx.trap(func_id, pc, span_id, Trap::StrNotCharBoundary));
                        }
                    }
                    budget
                        .charge_payload_bytes(end - start, 1)
                        .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                    let out = String::from(
                        &ctx.read_str(s, base, sources)
                            .map_err(|t| ctx.trap(func_id, pc, span_id, t))?
                            [start..end],
                    );
                    let h = ctx.arena.alloc_str(out);
                    ctx.write_str_handle(base, *dst, h);
                }
                ExecInstr::StrToBytes { dst, s } => {
                    let len = ctx
                        .read_str(s, base, sources)
                        .map_err(|t| ctx.trap(func_id, pc, span_id, t))?
                        .len();
                    budget
                        .charge_payload_bytes(len, 1)
                        .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                    let out = {
                        let s = ctx
                            .read_str(s, base, sources)
                            .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                        s.as_bytes().to_vec()
                    };
                    let h = ctx.arena.alloc_bytes(out);
                    ctx.write_bytes_handle(base, *dst, h);
                }
                ExecInstr::BytesToStr { dst, bytes } => {
                    let len = ctx
                        .read_bytes(bytes, base, sources)
                        .map_err(|t| ctx.trap(func_id, pc, span_id, t))?
                        .len();
                    budget
                        .charge_payload_bytes(len, 2)
                        .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                    let out = {
                        let bytes = ctx
                            .read_bytes(bytes, base, sources)
                            .map_err(|t| ctx.trap(func_id, pc, span_id, t))?;
                        String::from_utf8(bytes.to_vec())
                            .map_err(|_| ctx.trap(func_id, pc, span_id, Trap::InvalidUtf8))?
                    };
                    let h = ctx.arena.alloc_str(out);
                    ctx.write_str_handle(base, *dst, h);
                }
            }
            P::registers(
                register_state,
                trace,
                program_ref,
                ctx,
                TraceLocation {
                    unit: unit_id,
                    func: func_id,
                    pc: Pc(pc),
                },
                base,
                ValueSources::new(&self.units, args, self.memory.aggs())
                    .with_current(unit_id, program_ref),
                crate::trace::RegisterPhase::Outputs,
            );
            P::instr_end(
                trace,
                program_ref,
                ctx.frames.last().map(|frame| TraceLocation {
                    unit: frame.unit,
                    func: frame.func,
                    pc: Pc(frame.pc),
                }),
            );
        }
    }

    fn commit_return<P: TracePolicy>(
        &mut self,
        ctx: &mut Registers,
        budget: &mut Budget,
        checkpoint: Checkpoint,
        outputs: &mut [Value],
        trace: &mut TraceCtx<'_>,
        site: ReturnSite,
    ) -> Result<(), TrapInfo> {
        // Proof keys use precommit handles and must not survive compaction.
        budget.contract_scratch.clear_proofs();
        self.memory.commit(checkpoint, outputs).map_err(|error| {
            ctx.trap(
                site.location.func,
                site.location.pc.0,
                site.span,
                Trap::AggError(error),
            )
        })?;
        // An indirect tail call can replace the root with code from another unit.
        let program = self.units.unit(site.location.unit).program.program();
        P::call_scope_exit(trace, program, ctx.frames.len(), site.location, site.span);
        P::instr_end(trace, program, None);
        budget.frames -= 1;
        Ok(())
    }

    fn contract_value(ctx: &Registers, base: RegBase, register: VReg) -> Value {
        match register {
            VReg::Agg(reg) => Value::Agg(ctx.read_agg_handle(base, reg)),
            VReg::Func(reg) => Value::Func(ctx.read_func(base, reg)),
            VReg::Closure(reg) => Value::Closure(ctx.read_closure(base, reg)),
            _ => unreachable!("refined contract kind"),
        }
    }

    /// Checks `callee`'s argument contracts; most functions have none.
    #[inline]
    fn check_arg_contracts(
        &self,
        ctx: &mut Registers,
        budget: &mut Budget,
        unit: UnitId,
        callee: FuncId,
        vf: &ExecFunc,
        base: RegBase,
    ) -> Result<(), Trap> {
        if vf.arg_check_count == 0 {
            return Ok(());
        }
        let checks = &vf.contract_checks[..vf.arg_check_count as usize];
        self.check_arguments(ctx, budget, unit, callee, vf, base, checks)
    }

    /// Checks a closure body's environment contract alone, for a call whose own arguments the
    /// verifier proved. Checks are ordered by argument, so the environment's comes first.
    #[inline]
    fn check_environment_contract(
        &self,
        ctx: &mut Registers,
        budget: &mut Budget,
        unit: UnitId,
        callee: FuncId,
        vf: &ExecFunc,
        base: RegBase,
    ) -> Result<(), Trap> {
        let checks = &vf.contract_checks[..vf.arg_check_count as usize];
        debug_assert!(
            checks.is_sorted_by_key(|check| check.index),
            "argument checks are ordered by argument, so the environment's comes first"
        );
        match checks.first() {
            Some(check) if check.index == 0 => self.check_arguments(
                ctx,
                budget,
                unit,
                callee,
                vf,
                base,
                &vf.contract_checks[..1],
            ),
            _ => Ok(()),
        }
    }

    #[inline(never)]
    #[expect(
        clippy::too_many_arguments,
        reason = "the arguments of one function entry"
    )]
    fn check_arguments(
        &self,
        ctx: &mut Registers,
        budget: &mut Budget,
        unit: UnitId,
        callee: FuncId,
        vf: &ExecFunc,
        base: RegBase,
        checks: &[crate::typed::ContractCheck],
    ) -> Result<(), Trap> {
        for check in checks {
            let value =
                Self::contract_value(ctx, base, vf.reg_layout.arg_regs[check.index as usize]);
            budget
                .contract_scratch
                .check_value(
                    &self.units,
                    unit,
                    self.memory.aggs(),
                    &value,
                    check.contract,
                    budget.contract_limit,
                )
                .map_err(|error| {
                    self.contract_trap(
                        FuncRef::new(unit, callee),
                        ContractPosition::Argument {
                            callee,
                            index: check.index,
                        },
                        error,
                        budget.contract_limit,
                    )
                })?;
        }
        Ok(())
    }

    /// Checks `function`'s result contracts; most functions have none.
    #[inline]
    fn check_result_contracts(
        &self,
        ctx: &mut Registers,
        budget: &mut Budget,
        unit: UnitId,
        function: FuncId,
        vf: &ExecFunc,
        base: RegBase,
        rets: &[VReg],
    ) -> Result<(), Trap> {
        if vf.contract_checks.len() == vf.arg_check_count as usize {
            return Ok(());
        }
        self.check_result_contracts_slow(ctx, budget, unit, function, vf, base, rets)
    }

    #[inline(never)]
    fn check_result_contracts_slow(
        &self,
        ctx: &mut Registers,
        budget: &mut Budget,
        unit: UnitId,
        function: FuncId,
        vf: &ExecFunc,
        base: RegBase,
        rets: &[VReg],
    ) -> Result<(), Trap> {
        for check in &vf.contract_checks[vf.arg_check_count as usize..] {
            let value = Self::contract_value(ctx, base, rets[check.index as usize]);
            budget
                .contract_scratch
                .check_value(
                    &self.units,
                    unit,
                    self.memory.aggs(),
                    &value,
                    check.contract,
                    budget.contract_limit,
                )
                .map_err(|error| {
                    self.contract_trap(
                        FuncRef::new(unit, function),
                        ContractPosition::Result { index: check.index },
                        error,
                        budget.contract_limit,
                    )
                })?;
        }
        Ok(())
    }

    fn contract_trap(
        &self,
        function: FuncRef,
        position: ContractPosition,
        error: CheckError,
        limit: u64,
    ) -> Trap {
        match error {
            CheckError::Mismatch(error) => Trap::ContractMismatch {
                function,
                position,
                error,
            },
            CheckError::Limit => Trap::ContractWorkExceeded {
                function,
                position,
                limit,
            },
        }
    }

    /// Returns the embedded host, for inspecting state between runs.
    #[must_use]
    pub fn host(&self) -> &H {
        &self.host
    }

    /// Returns the embedded host, for updating host-owned state between runs.
    pub fn host_mut(&mut self) -> &mut H {
        &mut self.host
    }

    /// Returns the limits each run starts from.
    #[must_use]
    pub fn limits(&self) -> &Limits {
        &self.limits
    }

    /// Replaces the limits that later runs start from, keeping installed units, retained
    /// aggregates and the host.
    ///
    /// Every limit is a per-run budget: [`Self::run`], [`Self::run_into`] and [`Self::start`]
    /// copy it into a fresh budget when the run begins, and nothing a run leaves behind is
    /// charged against the next one. So the new limits apply from the next run on, and lowering
    /// them below what an earlier run used, or below what the VM already holds, is fine:
    /// installed units and retained aggregates are not counted by any limit (see
    /// [`Limits::max_aggregate_work`]) and stay valid. A run that needs more than the new limits
    /// allow traps as it would on a VM created with them.
    ///
    /// An [`Turn`] borrows its VM and exposes no `&mut Vm`, so limits cannot change
    /// while one is in progress; a suspended or awaiting turn keeps the budget it started
    /// with. The limits move with the VM through [`Self::replace_host`].
    ///
    /// ```compile_fail,E0499
    /// # use execution_tape::asm::{FunctionSig, ProgramBuilder, Reg};
    /// # use execution_tape::host::{Host, HostContext, HostError, SigHash, ValueRef};
    /// # use execution_tape::value::{FuncRef, Value};
    /// # use execution_tape::vm::{TurnOptions, Limits, Vm};
    /// # struct NoHost;
    /// # impl Host for NoHost {
    /// #     fn call(&mut self, _: &str, _: SigHash, _: &[ValueRef<'_>], _: &mut [Value],
    /// #         _: HostContext<'_, '_>) -> Result<u64, HostError> {
    /// #         Err(HostError::UnknownSymbol)
    /// #     }
    /// # }
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let mut builder = ProgramBuilder::new();
    /// # let entry = builder.declare_function(FunctionSig { arg_types: vec![], ret_types: vec![] })?;
    /// # let mut asm = builder.function_asm(entry)?;
    /// # asm.ret(Reg::EFFECT, &[]);
    /// # builder.define_function(entry, asm)?;
    /// # let mut vm = Vm::new(NoHost, Limits::default());
    /// # let entry = FuncRef::new(vm.install(builder.build_verified()?)?, entry);
    /// let mut turn = vm.start(entry, &[], TurnOptions::default())?;
    /// vm.set_limits(Limits::default()); // error: `vm` is borrowed by `turn`
    /// turn.drive(u64::MAX)?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn set_limits(&mut self, limits: Limits) {
        self.limits = limits;
    }

    /// Moves this VM's installed units, retained aggregates and limits to a VM around `host`,
    /// returning that VM and the previous host.
    ///
    /// This is how a host that borrows per-call state runs against units installed once: park
    /// the VM around a host that owns nothing, and for each call swap in a host holding the
    /// borrow, run, and swap the parked host back. The swap moves the VM's tables without
    /// copying or reinstalling them. See the crate documentation for the pattern.
    ///
    /// The VM holds nothing of a host between runs, and an [`Turn`] borrows the VM, so a
    /// host can only be replaced while no turn is in progress. Object handles are the
    /// hosts' own: [`Value::Obj`] values that outlive a run, in retained aggregates or in values
    /// the embedding kept, carry the same bits under the new host. When handles only mean
    /// something for one call, do not keep them past it, or reclaim retained aggregates before
    /// the next host sees them: with [`AggHeap::clear`] when no computations are saved, or with
    /// [`Self::collect`] after releasing their groups. Recordings capture handles as opaque
    /// tokens and replay without a host, so they are unaffected.
    #[must_use]
    pub fn replace_host<H2: Host>(self, host: H2) -> (Vm<H2>, H) {
        let Self {
            host: previous,
            limits,
            units,
            memory,
            roots,
            saved,
            exec,
            lease,
            stacks,
            identity,
            number,
        } = self;
        (
            Vm {
                host,
                limits,
                units,
                memory,
                roots,
                saved,
                exec,
                lease,
                stacks,
                identity,
                number,
            },
            previous,
        )
    }

    /// Consumes the VM and moves `values` and the aggregates they reach into a snapshot, without
    /// copying byte or string payloads.
    ///
    /// Sharing is preserved and unreachable aggregates are left behind. Function, closure and
    /// nominal IDs still need the programs that define them, and host objects stay host-owned.
    /// Saved computations are dropped with the VM. To keep the VM, copy with
    /// [`AggHeap::snapshot`] instead.
    pub fn into_snapshot(
        mut self,
        values: Vec<Value>,
    ) -> Result<crate::aggregates::ValueSnapshot, AggError> {
        self.settle();
        self.saved = saved::Store::new(0);
        let heap = core::mem::take(self.memory.aggs_mut());
        Ok(heap.into_snapshot(values)?.0)
    }

    /// Returns a reference to the aggregate heap.
    ///
    /// This reads the heap as it is: what a forgotten turn allocated stays visible here until
    /// the VM's next entry point discards it, and handles copied out of a turn that was dropped
    /// or forgotten may name aggregates later runs allocated in their place.
    pub fn aggregates(&self) -> &AggHeap {
        self.memory.aggs()
    }

    /// Returns a mutable reference to the aggregate heap.
    ///
    /// The heap also holds the shapes that installed units use. Use [`AggHeap::clear`] or
    /// [`AggHeap::take_nodes`] to release nodes; replacing the whole heap discards those shapes,
    /// after which installed units can no longer build or check structs and arrays.
    ///
    /// Releasing nodes this way bypasses registered groups ([`Self::root`]): their handles are
    /// left dangling, and [`Self::collect`] then refuses with
    /// [`CollectError::DanglingHandle`]. Reclaim through [`Self::collect`] instead when groups are
    /// registered. While computations are saved ([`Turn::finish`]), clearing or taking the
    /// heap's nodes panics, and replacing the heap is caught by the next resume or collection,
    /// which panics: their handles would name other aggregates.
    pub fn aggregates_mut(&mut self) -> &mut AggHeap {
        self.settle();
        self.memory.aggs_mut()
    }
}

impl Registers {
    #[inline]
    fn alloc_frame(&mut self, vf: &ExecFunc) -> RegBase {
        let counts = vf.reg_layout.counts;
        let base = RegBase {
            bools: self.bools.len(),
            i64s: self.i64s.len(),
            u64s: self.u64s.len(),
            f64s: self.f64s.len(),
            w32s: self.w32s.len(),
            decimals: self.decimals.len(),
            bytes: self.bytes.len(),
            strs: self.strs.len(),
            objs: self.objs.len(),
            aggs: self.aggs.len(),
            funcs: self.funcs.len(),
            closures: self.closures.len(),
            exns: self.exns.len(),
            conts: self.conts.len(),
        };

        // Most functions use few banks. Growing an unused bank still calls into `resize`.
        fn grow<T: Clone>(bank: &mut Vec<T>, count: usize, fill: T) {
            if count != 0 {
                bank.resize(bank.len() + count, fill);
            }
        }
        grow(&mut self.bools, counts.bools, false);
        grow(&mut self.i64s, counts.i64s, 0);
        grow(&mut self.u64s, counts.u64s, 0);
        grow(&mut self.f64s, counts.f64s, 0.0);
        grow(&mut self.w32s, counts.w32s, 0);
        grow(&mut self.decimals, counts.decimals, Decimal::new(0, 0));
        grow(&mut self.bytes, counts.bytes, BytesHandle(0));
        grow(&mut self.strs, counts.strs, StrHandle(0));
        grow(
            &mut self.objs,
            counts.objs,
            Obj {
                host_type: crate::program::HostTypeId(0),
                handle: ObjHandle(0),
            },
        );
        grow(&mut self.aggs, counts.aggs, AggHandle(0));
        let placeholder = FuncRef::new(UnitId(0), FuncId(0));
        grow(&mut self.funcs, counts.funcs, placeholder);
        grow(
            &mut self.closures,
            counts.closures,
            Closure {
                func: placeholder,
                env: AggHandle(0),
            },
        );
        grow(&mut self.exns, counts.exns, None);
        grow(&mut self.conts, counts.conts, ContRef::NONE);

        base
    }

    fn replace_banks(&mut self, base: RegBase, staged: RegBase) {
        // Remove just the replaced activation, sliding the staged frame into its place.
        self.bools.drain(base.bools..staged.bools);
        self.i64s.drain(base.i64s..staged.i64s);
        self.u64s.drain(base.u64s..staged.u64s);
        self.f64s.drain(base.f64s..staged.f64s);
        self.w32s.drain(base.w32s..staged.w32s);
        self.decimals.drain(base.decimals..staged.decimals);
        self.bytes.drain(base.bytes..staged.bytes);
        self.strs.drain(base.strs..staged.strs);
        self.objs.drain(base.objs..staged.objs);
        self.aggs.drain(base.aggs..staged.aggs);
        self.funcs.drain(base.funcs..staged.funcs);
        self.closures.drain(base.closures..staged.closures);
        self.exns.drain(base.exns..staged.exns);
        self.conts.drain(base.conts..staged.conts);
    }

    fn truncate_to(&mut self, base: RegBase) {
        self.bools.truncate(base.bools);
        self.i64s.truncate(base.i64s);
        self.u64s.truncate(base.u64s);
        self.f64s.truncate(base.f64s);
        self.w32s.truncate(base.w32s);
        self.decimals.truncate(base.decimals);
        self.bytes.truncate(base.bytes);
        self.strs.truncate(base.strs);
        self.objs.truncate(base.objs);
        self.aggs.truncate(base.aggs);
        self.funcs.truncate(base.funcs);
        self.closures.truncate(base.closures);
        self.exns.truncate(base.exns);
        self.conts.truncate(base.conts);
    }

    fn init_args(&mut self, base: RegBase, vf: &ExecFunc, args: &[Value]) -> Result<(), Trap> {
        if args.len() != vf.reg_layout.arg_regs.len() {
            return Err(Trap::InvalidPc);
        }
        for (index, (dst, v)) in vf
            .reg_layout
            .arg_regs
            .iter()
            .copied()
            .zip(args.iter())
            .enumerate()
        {
            self.write_borrowed_value(base, dst, v, PayloadSource::Argument(index))?;
        }
        Ok(())
    }

    fn write_owned_value(&mut self, base: RegBase, dst: VReg, value: Value) -> Result<(), Trap> {
        match (dst, value) {
            (VReg::Bytes(reg), Value::Bytes(bytes)) => {
                let handle = self.arena.alloc_bytes(bytes);
                self.write_bytes_handle(base, reg, handle);
                Ok(())
            }
            (VReg::Str(reg), Value::Str(s)) => {
                let handle = self.arena.alloc_str(s);
                self.write_str_handle(base, reg, handle);
                Ok(())
            }
            (_, value) => self.write_inline_value(base, dst, &value),
        }
    }

    #[inline]
    fn write_borrowed_value(
        &mut self,
        base: RegBase,
        dst: VReg,
        value: &Value,
        source: PayloadSource,
    ) -> Result<(), Trap> {
        match (dst, value) {
            (VReg::Bytes(reg), Value::Bytes(_)) => {
                let handle = self.arena.borrow_bytes(source);
                self.write_bytes_handle(base, reg, handle);
                Ok(())
            }
            (VReg::Str(reg), Value::Str(_)) => {
                let handle = self.arena.borrow_str(source);
                self.write_str_handle(base, reg, handle);
                Ok(())
            }
            _ => self.write_inline_value_here(base, dst, value),
        }
    }

    fn write_inline_value(&mut self, base: RegBase, dst: VReg, v: &Value) -> Result<(), Trap> {
        self.write_inline_value_here(base, dst, v)
    }

    /// [`Self::write_inline_value`], inlined where a run writes its entry arguments.
    #[inline(always)]
    fn write_inline_value_here(&mut self, base: RegBase, dst: VReg, v: &Value) -> Result<(), Trap> {
        match (dst, v) {
            (VReg::Unit, Value::Unit) => Ok(()),
            (VReg::Bool(r), Value::Bool(b)) => {
                self.write_bool(base, r, *b);
                Ok(())
            }
            (VReg::I64(r), Value::I64(i)) => {
                self.write_i64(base, r, *i);
                Ok(())
            }
            (VReg::U64(r), Value::U64(u)) => {
                self.write_u64(base, r, *u);
                Ok(())
            }
            (VReg::F64(r), Value::F64(f)) => {
                self.write_f64(base, r, *f);
                Ok(())
            }
            (VReg::I32(r), Value::I32(i)) => {
                self.write_i32(base, r, *i);
                Ok(())
            }
            (VReg::U32(r), Value::U32(u)) => {
                self.write_u32(base, r, *u);
                Ok(())
            }
            (VReg::F32(r), Value::F32(f)) => {
                self.write_f32(base, r, *f);
                Ok(())
            }
            (VReg::Decimal(r), Value::Decimal(d)) => {
                self.write_decimal(base, r, *d);
                Ok(())
            }
            (VReg::Obj(r), Value::Obj(o)) => {
                self.write_obj(base, r, *o);
                Ok(())
            }
            (VReg::Agg(r), Value::Agg(h)) => {
                self.write_agg_handle(base, r, *h);
                Ok(())
            }
            (VReg::Func(r), Value::Func(f)) => {
                self.write_func(base, r, *f);
                Ok(())
            }
            (VReg::Closure(r), Value::Closure(c)) => {
                self.write_closure(base, r, *c);
                Ok(())
            }
            _ => Err(Trap::InvalidPc),
        }
    }

    #[inline(always)]
    fn materialize_vreg(
        &mut self,
        budget: &mut Budget,
        base: RegBase,
        v: VReg,
        sources: ValueSources<'_>,
    ) -> Result<Value, Trap> {
        Ok(match v {
            VReg::Unit => Value::Unit,
            VReg::Bool(r) => Value::Bool(self.read_bool(base, r)),
            VReg::I64(r) => Value::I64(self.read_i64(base, r)),
            VReg::U64(r) => Value::U64(self.read_u64(base, r)),
            VReg::F64(r) => Value::F64(self.read_f64(base, r)),
            VReg::I32(r) => Value::I32(self.read_i32(base, r)),
            VReg::U32(r) => Value::U32(self.read_u32(base, r)),
            VReg::F32(r) => Value::F32(self.read_f32(base, r)),
            VReg::Decimal(r) => Value::Decimal(self.read_decimal(base, r)),
            VReg::Bytes(r) => {
                let handle = self.read_bytes_handle(base, r);
                let len = self
                    .arena
                    .bytes(handle, sources)
                    .ok_or(Trap::InvalidPc)?
                    .len();
                budget.charge_payload_bytes(len, 1)?;
                Value::Bytes(
                    self.arena
                        .bytes(handle, sources)
                        .ok_or(Trap::InvalidPc)?
                        .to_vec(),
                )
            }
            VReg::Str(r) => {
                let handle = self.read_str_handle(base, r);
                let len = self
                    .arena
                    .str(handle, sources)
                    .ok_or(Trap::InvalidPc)?
                    .len();
                budget.charge_payload_bytes(len, 1)?;
                Value::Str(String::from(
                    self.arena.str(handle, sources).ok_or(Trap::InvalidPc)?,
                ))
            }
            VReg::Obj(r) => Value::Obj(self.read_obj(base, r)),
            VReg::Agg(r) => Value::Agg(self.read_agg_handle(base, r)),
            VReg::Func(r) => Value::Func(self.read_func(base, r)),
            VReg::Closure(r) => Value::Closure(self.read_closure(base, r)),
            VReg::Exn(_) => return Err(Trap::ExceptionBoundary),
            VReg::Cont(_) => return Err(Trap::ContinuationBoundary),
        })
    }

    fn copy_vreg(
        &mut self,
        src_base: RegBase,
        src: VReg,
        dst_base: RegBase,
        dst: VReg,
    ) -> Result<(), Trap> {
        match (src, dst) {
            (VReg::Unit, VReg::Unit) => Ok(()),
            (VReg::Bool(s), VReg::Bool(d)) => {
                let v = self.read_bool(src_base, s);
                self.write_bool(dst_base, d, v);
                Ok(())
            }
            (VReg::I64(s), VReg::I64(d)) => {
                let v = self.read_i64(src_base, s);
                self.write_i64(dst_base, d, v);
                Ok(())
            }
            (VReg::U64(s), VReg::U64(d)) => {
                let v = self.read_u64(src_base, s);
                self.write_u64(dst_base, d, v);
                Ok(())
            }
            (VReg::F64(s), VReg::F64(d)) => {
                let v = self.read_f64(src_base, s);
                self.write_f64(dst_base, d, v);
                Ok(())
            }
            (VReg::I32(s), VReg::I32(d)) => {
                let v = self.read_i32(src_base, s);
                self.write_i32(dst_base, d, v);
                Ok(())
            }
            (VReg::U32(s), VReg::U32(d)) => {
                let v = self.read_u32(src_base, s);
                self.write_u32(dst_base, d, v);
                Ok(())
            }
            (VReg::F32(s), VReg::F32(d)) => {
                let v = self.read_f32(src_base, s);
                self.write_f32(dst_base, d, v);
                Ok(())
            }
            (VReg::Decimal(s), VReg::Decimal(d)) => {
                let v = self.read_decimal(src_base, s);
                self.write_decimal(dst_base, d, v);
                Ok(())
            }
            (VReg::Bytes(s), VReg::Bytes(d)) => {
                let v = self.read_bytes_handle(src_base, s);
                self.write_bytes_handle(dst_base, d, v);
                Ok(())
            }
            (VReg::Str(s), VReg::Str(d)) => {
                let v = self.read_str_handle(src_base, s);
                self.write_str_handle(dst_base, d, v);
                Ok(())
            }
            (VReg::Obj(s), VReg::Obj(d)) => {
                let v = self.read_obj(src_base, s);
                self.write_obj(dst_base, d, v);
                Ok(())
            }
            (VReg::Agg(s), VReg::Agg(d)) => {
                let v = self.read_agg_handle(src_base, s);
                self.write_agg_handle(dst_base, d, v);
                Ok(())
            }
            (VReg::Func(s), VReg::Func(d)) => {
                let v = self.read_func(src_base, s);
                self.write_func(dst_base, d, v);
                Ok(())
            }
            (VReg::Closure(s), VReg::Closure(d)) => {
                let v = self.read_closure(src_base, s);
                self.write_closure(dst_base, d, v);
                Ok(())
            }
            (VReg::Exn(s), VReg::Exn(d)) => {
                let v = self.exns[src_base.exns + s.0 as usize].clone();
                self.exns[dst_base.exns + d.0 as usize] = v;
                Ok(())
            }
            (VReg::Cont(s), VReg::Cont(d)) => {
                let v = self.read_cont(src_base, s);
                self.write_cont(dst_base, d, v);
                Ok(())
            }
            _ => Err(Trap::InvalidPc),
        }
    }

    /// Reads an initialized exception reference register.
    fn read_exn(&self, base: RegBase, r: ExnReg) -> Result<Arc<Exception>, Trap> {
        self.exns[base.exns + r.0 as usize]
            .clone()
            .ok_or(Trap::InvalidPc)
    }

    fn write_exn(&mut self, base: RegBase, r: ExnReg, exception: Arc<Exception>) {
        self.exns[base.exns + r.0 as usize] = Some(exception);
    }

    fn read_cont(&self, base: RegBase, r: ContReg) -> ContRef {
        self.conts[base.conts + r.0 as usize]
    }

    fn write_cont(&mut self, base: RegBase, r: ContReg, v: ContRef) {
        self.conts[base.conts + r.0 as usize] = v;
    }

    #[inline(always)]
    #[must_use]
    fn read_bool(&self, base: RegBase, r: BoolReg) -> bool {
        self.bools[base.bools + r.0 as usize]
    }
    #[inline(always)]
    fn write_bool(&mut self, base: RegBase, r: BoolReg, v: bool) {
        self.bools[base.bools + r.0 as usize] = v;
    }

    #[inline(always)]
    #[must_use]
    fn read_i64(&self, base: RegBase, r: I64Reg) -> i64 {
        self.i64s[base.i64s + r.0 as usize]
    }
    #[inline(always)]
    fn write_i64(&mut self, base: RegBase, r: I64Reg, v: i64) {
        self.i64s[base.i64s + r.0 as usize] = v;
    }

    #[inline(always)]
    #[must_use]
    fn read_u64(&self, base: RegBase, r: U64Reg) -> u64 {
        self.u64s[base.u64s + r.0 as usize]
    }
    #[inline(always)]
    fn write_u64(&mut self, base: RegBase, r: U64Reg, v: u64) {
        self.u64s[base.u64s + r.0 as usize] = v;
    }

    #[inline(always)]
    #[must_use]
    fn read_f64(&self, base: RegBase, r: F64Reg) -> f64 {
        self.f64s[base.f64s + r.0 as usize]
    }
    #[inline(always)]
    fn write_f64(&mut self, base: RegBase, r: F64Reg, v: f64) {
        self.f64s[base.f64s + r.0 as usize] = v;
    }

    #[inline(always)]
    #[must_use]
    fn read_i32(&self, base: RegBase, r: I32Reg) -> i32 {
        self.w32s[base.w32s + r.0 as usize].cast_signed()
    }
    #[inline(always)]
    fn write_i32(&mut self, base: RegBase, r: I32Reg, v: i32) {
        self.w32s[base.w32s + r.0 as usize] = v.cast_unsigned();
    }

    #[inline(always)]
    #[must_use]
    fn read_u32(&self, base: RegBase, r: U32Reg) -> u32 {
        self.w32s[base.w32s + r.0 as usize]
    }
    #[inline(always)]
    fn write_u32(&mut self, base: RegBase, r: U32Reg, v: u32) {
        self.w32s[base.w32s + r.0 as usize] = v;
    }

    #[inline(always)]
    #[must_use]
    fn read_f32(&self, base: RegBase, r: F32Reg) -> f32 {
        f32::from_bits(self.w32s[base.w32s + r.0 as usize])
    }
    #[inline(always)]
    fn write_f32(&mut self, base: RegBase, r: F32Reg, v: f32) {
        self.w32s[base.w32s + r.0 as usize] = v.to_bits();
    }

    #[inline(always)]
    #[must_use]
    fn read_decimal(&self, base: RegBase, r: DecimalReg) -> Decimal {
        self.decimals[base.decimals + r.0 as usize]
    }
    #[inline(always)]
    fn write_decimal(&mut self, base: RegBase, r: DecimalReg, v: Decimal) {
        self.decimals[base.decimals + r.0 as usize] = v;
    }

    #[inline(always)]
    #[must_use]
    fn read_bytes_handle(&self, base: RegBase, r: BytesReg) -> BytesHandle {
        self.bytes[base.bytes + r.0 as usize]
    }
    #[inline(always)]
    fn write_bytes_handle(&mut self, base: RegBase, r: BytesReg, v: BytesHandle) {
        self.bytes[base.bytes + r.0 as usize] = v;
    }

    #[inline(always)]
    #[must_use]
    fn read_str_handle(&self, base: RegBase, r: StrReg) -> StrHandle {
        self.strs[base.strs + r.0 as usize]
    }
    #[inline(always)]
    fn write_str_handle(&mut self, base: RegBase, r: StrReg, v: StrHandle) {
        self.strs[base.strs + r.0 as usize] = v;
    }

    #[inline(always)]
    #[must_use]
    fn read_obj(&self, base: RegBase, r: ObjReg) -> Obj {
        self.objs[base.objs + r.0 as usize]
    }
    #[inline(always)]
    fn write_obj(&mut self, base: RegBase, r: ObjReg, v: Obj) {
        self.objs[base.objs + r.0 as usize] = v;
    }

    #[inline(always)]
    #[must_use]
    fn read_agg_handle(&self, base: RegBase, r: AggReg) -> AggHandle {
        self.aggs[base.aggs + r.0 as usize]
    }
    #[inline(always)]
    fn write_agg_handle(&mut self, base: RegBase, r: AggReg, v: AggHandle) {
        self.aggs[base.aggs + r.0 as usize] = v;
    }

    #[inline(always)]
    #[must_use]
    fn read_func(&self, base: RegBase, r: FuncReg) -> FuncRef {
        self.funcs[base.funcs + r.0 as usize]
    }
    #[inline(always)]
    fn write_func(&mut self, base: RegBase, r: FuncReg, v: FuncRef) {
        self.funcs[base.funcs + r.0 as usize] = v;
    }

    #[inline(always)]
    #[must_use]
    fn read_closure(&self, base: RegBase, r: ClosureReg) -> Closure {
        self.closures[base.closures + r.0 as usize]
    }
    #[inline(always)]
    fn write_closure(&mut self, base: RegBase, r: ClosureReg, v: Closure) {
        self.closures[base.closures + r.0 as usize] = v;
    }

    #[inline]
    #[must_use = "reads can trap; handle the Result"]
    fn read_bytes<'a>(
        &'a self,
        reg: &BytesReg,
        base: RegBase,
        sources: ValueSources<'a>,
    ) -> Result<&'a [u8], Trap> {
        let h = self.read_bytes_handle(base, *reg);
        self.arena.bytes(h, sources).ok_or(Trap::InvalidPc)
    }

    #[inline]
    #[must_use = "reads can trap; handle the Result"]
    fn read_str<'a>(
        &'a self,
        reg: &StrReg,
        base: RegBase,
        sources: ValueSources<'a>,
    ) -> Result<&'a str, Trap> {
        let h = self.read_str_handle(base, *reg);
        self.arena.str(h, sources).ok_or(Trap::InvalidPc)
    }

    #[inline(always)]
    #[must_use]
    fn cur_func(&self) -> FuncId {
        self.frames.last().map(|f| f.func).unwrap_or(FuncId(0))
    }

    #[inline(always)]
    #[must_use]
    fn cur_pc(&self) -> u32 {
        self.frames.last().map(|f| f.pc).unwrap_or(0)
    }

    #[inline]
    #[must_use]
    fn cur_span(&self, program: &Program) -> Option<u64> {
        self.span_at(program, self.cur_func(), self.cur_pc())
    }

    #[inline]
    #[must_use]
    fn span_at(&self, program: &Program, func: FuncId, pc: u32) -> Option<u64> {
        let f = program.functions.get(func.0 as usize)?;
        let spans = f.spans(program).ok()?;
        let mut cur_pc: u64 = 0;
        let mut out: Option<u64> = None;
        for s in spans {
            cur_pc = cur_pc.saturating_add(s.pc_delta);
            if cur_pc > u64::from(pc) {
                break;
            }
            out = Some(s.span_id.get());
        }
        out
    }

    /// A trap at `func`/`pc` of the top frame's unit, or of the entry unit before any frame.
    fn trap(&self, func: FuncId, pc: u32, span_id: Option<u64>, trap: Trap) -> TrapInfo {
        TrapInfo {
            unit: self.frames.last().map_or(self.unit, |frame| frame.unit),
            func,
            pc: Pc(pc),
            span_id: span_id_at_boundary(span_id),
            trap,
        }
    }
}

/// Names a dispatch-loop span id for a trap or trace sink.
///
/// The dispatch loop carries span ids as plain `u64` (see `run_frames`); the public surface
/// names them with [`SpanId`]. Zero never names a span.
#[inline]
pub(crate) fn span_id_at_boundary(raw: Option<u64>) -> Option<SpanId> {
    raw.and_then(|raw| SpanId::try_from(raw).ok())
}

impl Value {
    /// Returns the corresponding [`ValueType`] tag.
    #[inline]
    #[must_use]
    pub fn value_type(&self) -> ValueType {
        match self {
            Self::Unit => ValueType::Unit,
            Self::Bool(_) => ValueType::Bool,
            Self::I64(_) => ValueType::I64,
            Self::U64(_) => ValueType::U64,
            Self::F64(_) => ValueType::F64,
            Self::I32(_) => ValueType::I32,
            Self::U32(_) => ValueType::U32,
            Self::F32(_) => ValueType::F32,
            Self::Decimal(_) => ValueType::Decimal,
            Self::Bytes(_) => ValueType::Bytes,
            Self::Str(_) => ValueType::Str,
            Self::Obj(o) => ValueType::Obj(o.host_type),
            Self::Agg(_) => ValueType::Agg,
            Self::Func(_) => ValueType::Func,
            Self::Closure(_) => ValueType::Closure,
        }
    }

    #[inline]
    pub(crate) fn check_type(&self, expected: ValueType) -> Result<(), Trap> {
        let actual = self.value_type();
        if actual != expected {
            return Err(Trap::TypeMismatch { expected, actual });
        }
        Ok(())
    }
}

/// Rejects an aggregate handle or closure environment that names no node of `heap`.
///
/// Host results and suspension answers are checked here, so a handle the embedding copied out
/// before a collection, which names no node afterwards, traps where it is delivered rather than
/// where the guest first reads it.
#[inline]
pub(crate) fn check_handle(heap: &AggHeap, value: &Value) -> Result<(), Trap> {
    match crate::aggregates::aggregate_handle(value) {
        Some(handle) => heap.agg_type(handle).map(|_| ()).map_err(Trap::AggError),
        None => Ok(()),
    }
}

/// Checks that an embedding may enter `entry` with `args`.
///
/// Uses the entry facts resolved at verification, so it walks no signature or contract table.
#[inline]
fn validate_entry_args(entry: &ExecFunc, args: &[Value]) -> Result<(), Trap> {
    match entry.entry_boundary {
        Some(crate::typed::EntryBoundary::Exception) => return Err(Trap::ExceptionBoundary),
        Some(crate::typed::EntryBoundary::Continuation) => {
            return Err(Trap::ContinuationBoundary);
        }
        None => {}
    }
    if entry.arg_types.len() != args.len() {
        return Err(Trap::ArityMismatch);
    }
    for (value, &kind) in args.iter().zip(&entry.arg_types) {
        value.check_type(kind)?;
    }
    Ok(())
}

/// Resolves an indirect call target in its own unit and checks it against `call_sig`.
///
/// Signatures are interned per VM, so a target in any unit matches by one comparison. On a
/// mismatch, the full kind vectors produce the precise trap.
#[inline]
fn indirect_target(
    units: &UnitTable,
    caller: UnitId,
    call_sig: crate::program::CallSigId,
    target: FuncRef,
    closure: bool,
) -> Result<(&Unit, &Function, &ExecFunc), Trap> {
    let callee = units
        .get(target.unit)
        .ok_or(Trap::UnknownUnit { unit: target.unit })?;
    let program = &callee.program;
    let function = program
        .program()
        .functions
        .get(target.func.0 as usize)
        .ok_or(Trap::InvalidPc)?;
    let body = program.verified(target.func).ok_or(Trap::InvalidPc)?;
    let caller = units.unit(caller);
    if !callee.accepts_call(target.func, closure, caller, call_sig) {
        indirect_signature_types(
            caller.program.program(),
            call_sig,
            program.program(),
            function,
            closure,
        )?;
        return Err(Trap::CallableSignatureMismatch {
            signature: call_sig,
            function: target,
        });
    }
    Ok((callee, function, body))
}

/// Reports the first kind disagreement between a call signature and a target in any program.
#[inline]
fn indirect_signature_types(
    caller: &Program,
    call_sig: crate::program::CallSigId,
    callee: &Program,
    callee_fn: &Function,
    is_closure: bool,
) -> Result<(), Trap> {
    let call_sig_entry = caller.call_sig(call_sig).ok_or(Trap::InvalidPc)?;
    let expected_args = caller
        .call_sig_args(call_sig_entry)
        .map_err(|_| Trap::InvalidPc)?;
    let expected_rets = caller
        .call_sig_rets(call_sig_entry)
        .map_err(|_| Trap::InvalidPc)?;
    let actual_args = callee_fn.arg_types(callee).map_err(|_| Trap::InvalidPc)?;
    let actual_rets = callee_fn.ret_types(callee).map_err(|_| Trap::InvalidPc)?;

    if is_closure {
        let Some((first, rest)) = actual_args.split_first() else {
            return Err(Trap::ArityMismatch);
        };
        if *first != ValueType::Agg {
            return Err(Trap::TypeMismatch {
                expected: ValueType::Agg,
                actual: *first,
            });
        }
        validate_signature_types(expected_args, rest.iter())?;
    } else {
        validate_signature_types(expected_args, actual_args.iter())?;
    }

    validate_signature_types(expected_rets, actual_rets.iter())
}

#[inline]
fn validate_signature_types<'a>(
    expected: crate::contract::ContractKinds<'_>,
    actual: impl ExactSizeIterator<Item = &'a ValueType>,
) -> Result<(), Trap> {
    if expected.len() != actual.len() {
        return Err(Trap::ArityMismatch);
    }
    for (&expected, &actual) in expected.iter().zip(actual) {
        if expected != actual {
            return Err(Trap::TypeMismatch { expected, actual });
        }
    }
    Ok(())
}

#[inline]
#[must_use = "host ABI reads can trap; handle the Result"]
fn read_value_ref_at<'a>(
    arena: &'a ValueArena,
    sources: ValueSources<'a>,
    bools: &'a [bool],
    i64s: &'a [i64],
    u64s: &'a [u64],
    f64s: &'a [f64],
    w32s: &'a [u32],
    decimals: &'a [Decimal],
    bytes: &'a [BytesHandle],
    strs: &'a [StrHandle],
    objs: &'a [Obj],
    aggs: &'a [AggHandle],
    funcs: &'a [FuncRef],
    closures: &'a [Closure],
    base: RegBase,
    v: VReg,
) -> Result<ValueRef<'a>, Trap> {
    Ok(match v {
        VReg::Unit => ValueRef::Unit,
        VReg::Bool(r) => ValueRef::Bool(bools[base.bools + r.0 as usize]),
        VReg::I64(r) => ValueRef::I64(i64s[base.i64s + r.0 as usize]),
        VReg::U64(r) => ValueRef::U64(u64s[base.u64s + r.0 as usize]),
        VReg::F64(r) => ValueRef::F64(f64s[base.f64s + r.0 as usize]),
        VReg::I32(r) => ValueRef::I32(w32s[base.w32s + r.0 as usize].cast_signed()),
        VReg::U32(r) => ValueRef::U32(w32s[base.w32s + r.0 as usize]),
        VReg::F32(r) => ValueRef::F32(f32::from_bits(w32s[base.w32s + r.0 as usize])),
        VReg::Decimal(r) => ValueRef::Decimal(&decimals[base.decimals + r.0 as usize]),
        VReg::Bytes(r) => {
            let h = bytes[base.bytes + r.0 as usize];
            ValueRef::Bytes(arena.bytes(h, sources).ok_or(Trap::InvalidPc)?)
        }
        VReg::Str(r) => {
            let h = strs[base.strs + r.0 as usize];
            ValueRef::Str(arena.str(h, sources).ok_or(Trap::InvalidPc)?)
        }
        VReg::Obj(r) => ValueRef::Obj(objs[base.objs + r.0 as usize]),
        VReg::Agg(r) => ValueRef::Agg(aggs[base.aggs + r.0 as usize]),
        VReg::Func(r) => ValueRef::Func(funcs[base.funcs + r.0 as usize]),
        VReg::Closure(r) => ValueRef::Closure(closures[base.closures + r.0 as usize]),
        // Exception references have no embedding-visible value; observers see them as absent.
        VReg::Exn(_) => return Err(Trap::ExceptionBoundary),
        VReg::Cont(_) => return Err(Trap::ContinuationBoundary),
    })
}

/// Maps a failed trapping float-to-integer conversion to its trap.
pub(crate) fn float_to_int_trap(e: float::FloatToIntError) -> Trap {
    match e {
        float::FloatToIntError::Invalid => Trap::FloatToIntInvalid,
        float::FloatToIntError::Overflow => Trap::IntCastOverflow,
    }
}

/// Bytes of capacity a vector holds.
fn capacity_bytes<T>(items: &Vec<T>) -> usize {
    items.capacity() * size_of::<T>()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ending_a_run_releases_payloads_and_preserves_register_capacity() {
        let mut ctx = Registers::default();
        let bytes = ctx.arena.alloc_bytes(vec![7; 8192]);
        let text = ctx.arena.alloc_str(String::from("computed"));
        ctx.i64s.extend([1, 2, 3]);
        let capacity = ctx.i64s.capacity();
        let heap = AggHeap::new();
        let units = UnitTable::default();
        let sources = ValueSources::new(&units, &[], &heap);
        assert_eq!(ctx.arena.bytes(bytes, sources).unwrap().len(), 8192);
        assert_eq!(ctx.arena.str(text, sources), Some("computed"));
        ctx.release_payloads();
        assert_eq!(ctx.arena.bytes(bytes, sources), None);
        assert_eq!(ctx.arena.str(text, sources), None);
        ctx.clear();
        assert!(ctx.i64s.is_empty());
        assert_eq!(ctx.i64s.capacity(), capacity);
    }
    use crate::asm::{Asm, FunctionSig, ProgramBuilder, Reg};
    use crate::bytecode::Instr;
    use crate::host::{AccessSink, HostContext, HostSig, ResourceKeyRef, SigHash};
    use crate::program::{ByteRange, CallSigEntry, FunctionDef, Program, TypeTableDef, ValueType};
    use crate::trace::{TraceMask, TraceOutcome, TraceSink};
    use crate::value::AggType;
    use crate::verifier::{VerifyConfig, verify_program_owned};
    use alloc::format;
    use alloc::vec;
    use alloc::vec::Vec;

    #[test]
    fn tail_calls_rotate_arguments_at_constant_depth_and_consume_fuel() {
        use ValueType::*;
        let mut b = ProgramBuilder::new();
        let sig = FunctionSig {
            arg_types: vec![I64, I64, I64],
            ret_types: vec![I64, I64],
        };
        let left = b.declare_function(sig.clone()).unwrap();
        let right = b.declare_function(sig.clone()).unwrap();
        for (id, other) in [(left, right), (right, left)] {
            let mut a = b.function_asm(id).unwrap();
            let done = a.label();
            let again = a.label();
            let one = a.alloc_register(I64);
            a.br_table(Reg(1), &[done], again);
            a.place(done).unwrap();
            a.ret(Reg::EFFECT, &[Reg(2), Reg(3)]);
            a.place(again).unwrap();
            a.const_i64(one, 1).i64_sub(Reg(1), Reg(1), one).tail_call(
                other,
                Reg::EFFECT,
                &[Reg(1), Reg(3), Reg(2)],
            );
            b.define_function(id, a).unwrap();
        }
        let mut vm = Vm::new(
            TestHost,
            Limits {
                max_call_depth: 1,
                max_frames: 1,
                fuel: 40_006,
                ..Limits::default()
            },
        );
        let unit = vm.install(b.build_verified().unwrap()).unwrap();
        let run = |vm: &mut Vm<TestHost>, n| {
            vm.run(
                FuncRef::new(unit, left),
                &[Value::I64(n), Value::I64(7), Value::I64(11)],
                TraceMask::NONE,
                None,
            )
        };
        assert_eq!(
            run(&mut vm, 10_001).unwrap(),
            [Value::I64(11), Value::I64(7)]
        );
        assert!(matches!(
            run(&mut vm, 10_002).unwrap_err().trap,
            Trap::FuelExceeded
        ));
    }

    #[test]
    fn tail_replacement_preserves_waiting_parent_and_changes_activation() {
        use ValueType::*;
        let mut b = ProgramBuilder::new();
        let sig = FunctionSig {
            arg_types: vec![I64],
            ret_types: vec![I64],
        };
        let root = b.declare_function(sig.clone()).unwrap();
        let middle = b.declare_function(sig.clone()).unwrap();
        let leaf = b.declare_function(sig).unwrap();
        let mut a = b.function_asm(root).unwrap();
        let dst = a.alloc_register(I64);
        a.call(Reg::EFFECT, middle, Reg::EFFECT, &[Reg(1)], &[dst])
            .i64_add(dst, dst, Reg(1))
            .ret(Reg::EFFECT, &[dst]);
        b.define_function(root, a).unwrap();
        let mut a = b.function_asm(middle).unwrap();
        a.tail_call(leaf, Reg::EFFECT, &[Reg(1)]);
        b.define_function(middle, a).unwrap();
        let mut a = b.function_asm(leaf).unwrap();
        let extra = a.alloc_register(I64);
        a.const_i64(extra, 2)
            .i64_add(extra, extra, Reg(1))
            .ret(Reg::EFFECT, &[extra]);
        b.define_function(leaf, a).unwrap();
        let mut vm = Vm::new(
            TestHost,
            Limits {
                max_call_depth: 2,
                ..Limits::default()
            },
        );
        let unit = vm.install(b.build_verified().unwrap()).unwrap();
        let args = [Value::I64(20)];
        let mut turn = vm
            .start(FuncRef::new(unit, root), &args, TurnOptions::default())
            .unwrap();
        turn.drive(1).unwrap();
        let old: Vec<_> = turn.inspect().frames().collect();
        turn.drive(1).unwrap();
        let new: Vec<_> = turn.inspect().frames().collect();
        assert_eq!(new.len(), 2);
        assert_eq!(old[1], new[1]);
        assert_eq!(old[0].caller, new[0].caller);
        assert_ne!(old[0].activation, new[0].activation);
        assert_eq!(new[0].location.func, leaf);
        turn.drive(5).unwrap();
        assert_eq!(turn.result().unwrap().unwrap(), &[Value::I64(42)]);
    }

    #[test]
    fn indirect_tail_call_can_replace_the_root_across_units() {
        #[derive(Default)]
        struct Scopes(Vec<(bool, UnitId)>);
        impl TraceSink for Scopes {
            fn scope_enter(
                &mut self,
                _: &Program,
                kind: ScopeKind,
                depth: usize,
                location: TraceLocation,
                _: Option<SpanId>,
            ) {
                assert_eq!(depth, 1);
                assert!(matches!(kind, ScopeKind::CallFrame { caller: None, .. }));
                self.0.push((true, location.unit));
            }
            fn scope_exit(
                &mut self,
                program: &Program,
                _: ScopeKind,
                depth: usize,
                location: TraceLocation,
                _: Option<SpanId>,
                _: TraceOutcome<'_>,
            ) {
                assert_eq!(depth, 1);
                assert_eq!(program.functions[0].arg_count, u32::from(self.0.len() == 1));
                self.0.push((false, location.unit));
            }
        }
        let mut vm = Vm::new(
            TestHost,
            Limits {
                max_call_depth: 1,
                ..Limits::default()
            },
        );
        let mut b = ProgramBuilder::new();
        let sig = FunctionSig {
            arg_types: vec![],
            ret_types: vec![ValueType::I64],
        };
        let callee = b.declare_function(sig.clone()).unwrap();
        let mut a = b.function_asm(callee).unwrap();
        let r = a.alloc_register(ValueType::I64);
        a.const_i64(r, 42).ret(Reg::EFFECT, &[r]);
        b.define_function(callee, a).unwrap();
        let fails = b.declare_function(sig.clone()).unwrap();
        let mut a = b.function_asm(fails).unwrap();
        a.trap(7);
        b.define_function(fails, a).unwrap();
        let target = vm.install(b.build_verified().unwrap()).unwrap();
        let mut b = ProgramBuilder::new();
        let cs = b.call_sig(sig).unwrap();
        let entry = b
            .declare_function(FunctionSig {
                arg_types: vec![ValueType::Func],
                ret_types: vec![ValueType::I64],
            })
            .unwrap();
        let mut a = b.function_asm(entry).unwrap();
        a.tail_call_indirect(cs, Reg(1), Reg::EFFECT, &[]);
        b.define_function(entry, a).unwrap();
        let source = vm.install(b.build_verified().unwrap()).unwrap();
        let mut trace = Scopes::default();
        let result = vm
            .run(
                FuncRef::new(source, entry),
                &[Value::Func(FuncRef::new(target, callee))],
                TraceMask::CALL,
                Some(&mut trace),
            )
            .unwrap();
        assert_eq!(result, [Value::I64(42)]);
        assert_eq!(
            trace.0,
            [
                (true, source),
                (false, source),
                (true, target),
                (false, target)
            ]
        );

        let args = [Value::Func(FuncRef::new(target, fails))];
        let mut trapped = Scopes::default();
        let error = vm
            .run(
                FuncRef::new(source, entry),
                &args,
                TraceMask::CALL,
                Some(&mut trapped),
            )
            .unwrap_err();
        assert!(matches!(error.trap, Trap::TrapCode(7)));
        assert_eq!(trapped.0, trace.0);

        let mut cancelled = Scopes::default();
        let mut turn = vm
            .start(
                FuncRef::new(source, entry),
                &args,
                TurnOptions::default().trace(TraceMask::CALL, &mut cancelled),
            )
            .unwrap();
        turn.drive(1).unwrap();
        drop(turn);
        assert_eq!(cancelled.0, trace.0);
    }

    #[test]
    fn tail_call_cannot_skip_a_refined_return_contract() {
        use crate::asm::FunctionAbi;
        for indirect in [false, true] {
            let mut b = ProgramBuilder::new();
            let tuple = b.contract(Contract::Tuple(&[])).unwrap();
            let sig = FunctionSig {
                arg_types: vec![ValueType::Agg],
                ret_types: vec![ValueType::Agg],
            };
            let target = b.declare_function(sig.clone()).unwrap();
            let mut a = b.function_asm(target).unwrap();
            a.ret(Reg::EFFECT, &[Reg(1)]);
            b.define_function(target, a).unwrap();
            let caller = b
                .declare_function(FunctionAbi {
                    args: vec![ValueType::Agg.into()],
                    rets: vec![tuple.into()],
                })
                .unwrap();
            let mut a = b.function_asm(caller).unwrap();
            if indirect {
                let r = a.alloc_register(ValueType::Func);
                a.const_func(r, target).tail_call_indirect(
                    b.call_sig(sig).unwrap(),
                    r,
                    Reg::EFFECT,
                    &[Reg(1)],
                );
            } else {
                a.tail_call(target, Reg::EFFECT, &[Reg(1)]);
            }
            b.define_function(caller, a).unwrap();
            let err = verify_program_owned(b.build(), &VerifyConfig::default()).unwrap_err();
            assert!(matches!(
                err.error,
                crate::verifier::VerifyError::TailCallResultMismatch { .. }
            ));
        }
    }

    #[test]
    fn aggregate_contracts_are_checked_before_entry_and_every_call_kind() {
        for mode in 0..7 {
            let mut pb = ProgramBuilder::new();
            let integer = pb.contract(Contract::Kind(ValueType::I64)).unwrap();
            let tuple_contract = pb.contract(Contract::Tuple(&[Some(integer)])).unwrap();
            let mut body = Asm::new();
            body.set_register_types(vec![ValueType::Unit, ValueType::Agg, ValueType::I64]);
            body.tuple_get(Reg(2), Reg(1), 0);
            body.ret(Reg::EFFECT, &[Reg(2)]);
            let target = pb
                .push_function_checked(
                    body,
                    crate::asm::FunctionAbi {
                        args: vec![tuple_contract.into()],
                        rets: vec![ValueType::I64.into()],
                    },
                )
                .unwrap();
            let entry = if mode == 0 {
                target
            } else {
                let mut caller = Asm::new();
                caller.set_register_types(vec![
                    ValueType::Unit,
                    ValueType::Agg,
                    ValueType::Func,
                    ValueType::Closure,
                    ValueType::I64,
                ]);
                let tail = mode > 3;
                match mode {
                    4 => {
                        caller.tail_call(target, Reg::EFFECT, &[Reg(1)]);
                    }
                    1 => {
                        caller.call(Reg::EFFECT, target, Reg::EFFECT, &[Reg(1)], &[Reg(4)]);
                    }
                    2 | 5 => {
                        let sig = pb
                            .call_sig(crate::asm::FunctionAbi {
                                args: vec![tuple_contract.into()],
                                rets: vec![ValueType::I64.into()],
                            })
                            .unwrap();
                        caller.const_func(Reg(2), target);
                        if tail {
                            caller.tail_call_indirect(sig, Reg(2), Reg::EFFECT, &[Reg(1)]);
                        } else {
                            caller.call_indirect(
                                Reg::EFFECT,
                                sig,
                                Reg(2),
                                Reg::EFFECT,
                                &[Reg(1)],
                                &[Reg(4)],
                            );
                        }
                    }
                    _ => {
                        let sig = pb
                            .call_sig(FunctionSig {
                                arg_types: vec![],
                                ret_types: vec![ValueType::I64],
                            })
                            .unwrap();
                        caller.const_func(Reg(2), target);
                        caller.closure_new(Reg(3), Reg(2), Reg(1));
                        if tail {
                            caller.tail_call_indirect(sig, Reg(3), Reg::EFFECT, &[]);
                        } else {
                            caller.call_indirect(
                                Reg::EFFECT,
                                sig,
                                Reg(3),
                                Reg::EFFECT,
                                &[],
                                &[Reg(4)],
                            );
                        }
                    }
                }
                if !tail {
                    caller.ret(Reg::EFFECT, &[Reg(4)]);
                }
                pb.push_function_checked(
                    caller,
                    FunctionSig {
                        arg_types: vec![ValueType::Agg],
                        ret_types: vec![ValueType::I64],
                    },
                )
                .unwrap()
            };
            let p = pb.build_verified().unwrap();
            let mut vm = Vm::new(TestHost, Limits::default());
            let wrong = vm
                .aggregates_mut()
                .tuple_new(vec![Value::Bool(true)])
                .unwrap();
            let good = vm.aggregates_mut().tuple_new(vec![Value::I64(42)]).unwrap();
            let mut outputs = Vec::new();
            for handle in [wrong, AggHandle(u32::MAX)] {
                let unit = vm.install(p.clone()).unwrap();
                let e = vm
                    .run_into(
                        FuncRef::new(unit, entry),
                        &[Value::Agg(handle)],
                        &mut outputs,
                        TraceMask::NONE,
                        None,
                        None,
                    )
                    .unwrap_err();
                assert_eq!(e.func, entry);
                assert!(
                    matches!(e.trap, Trap::ContractMismatch { position:ContractPosition::Argument{callee,index:0}, .. } if callee == target),
                    "mode={mode}: {e:?}"
                );
            }
            let unit = vm.install(p.clone()).unwrap();
            vm.run_into(
                FuncRef::new(unit, entry),
                &[Value::Agg(good)],
                &mut outputs,
                TraceMask::NONE,
                None,
                None,
            )
            .unwrap();
            assert_eq!(outputs, vec![Value::I64(42)]);
        }
    }

    #[test]
    fn trace_attempts_and_scopes_complete_on_success_and_traps() {
        #[derive(Default)]
        struct Sink {
            pending: Option<TraceLocation>,
            scopes: Vec<(ScopeKind, usize)>,
            ends: Vec<(TraceLocation, Option<TraceLocation>, bool)>,
            scope_ends: usize,
            trapped_scopes: usize,
        }
        impl TraceSink for Sink {
            fn instr(
                &mut self,
                _: &Program,
                location: TraceLocation,
                _: Pc,
                _: Option<SpanId>,
                _: u16,
            ) {
                let (func, pc) = (location.func, location.pc);
                assert!(
                    self.pending
                        .replace(TraceLocation {
                            unit: UnitId(0),
                            func,
                            pc
                        })
                        .is_none()
                );
            }
            fn instr_end(
                &mut self,
                _: &Program,
                location: TraceLocation,
                next: Option<TraceLocation>,
                outcome: TraceOutcome<'_>,
            ) {
                assert_eq!(self.pending.take(), Some(location));
                self.ends
                    .push((location, next, matches!(outcome, TraceOutcome::Trap(_))));
            }
            fn scope_enter(
                &mut self,
                _: &Program,
                kind: ScopeKind,
                depth: usize,
                _location: TraceLocation,
                _: Option<SpanId>,
            ) {
                self.scopes.push((kind, depth));
            }
            fn scope_exit(
                &mut self,
                _: &Program,
                kind: ScopeKind,
                depth: usize,
                _location: TraceLocation,
                _: Option<SpanId>,
                outcome: TraceOutcome<'_>,
            ) {
                assert_eq!(self.scopes.pop(), Some((kind, depth)));
                self.scope_ends += 1;
                self.trapped_scopes += usize::from(matches!(outcome, TraceOutcome::Trap(_)));
            }
        }
        struct HostMode(u8);
        impl Host for HostMode {
            fn call(
                &mut self,
                _: &str,
                _: SigHash,
                _: &[ValueRef<'_>],
                rets: &mut [Value],
                _: HostContext<'_, '_>,
            ) -> Result<u64, HostError> {
                match self.0 {
                    0 => Err(HostError::Failed),
                    1 => Ok(0),
                    _ => {
                        rets[0] = Value::I64(42);
                        Ok(0)
                    }
                }
            }
        }
        for mode in 0..7 {
            let mut pb = ProgramBuilder::new();
            let hs = pb.host_sig_for(
                "trace.test",
                HostSig {
                    args: vec![],
                    rets: vec![ValueType::I64],
                },
            );
            let mut callee = Asm::new();
            callee.set_register_types(vec![ValueType::Unit, ValueType::I64]);
            if mode == 2 {
                callee.trap(99);
            }
            callee.host_call_sig_id(Reg::EFFECT, hs, Reg::EFFECT, &[], &[Reg(1)]);
            callee.ret(Reg::EFFECT, &[Reg(1)]);
            let target = pb
                .push_function_checked(
                    callee,
                    FunctionSig {
                        arg_types: vec![],
                        ret_types: vec![ValueType::I64],
                    },
                )
                .unwrap();
            let mut caller = Asm::new();
            caller.set_register_types(vec![ValueType::Unit, ValueType::I64]);
            caller.call(Reg::EFFECT, target, Reg::EFFECT, &[], &[Reg(1)]);
            caller.ret(Reg::EFFECT, &[Reg(1)]);
            let entry = pb
                .push_function_checked(
                    caller,
                    FunctionSig {
                        arg_types: vec![],
                        ret_types: vec![ValueType::I64],
                    },
                )
                .unwrap();
            let p = pb.build_verified().unwrap();
            for mask in [
                TraceMask::INSTR,
                TraceMask::CALL,
                TraceMask::HOST,
                TraceMask::INSTR | TraceMask::CALL | TraceMask::HOST,
            ] {
                let mut limits = Limits::default();
                if mode == 3 {
                    limits.fuel = 0;
                }
                if mode == 4 {
                    limits.fuel = 1;
                }
                if mode == 5 {
                    limits.max_call_depth = 1;
                }
                let mut vm = Vm::new(HostMode(mode), limits);
                let mut sink = Sink::default();
                let unit = vm.install(p.clone()).unwrap();
                let result = vm.run(FuncRef::new(unit, entry), &[], mask, Some(&mut sink));
                assert_eq!(result.is_ok(), mode == 6, "mode={mode}: {result:?}");
                assert!(sink.pending.is_none());
                assert!(sink.scopes.is_empty());
                if mask.contains(TraceMask::INSTR) {
                    if mode == 3 {
                        assert!(sink.ends.is_empty());
                    } else if mode == 4 {
                        assert_eq!(sink.ends.len(), 1);
                        assert!(!sink.ends[0].2);
                    } else {
                        assert_eq!(sink.ends.last().unwrap().2, mode != 6);
                    }
                    if mode == 6 {
                        assert_eq!(
                            sink.ends[0].1,
                            Some(TraceLocation {
                                unit: UnitId(0),
                                func: target,
                                pc: Pc(0)
                            })
                        );
                        assert_eq!(sink.ends[2].1.unwrap().func, entry);
                        assert_eq!(sink.ends.last().unwrap().1, None);
                    }
                }
                if mask.contains(TraceMask::CALL) {
                    assert!(sink.scope_ends > 0);
                    assert_eq!(sink.trapped_scopes > 0, mode != 6);
                }
                if mask == TraceMask::HOST && (mode == 0 || mode == 1) {
                    assert_eq!(sink.trapped_scopes, 1);
                }
            }
        }
    }

    #[test]
    fn typed_host_failures_outlive_host_state_and_reach_instruction_outcomes() {
        use alloc::rc::Rc;
        use core::cell::Cell;
        use core::error::Error;

        // Deliberately neither Clone nor Eq: the host's domain model need not provide either.
        #[derive(Debug)]
        struct OperationFailure {
            operand: String,
            code: u32,
        }
        impl fmt::Display for OperationFailure {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "operation {} rejected {}", self.code, self.operand)
            }
        }
        impl Error for OperationFailure {}
        fn find<'a>(mut error: &'a (dyn Error + 'static)) -> &'a OperationFailure {
            loop {
                if let Some(failure) = error.downcast_ref::<OperationFailure>() {
                    return failure;
                }
                error = error.source().expect("operation failure in source chain");
            }
        }
        struct FailingHost {
            dropped: Rc<Cell<bool>>,
            operand: String,
        }
        impl Drop for FailingHost {
            fn drop(&mut self) {
                self.dropped.set(true);
            }
        }
        impl Host for FailingHost {
            fn call(
                &mut self,
                _: &str,
                _: SigHash,
                _: &[ValueRef<'_>],
                _: &mut [Value],
                _: HostContext<'_, '_>,
            ) -> Result<u64, HostError> {
                Err(HostError::custom(OperationFailure {
                    operand: self.operand.clone(),
                    code: 17,
                }))
            }
        }
        #[derive(Default)]
        struct Observe(bool);
        impl TraceSink for Observe {
            fn instr_end(
                &mut self,
                _: &Program,
                _: TraceLocation,
                _: Option<TraceLocation>,
                outcome: TraceOutcome<'_>,
            ) {
                if let TraceOutcome::Trap(error) = outcome {
                    assert_eq!(find(error).code, 17);
                    self.0 = true;
                }
            }
        }
        let mut pb = ProgramBuilder::new();
        let import = pb.host_sig_for(
            "fallible",
            HostSig {
                args: vec![],
                rets: vec![],
            },
        );
        let mut body = Asm::new();
        body.set_register_types(vec![ValueType::Unit, ValueType::Agg]);
        body.tuple_new(Reg(1), &[]);
        body.host_call_sig_id(Reg::EFFECT, import, Reg::EFFECT, &[], &[]);
        body.ret(Reg::EFFECT, &[]);
        let entry = pb
            .push_function_checked(
                body,
                FunctionSig {
                    arg_types: vec![],
                    ret_types: vec![],
                },
            )
            .unwrap();
        let p = pb.build_verified().unwrap();
        let dropped = Rc::new(Cell::new(false));
        let mut observer = Observe::default();
        let error = {
            let mut vm = Vm::new(
                FailingHost {
                    dropped: Rc::clone(&dropped),
                    operand: "owned input".into(),
                },
                Limits::default(),
            );
            let unit = vm.install(p.clone()).unwrap();
            let error = vm
                .run(
                    FuncRef::new(unit, entry),
                    &[],
                    TraceMask::INSTR,
                    Some(&mut observer),
                )
                .unwrap_err();
            assert_eq!(vm.aggregates().len_u32(), 0);
            error
        };
        assert!(dropped.get());
        assert!(observer.0);
        let failure = find(&error);
        assert_eq!(failure.operand, "owned input");
        assert_eq!(failure.code, 17);
        let cloned = error.clone();
        assert!(core::ptr::eq(failure, find(&cloned)));
        assert_eq!(error.func, entry);
        assert!(format!("{error}").contains("operation 17 rejected owned input"));
    }

    #[test]
    fn host_context_identifies_imports_and_host_state_is_accessible_between_runs() {
        #[derive(Default)]
        struct StateHost {
            offset: i64,
            calls: Vec<crate::program::HostSigId>,
        }
        impl Host for StateHost {
            fn call(
                &mut self,
                _: &str,
                _: SigHash,
                _: &[ValueRef<'_>],
                rets: &mut [Value],
                ctx: HostContext<'_, '_>,
            ) -> Result<u64, HostError> {
                let id = ctx.host_sig_id();
                assert!(ctx.program().host_sig(id).is_some());
                self.calls.push(id);
                rets[0] = Value::I64(self.offset + i64::from(id.0));
                Ok(0)
            }
        }
        let mut pb = ProgramBuilder::new();
        let sig = HostSig {
            args: vec![],
            rets: vec![ValueType::I64],
        };
        pb.host_sig_for("unused", sig.clone());
        let first = pb.host_sig_for("first", sig.clone());
        let second = pb.host_sig_for("second", sig);
        let mut body = Asm::new();
        body.set_register_types(vec![ValueType::Unit, ValueType::I64, ValueType::I64]);
        body.host_call_sig_id(Reg::EFFECT, first, Reg::EFFECT, &[], &[Reg(1)]);
        body.host_call_sig_id(Reg::EFFECT, second, Reg::EFFECT, &[], &[Reg(2)]);
        body.ret(Reg::EFFECT, &[Reg(1), Reg(2)]);
        let entry = pb
            .push_function_checked(
                body,
                FunctionSig {
                    arg_types: vec![],
                    ret_types: vec![ValueType::I64; 2],
                },
            )
            .unwrap();
        let program = pb.build_verified().unwrap();
        let mut vm = Vm::new(StateHost::default(), Limits::default());
        let unit = vm.install(program.clone()).unwrap();
        assert_eq!(
            vm.run(FuncRef::new(unit, entry), &[], TraceMask::NONE, None)
                .unwrap(),
            [Value::I64(1), Value::I64(2)]
        );
        assert_eq!(vm.host().calls, [first, second]);
        vm.host_mut().offset = 10;
        assert_eq!(
            vm.run(FuncRef::new(unit, entry), &[], TraceMask::NONE, None)
                .unwrap(),
            [Value::I64(11), Value::I64(12)]
        );
        assert_eq!(vm.host().calls, [first, second, first, second]);
    }

    #[test]
    fn temporary_aggregates_do_not_accumulate_across_returns_or_traps() {
        for mode in ["scalar", "retained", "trap"] {
            let mut pb = ProgramBuilder::new();
            let mut body = Asm::new();
            body.set_register_types(vec![
                ValueType::Unit,
                ValueType::Agg,
                ValueType::I64,
                ValueType::Agg,
            ]);
            body.const_i64(Reg(2), 42);
            for _ in 0..32 {
                body.tuple_new(Reg(3), &[Reg(2)]);
            }
            if mode == "trap" {
                body.trap(7);
            } else {
                body.ret(Reg::EFFECT, &[Reg(if mode == "scalar" { 2 } else { 1 })]);
            }
            let entry = pb
                .push_function_checked(
                    body,
                    FunctionSig {
                        arg_types: vec![ValueType::Agg],
                        ret_types: vec![if mode == "scalar" {
                            ValueType::I64
                        } else {
                            ValueType::Agg
                        }],
                    },
                )
                .unwrap();
            let program = pb.build_verified().unwrap();
            let mut vm = Vm::new(TestHost, Limits::default());
            let root = vm.aggregates_mut().tuple_new(vec![Value::I64(1)]).unwrap();
            let mut outputs = vec![Value::Unit];
            for _ in 0..100 {
                outputs.truncate(1);
                let unit = vm.install(program.clone()).unwrap();
                let result = vm.run_into(
                    FuncRef::new(unit, entry),
                    &[Value::Agg(root)],
                    &mut outputs,
                    TraceMask::NONE,
                    None,
                    None,
                );
                assert_eq!(result.is_err(), mode == "trap");
                assert_eq!(vm.aggregates().len_u32(), 1);
                assert_eq!(vm.aggregates().tuple_get(root, 0), Ok(Value::I64(1)));
                assert_eq!(outputs[0], Value::Unit);
                match mode {
                    "scalar" => assert_eq!(outputs[1..], [Value::I64(42)]),
                    "retained" => assert_eq!(outputs[1..], [Value::Agg(root)]),
                    _ => assert_eq!(outputs.len(), 1),
                }
            }
        }
    }

    #[test]
    fn returned_graphs_are_compacted_with_sharing_and_closure_environments() {
        let mut pb = ProgramBuilder::new();
        let mut target = Asm::new();
        target.set_register_types(vec![ValueType::Unit, ValueType::Agg]);
        target.ret(Reg::EFFECT, &[]);
        let target = pb
            .push_function_checked(
                target,
                FunctionSig {
                    arg_types: vec![ValueType::Agg],
                    ret_types: vec![],
                },
            )
            .unwrap();
        let text = pb.const_str("retained text");
        let mut body = Asm::new();
        body.set_register_types(vec![
            ValueType::Unit,
            ValueType::Str,
            ValueType::Agg,
            ValueType::Agg,
            ValueType::Func,
            ValueType::Closure,
            ValueType::Agg,
        ]);
        body.const_pool(Reg(1), text);
        body.tuple_new(Reg(2), &[Reg(1)]); // Unreachable allocation before the environment.
        body.tuple_new(Reg(3), &[Reg(1)]);
        body.const_func(Reg(4), target);
        body.closure_new(Reg(5), Reg(4), Reg(3));
        body.tuple_new(Reg(6), &[Reg(3), Reg(5), Reg(3)]);
        body.tuple_new(Reg(2), &[Reg(6)]); // Unreachable allocation after the returned graph.
        body.ret(Reg::EFFECT, &[Reg(6), Reg(5)]);
        let entry = pb
            .push_function_checked(
                body,
                FunctionSig {
                    arg_types: vec![],
                    ret_types: vec![ValueType::Agg, ValueType::Closure],
                },
            )
            .unwrap();
        let mut passthrough = Asm::new();
        passthrough.set_register_types(vec![ValueType::Unit, ValueType::Agg, ValueType::Agg]);
        passthrough.tuple_get(Reg(2), Reg(1), 0);
        passthrough.ret(Reg::EFFECT, &[Reg(2)]);
        let opaque = pb.contract(Contract::Kind(ValueType::Agg)).unwrap();
        let closure = pb.contract(Contract::Kind(ValueType::Closure)).unwrap();
        let read_contract = pb
            .contract(Contract::Tuple(&[
                Some(opaque),
                Some(closure),
                Some(opaque),
            ]))
            .unwrap();
        let read = pb
            .push_function_checked(
                passthrough,
                crate::asm::FunctionAbi {
                    args: vec![read_contract.into()],
                    rets: vec![ValueType::Agg.into()],
                },
            )
            .unwrap();
        let program = pb.build_verified().unwrap();
        let mut vm = Vm::new(TestHost, Limits::default());
        let mut prior = Vec::new();
        for run in 0..3 {
            let unit = vm.install(program.clone()).unwrap();
            let outputs = vm
                .run(FuncRef::new(unit, entry), &[], TraceMask::NONE, None)
                .unwrap();
            assert_eq!(vm.aggregates().len_u32(), (run + 1) * 2);
            let [Value::Agg(root), Value::Closure(closure)] = outputs[..] else {
                panic!("unexpected returned graph");
            };
            assert_eq!(
                vm.aggregates().tuple_get(root, 0),
                Ok(Value::Agg(closure.env))
            );
            assert_eq!(
                vm.aggregates().tuple_get(root, 1),
                Ok(Value::Closure(closure))
            );
            assert_eq!(
                vm.aggregates().tuple_get(root, 2),
                Ok(Value::Agg(closure.env))
            );
            assert_eq!(closure.func.func, target);
            assert_eq!(
                vm.aggregates().tuple_get(closure.env, 0),
                Ok(Value::Str("retained text".into()))
            );
            prior.push(root);
            for &old_root in &prior {
                assert_eq!(
                    vm.run(
                        FuncRef::new(unit, read),
                        &[Value::Agg(old_root)],
                        TraceMask::NONE,
                        None
                    )
                    .unwrap(),
                    [vm.aggregates().tuple_get(old_root, 0).unwrap()]
                );
            }
        }
    }

    #[test]
    fn dangling_return_traps_before_success_events_and_preserves_outputs() {
        #[derive(Default)]
        struct Ends {
            instructions: Vec<bool>,
            scopes: Vec<bool>,
        }
        impl TraceSink for Ends {
            fn instr_end(
                &mut self,
                _: &Program,
                _: TraceLocation,
                _: Option<TraceLocation>,
                outcome: TraceOutcome<'_>,
            ) {
                self.instructions.push(matches!(outcome, TraceOutcome::Ok));
            }

            fn scope_exit(
                &mut self,
                _: &Program,
                _: ScopeKind,
                _: usize,
                _location: TraceLocation,
                _: Option<SpanId>,
                outcome: TraceOutcome<'_>,
            ) {
                self.scopes.push(matches!(outcome, TraceOutcome::Ok));
            }
        }
        for ty in [ValueType::Agg, ValueType::Closure] {
            let mut pb = ProgramBuilder::new();
            let mut body = Asm::new();
            body.set_register_types(vec![ValueType::Unit, ty, ValueType::Agg]);
            body.tuple_new(Reg(2), &[]);
            body.ret(Reg::EFFECT, &[Reg(1)]);
            let entry = pb
                .push_function_checked(
                    body,
                    FunctionSig {
                        arg_types: vec![ty],
                        ret_types: vec![ty],
                    },
                )
                .unwrap();
            let program = pb.build_verified().unwrap();
            let invalid = AggHandle(99);
            let arg = if ty == ValueType::Agg {
                Value::Agg(invalid)
            } else {
                Value::Closure(Closure {
                    func: FuncRef::new(UnitId(0), entry),
                    env: invalid,
                })
            };
            let mut vm = Vm::new(TestHost, Limits::default());
            let mut outputs = vec![Value::I64(12)];
            let mut ends = Ends::default();
            let unit = vm.install(program.clone()).unwrap();
            let error = vm
                .run_into(
                    FuncRef::new(unit, entry),
                    &[arg],
                    &mut outputs,
                    TraceMask::INSTR | TraceMask::CALL,
                    Some(&mut ends),
                    None,
                )
                .unwrap_err();
            assert!(matches!(
                error.trap,
                Trap::AggError(AggError::UnresolvedStagedHandle)
            ));
            assert_eq!(outputs, [Value::I64(12)]);
            assert_eq!(vm.aggregates().len_u32(), 0);
            assert_eq!(ends.instructions, [true, false]);
            assert_eq!(ends.scopes, [false]);
            let env = vm.aggregates_mut().tuple_new(vec![]).unwrap();
            let valid = if ty == ValueType::Agg {
                Value::Agg(env)
            } else {
                Value::Closure(Closure {
                    func: FuncRef::new(UnitId(0), entry),
                    env,
                })
            };
            vm.run_into(
                FuncRef::new(unit, entry),
                core::slice::from_ref(&valid),
                &mut outputs,
                TraceMask::NONE,
                None,
                None,
            )
            .unwrap();
            assert_eq!(outputs, [Value::I64(12), valid]);
            assert_eq!(vm.aggregates().len_u32(), 1);
        }
    }

    #[test]
    fn hosts_can_retain_borrowed_graphs_even_when_the_run_traps() {
        #[derive(Default)]
        struct RetainingHost {
            retained: Vec<crate::aggregates::ValueSnapshot>,
        }
        impl Host for RetainingHost {
            fn call(
                &mut self,
                _: &str,
                _: SigHash,
                args: &[ValueRef<'_>],
                rets: &mut [Value],
                ctx: HostContext<'_, '_>,
            ) -> Result<u64, HostError> {
                self.retained
                    .push(ctx.retain(args).map_err(|_| HostError::Failed)?);
                rets[0] = args[0].to_value();
                Ok(0)
            }
        }
        for trap in [true, false] {
            let mut pb = ProgramBuilder::new();
            let sig = pb.host_sig_for(
                "remember",
                HostSig {
                    args: vec![ValueType::Agg],
                    rets: vec![ValueType::Agg],
                },
            );
            let mut body = Asm::new();
            body.set_register_types(vec![
                ValueType::Unit,
                ValueType::I64,
                ValueType::Agg,
                ValueType::Agg,
            ]);
            body.const_i64(Reg(1), 42);
            body.tuple_new(Reg(2), &[Reg(1)]);
            body.host_call_sig_id(Reg::EFFECT, sig, Reg::EFFECT, &[Reg(2)], &[Reg(3)]);
            if trap {
                body.trap(7);
            } else {
                body.ret(Reg::EFFECT, &[Reg(3)]);
            }
            let entry = pb
                .push_function_checked(
                    body,
                    FunctionSig {
                        arg_types: vec![],
                        ret_types: vec![ValueType::Agg],
                    },
                )
                .unwrap();
            let program = pb.build_verified().unwrap();
            let mut vm = Vm::new(RetainingHost::default(), Limits::default());
            let unit = vm.install(program.clone()).unwrap();
            let result = vm.run(FuncRef::new(unit, entry), &[], TraceMask::NONE, None);
            assert_eq!(result.is_err(), trap);
            assert_eq!(vm.aggregates().len_u32(), u32::from(!trap));
            if let Ok(outputs) = result {
                let [Value::Agg(root)] = outputs[..] else {
                    panic!("expected retained host return");
                };
                assert_eq!(vm.aggregates().tuple_get(root, 0), Ok(Value::I64(42)));
            }
            vm.aggregates_mut().clear();
            let values = vm.memory.aggs_mut().import(&vm.host.retained[0]).unwrap();
            let [Value::Agg(root)] = values[..] else {
                panic!("expected imported retained argument");
            };
            assert_eq!(vm.aggregates().tuple_get(root, 0), Ok(Value::I64(42)));
        }
    }

    #[test]
    fn reusable_results_append_preserve_on_traps_and_outlive_context_reset() {
        let mut pb = ProgramBuilder::new();
        let mut body = Asm::new();
        body.set_register_types(vec![
            ValueType::Unit,
            ValueType::I64,
            ValueType::Bytes,
            ValueType::Str,
            ValueType::Agg,
        ]);
        body.ret(Reg::EFFECT, &[Reg(1), Reg(2), Reg(3), Reg(4)]);
        let types = vec![
            ValueType::I64,
            ValueType::Bytes,
            ValueType::Str,
            ValueType::Agg,
        ];
        let entry = pb
            .push_function_checked(
                body,
                FunctionSig {
                    arg_types: types.clone(),
                    ret_types: types,
                },
            )
            .unwrap();
        let mut failing = Asm::new();
        failing.set_register_types(vec![ValueType::Unit]);
        failing.trap(123);
        let failure = pb
            .push_function_checked(
                failing,
                FunctionSig {
                    arg_types: vec![],
                    ret_types: vec![],
                },
            )
            .unwrap();
        let p = pb.build_verified().unwrap();
        let mut vm = Vm::new(TestHost, Limits::default());
        let aggregate = vm.aggregates_mut().tuple_new(vec![Value::I64(99)]).unwrap();
        let args = vec![
            Value::I64(42),
            Value::Bytes(vec![1, 2]),
            Value::Str("text".into()),
            Value::Agg(aggregate),
        ];
        let mut outputs = Vec::with_capacity(16);
        outputs.push(Value::Unit);
        let pointer = outputs.as_ptr();
        let unit = vm.install(p.clone()).unwrap();
        vm.run_into(
            FuncRef::new(unit, entry),
            &args,
            &mut outputs,
            TraceMask::NONE,
            None,
            None,
        )
        .unwrap();
        let first = outputs.clone();
        let error = vm
            .run_into(
                FuncRef::new(unit, failure),
                &[],
                &mut outputs,
                TraceMask::NONE,
                None,
                None,
            )
            .unwrap_err();
        assert!(matches!(error.trap, Trap::TrapCode(123)));
        assert_eq!(outputs, first);
        vm.run_into(
            FuncRef::new(unit, entry),
            &args,
            &mut outputs,
            TraceMask::NONE,
            None,
            None,
        )
        .unwrap();
        assert_eq!(outputs.as_ptr(), pointer);
        assert_eq!(&outputs[1..5], args);
        assert_eq!(&outputs[5..], args);
        assert_eq!(vm.aggregates().tuple_get(aggregate, 0), Ok(Value::I64(99)));
    }

    #[test]
    fn borrowed_payloads_survive_calls_projection_and_program_switches() {
        fn program(bytes: &[u8], text: &str) -> VerifiedProgram {
            let mut pb = ProgramBuilder::new();
            let mut callee = Asm::new();
            callee.set_register_types(vec![ValueType::Unit, ValueType::Bytes, ValueType::Str]);
            callee.ret(Reg::EFFECT, &[Reg(1), Reg(2)]);
            let types = vec![ValueType::Bytes, ValueType::Str];
            let target = pb
                .push_function_checked(
                    callee,
                    FunctionSig {
                        arg_types: types.clone(),
                        ret_types: types.clone(),
                    },
                )
                .unwrap();
            let bytes_id = pb.const_bytes(bytes);
            let text_id = pb.const_str(text);
            let mut caller = Asm::new();
            caller.set_register_types(vec![
                ValueType::Unit,
                ValueType::Bytes,
                ValueType::Str,
                ValueType::Bytes,
                ValueType::Str,
                ValueType::Agg,
                ValueType::Bytes,
                ValueType::Str,
                ValueType::Bytes,
                ValueType::Str,
            ]);
            caller.const_pool(Reg(1), bytes_id);
            caller.const_pool(Reg(2), text_id);
            caller.call(
                Reg::EFFECT,
                target,
                Reg::EFFECT,
                &[Reg(1), Reg(2)],
                &[Reg(3), Reg(4)],
            );
            caller.tuple_new(Reg(5), &[Reg(3), Reg(4)]);
            caller.tuple_get(Reg(6), Reg(5), 0);
            caller.tuple_get(Reg(7), Reg(5), 1);
            caller.bytes_concat(Reg(8), Reg(6), Reg(1));
            caller.str_concat(Reg(9), Reg(7), Reg(2));
            caller.ret(Reg::EFFECT, &[Reg(6), Reg(7), Reg(8), Reg(9)]);
            pb.push_function_checked(
                caller,
                FunctionSig {
                    arg_types: vec![],
                    ret_types: [types.clone(), types].concat(),
                },
            )
            .unwrap();
            pb.build_verified().unwrap()
        }
        let mut vm = Vm::new(TestHost, Limits::default());
        let mut outputs = Vec::new();
        for (bytes, text) in [(&b"first"[..], "\u{00e9}"), (&b"second"[..], "\u{1f980}")] {
            let p = program(bytes, text);
            let unit = vm.install(p.clone()).unwrap();
            vm.run_into(
                FuncRef::new(unit, FuncId(1)),
                &[],
                &mut outputs,
                TraceMask::NONE,
                None,
                None,
            )
            .unwrap();
            // Owned outputs are independent of program, source heap, and subsequent context reuse.
            drop(p);
            vm.aggregates_mut().clear();
        }
        assert_eq!(
            outputs,
            vec![
                Value::Bytes(b"first".to_vec()),
                Value::Str("\u{00e9}".into()),
                Value::Bytes(b"firstfirst".to_vec()),
                Value::Str("\u{00e9}\u{00e9}".into()),
                Value::Bytes(b"second".to_vec()),
                Value::Str("\u{1f980}".into()),
                Value::Bytes(b"secondsecond".to_vec()),
                Value::Str("\u{1f980}\u{1f980}".into()),
            ]
        );
    }

    #[test]
    fn host_reads_payloads_projected_from_all_aggregate_kinds() {
        struct InspectHost;
        impl Host for InspectHost {
            fn call(
                &mut self,
                _: &str,
                _: SigHash,
                args: &[ValueRef<'_>],
                rets: &mut [Value],
                _: HostContext<'_, '_>,
            ) -> Result<u64, HostError> {
                let [
                    ValueRef::Bytes(a),
                    ValueRef::Str(b),
                    ValueRef::Bytes(c),
                    ValueRef::Bytes(d),
                    ValueRef::Str(e),
                ] = args
                else {
                    panic!("unexpected host arguments")
                };
                assert_eq!(*a, b"second");
                assert_eq!(*b, "second");
                assert_eq!(*c, b"second");
                assert_eq!(*d, b"first");
                assert_eq!(*e, "second");
                rets[0] = Value::Bytes(a.to_vec());
                rets[1] = Value::Str((*e).into());
                Ok(0)
            }
        }
        let mut pb = ProgramBuilder::new();
        let b1 = pb.const_bytes(b"first");
        let b2 = pb.const_bytes(b"second");
        let s1 = pb.const_str("first");
        let s2 = pb.const_str("second");
        let st = pb.struct_type(crate::program::StructTypeDef {
            field_names: vec!["bytes".into(), "text".into()],
            field_types: vec![ValueType::Bytes, ValueType::Str],
        });
        let ab = pb.array_elem(ValueType::Bytes);
        let ats = pb.array_elem(ValueType::Str);
        let hs = pb.host_sig_for(
            "inspect",
            HostSig {
                args: vec![
                    ValueType::Bytes,
                    ValueType::Str,
                    ValueType::Bytes,
                    ValueType::Bytes,
                    ValueType::Str,
                ],
                rets: vec![ValueType::Bytes, ValueType::Str],
            },
        );
        let mut a = Asm::new();
        a.set_register_types(vec![
            ValueType::Unit,
            ValueType::Bytes,
            ValueType::Bytes,
            ValueType::Str,
            ValueType::Str,
            ValueType::Agg,
            ValueType::Bytes,
            ValueType::Str,
            ValueType::Agg,
            ValueType::U64,
            ValueType::Bytes,
            ValueType::Bytes,
            ValueType::Agg,
            ValueType::Str,
            ValueType::Agg,
            ValueType::Str,
            ValueType::Bytes,
            ValueType::Str,
        ]);
        a.const_pool(Reg(1), b1);
        a.const_pool(Reg(2), b2);
        a.const_pool(Reg(3), s1);
        a.const_pool(Reg(4), s2);
        a.struct_new(Reg(5), st, &[Reg(2), Reg(4)]);
        a.struct_get(Reg(6), Reg(5), 0);
        a.struct_get(Reg(7), Reg(5), 1);
        a.array_new(Reg(8), ab, &[Reg(1), Reg(2)]);
        a.const_u64(Reg(9), 1);
        a.array_get(Reg(10), Reg(8), Reg(9));
        a.array_get_imm(Reg(11), Reg(8), 0);
        a.array_new(Reg(12), ats, &[Reg(3), Reg(4)]);
        a.array_get_imm(Reg(13), Reg(12), 1);
        a.tuple_new(Reg(14), &[Reg(6), Reg(7), Reg(10), Reg(11), Reg(13)]);
        a.tuple_get(Reg(15), Reg(14), 4);
        a.host_call_sig_id(
            Reg::EFFECT,
            hs,
            Reg::EFFECT,
            &[Reg(6), Reg(7), Reg(10), Reg(11), Reg(15)],
            &[Reg(16), Reg(17)],
        );
        a.ret(Reg::EFFECT, &[Reg(16), Reg(17)]);
        pb.push_function_checked(
            a,
            FunctionSig {
                arg_types: vec![],
                ret_types: vec![ValueType::Bytes, ValueType::Str],
            },
        )
        .unwrap();
        let p = pb.build_verified().unwrap();
        let mut vm = Vm::new(InspectHost, Limits::default());
        let unit = vm.install(p.clone()).unwrap();
        assert_eq!(
            vm.run(FuncRef::new(unit, FuncId(0)), &[], TraceMask::NONE, None)
                .unwrap(),
            vec![
                Value::Bytes(b"second".to_vec()),
                Value::Str("second".into())
            ]
        );
    }

    struct TestHost;

    impl Host for TestHost {
        fn call(
            &mut self,
            symbol: &str,
            _sig_hash: SigHash,
            args: &[ValueRef<'_>],
            rets: &mut [Value],
            _ctx: HostContext<'_, '_>,
        ) -> Result<u64, HostError> {
            match symbol {
                "id" => {
                    for (slot, arg) in rets.iter_mut().zip(args) {
                        *slot = arg.to_value();
                    }
                    Ok(0)
                }
                _ => Err(HostError::UnknownSymbol),
            }
        }
    }

    fn add_call_sig(p: &mut Program, args: &[ValueType], rets: &[ValueType]) -> u32 {
        let mut table = crate::contract::ContractTableBuilder::new();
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
        id
    }

    #[test]
    fn vm_runs_const_and_ret() {
        // const_i64 r1, 7; ret r0, r1
        let mut a = Asm::new();
        a.set_register_types(vec![ValueType::Unit, ValueType::I64]);
        a.const_i64(Reg(1), 7);
        a.ret(Reg::EFFECT, &[Reg(1)]);

        let mut pb = ProgramBuilder::new();
        pb.push_function_checked(
            a,
            FunctionSig {
                arg_types: vec![],
                ret_types: vec![ValueType::I64],
            },
        )
        .unwrap();
        let p = pb.build_verified().unwrap();

        let mut vm = Vm::new(TestHost, Limits::default());
        let unit = vm.install(p.clone()).unwrap();
        let out = vm
            .run(FuncRef::new(unit, FuncId(0)), &[], TraceMask::NONE, None)
            .unwrap();
        assert_eq!(out, vec![Value::I64(7)]);
    }

    #[test]
    fn vm_trace_hooks_fire() {
        struct CollectingTrace {
            starts: u32,
            ends: u32,
            instrs: Vec<u16>,
        }

        impl TraceSink for CollectingTrace {
            fn mask(&self) -> TraceMask {
                TraceMask::RUN | TraceMask::INSTR
            }

            fn run_start(&mut self, _program: &Program, _entry: FuncRef, _arg_count: usize) {
                self.starts += 1;
            }

            fn instr(
                &mut self,
                _program: &Program,
                _location: TraceLocation,
                _next_pc: Pc,
                _span_id: Option<SpanId>,
                opcode: u16,
            ) {
                self.instrs.push(opcode);
            }

            fn run_end(&mut self, _program: &Program, outcome: TraceOutcome<'_>) {
                self.ends += 1;
                assert!(matches!(outcome, TraceOutcome::Ok));
            }
        }

        let mut a = Asm::new();
        a.set_register_types(vec![ValueType::Unit, ValueType::I64]);
        a.const_i64(Reg(1), 7);
        a.ret(Reg::EFFECT, &[Reg(1)]);

        let mut pb = ProgramBuilder::new();
        pb.push_function_checked(
            a,
            FunctionSig {
                arg_types: vec![],
                ret_types: vec![ValueType::I64],
            },
        )
        .unwrap();
        let p = pb.build_verified().unwrap();

        let mut vm = Vm::new(TestHost, Limits::default());
        let mut trace = CollectingTrace {
            starts: 0,
            ends: 0,
            instrs: Vec::new(),
        };
        let unit = vm.install(p.clone()).unwrap();
        let out = vm
            .run(
                FuncRef::new(unit, FuncId(0)),
                &[],
                TraceMask::RUN | TraceMask::INSTR,
                Some(&mut trace),
            )
            .unwrap();
        assert_eq!(out, vec![Value::I64(7)]);
        assert_eq!(trace.starts, 1);
        assert_eq!(trace.ends, 1);
        assert!(!trace.instrs.is_empty());
    }

    #[test]
    fn vm_calls_host() {
        // const_i64 r1, 9; host_call r0, sym0, hash, r0, argc=1 r1, retc=1 r2; ret r0, 1, r2
        let sig = HostSig {
            args: vec![ValueType::I64],
            rets: vec![ValueType::I64],
        };

        let mut pb = ProgramBuilder::new();
        let host_sig = pb.host_sig_for("id", sig.clone());

        let mut a = Asm::new();
        a.set_register_types(vec![ValueType::Unit, ValueType::I64, ValueType::I64]);
        a.const_i64(Reg(1), 9);
        a.host_call(Reg::EFFECT, host_sig, Reg::EFFECT, &[Reg(1)], &[Reg(2)]);
        a.ret(Reg::EFFECT, &[Reg(2)]);
        pb.push_function_checked(
            a,
            FunctionSig {
                arg_types: vec![],
                ret_types: vec![ValueType::I64],
            },
        )
        .unwrap();
        let p = pb.build_verified().unwrap();

        let mut vm = Vm::new(TestHost, Limits::default());
        let unit = vm.install(p.clone()).unwrap();
        let out = vm
            .run(FuncRef::new(unit, FuncId(0)), &[], TraceMask::NONE, None)
            .unwrap();
        assert_eq!(out, vec![Value::I64(9)]);
    }

    #[test]
    fn vm_calls_host_zero_args() {
        // 0-arg host call exercises the empty inline-slice path.
        let sig = HostSig {
            args: vec![],
            rets: vec![],
        };

        let mut pb = ProgramBuilder::new();
        let host_sig = pb.host_sig_for("id", sig);

        let mut a = Asm::new();
        a.set_register_types(vec![ValueType::Unit, ValueType::I64]);
        // host_call with 0 args, 0 rets — should succeed without touching the arg buffer.
        a.host_call(Reg::EFFECT, host_sig, Reg::EFFECT, &[], &[]);
        a.const_i64(Reg(1), 42);
        a.ret(Reg::EFFECT, &[Reg(1)]);
        pb.push_function_checked(
            a,
            FunctionSig {
                arg_types: vec![],
                ret_types: vec![ValueType::I64],
            },
        )
        .unwrap();
        let p = pb.build_verified().unwrap();

        let mut vm = Vm::new(TestHost, Limits::default());
        let unit = vm.install(p.clone()).unwrap();
        let out = vm
            .run(FuncRef::new(unit, FuncId(0)), &[], TraceMask::NONE, None)
            .unwrap();
        assert_eq!(out, vec![Value::I64(42)]);
    }

    #[test]
    fn host_call_trap_includes_symbol_and_signature() {
        let sig = HostSig {
            args: vec![],
            rets: vec![],
        };
        let expected_hash = crate::host::sig_hash(&sig);

        let mut pb = ProgramBuilder::new();
        let host_sig = pb.host_sig_for("missing.literal", sig);

        let mut a = Asm::new();
        a.set_register_types(vec![ValueType::Unit, ValueType::I64]);
        a.host_call(Reg::EFFECT, host_sig, Reg::EFFECT, &[], &[]);
        a.const_i64(Reg(1), 42);
        a.ret(Reg::EFFECT, &[Reg(1)]);
        pb.push_function_checked(
            a,
            FunctionSig {
                arg_types: vec![],
                ret_types: vec![ValueType::I64],
            },
        )
        .unwrap();
        let p = pb.build_verified().unwrap();

        let mut vm = Vm::new(TestHost, Limits::default());
        let unit = vm.install(p.clone()).unwrap();
        let err = vm
            .run(FuncRef::new(unit, FuncId(0)), &[], TraceMask::NONE, None)
            .unwrap_err();
        assert!(matches!(
            &err.trap,
            Trap::HostCallFailed { symbol, sig_hash, error: HostError::UnknownSymbol }
                if symbol.as_ref() == "missing.literal" && *sig_hash == expected_hash
        ));
        let rendered = format!("{err}");
        assert!(rendered.contains("host_call=missing.literal"));
        assert!(rendered.contains(&format!("sig_hash={}", expected_hash.0)));
        assert!(rendered.contains("unknown host symbol"));
    }

    #[test]
    fn vm_calls_host_nine_args() {
        // 9 args forces the Vec heap-fallback path (inline buffer is 8).
        let n: u32 = 9;
        let sig = HostSig {
            args: vec![ValueType::I64; n as usize],
            rets: vec![ValueType::I64; n as usize],
        };

        let mut pb = ProgramBuilder::new();
        let host_sig = pb.host_sig_for("id", sig);

        // Register layout:
        //   r0         = effect token
        //   r1 ..= r9  = arg values (distinct i64s 10..=18)
        //   r10..= r18 = ret values written by the host
        let mut a = Asm::new();
        a.set_register_types(vec![
            ValueType::Unit,
            ValueType::I64,
            ValueType::I64,
            ValueType::I64,
            ValueType::I64,
            ValueType::I64,
            ValueType::I64,
            ValueType::I64,
            ValueType::I64,
            ValueType::I64,
            ValueType::I64,
            ValueType::I64,
            ValueType::I64,
            ValueType::I64,
            ValueType::I64,
            ValueType::I64,
            ValueType::I64,
            ValueType::I64,
            ValueType::I64,
        ]);
        let arg_regs: Vec<Reg> = (1..=n).map(Reg).collect();
        let ret_regs: Vec<Reg> = (n + 1..=2 * n).map(Reg).collect();

        for (i, &r) in arg_regs.iter().enumerate() {
            a.const_i64(r, 10 + i as i64);
        }
        a.host_call(Reg::EFFECT, host_sig, Reg::EFFECT, &arg_regs, &ret_regs);
        a.ret(Reg::EFFECT, &ret_regs);

        pb.push_function_checked(
            a,
            FunctionSig {
                arg_types: vec![],
                ret_types: vec![ValueType::I64; n as usize],
            },
        )
        .unwrap();
        let p = pb.build_verified().unwrap();

        let mut vm = Vm::new(TestHost, Limits::default());
        let unit = vm.install(p.clone()).unwrap();
        let out = vm
            .run(FuncRef::new(unit, FuncId(0)), &[], TraceMask::NONE, None)
            .unwrap();
        // "id" host echoes args back — verify ordering is preserved.
        let expected: Vec<Value> = (10..10 + i64::from(n)).map(Value::I64).collect();
        assert_eq!(out, expected);
    }

    #[test]
    fn vm_traps_when_host_leaves_ret_slot_unwritten() {
        // A host that intentionally does NOT write into `rets`, leaving the
        // pre-filled `Value::Unit` in a slot declared as `I64`.
        struct LazyHost;

        impl Host for LazyHost {
            fn call(
                &mut self,
                _symbol: &str,
                _sig_hash: SigHash,
                _args: &[ValueRef<'_>],
                _rets: &mut [Value],
                _ctx: HostContext<'_, '_>,
            ) -> Result<u64, HostError> {
                // Deliberately leave rets[0] as Value::Unit.
                Ok(0)
            }
        }

        let sig = HostSig {
            args: vec![],
            rets: vec![ValueType::I64],
        };

        let mut pb = ProgramBuilder::new();
        let host_sig = pb.host_sig_for("lazy", sig);

        let mut a = Asm::new();
        a.set_register_types(vec![ValueType::Unit, ValueType::I64]);
        a.host_call(Reg::EFFECT, host_sig, Reg::EFFECT, &[], &[Reg(1)]);
        a.ret(Reg::EFFECT, &[Reg(1)]);
        pb.push_function_checked(
            a,
            FunctionSig {
                arg_types: vec![],
                ret_types: vec![ValueType::I64],
            },
        )
        .unwrap();
        let p = pb.build_verified().unwrap();

        let mut vm = Vm::new(LazyHost, Limits::default());
        let unit = vm.install(p.clone()).unwrap();
        let err = vm
            .run(FuncRef::new(unit, FuncId(0)), &[], TraceMask::NONE, None)
            .unwrap_err();
        assert!(matches!(
            err.trap,
            Trap::TypeMismatch {
                expected: ValueType::I64,
                actual: ValueType::Unit,
            }
        ));
    }

    #[derive(Debug, Default)]
    struct CountingAccessSink {
        reads: usize,
        writes: usize,
    }

    impl AccessSink for CountingAccessSink {
        fn read(&mut self, _key: ResourceKeyRef<'_>) {
            self.reads += 1;
        }

        fn write(&mut self, _key: ResourceKeyRef<'_>) {
            self.writes += 1;
        }
    }

    struct RecordingHost;

    impl Host for RecordingHost {
        fn call(
            &mut self,
            symbol: &str,
            sig_hash: SigHash,
            args: &[ValueRef<'_>],
            rets: &mut [Value],
            mut ctx: HostContext<'_, '_>,
        ) -> Result<u64, HostError> {
            ctx.record_read(ResourceKeyRef::OpaqueHost { op: sig_hash });
            ctx.record_read(ResourceKeyRef::HostState {
                op: sig_hash,
                key: 123,
            });
            match symbol {
                "id" => {
                    for (slot, arg) in rets.iter_mut().zip(args) {
                        *slot = arg.to_value();
                    }
                    Ok(0)
                }
                _ => Err(HostError::UnknownSymbol),
            }
        }
    }

    #[test]
    fn vm_host_call_can_record_accesses() {
        let sig = HostSig {
            args: vec![ValueType::I64],
            rets: vec![ValueType::I64],
        };

        let mut pb = ProgramBuilder::new();
        let host_sig = pb.host_sig_for("id", sig);

        let mut a = Asm::new();
        a.set_register_types(vec![ValueType::Unit, ValueType::I64, ValueType::I64]);
        a.const_i64(Reg(1), 9);
        a.host_call(Reg::EFFECT, host_sig, Reg::EFFECT, &[Reg(1)], &[Reg(2)]);
        a.ret(Reg::EFFECT, &[Reg(2)]);
        pb.push_function_checked(
            a,
            FunctionSig {
                arg_types: vec![],
                ret_types: vec![ValueType::I64],
            },
        )
        .unwrap();
        let p = pb.build_verified().unwrap();

        let mut vm = Vm::new(RecordingHost, Limits::default());
        let mut access = CountingAccessSink::default();

        let mut out = Vec::new();
        let unit = vm.install(p.clone()).unwrap();
        vm.run_into(
            FuncRef::new(unit, FuncId(0)),
            &[],
            &mut out,
            TraceMask::NONE,
            None,
            Some(&mut access),
        )
        .unwrap();

        assert_eq!(out, vec![Value::I64(9)]);
        assert!(access.reads > 0);
    }

    #[test]
    fn vm_host_call_can_read_aggregate_argument() {
        struct SumTupleHost;

        impl Host for SumTupleHost {
            fn call(
                &mut self,
                symbol: &str,
                _sig_hash: SigHash,
                args: &[ValueRef<'_>],
                rets: &mut [Value],
                ctx: HostContext<'_, '_>,
            ) -> Result<u64, HostError> {
                if symbol != "tuple.sum2" {
                    return Err(HostError::UnknownSymbol);
                }
                let [ValueRef::Agg(tuple)] = args else {
                    return Err(HostError::Failed);
                };
                if ctx.agg_type(*tuple).map_err(|_| HostError::Failed)?
                    != (AggType::Tuple { arity: 2 })
                {
                    return Err(HostError::Failed);
                }
                let ValueRef::I64(lhs) = ctx
                    .tuple_get_ref(*tuple, 0)
                    .map_err(|_| HostError::Failed)?
                else {
                    return Err(HostError::Failed);
                };
                let ValueRef::I64(rhs) = ctx
                    .tuple_get_ref(*tuple, 1)
                    .map_err(|_| HostError::Failed)?
                else {
                    return Err(HostError::Failed);
                };
                rets[0] = Value::I64(lhs + rhs);
                Ok(0)
            }
        }

        let sig = HostSig {
            args: vec![ValueType::Agg],
            rets: vec![ValueType::I64],
        };
        let mut pb = ProgramBuilder::new();
        let host_sig = pb.host_sig_for("tuple.sum2", sig);
        let mut a = Asm::new();
        a.set_register_types(vec![
            ValueType::Unit,
            ValueType::I64,
            ValueType::I64,
            ValueType::Agg,
            ValueType::I64,
        ]);
        a.const_i64(Reg(1), 20);
        a.const_i64(Reg(2), 22);
        a.tuple_new(Reg(3), &[Reg(1), Reg(2)]);
        a.host_call(Reg::EFFECT, host_sig, Reg::EFFECT, &[Reg(3)], &[Reg(4)]);
        a.ret(Reg::EFFECT, &[Reg(4)]);
        let entry = pb
            .push_function_checked(
                a,
                FunctionSig {
                    arg_types: vec![],
                    ret_types: vec![ValueType::I64],
                },
            )
            .unwrap();
        let p = pb.build_verified().unwrap();

        let mut vm = Vm::new(SumTupleHost, Limits::default());
        let unit = vm.install(p.clone()).unwrap();
        let out = vm
            .run(FuncRef::new(unit, entry), &[], TraceMask::NONE, None)
            .expect("host should read tuple contents");
        assert_eq!(out, vec![Value::I64(42)]);
    }

    #[test]
    fn vm_returns_closure_value() {
        let mut a = Asm::new();
        a.set_register_types(vec![ValueType::Unit, ValueType::Closure]);
        a.ret(Reg::EFFECT, &[Reg(1)]);

        let mut pb = ProgramBuilder::new();
        pb.push_function_checked(
            a,
            FunctionSig {
                arg_types: vec![ValueType::Closure],
                ret_types: vec![ValueType::Closure],
            },
        )
        .unwrap();
        let p = pb.build_verified().unwrap();

        let closure = Closure {
            func: FuncRef::new(UnitId(0), FuncId(123)),
            env: AggHandle(0),
        };

        let mut vm = Vm::new(TestHost, Limits::default());
        vm.aggregates_mut().tuple_new(vec![]).unwrap();
        let unit = vm.install(p.clone()).unwrap();
        let out = vm
            .run(
                FuncRef::new(unit, FuncId(0)),
                &[Value::Closure(closure)],
                TraceMask::NONE,
                None,
            )
            .unwrap();
        assert_eq!(out, vec![Value::Closure(closure)]);
    }

    #[test]
    fn vm_stores_and_loads_closure_via_tuple() {
        let mut a = Asm::new();
        a.set_register_types(vec![
            ValueType::Unit,
            ValueType::Closure,
            ValueType::Agg,
            ValueType::Closure,
        ]);
        a.tuple_new(Reg(2), &[Reg(1)]);
        a.tuple_get(Reg(3), Reg(2), 0);
        a.ret(Reg::EFFECT, &[Reg(3)]);

        let mut pb = ProgramBuilder::new();
        pb.push_function_checked(
            a,
            FunctionSig {
                arg_types: vec![ValueType::Closure],
                ret_types: vec![ValueType::Closure],
            },
        )
        .unwrap();
        let p = pb.build_verified().unwrap();

        let closure = Closure {
            func: FuncRef::new(UnitId(0), FuncId(42)),
            env: AggHandle(0),
        };

        let mut vm = Vm::new(TestHost, Limits::default());
        vm.aggregates_mut().tuple_new(vec![]).unwrap();
        let unit = vm.install(p.clone()).unwrap();
        let out = vm
            .run(
                FuncRef::new(unit, FuncId(0)),
                &[Value::Closure(closure)],
                TraceMask::NONE,
                None,
            )
            .unwrap();
        assert_eq!(out, vec![Value::Closure(closure)]);
    }

    #[test]
    fn vm_executes_closure_new() {
        let bytecode = crate::bytecode::encode_instructions(&[
            Instr::ConstFunc {
                dst: 2,
                func_id: FuncId(0),
            },
            Instr::ClosureNew {
                dst: 3,
                func: 2,
                env: 1,
            },
            Instr::Ret {
                eff_in: 0,
                rets: vec![3],
            },
        ])
        .unwrap();

        let p = Program::new(
            vec![],
            vec![],
            vec![],
            TypeTableDef::default(),
            vec![FunctionDef {
                arg_types: vec![ValueType::Agg],
                ret_types: vec![ValueType::Closure],
                register_types: vec![
                    ValueType::Unit,
                    ValueType::Agg,
                    ValueType::Func,
                    ValueType::Closure,
                ],
                bytecode,
                spans: vec![],
            }],
        );
        let p = verify_program_owned(p, &VerifyConfig::default()).unwrap();

        let mut vm = Vm::new(TestHost, Limits::default());
        let env = vm
            .aggregates_mut()
            .tuple_new(vec![Value::I64(11), Value::Bool(true)])
            .unwrap();
        let unit = vm.install(p.clone()).unwrap();

        let out = vm
            .run(
                FuncRef::new(unit, FuncId(0)),
                &[Value::Agg(env)],
                TraceMask::NONE,
                None,
            )
            .unwrap();
        let closure = match out.as_slice() {
            [Value::Closure(c)] => *c,
            other => panic!("expected single closure return, got {other:?}"),
        };

        assert_eq!(closure.func, FuncRef::new(UnitId(0), FuncId(0)));
        assert_eq!(closure.env, env);
        assert_eq!(vm.aggregates().tuple_len(closure.env), Ok(2));
        assert_eq!(
            vm.aggregates().tuple_get(closure.env, 0),
            Ok(Value::I64(11))
        );
        assert_eq!(
            vm.aggregates().tuple_get(closure.env, 1),
            Ok(Value::Bool(true))
        );
    }

    #[test]
    fn vm_executes_call_indirect_via_func() {
        let entry_bytecode = crate::bytecode::encode_instructions(&[
            Instr::ConstFunc {
                dst: 1,
                func_id: FuncId(1),
            },
            Instr::ConstI64 { dst: 2, imm: 9 },
            Instr::CallIndirect {
                eff_out: 0,
                call_sig: 0,
                callee: 1,
                eff_in: 0,
                args: vec![2],
                rets: vec![3],
            },
            Instr::Ret {
                eff_in: 0,
                rets: vec![3],
            },
        ])
        .unwrap();
        let callee_bytecode = crate::bytecode::encode_instructions(&[Instr::Ret {
            eff_in: 0,
            rets: vec![1],
        }])
        .unwrap();

        let mut p = Program::new(
            vec![],
            vec![],
            vec![],
            TypeTableDef::default(),
            vec![
                FunctionDef {
                    arg_types: vec![],
                    ret_types: vec![ValueType::I64],
                    register_types: vec![
                        ValueType::Unit,
                        ValueType::Func,
                        ValueType::I64,
                        ValueType::I64,
                    ],
                    bytecode: entry_bytecode,
                    spans: vec![],
                },
                FunctionDef {
                    arg_types: vec![ValueType::I64],
                    ret_types: vec![ValueType::I64],
                    register_types: vec![ValueType::Unit, ValueType::I64],
                    bytecode: callee_bytecode,
                    spans: vec![],
                },
            ],
        );
        assert_eq!(
            add_call_sig(&mut p, &[ValueType::I64], &[ValueType::I64]),
            0
        );
        let p = verify_program_owned(p, &VerifyConfig::default()).unwrap();

        let mut vm = Vm::new(TestHost, Limits::default());
        let unit = vm.install(p.clone()).unwrap();
        let out = vm
            .run(FuncRef::new(unit, FuncId(0)), &[], TraceMask::NONE, None)
            .unwrap();
        assert_eq!(out, vec![Value::I64(9)]);
    }

    #[test]
    fn vm_executes_call_indirect_via_closure_with_env_injection() {
        let entry_bytecode = crate::bytecode::encode_instructions(&[
            Instr::ConstI64 { dst: 1, imm: 11 },
            Instr::ConstI64 { dst: 2, imm: 22 },
            Instr::TupleNew {
                dst: 3,
                values: vec![1, 2],
            },
            Instr::ConstFunc {
                dst: 4,
                func_id: FuncId(1),
            },
            Instr::ClosureNew {
                dst: 5,
                func: 4,
                env: 3,
            },
            Instr::CallIndirect {
                eff_out: 0,
                call_sig: 0,
                callee: 5,
                eff_in: 0,
                args: vec![],
                rets: vec![6],
            },
            Instr::TupleLen { dst: 7, tuple: 6 },
            Instr::Ret {
                eff_in: 0,
                rets: vec![7],
            },
        ])
        .unwrap();
        let callee_bytecode = crate::bytecode::encode_instructions(&[Instr::Ret {
            eff_in: 0,
            rets: vec![1],
        }])
        .unwrap();

        let mut p = Program::new(
            vec![],
            vec![],
            vec![],
            TypeTableDef::default(),
            vec![
                FunctionDef {
                    arg_types: vec![],
                    ret_types: vec![ValueType::U64],
                    register_types: vec![
                        ValueType::Unit,
                        ValueType::I64,
                        ValueType::I64,
                        ValueType::Agg,
                        ValueType::Func,
                        ValueType::Closure,
                        ValueType::Agg,
                        ValueType::U64,
                    ],
                    bytecode: entry_bytecode,
                    spans: vec![],
                },
                FunctionDef {
                    arg_types: vec![ValueType::Agg],
                    ret_types: vec![ValueType::Agg],
                    register_types: vec![ValueType::Unit, ValueType::Agg],
                    bytecode: callee_bytecode,
                    spans: vec![],
                },
            ],
        );
        assert_eq!(add_call_sig(&mut p, &[], &[ValueType::Agg]), 0);
        let p = verify_program_owned(p, &VerifyConfig::default()).unwrap();

        let mut vm = Vm::new(TestHost, Limits::default());
        let unit = vm.install(p.clone()).unwrap();
        let out = vm
            .run(FuncRef::new(unit, FuncId(0)), &[], TraceMask::NONE, None)
            .unwrap();
        assert_eq!(out, vec![Value::U64(2)]);
    }

    #[test]
    fn vm_executes_closure_that_reads_typed_tuple_env() {
        let mut pb = ProgramBuilder::new();
        let call_sig = pb
            .call_sig(FunctionSig {
                arg_types: vec![ValueType::I64],
                ret_types: vec![ValueType::I64],
            })
            .unwrap();

        let mut entry = Asm::new();
        entry.set_register_types(vec![
            ValueType::Unit,
            ValueType::I64,
            ValueType::Agg,
            ValueType::Func,
            ValueType::Closure,
            ValueType::I64,
            ValueType::I64,
        ]);
        entry.const_i64(Reg(1), 40);
        entry.tuple_new(Reg(2), &[Reg(1)]);
        entry.const_func(Reg(3), FuncId(1));
        entry.closure_new(Reg(4), Reg(3), Reg(2));
        entry.const_i64(Reg(5), 2);
        entry.call_indirect(
            Reg::EFFECT,
            call_sig,
            Reg(4),
            Reg::EFFECT,
            &[Reg(5)],
            &[Reg(6)],
        );
        entry.ret(Reg::EFFECT, &[Reg(6)]);
        pb.push_function_checked(
            entry,
            FunctionSig {
                arg_types: vec![],
                ret_types: vec![ValueType::I64],
            },
        )
        .unwrap();

        let mut body = Asm::new();
        body.set_register_types(vec![
            ValueType::Unit,
            ValueType::Agg,
            ValueType::I64,
            ValueType::I64,
            ValueType::I64,
        ]);
        body.tuple_get(Reg(3), Reg(1), 0);
        body.i64_add(Reg(4), Reg(3), Reg(2));
        body.ret(Reg::EFFECT, &[Reg(4)]);
        let integer = pb.contract(Contract::Kind(ValueType::I64)).unwrap();
        let env_contract = pb.contract(Contract::Tuple(&[Some(integer)])).unwrap();
        pb.push_function_checked(
            body,
            crate::asm::FunctionAbi {
                args: vec![env_contract.into(), ValueType::I64.into()],
                rets: vec![ValueType::I64.into()],
            },
        )
        .unwrap();

        let p = pb.build_verified().unwrap();
        let mut vm = Vm::new(TestHost, Limits::default());
        let unit = vm.install(p.clone()).unwrap();
        let out = vm
            .run(FuncRef::new(unit, FuncId(0)), &[], TraceMask::NONE, None)
            .unwrap();
        assert_eq!(out, vec![Value::I64(42)]);
    }

    #[test]
    fn vm_traps_call_indirect_on_signature_arity_mismatch() {
        let entry_bytecode = crate::bytecode::encode_instructions(&[
            Instr::ConstI64 { dst: 2, imm: 7 },
            Instr::CallIndirect {
                eff_out: 0,
                call_sig: 0,
                callee: 1,
                eff_in: 0,
                args: vec![2],
                rets: vec![3],
            },
            Instr::Ret {
                eff_in: 0,
                rets: vec![3],
            },
        ])
        .unwrap();
        let callee_bytecode = crate::bytecode::encode_instructions(&[
            Instr::ConstI64 { dst: 1, imm: 99 },
            Instr::Ret {
                eff_in: 0,
                rets: vec![1],
            },
        ])
        .unwrap();

        let mut p = Program::new(
            vec![],
            vec![],
            vec![],
            TypeTableDef::default(),
            vec![
                FunctionDef {
                    arg_types: vec![ValueType::Func],
                    ret_types: vec![ValueType::I64],
                    register_types: vec![
                        ValueType::Unit,
                        ValueType::Func,
                        ValueType::I64,
                        ValueType::I64,
                    ],
                    bytecode: entry_bytecode,
                    spans: vec![],
                },
                FunctionDef {
                    arg_types: vec![],
                    ret_types: vec![ValueType::I64],
                    register_types: vec![ValueType::Unit, ValueType::I64],
                    bytecode: callee_bytecode,
                    spans: vec![],
                },
            ],
        );
        assert_eq!(
            add_call_sig(&mut p, &[ValueType::I64], &[ValueType::I64]),
            0
        );
        let p = verify_program_owned(p, &VerifyConfig::default()).unwrap();

        let mut vm = Vm::new(TestHost, Limits::default());
        let unit = vm.install(p.clone()).unwrap();
        let err = vm
            .run(
                FuncRef::new(unit, FuncId(0)),
                &[Value::Func(FuncRef::new(UnitId(0), FuncId(1)))],
                TraceMask::NONE,
                None,
            )
            .unwrap_err();
        assert!(matches!(err.trap, Trap::ArityMismatch));
    }

    #[test]
    fn vm_traps_call_indirect_on_signature_type_mismatch() {
        let entry_bytecode = crate::bytecode::encode_instructions(&[
            Instr::ConstI64 { dst: 2, imm: 7 },
            Instr::CallIndirect {
                eff_out: 0,
                call_sig: 0,
                callee: 1,
                eff_in: 0,
                args: vec![2],
                rets: vec![3],
            },
            Instr::Ret {
                eff_in: 0,
                rets: vec![3],
            },
        ])
        .unwrap();
        let callee_bytecode = crate::bytecode::encode_instructions(&[
            Instr::ConstI64 { dst: 2, imm: 99 },
            Instr::Ret {
                eff_in: 0,
                rets: vec![2],
            },
        ])
        .unwrap();

        let mut p = Program::new(
            vec![],
            vec![],
            vec![],
            TypeTableDef::default(),
            vec![
                FunctionDef {
                    arg_types: vec![ValueType::Func],
                    ret_types: vec![ValueType::I64],
                    register_types: vec![
                        ValueType::Unit,
                        ValueType::Func,
                        ValueType::I64,
                        ValueType::I64,
                    ],
                    bytecode: entry_bytecode,
                    spans: vec![],
                },
                FunctionDef {
                    arg_types: vec![ValueType::U64],
                    ret_types: vec![ValueType::I64],
                    register_types: vec![ValueType::Unit, ValueType::U64, ValueType::I64],
                    bytecode: callee_bytecode,
                    spans: vec![],
                },
            ],
        );
        assert_eq!(
            add_call_sig(&mut p, &[ValueType::I64], &[ValueType::I64]),
            0
        );
        let p = verify_program_owned(p, &VerifyConfig::default()).unwrap();

        let mut vm = Vm::new(TestHost, Limits::default());
        let unit = vm.install(p.clone()).unwrap();
        let err = vm
            .run(
                FuncRef::new(unit, FuncId(0)),
                &[Value::Func(FuncRef::new(UnitId(0), FuncId(1)))],
                TraceMask::NONE,
                None,
            )
            .unwrap_err();
        assert!(matches!(
            err.trap,
            Trap::TypeMismatch {
                expected: ValueType::I64,
                actual: ValueType::U64,
            }
        ));
    }

    #[test]
    fn vm_traps_call_indirect_when_closure_has_invalid_func_id() {
        let bytecode = crate::bytecode::encode_instructions(&[
            Instr::CallIndirect {
                eff_out: 0,
                call_sig: 0,
                callee: 1,
                eff_in: 0,
                args: vec![],
                rets: vec![2],
            },
            Instr::Ret {
                eff_in: 0,
                rets: vec![2],
            },
        ])
        .unwrap();

        let mut p = Program::new(
            vec![],
            vec![],
            vec![],
            TypeTableDef::default(),
            vec![FunctionDef {
                arg_types: vec![ValueType::Closure],
                ret_types: vec![ValueType::I64],
                register_types: vec![ValueType::Unit, ValueType::Closure, ValueType::I64],
                bytecode,
                spans: vec![],
            }],
        );
        assert_eq!(add_call_sig(&mut p, &[], &[ValueType::I64]), 0);
        let p = verify_program_owned(p, &VerifyConfig::default()).unwrap();

        let mut vm = Vm::new(TestHost, Limits::default());
        let unit = vm.install(p.clone()).unwrap();
        let err = vm
            .run(
                FuncRef::new(unit, FuncId(0)),
                &[Value::Closure(Closure {
                    func: FuncRef::new(UnitId(0), FuncId(99)),
                    env: AggHandle(0),
                })],
                TraceMask::NONE,
                None,
            )
            .unwrap_err();
        assert!(matches!(err.trap, Trap::InvalidPc));
    }

    #[test]
    fn vm_branches() {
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
        let mut pb = ProgramBuilder::new();
        pb.push_function_checked(
            a,
            FunctionSig {
                arg_types: vec![],
                ret_types: vec![ValueType::I64],
            },
        )
        .unwrap();
        let p = pb.build_verified().unwrap();

        let mut vm = Vm::new(TestHost, Limits::default());
        let unit = vm.install(p.clone()).unwrap();
        let out = vm
            .run(FuncRef::new(unit, FuncId(0)), &[], TraceMask::NONE, None)
            .unwrap();
        assert_eq!(out, vec![Value::I64(1)]);
    }

    #[test]
    fn vm_i64_add() {
        let mut a = Asm::new();
        a.set_register_types(vec![
            ValueType::Unit,
            ValueType::I64,
            ValueType::I64,
            ValueType::I64,
        ]);
        a.const_i64(Reg(1), 7);
        a.const_i64(Reg(2), 9);
        a.i64_add(Reg(3), Reg(1), Reg(2));
        a.ret(Reg::EFFECT, &[Reg(3)]);

        let mut pb = ProgramBuilder::new();
        pb.push_function_checked(
            a,
            FunctionSig {
                arg_types: vec![],
                ret_types: vec![ValueType::I64],
            },
        )
        .unwrap();
        let p = pb.build_verified().unwrap();

        let mut vm = Vm::new(TestHost, Limits::default());
        let unit = vm.install(p.clone()).unwrap();
        let out = vm
            .run(FuncRef::new(unit, FuncId(0)), &[], TraceMask::NONE, None)
            .unwrap();
        assert_eq!(out, vec![Value::I64(16)]);
    }

    #[test]
    fn vm_mov_closure() {
        // mov r2, r1; ret [r2] — r1 is the closure arg, r2 is the copy
        let mut a = Asm::new();
        a.set_register_types(vec![
            ValueType::Unit,
            ValueType::Closure,
            ValueType::Closure,
        ]);
        a.mov(Reg(2), Reg(1));
        a.ret(Reg::EFFECT, &[Reg(2)]);

        let mut pb = ProgramBuilder::new();
        pb.push_function_checked(
            a,
            FunctionSig {
                arg_types: vec![ValueType::Closure],
                ret_types: vec![ValueType::Closure],
            },
        )
        .unwrap();
        let p = pb.build_verified().unwrap();

        let closure = Closure {
            func: FuncRef::new(UnitId(0), FuncId(42)),
            env: AggHandle(0),
        };

        let mut vm = Vm::new(TestHost, Limits::default());
        vm.aggregates_mut().tuple_new(vec![]).unwrap();
        let unit = vm.install(p.clone()).unwrap();
        let out = vm
            .run(
                FuncRef::new(unit, FuncId(0)),
                &[Value::Closure(closure)],
                TraceMask::NONE,
                None,
            )
            .unwrap();
        assert_eq!(out, vec![Value::Closure(closure)]);
    }

    #[test]
    fn vm_select_closure() {
        // select r4, r1, r2, r3; ret [r4]
        // r1=cond (Bool), r2/r3=closures
        let mut a = Asm::new();
        a.set_register_types(vec![
            ValueType::Unit,
            ValueType::Bool,
            ValueType::Closure,
            ValueType::Closure,
            ValueType::Closure,
        ]);
        a.select(Reg(4), Reg(1), Reg(2), Reg(3));
        a.ret(Reg::EFFECT, &[Reg(4)]);

        let mut pb = ProgramBuilder::new();
        pb.push_function_checked(
            a,
            FunctionSig {
                arg_types: vec![ValueType::Bool, ValueType::Closure, ValueType::Closure],
                ret_types: vec![ValueType::Closure],
            },
        )
        .unwrap();
        let p = pb.build_verified().unwrap();

        let closure_a = Closure {
            func: FuncRef::new(UnitId(0), FuncId(10)),
            env: AggHandle(0),
        };
        let closure_b = Closure {
            func: FuncRef::new(UnitId(0), FuncId(20)),
            env: AggHandle(1),
        };

        // cond=true → selects r2 (closure_a)
        let mut vm = Vm::new(TestHost, Limits::default());
        vm.aggregates_mut().tuple_new(vec![]).unwrap();
        vm.aggregates_mut().tuple_new(vec![]).unwrap();
        let unit = vm.install(p.clone()).unwrap();
        let out = vm
            .run(
                FuncRef::new(unit, FuncId(0)),
                &[
                    Value::Bool(true),
                    Value::Closure(closure_a),
                    Value::Closure(closure_b),
                ],
                TraceMask::NONE,
                None,
            )
            .unwrap();
        assert_eq!(out, vec![Value::Closure(closure_a)]);

        // cond=false → selects r3 (closure_b)
        let mut vm = Vm::new(TestHost, Limits::default());
        vm.aggregates_mut().tuple_new(vec![]).unwrap();
        vm.aggregates_mut().tuple_new(vec![]).unwrap();
        let unit = vm.install(p.clone()).unwrap();
        let out = vm
            .run(
                FuncRef::new(unit, FuncId(0)),
                &[
                    Value::Bool(false),
                    Value::Closure(closure_a),
                    Value::Closure(closure_b),
                ],
                TraceMask::NONE,
                None,
            )
            .unwrap();
        assert_eq!(out, vec![Value::Closure(closure_b)]);
    }

    #[test]
    fn vm_recursive_indirect_call_traps_at_depth_limit() {
        // func0 (entry): creates closure wrapping func1, calls it via call.indirect
        // func1 (recursive): sig (Agg, I64) -> I64
        //   if n == 0 → return 0
        //   else → create closure over same env, call.indirect with n-1

        // -- func1 (recursive) --
        // r0 = eff, r1 = env (Agg), r2 = n (I64)
        // r3 = 0, r4 = (n == 0), branch on r4
        // base case: ret [r3]
        // recursive case: const_func r5 = FuncId(1), closure_new r6 = (r5, r1),
        //   i64_sub r7 = r2 - r3_one, call_indirect r8 = r6(r7), ret [r8]
        let mut a1 = Asm::new();
        a1.set_register_types(vec![
            ValueType::Unit,
            ValueType::Agg,
            ValueType::I64,
            ValueType::I64,
            ValueType::Bool,
            ValueType::Func,
            ValueType::Closure,
            ValueType::I64,
            ValueType::I64,
            ValueType::I64,
        ]);
        let l_base = a1.label();
        let l_recurse = a1.label();
        a1.const_i64(Reg(3), 0);
        a1.i64_eq(Reg(4), Reg(2), Reg(3));
        a1.br(Reg(4), l_base, l_recurse);
        // base case
        a1.place(l_base).unwrap();
        a1.ret(Reg::EFFECT, &[Reg(3)]);
        // recursive case
        a1.place(l_recurse).unwrap();
        a1.const_func(Reg(5), FuncId(1));
        a1.closure_new(Reg(6), Reg(5), Reg(1)); // closure over same env
        a1.const_i64(Reg(7), 1);
        a1.i64_sub(Reg(8), Reg(2), Reg(7)); // n - 1

        let mut pb = ProgramBuilder::new();
        let sig = pb
            .call_sig(FunctionSig {
                arg_types: vec![ValueType::I64],
                ret_types: vec![ValueType::I64],
            })
            .unwrap();
        a1.call_indirect(Reg::EFFECT, sig, Reg(6), Reg::EFFECT, &[Reg(8)], &[Reg(9)]);
        a1.ret(Reg::EFFECT, &[Reg(9)]);

        // -- func0 (entry) --
        // create a tuple env, create closure over func1, call it with n=100
        let mut a0 = Asm::new();
        a0.set_register_types(vec![
            ValueType::Unit,
            ValueType::I64,
            ValueType::Agg,
            ValueType::Func,
            ValueType::Closure,
            ValueType::I64,
            ValueType::I64,
        ]);
        a0.const_i64(Reg(1), 0);
        a0.tuple_new(Reg(2), &[Reg(1)]); // env = (0,)
        a0.const_func(Reg(3), FuncId(1));
        a0.closure_new(Reg(4), Reg(3), Reg(2));
        a0.const_i64(Reg(5), 100); // n=100, well above depth limit
        a0.call_indirect(Reg::EFFECT, sig, Reg(4), Reg::EFFECT, &[Reg(5)], &[Reg(6)]);
        a0.ret(Reg::EFFECT, &[Reg(6)]);

        pb.push_function_checked(
            a0,
            FunctionSig {
                arg_types: vec![],
                ret_types: vec![ValueType::I64],
            },
        )
        .unwrap();
        pb.push_function_checked(
            a1,
            FunctionSig {
                arg_types: vec![ValueType::Agg, ValueType::I64],
                ret_types: vec![ValueType::I64],
            },
        )
        .unwrap();
        let p = pb.build_verified().unwrap();

        let mut vm = Vm::new(
            TestHost,
            Limits {
                max_call_depth: 10,
                ..Limits::default()
            },
        );
        let unit = vm.install(p.clone()).unwrap();
        let err = vm
            .run(FuncRef::new(unit, FuncId(0)), &[], TraceMask::NONE, None)
            .unwrap_err();
        assert!(matches!(err.trap, Trap::CallDepthExceeded));
    }

    #[test]
    fn vm_multiple_closures_same_func_different_envs() {
        // callee (func1): sig (Agg) -> Agg — returns its env tuple directly
        // entry (func0): creates two envs, two closures, calls each, returns both Agg results

        // -- func1 (callee) --
        // r0 = eff, r1 = env (Agg)
        // ret [r1]
        let mut a1 = Asm::new();
        a1.set_register_types(vec![ValueType::Unit, ValueType::Agg]);
        a1.ret(Reg::EFFECT, &[Reg(1)]);

        let mut pb = ProgramBuilder::new();
        let sig = pb
            .call_sig(FunctionSig {
                arg_types: vec![],
                ret_types: vec![ValueType::Agg],
            })
            .unwrap();

        // -- func0 (entry) --
        let mut a0 = Asm::new();
        a0.set_register_types(vec![
            ValueType::Unit,
            ValueType::I64,
            ValueType::Agg,
            ValueType::I64,
            ValueType::Agg,
            ValueType::Func,
            ValueType::Closure,
            ValueType::Closure,
            ValueType::Agg,
            ValueType::Agg,
        ]);
        a0.const_i64(Reg(1), 11);
        a0.tuple_new(Reg(2), &[Reg(1)]); // env_a = (11,)
        a0.const_i64(Reg(3), 22);
        a0.tuple_new(Reg(4), &[Reg(3)]); // env_b = (22,)
        a0.const_func(Reg(5), FuncId(1));
        a0.closure_new(Reg(6), Reg(5), Reg(2)); // closure_a
        a0.closure_new(Reg(7), Reg(5), Reg(4)); // closure_b
        a0.call_indirect(Reg::EFFECT, sig, Reg(6), Reg::EFFECT, &[], &[Reg(8)]); // call closure_a → Agg
        a0.call_indirect(Reg::EFFECT, sig, Reg(7), Reg::EFFECT, &[], &[Reg(9)]); // call closure_b → Agg
        a0.ret(Reg::EFFECT, &[Reg(8), Reg(9)]);

        pb.push_function_checked(
            a0,
            FunctionSig {
                arg_types: vec![],
                ret_types: vec![ValueType::Agg, ValueType::Agg],
            },
        )
        .unwrap();
        pb.push_function_checked(
            a1,
            FunctionSig {
                arg_types: vec![ValueType::Agg],
                ret_types: vec![ValueType::Agg],
            },
        )
        .unwrap();
        let p = pb.build_verified().unwrap();

        let mut vm = Vm::new(TestHost, Limits::default());
        let unit = vm.install(p.clone()).unwrap();
        let out = vm
            .run(FuncRef::new(unit, FuncId(0)), &[], TraceMask::NONE, None)
            .unwrap();

        // Each closure should have returned its own env
        let (env_a, env_b) = match out.as_slice() {
            [Value::Agg(a), Value::Agg(b)] => (*a, *b),
            other => panic!("expected two Agg returns, got {other:?}"),
        };
        assert_eq!(vm.aggregates().tuple_get(env_a, 0), Ok(Value::I64(11)));
        assert_eq!(vm.aggregates().tuple_get(env_b, 0), Ok(Value::I64(22)));
    }

    #[test]
    fn vm_traps_call_indirect_closure_ret_type_mismatch() {
        // callee (func1): sig (Agg) -> U64 (returns U64)
        // call_sig: () -> I64 (expects I64 return)
        // Should trap with TypeMismatch { expected: I64, actual: U64 }

        // -- func1 (callee) --
        // r0 = eff, r1 = env (Agg)
        // const_u64 r2, 42; ret [r2]
        let callee_bytecode = crate::bytecode::encode_instructions(&[
            Instr::ConstU64 { dst: 2, imm: 42 },
            Instr::Ret {
                eff_in: 0,
                rets: vec![2],
            },
        ])
        .unwrap();

        // -- func0 (entry) --
        // const_i64 r1, 0; tuple_new r2, [r1]  → env
        // const_func r3, FuncId(1)
        // closure_new r4, r3, r2
        // call_indirect r5 = r4() with mismatched call_sig
        // ret [r5]
        let entry_bytecode = crate::bytecode::encode_instructions(&[
            Instr::CallIndirect {
                eff_out: 0,
                call_sig: 0,
                callee: 1,
                eff_in: 0,
                args: vec![],
                rets: vec![2],
            },
            Instr::Ret {
                eff_in: 0,
                rets: vec![2],
            },
        ])
        .unwrap();
        let mut p = Program::new(
            vec![],
            vec![],
            vec![],
            TypeTableDef::default(),
            vec![
                FunctionDef {
                    arg_types: vec![ValueType::Closure],
                    ret_types: vec![ValueType::I64],
                    register_types: vec![ValueType::Unit, ValueType::Closure, ValueType::I64],
                    bytecode: entry_bytecode,
                    spans: vec![],
                },
                FunctionDef {
                    arg_types: vec![ValueType::Agg],
                    ret_types: vec![ValueType::U64],
                    register_types: vec![ValueType::Unit, ValueType::Agg, ValueType::U64],
                    bytecode: callee_bytecode,
                    spans: vec![],
                },
            ],
        );
        // call_sig: () -> I64 — mismatches callee's return type of U64
        assert_eq!(add_call_sig(&mut p, &[], &[ValueType::I64]), 0);
        let p = verify_program_owned(p, &VerifyConfig::default()).unwrap();

        let mut vm = Vm::new(TestHost, Limits::default());
        let env = vm.aggregates_mut().tuple_new(vec![]).unwrap();
        let unit = vm.install(p.clone()).unwrap();
        let err = vm
            .run(
                FuncRef::new(unit, FuncId(0)),
                &[Value::Closure(Closure {
                    func: FuncRef::new(UnitId(0), FuncId(1)),
                    env,
                })],
                TraceMask::NONE,
                None,
            )
            .unwrap_err();
        assert!(matches!(
            err.trap,
            Trap::TypeMismatch {
                expected: ValueType::I64,
                actual: ValueType::U64,
            }
        ));
    }

    // Keep the rest of the legacy tests in conformance; PR6 focuses on the execution model.
    // (Full coverage remains in `execution_tape_conformance`.)
}
