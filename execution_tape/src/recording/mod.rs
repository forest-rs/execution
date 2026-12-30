// Copyright 2026 the Execution Tape Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! # Recording and checked replay
//!
//! Owned in-memory VM boundary recordings and checked replay through `execution_tape::recording`.
//! This module remains `no_std + alloc` and adds no dependencies. Capture is requested at runtime;
//! ordinary VM execution retains no recordings.
//!
//! Share a prepared module in `Arc`, construct [`Recorder::new`], and pass [`TraceSink::mask`]
//! and `Some(&mut recorder)` to ordinary VM execution. Execution may enter any installed unit:
//! the recording snapshots the VM's units, tags and link targets at entry, records installs and
//! relinks made while the turn waits at a host request or suspension, and keeps the VM's
//! unit and tag identities in every location and value. Replay points each link where it
//! pointed at entry, repeats those installs, tag definitions and relinks in order, and checks
//! the identities. Consume it with [`Recorder::finish`]
//! and inspect [`Recording::status`]. [`Recording::replay`] executes the guest
//! again in a fresh VM, checks host arguments and the final values/trap, and returns the actual
//! replay result. It invokes no live host or resource-access sink.
//!
//! A recording follows one computation from its entry to its outcome, across turns when
//! the computation is saved ([`crate::vm::Turn::finish`]) and resumed
//! ([`crate::vm::Vm::resume`]): pass the same recorder to each turn that runs it. It notes
//! where each turn saved the computation, the limits each resuming turn's allowance
//! came from, and the installs, tag definitions and relinks made while it was saved; replay
//! saves and resumes its own run at the same points, so fuel and work limits apply as they did.
//! Nothing else may change the heap while the computation is saved, neither another
//! turn or run nor a collection, or the capture reports
//! [`CaptureFault::Interleaved`]: replay identifies guest-created aggregates by their order.
//! A turn of the computation the recorder did not observe makes it report
//! [`CaptureFault::Unrecorded`], and a recorder that joins a computation it did not see start
//! reports [`CaptureFault::MissingEntry`].
//!
//! Embedding-requested guest callbacks through `PendingHostCall::call_guest` are retained as
//! [`ControlCommand`]s. Replay issues those commands into the same turn and executes the
//! guest bodies again; it checks actual callback results rather than supplying saved guest results.
//! Commands, callback returns and native host outcomes carry a shared observation sequence.
//! A callback return does not complete its parent host request or publish the root result.
//!
//! Suspensions yielded to the embedding (see
//! [`TurnOptions::yield_suspensions`](crate::vm::TurnOptions::yield_suspensions))
//! are retained as [`YieldedSuspension`]s: the guest's payload, which replay checks, and the
//! embedding's answer, which replay delivers again instead of asking an embedding.
//!
//! Exceptions retain each raise and its payload once, each catch and its handler, and each
//! rethrow's link to the exception it rethrows. A host-raised exception is retained as the host
//! outcome, so replay delivers the same tag and payload instead of running the host again.
//! Callbacks abandoned by an exception keep no recorded return.
//!
//! Host object queries that instructions answer without a host call, such as the keys `obj.key`
//! reads, are retained in execution order ([`Recording::object_queries`]). Replay answers each
//! from the recording instead of asking a host, and checks that the same instruction asked
//! about the same object.
//!
//! ```
//! use std::sync::Arc;
//! use execution_tape::{
//!     host::Host,
//!     recording::{RecordLimits, Recorder, Recording},
//!     trace::TraceSink,
//!     value::{FuncId, FuncRef, Value},
//!     verifier::VerifiedModule,
//!     vm::{Limits, Vm},
//! };
//!
//! fn capture<H: Host>(
//!     program: Arc<VerifiedModule>, entry: FuncId, host: H, args: &[Value],
//! ) -> Result<Recording, Box<dyn std::error::Error>> {
//!     let mut recorder = Recorder::new(Arc::clone(&program), RecordLimits::default());
//!     let mut vm = Vm::new(host, Limits::default());
//!     let unit = vm.install(program)?;
//!     // Capture successful returns and guest traps alike.
//!     let _live_result = vm.run(
//!         FuncRef::new(unit, entry), args, recorder.mask(), Some(&mut recorder),
//!     );
//!     let recording = recorder.finish();
//!     recording.status().map_err(Clone::clone)?;
//!     let _checked_outcome = recording.replay()?;
//!     Ok(recording)
//! }
//! ```
//!
//! Recorded values expose function/import identities, host arguments and raw outcomes, exact
//! float bits, decimal scales, and aggregate graphs. Nodes have recording-local IDs: shared
//! references stay shared and distinct equal nodes stay distinct. `aggregate(id)` borrows one
//! node's immediate contents. Equal string/byte payloads share owned contents. The recorder
//! retains only observed graph nodes and shares the immutable prepared module.
//!
//! The recommended mask also captures guest activations through `CALL`, including exact caller
//! instruction locations. Each host observation and final outcome borrows an innermost-to-root
//! `CallStack`; suspended callers point at the instruction that entered their child. A parent-linked
//! arena shares ancestry across observations without copying a stack per call. It retains every
//! entered activation, including ones with no host calls, up to `RecordLimits::call_frames`.
//! `RecordStats::call_frames` counts this storage. Trap ancestry is pinned before VM unwinding.
//! [`Recording::activations`] lists those activations in entry order with their exits: where and
//! how each ended, and where its entry and exit fall in the observation sequence.
//! Missing call callbacks, rejected entry and failed capture leave stack data explicitly unavailable.
//! Replay checks captured activation order, caller locations and boundary ancestry as well as values.
//!
//! Replay restores observed initial nodes before execution and adopted host-produced nodes at
//! their recorded boundary, preserving construction order, sharing and exact work debits.
//! Discarded host staging spends work without retaining nodes. Guest-created nodes are matched
//! through boundary values and allocation ordinals relative to the initial heap. VM heaps append
//! immutable nodes until root commit; this lets replay resolve a host return even when that node
//! was never an entry argument. Final heap compaction does not change recording identities.
//!
//! Capture limits bound value/node/host-call/activation/object-query counts and copied payload
//! bytes. They do not measure
//! vector capacity, allocator overhead, the shared program or opaque custom-error payload sizes.
//! Exceeding a budget stops value/graph retention while live execution continues. The final VM
//! trap is still retained when its payload budget permits. Missing entry/completion,
//! invalid aggregate references, program mismatch and recorder reuse mark a capture incomplete.
//! The original turn can still return or trap normally. Partial captures remain inspectable;
//! replay rejects them before running guest code.
//!
//! These recordings are in-memory artifacts. Custom errors retain their typed owned payloads;
//! object/function handles retain their original domains. External object state, host effects and
//! resource accesses are not reconstructed. No portable archive, cross-platform float guarantee,
//! is implied.
//!
//! Run `cargo run -p execution_tape_examples --bin record_replay` from the workspace for an
//! executable capture/drop/replay example. Optional arguments select host-call count, shared graph
//! depth and byte-payload size. `cargo bench -p execution_tape_wind_tunnel --bench recording`
//! measures ordinary execution, capture/freeze/drop and fresh replay/drop separately.
//!
//! ## Optional execution explanations
//!
//! Configure [`Recorder::with_instructions`] with [`InstructionCapture`]
//! before running, and pass its recommended mask. Default recorders retain no instruction history
//! and request no register inspection. `instructions()` iterates actual attempts in execution order;
//! `instruction(index)` directly accesses one attempt, its actual successor and guest ancestry.
//! Typed block headers have no execution event. Calls complete at callee entry; returns resume the
//! suspended caller. Callback instructions link to their still-outstanding parent host attempt
//! through `InstructionStep::parent_attempt`; completion order can differ from admission order.
//! A callback return has no guest successor while embedding code decides what to do next.
//! Fuel exhaustion before fetching an instruction creates no attempted step.
//!
//! `instruction_status()` is independent of boundary `status()`: a truncated instruction prefix
//! can coexist with complete boundary data and successful replay. Replay checks retained instruction
//! locations, opcodes, successors, outcomes and watched values as well as ordinary boundary evidence.
//! A missing callback or completion reports incomplete history; it never invents successful execution.
//!
//! Each `RegisterWatch` selects one source location and virtual registers. Inputs are borrowed
//! before execution; successful local writes are borrowed afterward. Call dispatch and guest return
//! have no output-register event. Unwatched values and non-operands remain unknown. Before/after
//! aggregate observations preserve their separate identities, even when a destination aliases an
//! input. The VM builds optional source-to-bank maps only for requested functions, for that run;
//! no observation maps are retained in ordinary prepared modules. Watched values use the existing
//! value/aggregate/payload budgets; exhausting one still makes boundary capture incomplete.
//!
//! Trace forwarding wrappers must forward [`TraceSink::run_mask`] as well as instruction/value
//! callbacks. The VM reports the actual nonempty subscription before event delivery, independently
//! of `RUN`; `NONE` still emits no callbacks. History uses that evidence to distinguish zero attempts
//! from disabled callbacks. A recommended mask alone does not establish which events were enabled.

mod capture;
mod control;
mod frames;
mod instructions;
mod replay;
mod values;

use crate::host::HostError;
use crate::module::{HostSigId, LinkId, RegionId, ValueType};
use crate::trace::{TraceLocation, ValueEvent};
use crate::value::{AggHandle, FuncRef, Obj, TagRef, UnitId};
use crate::verifier::VerifiedModule;
use crate::vm::{Limits, LinkGuard, TrapInfo};
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ops::Range;

pub use capture::Recorder;
pub use control::{ControlAction, ControlCommand, GuestReturn};
pub use frames::{Activation, ActivationExit, ActivationOutcome, CallStack};
pub use instructions::{
    InstructionCapture, InstructionOutcome, InstructionStatus, InstructionStep,
    RegisterObservations, RegisterWatch,
};
pub use replay::{Divergence, ReplayBoundary, ReplayError, ReplayOutcome};
pub use values::{Aggregate, AggregateId, RecordedValue};

#[cfg(doc)]
use crate::trace::TraceSink;

/// Limits on capture-owned items and copied byte/string payloads.
///
/// Counts bound used items; vector capacity, indexes and allocator overhead are additional.
/// The shared prepared module and opaque custom-error payloads are not copied or charged.
#[derive(Clone, Debug)]
pub struct RecordLimits {
    /// Maximum captured value occurrences, including roots and aggregate fields.
    pub values: usize,
    /// Maximum distinct observed aggregate nodes.
    pub aggregates: usize,
    /// Maximum host-call observations.
    pub host_calls: usize,
    /// Maximum embedding control commands, including rejected guest callback requests.
    pub control_commands: usize,
    /// Maximum suspensions yielded to the embedding.
    pub suspensions: usize,
    /// Maximum entered guest activations, including ones with no host observations.
    /// The effective limit is capped at `u32::MAX` for compact recording-local identities.
    pub call_frames: usize,
    /// Maximum copied bytes in distinct byte/string contents and trap symbol text.
    pub payload_bytes: usize,
    /// Maximum host object queries answered without a host call, such as `obj.key`
    /// ([`crate::host::Host::object_key`]).
    pub object_queries: usize,
}

impl Default for RecordLimits {
    fn default() -> Self {
        Self {
            values: 1_000_000,
            aggregates: 100_000,
            host_calls: 10_000,
            control_commands: 10_000,
            suspensions: 10_000,
            call_frames: 100_000,
            payload_bytes: 64 * 1024 * 1024,
            object_queries: 1_000_000,
        }
    }
}

/// The capture budget that was exhausted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CaptureResource {
    /// Captured value occurrences.
    Values,
    /// Distinct aggregate nodes.
    Aggregates,
    /// Host-call observations.
    HostCalls,
    /// Embedding control commands.
    ControlCommands,
    /// Suspensions yielded to the embedding.
    Suspensions,
    /// Entered guest activations.
    CallFrames,
    /// Copied byte/string contents and trap symbol text.
    PayloadBytes,
    /// Host object queries, such as `obj.key`.
    ObjectQueries,
}

/// Why a recording cannot be replayed as a complete turn.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CaptureFault {
    /// The sink did not observe turn values, or was handed a computation it did not see
    /// enter.
    MissingEntry,
    /// The turn never returned or trapped: completion was missing or execution was cancelled.
    MissingCompletion,
    /// One recorder observed the entry of more than one computation.
    MultipleRuns,
    /// The VM ran a different prepared module from the recorder's source.
    ProgramMismatch,
    /// A configured capture budget was exhausted.
    Budget {
        /// Exhausted resource.
        resource: CaptureResource,
        /// Configured item or byte limit.
        limit: usize,
    },
    /// An observed aggregate reference could not be retained.
    InvalidAggregate {
        /// Raw source handle, valid only in the observed turn's heap domain.
        handle: AggHandle,
    },
    /// Boundary callbacks were missing or out of order.
    InvalidSequence,
    /// Execution named a unit whose installation the recording never observed, so replay could
    /// not rebuild it. Installs while the turn is suspended must go through
    /// [`crate::vm::Turn::install`] or [`crate::vm::PendingHostCall::install`].
    ForeignUnit,
    /// An explicit collection moved the turn's aggregates while it waited
    /// ([`crate::vm::Turn::collect`]).
    ///
    /// Replay identifies guest-created aggregates by their order in an append-only heap, which
    /// a moving collection does not preserve. Collect between recorded runs instead, with
    /// [`crate::vm::Vm::collect`]: each recording captures the aggregates it observes at entry.
    Relocated,
    /// While the recorded computation was saved, something changed the heap: another
    /// turn or run allocated, a collection moved aggregates, or the embedding built or
    /// released some.
    ///
    /// Replay identifies guest-created aggregates by their order in an append-only heap, which
    /// such a change breaks. Run nothing else on the VM, and collect, only after the recorded
    /// computation finishes.
    Interleaved,
    /// A turn ran the recorded computation without the recorder, between two it
    /// recorded.
    ///
    /// Pass the same recorder to every turn that runs the computation.
    Unrecorded,
}

impl core::fmt::Display for CaptureFault {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "incomplete capture: {self:?}")
    }
}
impl core::error::Error for CaptureFault {}

/// One installed unit of the recorded VM: its program, tag bindings and when it was installed.
#[derive(Clone, Copy, Debug)]
pub struct RecordedUnit<'a> {
    /// The unit's identity, which replay reproduces.
    pub unit: UnitId,
    /// The installed module.
    pub program: &'a Arc<VerifiedModule>,
    /// The VM tag of each program tag, in [`crate::module::TagId`] order; imports are among them.
    pub tags: &'a [TagRef],
    /// The function each link of the program named when the unit was recorded, in
    /// [`crate::module::LinkId`] order: at entry for a unit installed before the turn,
    /// and at installation otherwise.
    pub links: &'a [FuncRef],
    /// Initial guest bindings required to recreate the unit before replaying relinks.
    pub guest_imports: &'a [(LinkId, FuncRef)],
    /// The guard of each link at the same point, in [`crate::module::LinkId`] order; `None`
    /// for an unguarded link.
    pub guards: &'a [Option<LinkGuard>],
    /// The observation sequence before which the unit was installed while the turn was
    /// suspended, or `None` for a unit installed before the turn started.
    pub installed: Option<usize>,
}

/// One tag the recorded VM's embedding defined with [`crate::vm::Vm::define_tag`].
#[derive(Clone, Copy, Debug)]
pub struct RecordedTag<'a> {
    /// The tag's identity, which replay reproduces.
    pub tag: TagRef,
    /// The name programs import it by.
    pub name: &'a str,
    /// Payload storage kinds.
    pub payload: &'a [ValueType],
    /// Storage kinds of the values resuming a suspension; empty for an exception tag.
    pub results: &'a [ValueType],
}

/// A link the embedding repointed while the recorded turn waited at a host request or
/// suspension.
///
/// Relinks before the turn are not listed: [`RecordedUnit::links`] holds where every link
/// pointed at entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct RecordedRelink {
    /// The unit whose link changed.
    pub unit: UnitId,
    /// The link of that unit's program.
    pub link: LinkId,
    /// The function the link named from then on.
    pub target: FuncRef,
    /// The guard of a guarded link from then on; `None` for an unguarded link.
    pub guard: Option<LinkGuard>,
    /// The observation sequence before which the link was repointed.
    pub relinked: usize,
}

/// One host object query an instruction answered without a host call, such as `obj.key`,
/// `obj.convert` or `obj.bytes_get`, which replay answers again instead of asking a host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct RecordedObjectQuery {
    /// The querying instruction.
    pub location: TraceLocation,
    /// The object asked about.
    pub object: Obj,
    /// The host's answer.
    pub answer: ObjectAnswer,
}

/// A host's answer to a [`RecordedObjectQuery`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ObjectAnswer {
    /// The key `obj.key` read ([`crate::host::Host::object_key`]); `None` trapped with
    /// [`crate::vm::Trap::NoObjectKey`].
    Key(Option<u64>),
    /// The object `obj.convert` produced ([`crate::host::Host::convert_object`]); `None`, or
    /// an object of another host type, trapped with [`crate::vm::Trap::NoObjectConversion`].
    Converted {
        /// The destination's host type.
        to: crate::module::HostTypeId,
        /// The host's answer.
        converted: Option<Obj>,
    },
    /// The bytes an instruction such as `obj.bytes_get` read
    /// ([`crate::host::Host::object_bytes`]), as an index into
    /// [`Recording::object_bytes`]; `None` trapped with [`crate::vm::Trap::NoObjectBytes`].
    ///
    /// Only the first read of an object since host code last ran is recorded: an object's
    /// bytes cannot change while only guest code runs, so replay answers its later reads with
    /// the same copy until it sees host code run where the recording did. Later reads are not
    /// checked against the recording, so a replay that diverges among them is reported at the
    /// next recorded boundary or at its outcome.
    Bytes(Option<usize>),
    /// The value an `obj.field` read ([`crate::host::Host::object_field`]), as an index into
    /// [`Recording::object_values`]; `None` trapped with [`crate::vm::Trap::NoObjectField`].
    Field {
        /// The field.
        field: u32,
        /// The host's answer.
        value: Option<usize>,
    },
    /// A store `obj.set_field` made ([`crate::host::Host::set_object_field`]): the value, as an
    /// index into [`Recording::object_values`], and whether the host took it.
    FieldSet {
        /// The field.
        field: u32,
        /// The value stored.
        value: usize,
        /// Whether the host stored it; `false` trapped with [`crate::vm::Trap::NoObjectField`].
        accepted: bool,
    },
}

/// Forgets the object bytes in `seen` that `event` may have invalidated, so the next read of
/// those objects is recorded again.
///
/// Recording and replay both apply this rule, so they agree on which reads are recorded.
/// After host code may have run, any handle may name another object. A conversion's answer
/// names an object the guest may not have read before under that handle, so it is forgotten
/// too, even though conversions are pure.
fn expire_object_bytes(seen: &mut BTreeMap<(u64, u64), usize>, event: &ValueEvent<'_>) {
    if host_may_run(event) {
        seen.clear();
    } else if let ValueEvent::ObjectConversion {
        converted: Some(converted),
        ..
    } = event
    {
        seen.remove(&object_id(*converted));
    }
}

/// Whether host code may run between the guest code before `event` and the guest code after
/// it, so a handle may name another object afterwards.
///
/// A host's object byte queries are pure and an object's bytes do not change while it lives,
/// and a guest can only receive a handle the host reused through host code these events
/// report, or through a conversion, which [`expire_object_bytes`] also handles.
fn host_may_run(event: &ValueEvent<'_>) -> bool {
    match event {
        ValueEvent::Entry { .. }
        | ValueEvent::Installed { .. }
        | ValueEvent::Relinked { .. }
        | ValueEvent::Collected { .. }
        | ValueEvent::Saved { .. }
        | ValueEvent::Resumed { .. }
        | ValueEvent::HostCall { .. }
        | ValueEvent::CallbackEnter { .. }
        | ValueEvent::CallbackReturn { .. }
        | ValueEvent::SuspensionYielded { .. }
        | ValueEvent::SuspensionAnswered { .. }
        | ValueEvent::ObjectFieldSet { .. } => true,
        ValueEvent::ObjectKey { .. }
        | ValueEvent::ObjectField { .. }
        | ValueEvent::ObjectConversion { .. }
        | ValueEvent::ObjectBytes { .. }
        | ValueEvent::ReturnCandidate { .. }
        | ValueEvent::Thrown { .. }
        | ValueEvent::Rethrown { .. }
        | ValueEvent::Caught { .. } => false,
    }
}

/// An object's identity as a map key: its host type and handle.
fn object_id(object: Obj) -> (u64, u64) {
    (object.host_type.0, object.handle.0)
}

/// Where a recorded computation was saved and then resumed in a new turn.
#[derive(Debug)]
struct Resumption {
    /// The observation sequence when it was saved; nothing is observed while it is saved.
    sequence: usize,
    /// Fuel the saving turn spent, which replay reaches before it saves too.
    fuel: u64,
    /// Store records repeated before resuming: installs, tags and relinks up to here happened
    /// before the resuming turn ran.
    stored: usize,
    /// Limits the resuming turn's allowance came from.
    limits: Limits,
    /// Frames the recorded VM's other computations held when it resumed.
    resident_frames: usize,
    /// Whether the resuming turn yielded unhandled suspensions.
    yields_suspensions: bool,
}

/// One install, tag definition or relink of the recorded VM, in the order it happened.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub enum StoreRecord<'a> {
    /// A program was installed.
    Installed(RecordedUnit<'a>),
    /// The embedding defined a tag.
    DefinedTag(RecordedTag<'a>),
    /// The embedding repointed a link while the turn waited.
    Relinked(RecordedRelink),
}

#[derive(Debug)]
struct UnitRecord {
    unit: UnitId,
    program: Arc<VerifiedModule>,
    tags: Box<[TagRef]>,
    guest_imports: Box<[(LinkId, FuncRef)]>,
    links: Box<[FuncRef]>,
    guards: Box<[Option<LinkGuard>]>,
    installed: Option<usize>,
}
#[derive(Debug)]
struct TagRecord {
    tag: TagRef,
    name: Box<str>,
    payload: Box<[ValueType]>,
    results: Box<[ValueType]>,
    /// The observation sequence before which the tag was defined while the recorded
    /// computation was saved; `None` before entry.
    defined: Option<usize>,
}
#[derive(Debug)]
enum Store {
    /// Index into [`Recording::units`]; units are recorded in [`UnitId`] order.
    Unit(usize),
    Tag(TagRecord),
    Relink(RecordedRelink),
}

impl Store {
    /// The observation sequence before which this change happened during the turn, or
    /// `None` when it happened before entry.
    fn during(&self, units: &[UnitRecord]) -> Option<usize> {
        match self {
            Self::Unit(index) => units[*index].installed,
            Self::Tag(tag) => tag.defined,
            Self::Relink(relink) => Some(relink.relinked),
        }
    }
}

/// The recorded computation's entry: its function, arguments and first turn's limits,
/// borrowed from a recording.
#[derive(Debug)]
pub struct RecordedEntry<'a> {
    /// Requested entry function and its unit, including rejected entries.
    pub entry: FuncRef,
    /// Captured entry values in argument order.
    pub args: &'a [RecordedValue],
    /// Limits the computation's first turn ran under.
    pub limits: &'a Limits,
    /// Whether the first turn yielded unhandled suspensions to the embedding.
    pub yields_suspensions: bool,
    /// Input preparation already debited before guest execution began.
    pub work: crate::vm::DataWork,
}

/// Recorded return values and extra fuel, or the original typed host error.
#[derive(Debug)]
#[non_exhaustive]
pub enum HostOutcome<'a> {
    /// Raw host return slots before VM ABI validation.
    Returned {
        /// Captured values in return-slot order.
        values: &'a [RecordedValue],
        /// Extra fuel requested by the host.
        extra_fuel: u64,
    },
    /// Owned operation failure borrowed from this recording.
    Failed(&'a HostError),
    /// The host raised a guest exception. Replay delivers the same tag and payload.
    Threw {
        /// Raised VM tag, which replay reproduces.
        tag: TagRef,
        /// Captured payload values.
        payload: &'a [RecordedValue],
    },
}

/// One host-call observation, without expanding its aggregate graph.
#[derive(Debug)]
pub struct HostCall<'a> {
    /// Zero-based observation order shared with control commands and callback returns.
    pub sequence: usize,
    /// Calling guest instruction.
    pub location: TraceLocation,
    /// Module-local import identity.
    pub import: HostSigId,
    /// Captured arguments.
    pub args: &'a [RecordedValue],
    /// Host construction work, including staged values discarded before completion.
    pub work: crate::vm::DataWork,
    /// Adopted host aggregate nodes, in their original construction order.
    pub constructed: &'a [AggregateId],
    /// Raw host outcome, before VM validation.
    pub outcome: HostOutcome<'a>,
    /// Actual guest callers, innermost first, when call-frame callbacks were captured.
    /// `None` means unavailable, rather than an empty or inferred stack.
    pub stack: Option<CallStack<'a>>,
}

/// A suspension the guest yielded to the embedding, and the embedding's answer.
#[derive(Debug)]
pub struct YieldedSuspension<'a> {
    /// Zero-based observation order of the answer, shared with host calls, control commands
    /// and callback returns. Installs made while the suspension waited come before it.
    pub sequence: usize,
    /// The `suspend` instruction.
    pub location: TraceLocation,
    /// The suspended VM tag, which replay reproduces.
    pub tag: TagRef,
    /// Captured payload values, which replay checks against the re-executed guest.
    pub payload: &'a [RecordedValue],
    /// The embedding's raw answer, or `None` when the turn ended while it waited.
    pub answer: Option<RecordedAnswer<'a>>,
    /// Suspended guest frames, innermost first, when call-frame callbacks were captured.
    pub stack: Option<CallStack<'a>>,
}

/// The embedding's raw answer to a yielded suspension, before VM validation.
#[derive(Debug)]
#[non_exhaustive]
pub enum RecordedAnswer<'a> {
    /// Resumed with values for the `suspend`'s results.
    Resumed(&'a [RecordedValue]),
    /// Raised an exception at the `suspend`.
    Threw {
        /// Raised VM tag, which replay reproduces.
        tag: TagRef,
        /// Captured payload values.
        payload: &'a [RecordedValue],
    },
    /// Discarded the suspension, ending the turn.
    Discarded,
}

/// Authoritative final VM outcome of the original turn.
#[derive(Debug)]
pub enum Outcome<'a> {
    /// Committed return values, interpreted through this recording's graph IDs.
    Returned(&'a [RecordedValue]),
    /// Original VM trap, with its typed error payload intact.
    Trapped(&'a TrapInfo),
}

/// Used capture-owned storage, excluding the shared program and opaque error payloads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordStats {
    /// Retained optional instruction attempts; zero when history was not requested.
    pub instructions: usize,
    /// Captured value occurrences.
    pub values: usize,
    /// Discovered aggregate nodes; an incomplete capture can contain unfinished nodes.
    pub aggregates: usize,
    /// Retained host-call observations.
    pub host_calls: usize,
    /// Retained embedding control commands.
    pub control_commands: usize,
    /// Retained yielded suspensions.
    pub suspensions: usize,
    /// Retained entered guest activations, shared by boundary stacks.
    pub call_frames: usize,
    /// Copied byte/string contents and trap symbol text, counted once per retained allocation.
    pub payload_bytes: usize,
    /// Retained host object queries, such as `obj.key` answers.
    pub object_queries: usize,
}

#[derive(Debug)]
struct Entry {
    func: FuncRef,
    args: Range<usize>,
    limits: Limits,
    /// Frames the recorded VM's other computations held at entry.
    resident_frames: usize,
    /// Whether the first turn yielded unhandled suspensions.
    yields_suspensions: bool,
    work: crate::vm::DataWork,
}
#[derive(Debug)]
struct Call {
    sequence: usize,
    work: crate::vm::DataWork,
    constructed: Vec<AggregateId>,
    frame: Option<frames::FrameId>,
    location: TraceLocation,
    import: HostSigId,
    args: Range<usize>,
    outcome: CallOutcome,
}
#[derive(Debug)]
enum CallOutcome {
    Returned { values: Range<usize>, fuel: u64 },
    Failed(HostError),
    Threw { tag: TagRef, payload: Range<usize> },
}
#[derive(Clone, Debug)]
struct Yielded {
    sequence: usize,
    location: TraceLocation,
    tag: TagRef,
    payload: Range<usize>,
    frame: Option<frames::FrameId>,
    answer: Option<Answer>,
}
#[derive(Clone, Debug)]
enum Answer {
    Resumed(Range<usize>),
    Threw { tag: TagRef, payload: Range<usize> },
    Discarded,
}
#[derive(Debug)]
enum End {
    Returned,
    Trapped(TrapInfo),
}
/// One `throw` in raise order, with its payload captured once at the throw.
#[derive(Debug)]
struct Thrown {
    location: TraceLocation,
    tag: TagRef,
    values: Range<usize>,
}
/// One propagation of an exception: its `throw`, or a later `throw_ref` linking back to it.
#[derive(Debug)]
struct Propagation {
    /// Index of the original exception in [`Recording::thrown`].
    exception: usize,
    /// Raising instruction.
    location: TraceLocation,
    caught: Option<Caught>,
}
/// The clause that handled an exception and where execution resumed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Caught {
    handler: TraceLocation,
    depth: usize,
    region: RegionId,
    clause: u32,
    unwound_callbacks: usize,
}

/// Immutable observations of one turn, including an explicit completeness result.
///
/// Construction indexes are discarded when the recorder finishes. Aggregate IDs belong to
/// this recording, not to a VM heap. Incomplete recordings remain inspectable, but replay rejects
/// them before executing guest code. Callback arguments and outcome payloads are never formatted.
pub struct Recording {
    history: Option<Box<instructions::History>>,
    /// Where the recorded computation was saved and resumed, in order.
    resumptions: Vec<Resumption>,
    program: Arc<VerifiedModule>,
    units: Vec<UnitRecord>,
    store: Vec<Store>,
    arena: values::Arena,
    initial: Vec<AggregateId>,
    entry: Option<Entry>,
    calls: Vec<Call>,
    queries: Vec<RecordedObjectQuery>,
    object_bytes: Vec<Arc<[u8]>>,
    object_values: Vec<crate::value::Value>,
    commands: Vec<control::Command>,
    suspensions: Vec<Yielded>,
    frames: Vec<frames::Frame>,
    outcome_frame: Option<frames::FrameId>,
    candidate: Option<(TraceLocation, Range<usize>)>,
    thrown: Vec<Thrown>,
    propagations: Vec<Propagation>,
    end: Option<End>,
    fault: Option<CaptureFault>,
    fault_location: Option<TraceLocation>,
}

impl Recording {
    /// Returns optional instruction-history completeness. `None` means it was not requested.
    /// Boundary capture status is reported separately by [`Self::status`].
    pub fn instruction_status(&self) -> Option<InstructionStatus> {
        self.history.as_ref().map(|history| history.status)
    }

    /// Iterates retained attempts without reconstructing a path from static control flow.
    /// Check [`Self::instruction_status`] before treating the prefix as the whole execution.
    pub fn instructions(&self) -> impl ExactSizeIterator<Item = InstructionStep<'_>> {
        self.history
            .as_ref()
            .map_or(&[][..], |h| h.steps.as_slice())
            .iter()
            .map(|step| InstructionStep {
                inputs: RegisterObservations {
                    entries: &self.history.as_ref().expect("history").registers
                        [step.inputs.clone()],
                    arena: &self.arena,
                },
                outputs: RegisterObservations {
                    entries: &self.history.as_ref().expect("history").registers
                        [step.outputs.clone()],
                    arena: &self.arena,
                },
                location: step.location,
                parent_attempt: step.parent,
                opcode: step.opcode,
                next: step.next,
                outcome: step.outcome,
                stack: step
                    .frame
                    .map(|frame| CallStack::new(&self.frames, frame, step.location)),
            })
    }

    /// Looks up one retained attempt by its execution ordinal, without scanning history.
    pub fn instruction(&self, index: usize) -> Option<InstructionStep<'_>> {
        let step = self.history.as_ref()?.steps.get(index)?;
        Some(InstructionStep {
            inputs: RegisterObservations {
                entries: &self.history.as_ref()?.registers[step.inputs.clone()],
                arena: &self.arena,
            },
            outputs: RegisterObservations {
                entries: &self.history.as_ref()?.registers[step.outputs.clone()],
                arena: &self.arena,
            },
            location: step.location,
            parent_attempt: step.parent,
            opcode: step.opcode,
            next: step.next,
            outcome: step.outcome,
            stack: step
                .frame
                .map(|frame| CallStack::new(&self.frames, frame, step.location)),
        })
    }
    /// Returns whether all required boundary data and the final outcome were captured.
    pub fn status(&self) -> Result<(), &CaptureFault> {
        self.fault.as_ref().map_or(Ok(()), Err)
    }

    /// Returns the instruction where capture first failed, when one was available.
    /// Entry and turn-protocol failures have no instruction location.
    pub fn fault_location(&self) -> Option<TraceLocation> {
        self.fault_location
    }

    /// Borrows the entry unit's program, the one given to [`Recorder::new`].
    ///
    /// Function and import IDs mean something in the program of the unit that names them; see
    /// [`Self::unit`].
    pub fn module(&self) -> &VerifiedModule {
        &self.program
    }

    /// Looks up one unit of the recorded VM.
    #[must_use]
    pub fn unit(&self, unit: UnitId) -> Option<RecordedUnit<'_>> {
        self.units.get(unit.0 as usize).map(UnitRecord::view)
    }

    /// Iterates the recorded VM's units in installation order, including units installed while
    /// the turn was suspended.
    pub fn units(&self) -> impl ExactSizeIterator<Item = RecordedUnit<'_>> {
        self.units.iter().map(UnitRecord::view)
    }

    /// The name of a tag of the recorded VM: a defined tag, or a tag a recorded program declares.
    #[must_use]
    pub fn tag_name(&self, tag: TagRef) -> Option<&str> {
        self.store
            .iter()
            .find_map(|record| match record {
                Store::Tag(defined) if defined.tag == tag => Some(&*defined.name),
                _ => None,
            })
            .or_else(|| {
                self.units.iter().find_map(|unit| {
                    let local = unit.tags.iter().position(|&bound| bound == tag)?;
                    unit.program
                        .module()
                        .tag_name(crate::module::TagId(u32::try_from(local).ok()?))
                })
            })
    }

    /// Iterates the recorded VM's installs, tag definitions and relinks during the turn,
    /// in the order they happened.
    ///
    /// Replay repeats them in a fresh VM and checks that every unit and tag gets its recorded
    /// identity.
    pub fn store(&self) -> impl ExactSizeIterator<Item = StoreRecord<'_>> {
        self.store.iter().map(|record| match record {
            Store::Unit(index) => StoreRecord::Installed(self.units[*index].view()),
            Store::Tag(tag) => StoreRecord::DefinedTag(RecordedTag {
                tag: tag.tag,
                name: &tag.name,
                payload: &tag.payload,
                results: &tag.results,
            }),
            Store::Relink(relink) => StoreRecord::Relinked(*relink),
        })
    }

    /// Borrows the computation's entry, arguments and first turn's limits, if captured.
    pub fn entry(&self) -> Option<RecordedEntry<'_>> {
        self.entry.as_ref().map(|entry| RecordedEntry {
            entry: entry.func,
            args: self.arena.slice(&entry.args),
            limits: &entry.limits,
            yields_suspensions: entry.yields_suspensions,
            work: entry.work,
        })
    }

    /// Iterates retained host calls in execution order.
    pub fn host_calls(&self) -> impl ExactSizeIterator<Item = HostCall<'_>> {
        self.calls.iter().map(|call| HostCall {
            sequence: call.sequence,
            location: call.location,
            stack: call
                .frame
                .map(|top| CallStack::new(&self.frames, top, call.location)),
            import: call.import,
            work: call.work,
            constructed: &call.constructed,
            args: self.arena.slice(&call.args),
            outcome: match &call.outcome {
                CallOutcome::Returned { values, fuel } => HostOutcome::Returned {
                    values: self.arena.slice(values),
                    extra_fuel: *fuel,
                },
                CallOutcome::Failed(error) => HostOutcome::Failed(error),
                CallOutcome::Threw { tag, payload } => HostOutcome::Threw {
                    tag: *tag,
                    payload: self.arena.slice(payload),
                },
            },
        })
    }

    /// The host object queries instructions answered without a host call, such as the keys
    /// `obj.key` read, in execution order.
    #[must_use]
    pub fn object_queries(&self) -> &[RecordedObjectQuery] {
        &self.queries
    }

    /// The distinct bytes host object queries answered, in the order first read, which
    /// [`ObjectAnswer::Bytes`] indexes. Each is counted once against
    /// [`RecordLimits::payload_bytes`]. After host code runs, the first read of each object
    /// compares its bytes with these copies to share an equal one, so recording a guest that
    /// alternates host calls with reads of a large object costs time in its size per call.
    #[must_use]
    pub fn object_bytes(&self) -> &[Arc<[u8]>] {
        &self.object_bytes
    }

    /// The values host object field reads answered and field stores wrote, in order, which
    /// [`ObjectAnswer::Field`] and [`ObjectAnswer::FieldSet`] index. They are inline values
    /// ([`ValueType::is_inline`]), which hold nothing the recording must capture apart.
    #[must_use]
    pub fn object_values(&self) -> &[crate::value::Value] {
        &self.object_values
    }

    /// Iterates captured embedding commands in admission order, without expanding value graphs.
    /// Sequence numbers interleave commands, callback returns and host outcomes.
    pub fn control_commands(&self) -> impl ExactSizeIterator<Item = ControlCommand<'_>> {
        self.commands.iter().map(|command| command.view(self))
    }

    /// Iterates suspensions yielded to the embedding, in order, with their answers.
    ///
    /// Sequence numbers interleave answers with host outcomes, commands and callback returns.
    pub fn suspensions(&self) -> impl ExactSizeIterator<Item = YieldedSuspension<'_>> {
        self.suspensions.iter().map(|yielded| YieldedSuspension {
            sequence: yielded.sequence,
            location: yielded.location,
            tag: yielded.tag,
            payload: self.arena.slice(&yielded.payload),
            answer: yielded.answer.as_ref().map(|answer| match answer {
                Answer::Resumed(values) => RecordedAnswer::Resumed(self.arena.slice(values)),
                Answer::Threw { tag, payload } => RecordedAnswer::Threw {
                    tag: *tag,
                    payload: self.arena.slice(payload),
                },
                Answer::Discarded => RecordedAnswer::Discarded,
            }),
            stack: yielded
                .frame
                .map(|frame| CallStack::new(&self.frames, frame, yielded.location)),
        })
    }

    /// Borrows one complete aggregate node without expanding other nodes.
    pub fn aggregate(&self, id: AggregateId) -> Option<Aggregate<'_>> {
        self.arena.aggregate(id)
    }

    /// Resolves a struct or array shape named by a recorded [`Aggregate::kind`].
    #[must_use]
    pub fn shape(&self, id: crate::value::ShapeId) -> Option<&crate::aggregates::AggShape> {
        self.arena.shapes.get(id)
    }

    /// Borrows the authoritative VM outcome, when it was retained.
    ///
    /// A capture fault can coexist with a VM trap. Inspect [`Self::status`] separately.
    pub fn outcome(&self) -> Option<Outcome<'_>> {
        match self.end.as_ref()? {
            End::Returned => self
                .candidate
                .as_ref()
                .map(|(_, values)| Outcome::Returned(self.arena.slice(values))),
            End::Trapped(error) => Some(Outcome::Trapped(error)),
        }
    }

    /// Returns the final return/trap instruction when the VM outcome was captured.
    ///
    /// Rejected turns can report the VM's synthetic entry location. A root return's
    /// location refers to its precommit candidate, before aggregate handles are compacted.
    pub fn outcome_location(&self) -> Option<TraceLocation> {
        match self.end.as_ref()? {
            End::Returned => self.candidate.as_ref().map(|(location, _)| *location),
            End::Trapped(trap) => Some(TraceLocation {
                unit: trap.unit,
                func: trap.func,
                pc: trap.pc,
            }),
        }
    }

    /// Borrows the guest call stack at the captured final return or trap, innermost first.
    ///
    /// `None` means no stack was observed: call callbacks may have been omitted, turn
    /// validation may have rejected entry, completion may be missing, or capture may have failed.
    /// Trap stacks are retained before VM unwinding removes activations. No inactive callee
    /// is synthesized for a rejected call. This contains guest frames only.
    pub fn outcome_stack(&self) -> Option<CallStack<'_>> {
        Some(CallStack::new(
            &self.frames,
            self.outcome_frame?,
            self.outcome_location()?,
        ))
    }

    /// Iterates every entered guest activation in entry order, with its exit when observed.
    ///
    /// Needs only call-frame observations, not instruction history. Empty when call-frame
    /// callbacks were not captured or entry was rejected; retention stops at
    /// [`RecordLimits::call_frames`], which makes the capture incomplete.
    pub fn activations(&self) -> impl ExactSizeIterator<Item = Activation> + '_ {
        self.frames
            .iter()
            .enumerate()
            .map(|(ordinal, frame)| frame.view(ordinal))
    }

    /// Looks up one activation by its entry ordinal.
    #[must_use]
    pub fn activation(&self, ordinal: usize) -> Option<Activation> {
        self.frames.get(ordinal).map(|frame| frame.view(ordinal))
    }

    /// Returns used storage counts, not allocator traffic, capacity or RSS.
    pub fn stats(&self) -> RecordStats {
        RecordStats {
            instructions: self.history.as_ref().map_or(0, |h| h.steps.len()),
            values: self.arena.values.len(),
            aggregates: self.arena.nodes.len(),
            host_calls: self.calls.len(),
            control_commands: self.commands.len(),
            suspensions: self.suspensions.len(),
            call_frames: self.frames.len(),
            payload_bytes: self.arena.payload_bytes,
            object_queries: self.queries.len(),
        }
    }
}

impl UnitRecord {
    fn view(&self) -> RecordedUnit<'_> {
        RecordedUnit {
            unit: self.unit,
            program: &self.program,
            tags: &self.tags,
            guest_imports: &self.guest_imports,
            links: &self.links,
            guards: &self.guards,
            installed: self.installed,
        }
    }
}

impl core::fmt::Debug for Recording {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Recording")
            .field("status", &self.status())
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}
