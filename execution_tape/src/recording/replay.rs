// Copyright 2026 the Execution Tape Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

use crate::aggregates::{AggError, AggHeap, ValueSnapshot};
use crate::host::{Host, HostContext, HostError, SigHash, ValueRef};
use crate::module::{HostSigId, LinkId, Module, Pc, SpanId};
use crate::recording::control::Action;
use crate::recording::{
    AggregateId, Answer, CallOutcome, CaptureFault, End, ObjectAnswer, RecordedObjectQuery,
    RecordedRelink, RecordedValue, Recording, Store, TagRecord, UnitRecord,
};
use crate::trace::{
    ScopeKind, SuspensionAnswer, TraceLocation, TraceMask, TraceOutcome, TraceSink, ValueEvent,
};
use crate::value::{AggHandle, AggType, Closure, FuncRef, Obj, TagRef, UnitId, Value};
use crate::vm::{InstallError, LinkGuard, RelinkError, Trap, TrapInfo, Units, Vm};
use alloc::collections::BTreeMap;
use alloc::rc::Rc;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cell::RefCell;

/// Difference between the replay and the captured boundary contract.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Divergence {
    /// Host turn occurred at another guest instruction.
    Location {
        /// Recorded instruction.
        expected: TraceLocation,
        /// Observed replay instruction, if any.
        actual: Option<TraceLocation>,
    },
    /// A different module-local import was invoked.
    Import {
        /// Recorded import.
        expected: HostSigId,
        /// Replay import.
        actual: HostSigId,
    },
    /// A root value, or an immediate field of the identified aggregate, differs.
    Value {
        /// Containing recorded aggregate; `None` identifies a boundary root.
        aggregate: Option<AggregateId>,
        /// Argument/result/field index.
        index: usize,
    },
    /// Shared or distinct aggregate identities changed.
    Identity {
        /// Recorded aggregate whose binding differs.
        aggregate: AggregateId,
    },
    /// A captured aggregate cannot be resolved in the replay heap.
    UnresolvedAggregate {
        /// Recorded aggregate.
        aggregate: AggregateId,
    },
    /// The number of host calls differs.
    HostCalls {
        /// Recorded count.
        expected: usize,
        /// Observed count, including a refused extra call.
        actual: usize,
    },
    /// The number of embedding commands differs.
    ControlCommands {
        /// Recorded count.
        expected: usize,
        /// Observed command admissions.
        actual: usize,
    },
    /// The number of suspensions yielded to the embedding differs.
    Suspensions {
        /// Recorded count.
        expected: usize,
        /// Observed count, including an extra yielded suspension.
        actual: usize,
    },
    /// A host outcome, command or guest return occurred out of observation order.
    ObservationOrder {
        /// Recorded observation ordinal.
        expected: usize,
        /// Next ordinal in this replay.
        actual: usize,
    },
    /// The number of argument/result values differs.
    Arity {
        /// Recorded argument/result/field count.
        expected: usize,
        /// Observed replay count.
        actual: usize,
    },
    /// Final return/trap or return-candidate presence differs.
    Outcome,
    /// Guest activation ancestry, call site or observed stack differs.
    CallStack,
    /// Rebuilding the recorded VM installed a unit with another identity or other tag
    /// bindings, or could not install it.
    Unit {
        /// Recorded unit.
        expected: UnitId,
        /// Unit the replay install produced, if it succeeded.
        actual: Option<UnitId>,
    },
    /// Rebuilding the recorded VM could not point a link at its recorded target.
    Relink {
        /// The unit whose link was repointed.
        unit: UnitId,
        /// The link.
        link: LinkId,
        /// The recorded target.
        expected: FuncRef,
        /// The replay unit's target for the link afterwards, if it has the link.
        actual: Option<FuncRef>,
    },
    /// Rebuilding the recorded VM defined a tag with another identity, or could not define it.
    Tag {
        /// Recorded tag.
        expected: TagRef,
        /// Tag the replay definition produced, if it succeeded.
        actual: Option<TagRef>,
    },
    /// Rebuilding the recorded VM could not give a guarded link its recorded guard: the one
    /// [`crate::recording::RecordedUnit::guards`] or [`crate::recording::RecordedRelink::guard`]
    /// holds.
    Guard {
        /// The unit whose link was guarded.
        unit: UnitId,
        /// The link.
        link: LinkId,
    },
    /// A recorded instruction, successor, completion or activation differs.
    Instruction,
    /// The number of host object queries, such as `obj.key` reads, differs.
    ObjectQueries {
        /// Recorded count.
        expected: usize,
        /// Observed count, including an extra query.
        actual: usize,
    },
    /// A host object query, such as an `obj.key` read, asked about another object than the
    /// recorded one.
    Object {
        /// Recorded object.
        expected: Obj,
        /// Object the replay read.
        actual: Obj,
    },
    /// A host object field read or store, such as an `obj.set_field`, named another field than
    /// the recorded one, or stored another value.
    ObjectField {
        /// Zero-based ordinal of the query, indexing [`Recording::object_queries`].
        query: usize,
    },
}

/// Boundary being checked when replay diverged.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum ReplayBoundary {
    /// Checking one retained instruction attempt or completion.
    Instruction {
        /// Zero-based attempt ordinal.
        index: usize,
    },
    /// Restoring recorded initial values before guest execution.
    #[default]
    InitialState,
    /// Repeating one recorded install or tag definition.
    Store {
        /// Zero-based ordinal, also indexing [`Recording::store`].
        index: usize,
    },
    /// Checking one host turn in execution order.
    HostCall {
        /// Zero-based ordinal, also indexing [`Recording::host_calls`].
        index: usize,
    },
    /// Checking an embedding command's admission.
    ControlCommand {
        /// Zero-based command ordinal.
        index: usize,
    },
    /// Checking a command's actual guest return.
    ControlReturn {
        /// Zero-based command ordinal.
        index: usize,
    },
    /// Checking a suspension yielded to the embedding, or delivering its recorded answer.
    Suspension {
        /// Zero-based ordinal, also indexing [`Recording::suspensions`].
        index: usize,
    },
    /// Checking a host object query, such as an `obj.key` read, and delivering its recorded
    /// answer.
    ObjectQuery {
        /// Zero-based ordinal, also indexing [`Recording::object_queries`].
        index: usize,
    },
    /// Checking the top-level return candidate before heap commit.
    ReturnCandidate,
    /// Checking a raised exception's tag, location and payload before contract checks.
    Thrown {
        /// Zero-based exception ordinal in raise order.
        index: usize,
    },
    /// Checking a `throw_ref` and the original exception it rethrows.
    Rethrown {
        /// Zero-based propagation ordinal, counting throws and rethrows.
        index: usize,
    },
    /// Checking the catch clause and handler that received a propagation.
    Caught {
        /// Zero-based propagation ordinal, counting throws and rethrows.
        index: usize,
    },
    /// Comparing final call counts and run outcomes.
    Completion,
}

/// Replay could not establish the captured turn's result.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum ReplayError {
    /// A partial capture cannot be replayed as complete.
    Incomplete(CaptureFault),
    /// Guest execution diverged from recorded boundary values or outcomes.
    Diverged {
        /// Boundary and host-call ordinal being checked.
        boundary: ReplayBoundary,
        /// Best available replay instruction location.
        location: Option<TraceLocation>,
        /// Structured mismatch.
        reason: Divergence,
    },
    /// Rebuilding or retaining the replay heap failed.
    Aggregate(AggError),
}

impl core::fmt::Display for ReplayError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "replay failed: {self:?}")
    }
}
impl core::error::Error for ReplayError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Incomplete(error) => Some(error),
            Self::Aggregate(error) => Some(error),
            Self::Diverged { .. } => None,
        }
    }
}

/// Actual result produced by a fresh VM after it matched the recording.
#[derive(Debug)]
pub enum ReplayOutcome {
    /// Independently retained values computed by guest execution during replay.
    Returned(ValueSnapshot),
    /// Actual replay trap, including the original typed host error when applicable.
    Trapped(TrapInfo),
}

#[derive(Default)]
struct State {
    /// Recorded store entries already repeated.
    stored: usize,
    instructions: usize,
    pending: Vec<usize>,
    commands: usize,
    /// Yielded suspensions observed, and how many of them replay answered.
    suspensions: usize,
    answered: usize,
    sequence: usize,
    active_commands: Vec<usize>,
    boundary: ReplayBoundary,
    bindings: BTreeMap<AggregateId, AggHandle>,
    inverse: BTreeMap<u32, AggregateId>,
    initial_count: u32,
    calls: usize,
    /// Recorded host object queries answered and checked.
    queries: usize,
    /// The recorded bytes of each object read since host code last ran, as the recording
    /// kept them, by [`super::object_id`].
    object_bytes_seen: BTreeMap<(u64, u64), usize>,
    location: Option<TraceLocation>,
    candidate: bool,
    thrown: usize,
    propagations: usize,
    caught: usize,
    frames: usize,
    top: Option<crate::recording::frames::FrameId>,
    final_top: Option<crate::recording::frames::FrameId>,
    error: Option<ReplayError>,
}

impl State {
    fn mismatch(&self, reason: Divergence) -> ReplayError {
        ReplayError::Diverged {
            boundary: self.boundary,
            location: self.location,
            reason,
        }
    }

    fn bind(&mut self, id: AggregateId, handle: AggHandle) -> Result<bool, ReplayError> {
        if let Some(&existing) = self.bindings.get(&id) {
            return if existing == handle {
                Ok(false)
            } else {
                Err(self.mismatch(Divergence::Identity { aggregate: id }))
            };
        }
        if self.inverse.contains_key(&handle.0) {
            return Err(self.mismatch(Divergence::Identity { aggregate: id }));
        }
        self.bindings.insert(id, handle);
        self.inverse.insert(handle.0, id);
        Ok(true)
    }

    // Scalar roots and previously checked immutable identities need no work allocation.
    fn match_value(
        &mut self,
        expected: &RecordedValue,
        actual: ValueRef<'_>,
        aggregate: Option<AggregateId>,
        index: usize,
        work: &mut Vec<(AggregateId, AggHandle)>,
    ) -> Result<(), ReplayError> {
        let pair = match (expected, actual) {
            (RecordedValue::Unit, ValueRef::Unit) => None,
            (RecordedValue::Bool(a), ValueRef::Bool(b)) if *a == b => None,
            (RecordedValue::I64(a), ValueRef::I64(b)) if *a == b => None,
            (RecordedValue::U64(a), ValueRef::U64(b)) if *a == b => None,
            (RecordedValue::F64(a), ValueRef::F64(b)) if *a == b.to_bits() => None,
            (RecordedValue::I32(a), ValueRef::I32(b)) if *a == b => None,
            (RecordedValue::U32(a), ValueRef::U32(b)) if *a == b => None,
            (RecordedValue::F32(a), ValueRef::F32(b)) if *a == b.to_bits() => None,
            (RecordedValue::Decimal(a), ValueRef::Decimal(b)) if a == b => None,
            (RecordedValue::Bytes(a), ValueRef::Bytes(b)) if a.as_ref() == b => None,
            (RecordedValue::Str(a), ValueRef::Str(b)) if a.as_ref() == b => None,
            (RecordedValue::Obj(a), ValueRef::Obj(b)) if *a == b => None,
            (RecordedValue::Func(a), ValueRef::Func(b)) if *a == b => None,
            (RecordedValue::Agg(id), ValueRef::Agg(handle)) => Some((*id, handle)),
            (RecordedValue::Closure { func, env }, ValueRef::Closure(value))
                if *func == value.func =>
            {
                Some((*env, value.env))
            }
            _ => return Err(self.mismatch(Divergence::Value { aggregate, index })),
        };
        let Some((id, handle)) = pair else {
            return Ok(());
        };
        if self.bind(id, handle)? {
            work.push((id, handle));
        }
        Ok(())
    }

    fn matches<'a>(
        &mut self,
        record: &Recording,
        expected: &[RecordedValue],
        actual: impl IntoIterator<Item = ValueRef<'a>>,
        heap: &'a AggHeap,
    ) -> Result<(), ReplayError> {
        let actual = actual.into_iter();
        let mut work = Vec::new();
        let mut count = 0;
        for (index, value) in actual.enumerate() {
            if let Some(expected) = expected.get(index) {
                self.match_value(expected, value, None, index, &mut work)?;
            }
            count += 1;
        }
        if count != expected.len() {
            return Err(self.mismatch(Divergence::Arity {
                expected: expected.len(),
                actual: count,
            }));
        }
        while let Some((id, handle)) = work.pop() {
            let node = record
                .aggregate(id)
                .ok_or_else(|| self.mismatch(Divergence::UnresolvedAggregate { aggregate: id }))?;
            let actual_kind = heap.agg_type(handle).map_err(ReplayError::Aggregate)?;
            if !same_kind(record, node.kind, heap, actual_kind) {
                return Err(self.mismatch(Divergence::Value {
                    aggregate: Some(id),
                    index: 0,
                }));
            }
            let count = match actual_kind {
                AggType::Tuple { .. } => heap.tuple_len(handle),
                AggType::Struct { .. } => heap.struct_field_count(handle),
                AggType::Array { .. } => heap.array_len(handle),
            }
            .map_err(ReplayError::Aggregate)?;
            if count != node.values.len() {
                return Err(self.mismatch(Divergence::Arity {
                    expected: node.values.len(),
                    actual: count,
                }));
            }
            for (index, expected) in node.values.iter().enumerate() {
                let value = match actual_kind {
                    AggType::Tuple { .. } => heap.tuple_get_ref(handle, index),
                    AggType::Struct { .. } => heap.struct_get_ref(handle, index),
                    AggType::Array { .. } => heap.array_get_ref(handle, index),
                }
                .map_err(ReplayError::Aggregate)?;
                self.match_value(
                    expected,
                    ValueRef::from_value(value),
                    Some(id),
                    index,
                    &mut work,
                )?;
            }
        }
        Ok(())
    }

    fn materialize(
        &mut self,
        record: &Recording,
        values: &[RecordedValue],
        heap: &AggHeap,
    ) -> Result<Vec<Value>, ReplayError> {
        let mut output = Vec::with_capacity(values.len());
        for value in values {
            output.push(self.materialize_value(record, value, heap)?);
        }
        Ok(output)
    }

    fn materialize_value(
        &mut self,
        record: &Recording,
        value: &RecordedValue,
        heap: &AggHeap,
    ) -> Result<Value, ReplayError> {
        let reference = match value {
            RecordedValue::Agg(id) => Some(*id),
            RecordedValue::Closure { env, .. } => Some(*env),
            _ => None,
        };
        if let Some(id) = reference
            && !self.bindings.contains_key(&id)
        {
            // The VM appends guest-created nodes until root commit. Replaying the same
            // guest allocations preserves their ordinal relative to the initial heap,
            // even when only observed initial nodes were restored. Check contents/aliasing
            // before using this mapping; no host mutation or guessed persistent ID needed.
            let node = &record.arena.nodes[id.0 as usize];
            let handle = node
                .created_offset
                .and_then(|offset| self.initial_count.checked_add(offset))
                .map(AggHandle)
                .ok_or_else(|| self.mismatch(Divergence::UnresolvedAggregate { aggregate: id }))?;
            self.matches(
                record,
                core::slice::from_ref(value),
                [match value {
                    RecordedValue::Agg(_) => ValueRef::Agg(handle),
                    RecordedValue::Closure { func, .. } => ValueRef::Closure(Closure {
                        func: *func,
                        env: handle,
                    }),
                    _ => unreachable!(),
                }],
                heap,
            )?;
        }
        Ok(match value {
            RecordedValue::Unit => Value::Unit,
            RecordedValue::Bool(value) => Value::Bool(*value),
            RecordedValue::I64(value) => Value::I64(*value),
            RecordedValue::U64(value) => Value::U64(*value),
            RecordedValue::F64(value) => Value::F64(f64::from_bits(*value)),
            RecordedValue::I32(value) => Value::I32(*value),
            RecordedValue::U32(value) => Value::U32(*value),
            RecordedValue::F32(value) => Value::F32(f32::from_bits(*value)),
            RecordedValue::Decimal(value) => Value::Decimal(*value),
            RecordedValue::Bytes(value) => Value::Bytes(value.to_vec()),
            RecordedValue::Str(value) => Value::Str(value.as_ref().into()),
            RecordedValue::Obj(value) => Value::Obj(*value),
            RecordedValue::Func(value) => Value::Func(*value),
            RecordedValue::Agg(id) => Value::Agg(self.bindings[id]),
            RecordedValue::Closure { func, env } => Value::Closure(Closure {
                func: *func,
                env: self.bindings[env],
            }),
        })
    }
}

enum Delivery {
    CallGuest { callee: Value, args: Vec<Value> },
    Host(Result<(Vec<Value>, u64), HostError>),
}
fn restore_construction(
    record: &Recording,
    state: &mut State,
    request: &mut crate::vm::PendingHostCall<'_, '_, NoReplayEffects<'_>>,
    work: crate::vm::DataWork,
    constructed: &[AggregateId],
) -> Result<(), ReplayError> {
    // A recorded debit may include discarded staging, but cannot be smaller than the
    // nodes/fields and immediate payloads it asks replay to reconstruct.
    let mut minimum = crate::vm::DataWork::default();
    for &id in constructed {
        let node = record
            .aggregate(id)
            .ok_or_else(|| state.mismatch(Divergence::UnresolvedAggregate { aggregate: id }))?;
        minimum.aggregate = minimum
            .aggregate
            .checked_add(
                u64::try_from(node.values.len())
                    .ok()
                    .and_then(|fields| fields.checked_add(1))
                    .ok_or_else(|| state.mismatch(Divergence::Outcome))?,
            )
            .ok_or_else(|| state.mismatch(Divergence::Outcome))?;
        for value in node.values {
            let bytes = match value {
                RecordedValue::Bytes(bytes) => bytes.len(),
                RecordedValue::Str(text) => text.len(),
                _ => 0,
            };
            minimum.payload = minimum
                .payload
                .checked_add(u64::try_from(bytes).map_err(|_| state.mismatch(Divergence::Outcome))?)
                .ok_or_else(|| state.mismatch(Divergence::Outcome))?;
        }
    }
    if work.aggregate < minimum.aggregate || work.payload < minimum.payload {
        return Err(state.mismatch(Divergence::Outcome));
    }
    request
        .restore_host_work(work)
        .map_err(|_| state.mismatch(Divergence::Outcome))?;
    for &id in constructed {
        let node = record
            .aggregate(id)
            .ok_or_else(|| state.mismatch(Divergence::UnresolvedAggregate { aggregate: id }))?;
        let values = state.materialize(record, node.values, request.aggregates())?;
        let kind = match node.kind {
            AggType::Tuple { .. } => node.kind,
            AggType::Struct { shape } | AggType::Array { shape } => {
                let shape = record.shape(shape).ok_or_else(|| {
                    state.mismatch(Divergence::UnresolvedAggregate { aggregate: id })
                })?;
                let shape = request
                    .intern_shape(shape.clone())
                    .map_err(ReplayError::Aggregate)?;
                match node.kind {
                    AggType::Struct { .. } => AggType::Struct { shape },
                    _ => AggType::Array { shape },
                }
            }
        };
        let handle = request
            .restore_host_node(kind, values)
            .map_err(ReplayError::Aggregate)?;
        state.bind(id, handle)?;
    }
    Ok(())
}
/// Whether a recorded node kind matches a replayed one, comparing shapes structurally.
fn same_kind(record: &Recording, recorded: AggType, heap: &AggHeap, actual: AggType) -> bool {
    match (recorded, actual) {
        (AggType::Tuple { arity: a }, AggType::Tuple { arity: b }) => a == b,
        (AggType::Struct { shape: a }, AggType::Struct { shape: b })
        | (AggType::Array { shape: a }, AggType::Array { shape: b }) => {
            record.shape(a).is_some_and(|a| heap.shape(b) == Some(a))
        }
        _ => false,
    }
}

fn check_created(
    record: &Recording,
    state: &mut State,
    constructed: &[AggregateId],
    created: &core::ops::Range<u32>,
) -> Result<(), ReplayError> {
    if constructed.len() != (created.end - created.start) as usize {
        return Err(state.mismatch(Divergence::Outcome));
    }
    for (&id, handle) in constructed.iter().zip(created.clone()) {
        let offset = record
            .arena
            .nodes
            .get(id.0 as usize)
            .and_then(|node| node.created_offset);
        if offset != handle.checked_sub(state.initial_count) {
            return Err(state.mismatch(Divergence::Identity { aggregate: id }));
        }
        state.bind(id, AggHandle(handle))?;
    }
    Ok(())
}
/// Checks that repeating a recorded install produced the recorded unit and tag bindings.
fn check_install(
    state: &State,
    unit: &UnitRecord,
    installed: Result<UnitId, InstallError>,
    units: Units<'_>,
) -> Result<(), ReplayError> {
    let actual = installed.ok();
    if actual != Some(unit.unit) || units.tags(unit.unit) != Some(&*unit.tags) {
        return Err(state.mismatch(Divergence::Unit {
            expected: unit.unit,
            actual,
        }));
    }
    Ok(())
}

/// Checks that a repeated relink left the link where the recording says it pointed.
fn check_relink(
    state: &State,
    relink: &RecordedRelink,
    units: Units<'_>,
) -> Result<(), ReplayError> {
    check_link(
        state,
        units,
        relink.unit,
        relink.link,
        relink.target,
        relink.guard,
    )
}

/// Checks that `link` of `unit` names `target` behind `guard`.
fn check_link(
    state: &State,
    units: Units<'_>,
    unit: UnitId,
    link: LinkId,
    target: FuncRef,
    guard: Option<LinkGuard>,
) -> Result<(), ReplayError> {
    let actual = units
        .links(unit)
        .and_then(|links| links.get(link.0 as usize).copied());
    if actual != Some(target) {
        return Err(state.mismatch(Divergence::Relink {
            unit,
            link,
            expected: target,
            actual,
        }));
    }
    let actual = units
        .link_guards(unit)
        .and_then(|guards| guards.get(link.0 as usize).copied());
    if actual != Some(guard) {
        return Err(state.mismatch(Divergence::Guard { unit, link }));
    }
    Ok(())
}

/// Points every link of `unit` where the recording found it, checking that each now does.
fn restore_links(
    state: &State,
    vm: &mut Vm<NoReplayEffects<'_>>,
    unit: &UnitRecord,
) -> Result<(), ReplayError> {
    for (index, (&target, &guard)) in unit.links.iter().zip(&unit.guards).enumerate() {
        let link = LinkId(u32::try_from(index).expect("verified link count"));
        // A failure leaves the old target and guard, which the check below reports.
        let _ = match guard {
            None => vm.relink(unit.unit, link, target).map(drop),
            Some(guard) => vm.relink_guarded(unit.unit, link, guard, target).map(drop),
        };
        check_link(state, vm.units(), unit.unit, link, target, guard)?;
    }
    Ok(())
}

/// Checks a host object query against the next recorded one, whose answer the replay host
/// delivered, and counts it.
fn check_query(
    record: &Recording,
    state: &mut State,
    location: TraceLocation,
    object: Obj,
    answer: ObjectAnswer,
) -> Result<(), ReplayError> {
    let index = state.queries;
    state.boundary = ReplayBoundary::ObjectQuery { index };
    state.location = Some(location);
    let recorded = record.queries.get(index).ok_or_else(|| {
        state.mismatch(Divergence::ObjectQueries {
            expected: record.queries.len(),
            actual: index + 1,
        })
    })?;
    if recorded.location != location {
        return Err(state.mismatch(Divergence::Location {
            expected: recorded.location,
            actual: Some(location),
        }));
    }
    if recorded.object != object {
        return Err(state.mismatch(Divergence::Object {
            expected: recorded.object,
            actual: object,
        }));
    }
    // The location fixes the instruction, and so the kind of query.
    debug_assert_eq!(
        recorded.answer, answer,
        "replay delivered the recorded answer"
    );
    state.queries += 1;
    Ok(())
}

/// Checks that the next recorded host object query was asked at `location` about `object`,
/// as [`check_query`] does, and returns its answer, or `None` past the record, which
/// [`check_query`] then reports. It counts nothing.
fn check_place(
    record: &Recording,
    state: &mut State,
    location: TraceLocation,
    object: Obj,
) -> Result<Option<ObjectAnswer>, ReplayError> {
    let index = state.queries;
    state.boundary = ReplayBoundary::ObjectQuery { index };
    state.location = Some(location);
    let Some(recorded) = record.queries.get(index) else {
        return Ok(None);
    };
    if recorded.location != location {
        return Err(state.mismatch(Divergence::Location {
            expected: recorded.location,
            actual: Some(location),
        }));
    }
    if recorded.object != object {
        return Err(state.mismatch(Divergence::Object {
            expected: recorded.object,
            actual: object,
        }));
    }
    Ok(Some(recorded.answer))
}

/// Whether two field values are the same, comparing floats by their bits, as replay compares
/// every value: a NaN is the same NaN, and `-0.0` is not `0.0`.
fn same_values(recorded: Option<&Value>, replayed: Option<&Value>) -> bool {
    match (recorded, replayed) {
        (Some(Value::F64(a)), Some(Value::F64(b))) => a.to_bits() == b.to_bits(),
        (Some(Value::F32(a)), Some(Value::F32(b))) => a.to_bits() == b.to_bits(),
        (recorded, replayed) => recorded == replayed,
    }
}

fn check_sequence(state: &State, expected: usize) -> Result<(), ReplayError> {
    if state.sequence != expected {
        return Err(state.mismatch(Divergence::ObservationOrder {
            expected,
            actual: state.sequence,
        }));
    }
    Ok(())
}

/// Where replay repeats installs and relinks: a waiting host request or a waiting suspension.
trait Installs {
    fn install_recorded(&mut self, unit: &UnitRecord) -> Result<UnitId, InstallError>;
    fn relink(&mut self, relink: &RecordedRelink) -> Result<(), RelinkError>;
    fn units(&self) -> Units<'_>;
    /// Defines a recorded tag; only the VM between turns can.
    fn define_tag(&mut self, _tag: &TagRecord) -> Option<TagRef> {
        None
    }
}
impl Installs for crate::vm::PendingHostCall<'_, '_, NoReplayEffects<'_>> {
    fn install_recorded(&mut self, unit: &UnitRecord) -> Result<UnitId, InstallError> {
        Self::install_with_imports(self, Arc::clone(&unit.program), &unit.guest_imports)
    }
    fn relink(&mut self, relink: &RecordedRelink) -> Result<(), RelinkError> {
        let RecordedRelink {
            unit, link, target, ..
        } = *relink;
        match relink.guard {
            None => Self::relink(self, unit, link, target).map(drop),
            Some(guard) => Self::relink_guarded(self, unit, link, guard, target).map(drop),
        }
    }
    fn units(&self) -> Units<'_> {
        Self::units(self)
    }
}
impl Installs for crate::vm::PendingSuspension<'_, '_, NoReplayEffects<'_>> {
    fn install_recorded(&mut self, unit: &UnitRecord) -> Result<UnitId, InstallError> {
        Self::install_with_imports(self, Arc::clone(&unit.program), &unit.guest_imports)
    }
    fn relink(&mut self, relink: &RecordedRelink) -> Result<(), RelinkError> {
        let RecordedRelink {
            unit, link, target, ..
        } = *relink;
        match relink.guard {
            None => Self::relink(self, unit, link, target).map(drop),
            Some(guard) => Self::relink_guarded(self, unit, link, guard, target).map(drop),
        }
    }
    fn units(&self) -> Units<'_> {
        Self::units(self)
    }
}
impl<H: Host> Installs for Vm<H> {
    fn install_recorded(&mut self, unit: &UnitRecord) -> Result<UnitId, InstallError> {
        Self::install_with_imports(self, Arc::clone(&unit.program), &unit.guest_imports)
    }
    fn relink(&mut self, relink: &RecordedRelink) -> Result<(), RelinkError> {
        let RecordedRelink {
            unit, link, target, ..
        } = *relink;
        match relink.guard {
            None => Self::relink(self, unit, link, target).map(drop),
            Some(guard) => Self::relink_guarded(self, unit, link, guard, target).map(drop),
        }
    }
    fn units(&self) -> Units<'_> {
        Self::units(self)
    }
    fn define_tag(&mut self, tag: &TagRecord) -> Option<TagRef> {
        self.define_tag_with_results(&tag.name, &tag.payload, &tag.results)
            .ok()
    }
}

/// Repeats one recorded install, relink or tag definition, checking its outcome.
fn repeat_store(
    state: &State,
    record: &Recording,
    store: &Store,
    request: &mut impl Installs,
) -> Result<(), ReplayError> {
    match store {
        Store::Unit(index) => {
            let unit = &record.units[*index];
            let installed = request.install_recorded(unit);
            check_install(state, unit, installed, request.units())
        }
        Store::Relink(relink) => {
            // A failure leaves the old target, which the check reports.
            let _ = request.relink(relink);
            check_relink(state, relink, request.units())
        }
        Store::Tag(tag) => check_tag(state, tag, request.define_tag(tag)),
    }
}

/// Checks that defining a recorded tag gave it its recorded identity.
fn check_tag(state: &State, tag: &TagRecord, defined: Option<TagRef>) -> Result<(), ReplayError> {
    if defined == Some(tag.tag) {
        Ok(())
    } else {
        Err(state.mismatch(Divergence::Tag {
            expected: tag.tag,
            actual: defined,
        }))
    }
}

/// A recorded answer to a yielded suspension, ready to deliver.
enum Reply {
    Resume(Vec<Value>),
    Throw(TagRef, Vec<Value>),
    Discard,
}

struct RecordedHost<'a> {
    record: &'a Recording,
    state: Rc<RefCell<State>>,
}
impl RecordedHost<'_> {
    /// Repeats the installs and relinks recorded before the next observation, while the
    /// request waits.
    ///
    /// No state borrow is held across an install or relink: each reports a [`ValueEvent`].
    fn install_due(&mut self, request: &mut impl Installs) -> Result<(), ReplayError> {
        loop {
            let store = {
                let state = self.state.borrow();
                if let Some(error) = &state.error {
                    return Err(error.clone());
                }
                match self.record.store.get(state.stored) {
                    Some(store)
                        if store
                            .during(&self.record.units)
                            .is_some_and(|before| before <= state.sequence) =>
                    {
                        store
                    }
                    _ => return Ok(()),
                }
            };
            // Repeat without a state borrow, then check under one.
            match store {
                Store::Unit(index) => {
                    let unit = &self.record.units[*index];
                    let installed = request.install_recorded(unit);
                    let mut state = self.state.borrow_mut();
                    state.boundary = ReplayBoundary::Store {
                        index: state.stored,
                    };
                    check_install(&state, unit, installed, request.units())?;
                }
                Store::Relink(relink) => {
                    let _ = request.relink(relink);
                    let mut state = self.state.borrow_mut();
                    state.boundary = ReplayBoundary::Store {
                        index: state.stored,
                    };
                    check_relink(&state, relink, request.units())?;
                }
                Store::Tag(tag) => {
                    // Tags are defined between turns, where replay repeats them.
                    let state = self.state.borrow();
                    check_tag(&state, tag, request.define_tag(tag))?;
                }
            }
            self.state.borrow_mut().stored += 1;
        }
    }

    /// The recorded answer to the suspension waiting now, after repeating installs before it.
    fn answer(
        &mut self,
        pending: &mut crate::vm::PendingSuspension<'_, '_, NoReplayEffects<'_>>,
    ) -> Result<Reply, ReplayError> {
        self.install_due(pending)?;
        let mut state = self.state.borrow_mut();
        if let Some(error) = &state.error {
            return Err(error.clone());
        }
        // The yielded event was checked against the record when it was observed.
        let index = state.answered;
        state.boundary = ReplayBoundary::Suspension { index };
        state.location = Some(pending.location());
        let answer = self
            .record
            .suspensions
            .get(index)
            .filter(|_| index + 1 == state.suspensions)
            .and_then(|yielded| yielded.answer.as_ref())
            .ok_or_else(|| state.mismatch(Divergence::Outcome))?;
        state.answered += 1;
        let heap = pending.aggregates();
        Ok(match answer {
            Answer::Resumed(values) => Reply::Resume(state.materialize(
                self.record,
                self.record.arena.slice(values),
                heap,
            )?),
            Answer::Threw { tag, payload } => Reply::Throw(
                *tag,
                state.materialize(self.record, self.record.arena.slice(payload), heap)?,
            ),
            Answer::Discarded => Reply::Discard,
        })
    }

    fn invoke(
        &mut self,
        request: &mut crate::vm::PendingHostCall<'_, '_, NoReplayEffects<'_>>,
    ) -> Result<Delivery, ReplayError> {
        self.install_due(request)?;
        let mut state = self.state.borrow_mut();
        if let Some(error) = &state.error {
            return Err(error.clone());
        }
        state.location = Some(request.location());
        if let Some(command) = self.record.commands.get(state.commands)
            && command.sequence <= state.sequence
        {
            state.boundary = ReplayBoundary::ControlCommand {
                index: state.commands,
            };
            check_sequence(&state, command.sequence)?;
            if command.location != request.location() {
                return Err(state.mismatch(Divergence::Location {
                    expected: command.location,
                    actual: Some(request.location()),
                }));
            }
            if !self.record.frames.is_empty() && command.frame != state.top {
                return Err(state.mismatch(Divergence::CallStack));
            }
            let (work, constructed) = command.action.construction();
            restore_construction(self.record, &mut state, request, work, constructed)?;
            return match &command.action {
                Action::CallGuest { callee, args, .. } => {
                    let callee = state.materialize_value(
                        self.record,
                        &self.record.arena.values[*callee],
                        request.aggregates(),
                    )?;
                    let args = state.materialize(
                        self.record,
                        self.record.arena.slice(args),
                        request.aggregates(),
                    )?;
                    Ok(Delivery::CallGuest { callee, args })
                }
            };
        }
        let index = state.calls;
        state.boundary = ReplayBoundary::HostCall { index };
        let call = self.record.calls.get(index).ok_or_else(|| {
            state.mismatch(Divergence::HostCalls {
                expected: self.record.calls.len(),
                actual: index + 1,
            })
        })?;
        check_sequence(&state, call.sequence)?;
        if request.location() != call.location {
            return Err(state.mismatch(Divergence::Location {
                expected: call.location,
                actual: state.location,
            }));
        }
        if !self.record.frames.is_empty() && call.frame != state.top {
            return Err(state.mismatch(Divergence::CallStack));
        }
        let import = request.import();
        if import != call.import {
            return Err(state.mismatch(Divergence::Import {
                expected: call.import,
                actual: import,
            }));
        }
        state.matches(
            self.record,
            self.record.arena.slice(&call.args),
            request.arguments(),
            request.aggregates(),
        )?;
        restore_construction(
            self.record,
            &mut state,
            request,
            call.work,
            &call.constructed,
        )?;
        match &call.outcome {
            CallOutcome::Failed(error) => Ok(Delivery::Host(Err(error.clone()))),
            CallOutcome::Returned { values, fuel } => {
                let values = state.materialize(
                    self.record,
                    self.record.arena.slice(values),
                    request.aggregates(),
                )?;
                Ok(Delivery::Host(Ok((values, *fuel))))
            }
            CallOutcome::Threw { tag, payload } => {
                let payload = state.materialize(
                    self.record,
                    self.record.arena.slice(payload),
                    request.aggregates(),
                )?;
                Ok(Delivery::Host(Err(HostError::throw(*tag, payload))))
            }
        }
    }
}

/// The replay VM's host: it has no effects, and answers only host object queries, with
/// recorded answers.
struct NoReplayEffects<'a> {
    queries: &'a [RecordedObjectQuery],
    /// The recorded bytes that [`ObjectAnswer::Bytes`] indexes.
    object_bytes: &'a [Arc<[u8]>],
    /// The recorded values that [`ObjectAnswer::Field`] and [`ObjectAnswer::FieldSet`] index.
    object_values: &'a [Value],
    state: Rc<RefCell<State>>,
}
impl NoReplayEffects<'_> {
    fn next_answer(&self) -> Option<ObjectAnswer> {
        let state = self.state.borrow();
        self.queries
            .get(state.queries)
            .map(|recorded| recorded.answer)
    }
}
impl Host for NoReplayEffects<'_> {
    fn call(
        &mut self,
        _: &str,
        _: SigHash,
        _: &[ValueRef<'_>],
        _: &mut [Value],
        _: HostContext<'_, '_>,
    ) -> Result<u64, HostError> {
        unreachable!("checked replay delivers recorded outcomes through yielded host requests")
    }

    /// The next recorded key. The checking sink compares the query with the record when it
    /// is observed, and counts it; a query beyond the record, or of another kind, gets no key
    /// and diverges there.
    fn object_key(&self, _: Obj) -> Option<u64> {
        match self.next_answer()? {
            ObjectAnswer::Key(key) => key,
            ObjectAnswer::Converted { .. }
            | ObjectAnswer::Bytes(_)
            | ObjectAnswer::Field { .. }
            | ObjectAnswer::FieldSet { .. } => None,
        }
    }

    /// The next recorded conversion, checked like [`Self::object_key`]'s keys.
    fn convert_object(&self, _: Obj, _: crate::module::HostTypeId) -> Option<Obj> {
        match self.next_answer()? {
            ObjectAnswer::Converted { converted, .. } => converted,
            ObjectAnswer::Key(_)
            | ObjectAnswer::Bytes(_)
            | ObjectAnswer::Field { .. }
            | ObjectAnswer::FieldSet { .. } => None,
        }
    }

    /// The recorded copy of the object's bytes: the one an earlier read since host code last
    /// ran delivered, or else the next query's, checked like [`Self::object_key`]'s keys.
    fn object_bytes<R>(&self, object: Obj, read: impl FnOnce(Option<&[u8]>) -> R) -> R {
        read(self.recorded_bytes(object))
    }

    /// The next recorded field value, checked like [`Self::object_key`]'s keys.
    fn object_field(&self, _: Obj, _: u32) -> Option<Value> {
        match self.next_answer()? {
            ObjectAnswer::Field { value, .. } => self.object_values.get(value?).cloned(),
            _ => None,
        }
    }

    /// The next recorded store's answer, without storing anything: the checking sink compares
    /// the store with the record when it is observed.
    fn set_object_field(&mut self, _: Obj, _: u32, _: Value) -> bool {
        matches!(
            self.next_answer(),
            Some(ObjectAnswer::FieldSet { accepted: true, .. })
        )
    }
}

impl NoReplayEffects<'_> {
    /// See [`Host::object_bytes`] on this type.
    fn recorded_bytes(&self, object: Obj) -> Option<&[u8]> {
        let seen = self
            .state
            .borrow()
            .object_bytes_seen
            .get(&super::object_id(object))
            .copied();
        let index = match seen {
            Some(index) => index,
            None => match self.next_answer()? {
                ObjectAnswer::Bytes(index) => index?,
                ObjectAnswer::Key(_)
                | ObjectAnswer::Converted { .. }
                | ObjectAnswer::Field { .. }
                | ObjectAnswer::FieldSet { .. } => return None,
            },
        };
        self.object_bytes.get(index).map(|bytes| &**bytes)
    }
}

struct Check<'a> {
    record: &'a Recording,
    state: Rc<RefCell<State>>,
}
impl TraceSink for Check<'_> {
    fn wants_registers(&self, location: TraceLocation, phase: crate::trace::RegisterPhase) -> bool {
        let state = self.state.borrow();
        let Some(step) = state
            .pending
            .last()
            .copied()
            .and_then(|index| self.record.instruction(index))
        else {
            return false;
        };
        step.location == location
            && match phase {
                crate::trace::RegisterPhase::Inputs => !step.inputs.is_empty(),
                crate::trace::RegisterPhase::Outputs => !step.outputs.is_empty(),
            }
    }

    fn registers(&mut self, _: &Module, event: crate::trace::RegisterEvent<'_>) {
        let mut state = self.state.borrow_mut();
        if state.error.is_some() {
            return;
        }
        let Some(index) = state.pending.last().copied() else {
            return;
        };
        let Some(step) = self.record.instruction(index) else {
            return;
        };
        let expected = match event.phase {
            crate::trace::RegisterPhase::Inputs => step.inputs,
            crate::trace::RegisterPhase::Outputs => step.outputs,
        };
        state.boundary = ReplayBoundary::Instruction { index };
        let mut actual = event
            .values
            .iter()
            .filter(|(reg, _)| expected.iter().any(|(wanted, _)| wanted == *reg));
        for (reg, value) in expected.iter() {
            let Some((actual_reg, Some(actual_value))) = actual.next() else {
                state.error = Some(state.mismatch(Divergence::Instruction));
                return;
            };
            if reg != actual_reg {
                state.error = Some(state.mismatch(Divergence::Instruction));
                return;
            }
            if let Err(error) = state.matches(
                self.record,
                core::slice::from_ref(value),
                core::iter::once(actual_value),
                event.aggregates,
            ) {
                state.error = Some(error);
                return;
            }
        }
        if actual.next().is_some() {
            state.error = Some(state.mismatch(Divergence::Instruction));
        }
    }
    fn scope_enter(
        &mut self,
        _: &Module,
        kind: ScopeKind,
        depth: usize,
        location: TraceLocation,
        _: Option<SpanId>,
    ) {
        let ScopeKind::CallFrame {
            func: callee,
            caller,
        } = kind
        else {
            return;
        };
        let mut state = self.state.borrow_mut();
        if state.error.is_some() {
            return;
        }
        let expected = self.record.frames.get(state.frames);
        if !expected.is_some_and(|frame| {
            (frame.func, frame.caller, frame.parent, frame.depth as usize)
                == (callee, caller, state.top, depth)
        }) {
            state.boundary = ReplayBoundary::Completion;
            state.location = caller.or(Some(location));
            state.error = Some(state.mismatch(Divergence::CallStack));
            return;
        }
        state.top = crate::recording::frames::FrameId::new(state.frames);
        state.frames += 1;
    }

    fn scope_exit(
        &mut self,
        _: &Module,
        kind: ScopeKind,
        _: usize,
        _: TraceLocation,
        _: Option<SpanId>,
        outcome: TraceOutcome<'_>,
    ) {
        if !matches!(kind, ScopeKind::CallFrame { .. }) {
            return;
        }
        let mut state = self.state.borrow_mut();
        if state.error.is_some() {
            return;
        }
        if matches!(outcome, TraceOutcome::Trap(_)) && state.final_top.is_none() {
            state.final_top = state.top;
        }
        state.top = state
            .top
            .and_then(|top| self.record.frames[top.index()].parent);
    }

    fn instr(
        &mut self,
        _: &Module,
        location: TraceLocation,
        _: Pc,
        _: Option<SpanId>,
        opcode: u16,
    ) {
        let mut state = self.state.borrow_mut();
        state.location = Some(location);
        let index = state.instructions;
        state.instructions = state.instructions.saturating_add(1);
        if state.error.is_some() {
            return;
        }
        if let Some(history) = &self.record.history {
            state.boundary = ReplayBoundary::Instruction { index };
            if let Some(step) = history.steps.get(index) {
                if step.location != location
                    || step.opcode != opcode
                    || step.frame.is_some_and(|frame| Some(frame) != state.top)
                    || step.parent
                        != state
                            .pending
                            .last()
                            .copied()
                            .filter(|&parent| parent < history.steps.len())
                {
                    state.error = Some(state.mismatch(Divergence::Instruction));
                }
            } else if history.status == crate::recording::InstructionStatus::Complete {
                state.error = Some(state.mismatch(Divergence::Instruction));
            }
        }
        if self.record.history.is_some() {
            state.pending.push(index);
        }
    }

    fn instr_end(
        &mut self,
        _: &Module,
        location: TraceLocation,
        next: Option<TraceLocation>,
        outcome: TraceOutcome<'_>,
    ) {
        let mut state = self.state.borrow_mut();
        if state.error.is_some() {
            return;
        }
        let Some(index) = state.pending.pop() else {
            return;
        };
        let Some(step) = self
            .record
            .history
            .as_ref()
            .and_then(|h| h.steps.get(index))
        else {
            return;
        };
        let actual = match outcome {
            TraceOutcome::Ok => crate::recording::InstructionOutcome::Completed,
            TraceOutcome::Trap(_) => crate::recording::InstructionOutcome::Trapped,
            TraceOutcome::Caught { depth } => {
                crate::recording::InstructionOutcome::Caught { depth }
            }
            TraceOutcome::Cancelled | TraceOutcome::Suspended => {
                state.boundary = ReplayBoundary::Instruction { index };
                state.error = Some(state.mismatch(Divergence::Instruction));
                return;
            }
        };
        if step.outcome != crate::recording::InstructionOutcome::Pending
            && (step.location != location || step.next != next || step.outcome != actual)
        {
            state.boundary = ReplayBoundary::Instruction { index };
            state.error = Some(state.mismatch(Divergence::Instruction));
        }
    }
    fn values(&mut self, _: &Module, event: ValueEvent<'_>) {
        let mut state = self.state.borrow_mut();
        super::expire_object_bytes(&mut state.object_bytes_seen, &event);
        if state.error.is_some() {
            return;
        }
        let result = (|| -> Result<(), ReplayError> {
            match event {
                // Recorded installs are repeated and checked where they happen.
                ValueEvent::Entry { .. }
                | ValueEvent::Installed { .. }
                | ValueEvent::Relinked { .. } => {}
                // Replay drives its own turn and never collects it. It saves and resumes
                // it where the recording did, and checks that in the driver.
                ValueEvent::Collected { .. }
                | ValueEvent::Saved { .. }
                | ValueEvent::Resumed { .. } => {}
                ValueEvent::HostCall {
                    location,
                    host_sig,
                    args,
                    outcome: _,
                    work,
                    created,
                    aggregates,
                } => {
                    let index = state.calls;
                    state.boundary = ReplayBoundary::HostCall { index };
                    state.location = Some(location);
                    let call = self.record.calls.get(index).ok_or_else(|| {
                        state.mismatch(Divergence::HostCalls {
                            expected: self.record.calls.len(),
                            actual: index + 1,
                        })
                    })?;
                    check_sequence(&state, call.sequence)?;
                    if call.location != location {
                        return Err(state.mismatch(Divergence::Location {
                            expected: call.location,
                            actual: Some(location),
                        }));
                    }
                    if call.import != host_sig {
                        return Err(state.mismatch(Divergence::Import {
                            expected: call.import,
                            actual: host_sig,
                        }));
                    }
                    if call.work != work {
                        return Err(state.mismatch(Divergence::Outcome));
                    }
                    check_created(self.record, &mut state, &call.constructed, created)?;
                    state.matches(
                        self.record,
                        self.record.arena.slice(&call.args),
                        args.iter().copied(),
                        aggregates,
                    )?;
                    state.calls += 1;
                    state.sequence += 1;
                }
                ValueEvent::ObjectKey {
                    location,
                    object,
                    key,
                } => check_query(
                    self.record,
                    &mut state,
                    location,
                    object,
                    ObjectAnswer::Key(key),
                )?,
                ValueEvent::ObjectConversion {
                    location,
                    object,
                    to,
                    converted,
                } => check_query(
                    self.record,
                    &mut state,
                    location,
                    object,
                    ObjectAnswer::Converted { to, converted },
                )?,
                ValueEvent::ObjectField {
                    location,
                    object,
                    field,
                    value,
                } => {
                    // Where it was read first, then what: a replay that reads elsewhere
                    // diverges there, whatever field it reads.
                    let recorded = check_place(self.record, &mut state, location, object)?;
                    let answer = match recorded {
                        Some(ObjectAnswer::Field {
                            field: recorded_field,
                            value: index,
                        }) if recorded_field == field
                            && same_values(
                                index.and_then(|index| self.record.object_values.get(index)),
                                value,
                            ) =>
                        {
                            ObjectAnswer::Field {
                                field,
                                value: index,
                            }
                        }
                        Some(_) => {
                            return Err(state.mismatch(Divergence::ObjectField {
                                query: state.queries,
                            }));
                        }
                        None => ObjectAnswer::Field { field, value: None },
                    };
                    check_query(self.record, &mut state, location, object, answer)?;
                }
                ValueEvent::ObjectFieldSet {
                    location,
                    object,
                    field,
                    value,
                    accepted,
                } => {
                    let recorded = check_place(self.record, &mut state, location, object)?;
                    let answer = match recorded {
                        Some(ObjectAnswer::FieldSet {
                            field: recorded_field,
                            value: index,
                            accepted: recorded_accepted,
                        }) if recorded_field == field
                            && recorded_accepted == accepted
                            && same_values(self.record.object_values.get(index), Some(value)) =>
                        {
                            ObjectAnswer::FieldSet {
                                field,
                                value: index,
                                accepted,
                            }
                        }
                        Some(_) => {
                            return Err(state.mismatch(Divergence::ObjectField {
                                query: state.queries,
                            }));
                        }
                        None => ObjectAnswer::FieldSet {
                            field,
                            value: 0,
                            accepted,
                        },
                    };
                    check_query(self.record, &mut state, location, object, answer)?;
                }
                ValueEvent::ObjectBytes {
                    location,
                    object,
                    bytes,
                } => {
                    let id = super::object_id(object);
                    // A read the window's first read answered was not recorded.
                    if bytes.is_none() || !state.object_bytes_seen.contains_key(&id) {
                        // Replay delivered the copy the next recorded answer names, if any.
                        let index = match self.record.queries.get(state.queries) {
                            Some(RecordedObjectQuery {
                                answer: ObjectAnswer::Bytes(index),
                                ..
                            }) if bytes.is_some() => *index,
                            _ => None,
                        };
                        check_query(
                            self.record,
                            &mut state,
                            location,
                            object,
                            ObjectAnswer::Bytes(index),
                        )?;
                        if let Some(index) = index {
                            state.object_bytes_seen.insert(id, index);
                        }
                    }
                }
                ValueEvent::CallbackEnter {
                    location,
                    callee,
                    args,
                    work,
                    created,
                    aggregates,
                } => {
                    let index = state.commands;
                    state.boundary = ReplayBoundary::ControlCommand { index };
                    state.location = Some(location);
                    let command = self.record.commands.get(index).ok_or_else(|| {
                        state.mismatch(Divergence::ControlCommands {
                            expected: self.record.commands.len(),
                            actual: index + 1,
                        })
                    })?;
                    check_sequence(&state, command.sequence)?;
                    if command.location != location {
                        return Err(state.mismatch(Divergence::Location {
                            expected: command.location,
                            actual: Some(location),
                        }));
                    }
                    if !self.record.frames.is_empty() && command.frame != state.top {
                        return Err(state.mismatch(Divergence::CallStack));
                    }
                    let Action::CallGuest {
                        callee: expected,
                        args: expected_args,
                        work: expected_work,
                        constructed,
                        ..
                    } = &command.action;
                    if *expected_work != work {
                        return Err(state.mismatch(Divergence::Outcome));
                    }
                    check_created(self.record, &mut state, constructed, created)?;
                    state.matches(
                        self.record,
                        core::slice::from_ref(&self.record.arena.values[*expected]),
                        core::iter::once(ValueRef::from_value(callee)),
                        aggregates,
                    )?;
                    state.matches(
                        self.record,
                        self.record.arena.slice(expected_args),
                        args.iter().map(ValueRef::from_value),
                        aggregates,
                    )?;
                    state.active_commands.push(index);
                    state.commands += 1;
                    state.sequence += 1;
                }
                ValueEvent::CallbackReturn {
                    location,
                    caller,
                    values,
                    aggregates,
                } => {
                    let index = state
                        .active_commands
                        .pop()
                        .ok_or_else(|| state.mismatch(Divergence::Outcome))?;
                    state.boundary = ReplayBoundary::ControlReturn { index };
                    state.location = Some(location);
                    let command = &self.record.commands[index];
                    let Action::CallGuest { returned, .. } = &command.action;
                    let returned = returned
                        .as_ref()
                        .ok_or_else(|| state.mismatch(Divergence::Outcome))?;
                    check_sequence(&state, returned.sequence)?;
                    if caller != command.location || location != returned.location {
                        return Err(state.mismatch(Divergence::Location {
                            expected: returned.location,
                            actual: Some(location),
                        }));
                    }
                    if !self.record.frames.is_empty() && returned.frame != state.top {
                        return Err(state.mismatch(Divergence::CallStack));
                    }
                    state.matches(
                        self.record,
                        self.record.arena.slice(&returned.values),
                        values.iter().map(ValueRef::from_value),
                        aggregates,
                    )?;
                    state.sequence += 1;
                }
                ValueEvent::SuspensionYielded {
                    location,
                    tag,
                    payload,
                    aggregates,
                    ..
                } => {
                    let index = state.suspensions;
                    state.boundary = ReplayBoundary::Suspension { index };
                    state.location = Some(location);
                    let yielded = self.record.suspensions.get(index).ok_or_else(|| {
                        state.mismatch(Divergence::Suspensions {
                            expected: self.record.suspensions.len(),
                            actual: index + 1,
                        })
                    })?;
                    check_sequence(&state, yielded.sequence)?;
                    if yielded.location != location || yielded.tag != tag {
                        return Err(state.mismatch(Divergence::Location {
                            expected: yielded.location,
                            actual: Some(location),
                        }));
                    }
                    if !self.record.frames.is_empty() && yielded.frame != state.top {
                        return Err(state.mismatch(Divergence::CallStack));
                    }
                    state.matches(
                        self.record,
                        self.record.arena.slice(&yielded.payload),
                        payload.iter().copied(),
                        aggregates,
                    )?;
                    state.suspensions += 1;
                }
                ValueEvent::SuspensionAnswered {
                    location,
                    tag,
                    answer,
                    aggregates,
                } => {
                    let index = state.suspensions.wrapping_sub(1);
                    state.boundary = ReplayBoundary::Suspension { index };
                    state.location = Some(location);
                    let yielded = self
                        .record
                        .suspensions
                        .get(index)
                        .filter(|yielded| yielded.location == location && yielded.tag == tag)
                        .ok_or_else(|| state.mismatch(Divergence::Outcome))?;
                    check_sequence(&state, yielded.sequence)?;
                    match (&yielded.answer, answer) {
                        (Some(Answer::Resumed(expected)), SuspensionAnswer::Resumed { values }) => {
                            state.matches(
                                self.record,
                                self.record.arena.slice(expected),
                                values.iter().map(ValueRef::from_value),
                                aggregates,
                            )?;
                        }
                        (
                            Some(Answer::Threw {
                                tag: expected,
                                payload: recorded,
                            }),
                            SuspensionAnswer::Threw { tag, payload, .. },
                        ) if *expected == tag => {
                            state.matches(
                                self.record,
                                self.record.arena.slice(recorded),
                                payload.iter().map(ValueRef::from_value),
                                aggregates,
                            )?;
                        }
                        (Some(Answer::Discarded), SuspensionAnswer::Discarded) => {}
                        _ => return Err(state.mismatch(Divergence::Outcome)),
                    }
                    state.sequence += 1;
                }
                ValueEvent::ReturnCandidate {
                    location,
                    values,
                    aggregates,
                } => {
                    state.candidate = true;
                    state.final_top = state.top;
                    state.boundary = ReplayBoundary::ReturnCandidate;
                    state.location = Some(location);
                    match &self.record.candidate {
                        Some((expected, roots)) if *expected == location => state.matches(
                            self.record,
                            self.record.arena.slice(roots),
                            values.iter().map(ValueRef::from_value),
                            aggregates,
                        )?,
                        _ => return Err(state.mismatch(Divergence::Outcome)),
                    }
                }
                ValueEvent::Thrown {
                    location,
                    tag,
                    values,
                    aggregates,
                    ..
                } => {
                    let index = state.thrown;
                    state.thrown += 1;
                    let propagation = state.propagations;
                    state.propagations += 1;
                    state.boundary = ReplayBoundary::Thrown { index };
                    state.location = Some(location);
                    if !self
                        .record
                        .propagations
                        .get(propagation)
                        .is_some_and(|p| p.exception == index && p.location == location)
                    {
                        return Err(state.mismatch(Divergence::Outcome));
                    }
                    match self.record.thrown.get(index) {
                        Some(expected) if expected.location == location && expected.tag == tag => {
                            state.matches(
                                self.record,
                                self.record.arena.slice(&expected.values),
                                values.iter().map(ValueRef::from_value),
                                aggregates,
                            )?;
                        }
                        _ => return Err(state.mismatch(Divergence::Outcome)),
                    }
                }
                ValueEvent::Rethrown {
                    location,
                    tag,
                    exception,
                    origin,
                    ..
                } => {
                    let index = state.propagations;
                    state.propagations += 1;
                    state.boundary = ReplayBoundary::Rethrown { index };
                    state.location = Some(location);
                    let linked =
                        self.record
                            .propagations
                            .get(index)
                            .is_some_and(|p| p.exception == exception && p.location == location)
                            && self.record.thrown.get(exception).is_some_and(|thrown| {
                                thrown.tag == tag && thrown.location == origin
                            });
                    if !linked {
                        return Err(state.mismatch(Divergence::Outcome));
                    }
                }
                ValueEvent::Caught {
                    location,
                    tag,
                    handler,
                    depth,
                    region,
                    clause,
                    unwound_callbacks,
                    ..
                } => {
                    let index = state.propagations.wrapping_sub(1);
                    state.caught += 1;
                    state.boundary = ReplayBoundary::Caught { index };
                    state.location = Some(location);
                    let actual = crate::recording::Caught {
                        handler,
                        depth,
                        region,
                        clause,
                        unwound_callbacks,
                    };
                    match self.record.propagations.get(index) {
                        Some(expected)
                            if expected.location == location
                                && self.record.thrown[expected.exception].tag == tag
                                && expected.caught == Some(actual) => {}
                        _ => return Err(state.mismatch(Divergence::Outcome)),
                    }
                    let active = state
                        .active_commands
                        .len()
                        .checked_sub(unwound_callbacks)
                        .ok_or_else(|| state.mismatch(Divergence::Outcome))?;
                    state.active_commands.truncate(active);
                }
            }
            Ok(())
        })();
        if let Err(error) = result {
            state.error = Some(error);
        }
    }
}

impl Recording {
    /// Reexecutes guest code in a fresh VM and verifies its recorded boundary contract.
    ///
    /// Only discovered initial graph nodes are restored. Guest-created identities are matched
    /// across events and allocation ordinals; host results and fuel replace live host execution.
    /// The returned snapshot/trap is produced by this execution. External state and resource
    /// access side effects are not replayed. No portable archive or cross-platform float guarantee
    /// is implied; any observed value or outcome mismatch is reported.
    pub fn replay(&self) -> Result<ReplayOutcome, ReplayError> {
        self.status()
            .map_err(|fault| ReplayError::Incomplete(fault.clone()))?;
        let entry = self.entry.as_ref().expect("complete recording entry");
        let state = Rc::new(RefCell::new(State::default()));
        let mut recorded_host = RecordedHost {
            record: self,
            state: Rc::clone(&state),
        };
        let mut vm = Vm::new(
            NoReplayEffects {
                queries: &self.queries,
                object_bytes: &self.object_bytes,
                object_values: &self.object_values,
                state: Rc::clone(&state),
            },
            entry.limits.clone(),
        );
        // Frames the recorded VM's other computations held count against its frame limit.
        vm.reserve_frames(entry.resident_frames);
        // Rebuild the units and tags that existed at entry, in their original order.
        for (index, record) in self.store.iter().enumerate() {
            let mut state = state.borrow_mut();
            state.boundary = ReplayBoundary::Store { index };
            match record {
                record if record.during(&self.units).is_some() => break,
                Store::Relink(_) => unreachable!("relinks are recorded only during the run"),
                Store::Unit(unit) => {
                    let unit = &self.units[*unit];
                    let installed = vm.install_recorded(unit);
                    check_install(&state, unit, installed, vm.units())?;
                }
                Store::Tag(tag) => {
                    let defined = vm
                        .define_tag_with_results(&tag.name, &tag.payload, &tag.results)
                        .ok();
                    if defined != Some(tag.tag) {
                        return Err(state.mismatch(Divergence::Tag {
                            expected: tag.tag,
                            actual: defined,
                        }));
                    }
                }
            }
            state.stored = index + 1;
        }
        // Links may name units installed after their own, so they are restored once all exist.
        {
            let mut state = state.borrow_mut();
            state.boundary = ReplayBoundary::InitialState;
            for unit in self.units.iter().filter(|unit| unit.installed.is_none()) {
                restore_links(&state, &mut vm, unit)?;
            }
        }
        for &id in &self.initial {
            let node = self.aggregate(id).expect("complete initial node");
            let values = state
                .borrow_mut()
                .materialize(self, node.values, vm.aggregates())?;
            let heap = vm.aggregates_mut();
            let mut shape = |shape| {
                let shape = self.shape(shape).ok_or(AggError::UnknownShape)?;
                heap.intern_shape(shape.clone())
            };
            let handle = match node.kind {
                AggType::Tuple { .. } => vm.aggregates_mut().tuple_new(values),
                AggType::Struct { shape: id } => {
                    shape(id).and_then(|id| vm.aggregates_mut().struct_new(id, values))
                }
                AggType::Array { shape: id } => {
                    shape(id).and_then(|id| vm.aggregates_mut().array_new(id, values))
                }
            }
            .map_err(ReplayError::Aggregate)?;
            state.borrow_mut().bind(id, handle)?;
        }
        state.borrow_mut().initial_count = vm.aggregates().handle_end();
        let args =
            state
                .borrow_mut()
                .materialize(self, self.arena.slice(&entry.args), vm.aggregates())?;
        let mut check = Check {
            record: self,
            state: Rc::clone(&state),
        };
        let mask = TraceMask::INSTR
            | TraceMask::VALUES
            | if self
                .history
                .as_ref()
                .is_some_and(|h| !h.config.watches.is_empty())
            {
                TraceMask::REGISTERS
            } else {
                TraceMask::NONE
            }
            | if self.frames.is_empty() {
                TraceMask::NONE
            } else {
                TraceMask::CALL
            };
        // Each turn yields unhandled suspensions as its original did; replay answers them again.
        // A function, not a closure, so each turn's options borrow anew.
        fn options<'a>(yields: bool) -> crate::vm::TurnOptions<'a> {
            let options = crate::vm::TurnOptions::default().yield_host_calls();
            if yields {
                options.yield_suspensions()
            } else {
                options
            }
        }
        let mut yields = entry.yields_suspensions;
        let mut resumptions = self.resumptions.iter();
        let mut next = resumptions.next();
        let mut saved = None;
        // One pass per turn of the recorded computation: replay saves and resumes it
        // where the recording did, so each turn gets the allowance the original had.
        let result = loop {
            let mut turn = match saved.take() {
                None => match vm.start_prepaid(
                    entry.func,
                    &args,
                    options(yields).trace(mask, &mut check),
                    entry.work,
                ) {
                    Ok(turn) => turn,
                    Err(error) => break Err(error),
                },
                Some(id) => match vm.resume(id, options(yields).trace(mask, &mut check)) {
                    Ok(turn) => turn,
                    Err(_) => return Err(state.borrow().mismatch(Divergence::Outcome)),
                },
            };
            let finished = loop {
                // The recording saved its computation after this many observations and this
                // much fuel; replay runs exactly that far before saving too.
                let mut quantum = u64::MAX;
                if let Some(resumption) = next
                    && state.borrow().sequence == resumption.sequence
                {
                    let fuel = turn.work().fuel;
                    if fuel == resumption.fuel {
                        break None;
                    }
                    if fuel > resumption.fuel {
                        return Err(state.borrow().mismatch(Divergence::Outcome));
                    }
                    quantum = resumption.fuel - fuel;
                }
                let status = match turn.drive(quantum) {
                    Err(error) => break Some(Err(error)),
                    Ok(status) => status,
                };
                // A computation saved while it waited is saved before its wait is answered.
                if status != crate::vm::RunStatus::Suspended
                    && status != crate::vm::RunStatus::Complete
                    && next.is_some_and(|resumption| {
                        state.borrow().sequence == resumption.sequence
                            && turn.work().fuel == resumption.fuel
                    })
                {
                    break None;
                }
                match status {
                    crate::vm::RunStatus::Suspended | crate::vm::RunStatus::Yielded => {}
                    crate::vm::RunStatus::AwaitingHandler => {
                        let mut pending = turn
                            .pending_suspension()
                            .expect("yielded replay suspension");
                        let delivered = match recorded_host.answer(&mut pending)? {
                            Reply::Resume(values) => pending.resume(values),
                            Reply::Throw(tag, payload) => pending.resume_throw(tag, payload),
                            Reply::Discard => Err(pending.discard()),
                        };
                        if let Err(error) = delivered {
                            break Some(Err(error));
                        }
                    }
                    crate::vm::RunStatus::Complete => break Some(Ok(())),
                    crate::vm::RunStatus::AwaitingHost | crate::vm::RunStatus::CallbackReturned => {
                        let mut request = turn.pending_host_call().expect("yielded replay request");
                        let outcome = recorded_host.invoke(&mut request)?;
                        let outcome = match outcome {
                            Delivery::CallGuest { callee, args } => {
                                if let Err(error) = request.call_guest(callee, args) {
                                    break Some(Err(error));
                                }
                                continue;
                            }
                            Delivery::Host(outcome) => outcome,
                        };
                        let (mut values, outcome) = match outcome {
                            Ok((values, fuel)) => (values, Ok(fuel)),
                            Err(error) => (Vec::new(), Err(error)),
                        };
                        if let Err(error) = request.complete(&mut values, outcome) {
                            break Some(Err(error));
                        }
                    }
                }
            };
            if let Some(result) = finished {
                // Every recorded save must have been repeated.
                if next.is_some() {
                    return Err(state.borrow().mismatch(Divergence::Outcome));
                }
                break result.map(|()| match turn.finish() {
                    Ok(crate::vm::TurnOutcome::Returned(values)) => values,
                    _ => unreachable!("a completed replay returned"),
                });
            }
            let resumption = next.expect("replay saves only at a recorded resumption");
            let Ok(crate::vm::TurnOutcome::Saved(id)) = turn.finish() else {
                return Err(state.borrow().mismatch(Divergence::Outcome));
            };
            // Installs, tags and relinks made while it was saved come before the next turn.
            {
                let mut state = state.borrow_mut();
                while state.stored < resumption.stored {
                    let store = &self.store[state.stored];
                    state.boundary = ReplayBoundary::Store {
                        index: state.stored,
                    };
                    repeat_store(&state, self, store, &mut vm)?;
                    state.stored += 1;
                }
            }
            vm.set_limits(resumption.limits.clone());
            vm.reserve_frames(resumption.resident_frames);
            yields = resumption.yields_suspensions;
            saved = Some(id);
            next = resumptions.next();
        };
        let mut state = state.borrow_mut();
        if let Some(error) = &state.error {
            return Err(error.clone());
        }
        // Installs and relinks after the last host request still belong to the recorded VM.
        while let Some(store @ (Store::Unit(_) | Store::Relink(_))) = self.store.get(state.stored) {
            state.boundary = ReplayBoundary::Store {
                index: state.stored,
            };
            repeat_store(&state, self, store, &mut vm)?;
            state.stored += 1;
        }
        if state.stored != self.store.len() {
            return Err(state.mismatch(Divergence::Outcome));
        }
        state.boundary = ReplayBoundary::Completion;
        if let Some(history) = &self.history
            && (state.instructions < history.steps.len()
                || (history.status == crate::recording::InstructionStatus::Complete
                    && state.instructions != history.steps.len()))
        {
            return Err(state.mismatch(Divergence::Instruction));
        }
        if state.calls != self.calls.len() {
            return Err(state.mismatch(Divergence::HostCalls {
                expected: self.calls.len(),
                actual: state.calls,
            }));
        }
        if state.queries != self.queries.len() {
            return Err(state.mismatch(Divergence::ObjectQueries {
                expected: self.queries.len(),
                actual: state.queries,
            }));
        }
        if state.commands != self.commands.len() {
            return Err(state.mismatch(Divergence::ControlCommands {
                expected: self.commands.len(),
                actual: state.commands,
            }));
        }
        let answered = self
            .suspensions
            .iter()
            .filter(|yielded| yielded.answer.is_some())
            .count();
        if state.suspensions != self.suspensions.len() || state.answered != answered {
            return Err(state.mismatch(Divergence::Suspensions {
                expected: self.suspensions.len(),
                actual: state.suspensions,
            }));
        }
        if !state.pending.is_empty()
            || state.active_commands.iter().any(|&index| {
                matches!(
                    &self.commands[index].action,
                    Action::CallGuest {
                        returned: Some(_),
                        ..
                    }
                )
            })
            || (matches!(self.end, Some(End::Returned)) && !state.active_commands.is_empty())
            || state.thrown != self.thrown.len()
            || state.propagations != self.propagations.len()
            || state.caught
                != self
                    .propagations
                    .iter()
                    .filter(|propagation| propagation.caught.is_some())
                    .count()
        {
            return Err(state.mismatch(Divergence::Outcome));
        }
        if state.frames != self.frames.len()
            || (!self.frames.is_empty() && self.outcome_frame != state.final_top)
        {
            return Err(state.mismatch(Divergence::CallStack));
        }
        match (
            self.end.as_ref().expect("complete recording outcome"),
            result,
        ) {
            (End::Returned, Ok(values)) if state.candidate => Ok(ReplayOutcome::Returned(
                vm.aggregates()
                    .snapshot(&values)
                    .map_err(ReplayError::Aggregate)?,
            )),
            (End::Trapped(expected), Err(actual)) if same_trap(expected, &actual) => {
                Ok(ReplayOutcome::Trapped(actual))
            }
            _ => Err(state.mismatch(Divergence::Outcome)),
        }
    }
}

fn same_host_error(a: &HostError, b: &HostError) -> bool {
    match (a, b) {
        (HostError::UnknownSymbol, HostError::UnknownSymbol)
        | (HostError::SignatureMismatch, HostError::SignatureMismatch)
        | (HostError::ProgramMismatch, HostError::ProgramMismatch)
        | (HostError::Failed, HostError::Failed) => true,
        (HostError::Custom(a), HostError::Custom(b)) => Arc::ptr_eq(a, b),
        _ => false,
    }
}

fn same_trap(a: &TrapInfo, b: &TrapInfo) -> bool {
    if a.func != b.func || a.pc != b.pc || a.span_id != b.span_id {
        return false;
    }
    match (&a.trap, &b.trap) {
        (Trap::FuelExceeded, Trap::FuelExceeded)
        | (Trap::CallDepthExceeded, Trap::CallDepthExceeded)
        | (Trap::HostCallLimitExceeded, Trap::HostCallLimitExceeded)
        | (Trap::AggregateSizeOverflow, Trap::AggregateSizeOverflow)
        | (Trap::PayloadSizeOverflow, Trap::PayloadSizeOverflow)
        | (Trap::InvalidPc, Trap::InvalidPc)
        | (Trap::RegOutOfBounds, Trap::RegOutOfBounds)
        | (Trap::ConstOutOfBounds, Trap::ConstOutOfBounds)
        | (Trap::TypeIdOutOfBounds, Trap::TypeIdOutOfBounds)
        | (Trap::ElemTypeIdOutOfBounds, Trap::ElemTypeIdOutOfBounds)
        | (Trap::ArityMismatch, Trap::ArityMismatch)
        | (Trap::IntCastOverflow, Trap::IntCastOverflow)
        | (Trap::DecimalScaleMismatch, Trap::DecimalScaleMismatch)
        | (Trap::DecimalOverflow, Trap::DecimalOverflow)
        | (Trap::DivByZero, Trap::DivByZero)
        | (Trap::IntDivOverflow, Trap::IntDivOverflow)
        | (Trap::FloatToIntInvalid, Trap::FloatToIntInvalid)
        | (Trap::ClampBoundsInvalid, Trap::ClampBoundsInvalid)
        | (Trap::IndexOutOfBounds, Trap::IndexOutOfBounds)
        | (Trap::StrNotCharBoundary, Trap::StrNotCharBoundary)
        | (Trap::InvalidUtf8, Trap::InvalidUtf8) => true,
        (
            Trap::FrameLimitExceeded {
                limit: al,
                resident: ar,
            },
            Trap::FrameLimitExceeded {
                limit: bl,
                resident: br,
            },
        ) => al == bl && ar == br,
        (
            Trap::SavedComputationLimitExceeded { limit: al },
            Trap::SavedComputationLimitExceeded { limit: bl },
        ) => al == bl,
        (
            Trap::TypeMismatch {
                expected: ae,
                actual: aa,
            },
            Trap::TypeMismatch {
                expected: be,
                actual: right_actual,
            },
        ) => ae == be && aa == right_actual,
        (
            Trap::PayloadWorkExceeded {
                limit: al,
                used: au,
                requested: ar,
            },
            Trap::PayloadWorkExceeded {
                limit: bl,
                used: bu,
                requested: br,
            },
        )
        | (
            Trap::AggregateWorkExceeded {
                limit: al,
                used: au,
                requested: ar,
            },
            Trap::AggregateWorkExceeded {
                limit: bl,
                used: bu,
                requested: br,
            },
        ) => al == bl && au == bu && ar == br,
        (Trap::AggError(a), Trap::AggError(b)) => a == b,
        (
            Trap::NoObjectField {
                object: a,
                field: af,
            },
            Trap::NoObjectField {
                object: b,
                field: bf,
            },
        ) => a == b && af == bf,
        (Trap::NoObjectKey { object: a }, Trap::NoObjectKey { object: b })
        | (Trap::NoObjectBytes { object: a }, Trap::NoObjectBytes { object: b }) => a == b,
        (
            Trap::NoObjectConversion {
                object: a,
                to: at,
                converted: ac,
            },
            Trap::NoObjectConversion {
                object: b,
                to: bt,
                converted: bc,
            },
        ) => a == b && at == bt && ac == bc,
        (
            Trap::CallableSignatureMismatch {
                signature: a,
                function: af,
            },
            Trap::CallableSignatureMismatch {
                signature: b,
                function: bf,
            },
        ) => a == b && af.func == bf.func,
        (
            Trap::ContractWorkExceeded {
                function: af,
                position: ap,
                limit: al,
            },
            Trap::ContractWorkExceeded {
                function: bf,
                position: bp,
                limit: bl,
            },
        ) => af.func == bf.func && ap == bp && al == bl,

        (
            Trap::ContractMismatch {
                function: ac,
                position: aa,
                error: ae,
            },
            Trap::ContractMismatch {
                function: bc,
                position: right_arg,
                error: be,
            },
        ) => ac.func == bc.func && aa == right_arg && ae == be,
        (
            Trap::HostCallFailed {
                symbol: as_,
                sig_hash: ah,
                error: ae,
            },
            Trap::HostCallFailed {
                symbol: bs,
                sig_hash: bh,
                error: be,
            },
        ) => as_ == bs && ah == bh && same_host_error(ae, be),
        (
            Trap::HostReturnArityMismatch {
                expected: ae,
                actual: aa,
            },
            Trap::HostReturnArityMismatch {
                expected: be,
                actual: right_actual,
            },
        ) => ae == be && aa == right_actual,
        (Trap::TrapCode(a), Trap::TrapCode(b)) => a == b,
        (Trap::UnknownTag { tag: a }, Trap::UnknownTag { tag: b }) => a == b,
        (Trap::ExceptionBoundary, Trap::ExceptionBoundary)
        | (Trap::ContinuationBoundary, Trap::ContinuationBoundary)
        | (Trap::ContinuationConsumed, Trap::ContinuationConsumed) => true,
        (
            Trap::ContinuationSignatureMismatch { signature: a },
            Trap::ContinuationSignatureMismatch { signature: b },
        ) => a == b,
        (Trap::UnhandledSuspension { tag: a }, Trap::UnhandledSuspension { tag: b })
        | (Trap::SuspensionAcrossHost { tag: a }, Trap::SuspensionAcrossHost { tag: b }) => a == b,
        // Payload values and sharing were checked against the recorded `Thrown` event.
        (Trap::Uncaught(a), Trap::Uncaught(b)) => {
            a.local_tag() == b.local_tag() && a.name() == b.name()
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::asm::{Asm, FunctionSig, ModuleBuilder, Reg};
    use crate::host::HostSig;
    use crate::module::ValueType;
    use crate::recording::{Call, RecordLimits, Recorder};
    use crate::value::{FuncId, FuncRef};

    use crate::vm::Limits;
    use alloc::vec;

    struct Echo;
    impl Host for Echo {
        fn call(
            &mut self,
            _: &str,
            _: SigHash,
            args: &[ValueRef<'_>],
            rets: &mut [Value],
            _: HostContext<'_, '_>,
        ) -> Result<u64, HostError> {
            rets[0] = args[0].to_value();
            Ok(0)
        }
    }

    fn record(host: bool, aggregate: bool) -> Recording {
        let kind = if aggregate {
            ValueType::Agg
        } else {
            ValueType::I64
        };
        let mut builder = ModuleBuilder::new();
        let mut body = Asm::new();
        body.set_register_types(vec![ValueType::Unit, kind, kind]);
        if host {
            let import = builder.host_sig_for(
                "echo",
                HostSig {
                    args: vec![kind],
                    rets: vec![kind],
                },
            );
            body.host_call_sig_id(Reg::EFFECT, import, Reg::EFFECT, &[Reg(1)], &[Reg(2)]);
            body.ret(Reg::EFFECT, &[Reg(2)]);
        } else {
            body.const_i64(Reg(2), 7);
            body.ret(Reg::EFFECT, &[Reg(2)]);
        }
        builder
            .push_function_checked(
                body,
                FunctionSig {
                    arg_types: vec![kind],
                    ret_types: vec![kind],
                },
            )
            .unwrap();
        let program = Arc::new(builder.build_verified().unwrap());
        let mut vm = Vm::new(Echo, Limits::default());
        let arg = if aggregate {
            let first = vm.aggregates_mut().tuple_new(vec![Value::I64(7)]).unwrap();
            let second = vm.aggregates_mut().tuple_new(vec![Value::I64(7)]).unwrap();
            Value::Agg(
                vm.aggregates_mut()
                    .tuple_new(vec![Value::Agg(first), Value::Agg(second)])
                    .unwrap(),
            )
        } else {
            Value::I64(7)
        };
        let mut recorder = Recorder::new(Arc::clone(&program), RecordLimits::default());
        let unit = vm.install(program.clone()).unwrap();
        vm.run(
            FuncRef::new(unit, FuncId(0)),
            &[arg],
            recorder.mask(),
            Some(&mut recorder),
        )
        .unwrap();
        recorder.finish()
    }

    #[test]
    fn replay_rejects_a_unit_whose_definition_no_longer_matches() {
        let mut record = record(false, false);
        record.replay().unwrap();
        // A program declaring a tag binds a tag the recorded unit never had.
        let mut builder = ModuleBuilder::new();
        builder.declare_tag("extra", &[]).unwrap();
        record.units[0].program = Arc::new(builder.build_verified().unwrap());
        assert!(matches!(
            record.replay(),
            Err(ReplayError::Diverged {
                boundary: ReplayBoundary::Store { index: 0 },
                reason: Divergence::Unit {
                    expected: UnitId(0),
                    actual: Some(UnitId(0)),
                },
                ..
            })
        ));
        // An import nothing defines cannot be installed at all.
        let mut builder = ModuleBuilder::new();
        builder.import_tag("missing", &[]).unwrap();
        record.units[0].program = Arc::new(builder.build_verified().unwrap());
        assert!(matches!(
            record.replay(),
            Err(ReplayError::Diverged {
                reason: Divergence::Unit { actual: None, .. },
                ..
            })
        ));
    }

    fn callback_recording() -> Recording {
        use crate::trace::TraceSink;
        use crate::vm::{RunStatus, TurnOptions};
        let mut b = ModuleBuilder::new();
        let sig = FunctionSig {
            arg_types: vec![ValueType::I64],
            ret_types: vec![ValueType::I64],
        };
        let root = b.declare_function(sig.clone()).unwrap();
        let handler = b.declare_function(sig).unwrap();
        let import = b.host_sig_for(
            "signal",
            HostSig {
                args: vec![ValueType::I64],
                rets: vec![ValueType::I64],
            },
        );
        let mut a = b.function_asm(root).unwrap();
        let result = a.alloc_register(ValueType::I64);
        a.host_call_sig_id(Reg::EFFECT, import, Reg::EFFECT, &[Reg(1)], &[result])
            .ret(Reg::EFFECT, &[result]);
        b.define_function(root, a).unwrap();
        let mut a = b.function_asm(handler).unwrap();
        let one = a.alloc_register(ValueType::I64);
        let result = a.alloc_register(ValueType::I64);
        a.const_i64(one, 1)
            .i64_add(result, Reg(1), one)
            .ret(Reg::EFFECT, &[result]);
        b.define_function(handler, a).unwrap();
        let program = Arc::new(b.build_verified().unwrap());
        let recorder = Rc::new(RefCell::new(
            Recorder::new(program.clone(), RecordLimits::default())
                .with_instructions(crate::recording::InstructionCapture::default()),
        ));
        let mut vm = Vm::new(Echo, Limits::default());
        let args = [Value::I64(41)];
        let unit = vm.install(program.clone()).unwrap();
        let mut sink = Rc::clone(&recorder);
        let mut run = vm
            .start(
                FuncRef::new(unit, root),
                &args,
                TurnOptions::default()
                    .yield_host_calls()
                    .trace(recorder.mask(), &mut sink),
            )
            .unwrap();
        assert_eq!(run.drive(100).unwrap(), RunStatus::AwaitingHost);
        run.pending_host_call()
            .unwrap()
            .call_guest(Value::Func(FuncRef::new(unit, handler)), args.to_vec())
            .unwrap();
        assert_eq!(run.drive(100).unwrap(), RunStatus::CallbackReturned);
        let mut request = run.pending_host_call().unwrap();
        let mut results = request.take_callback_results().unwrap();
        request.complete(&mut results, Ok(0)).unwrap();
        assert_eq!(run.drive(100).unwrap(), RunStatus::Complete);
        drop(run);
        drop(sink);
        let record = Rc::try_unwrap(recorder).unwrap().into_inner().finish();
        record.replay().unwrap();
        record
    }

    #[test]
    fn corrupted_callback_return_is_checked_against_reexecuted_guest() {
        let mut record = callback_recording();
        let Action::CallGuest {
            returned: Some(returned),
            ..
        } = &record.commands[0].action
        else {
            panic!("return")
        };
        record.arena.values[returned.values.start] = RecordedValue::I64(99);
        assert!(matches!(
            record.replay(),
            Err(ReplayError::Diverged {
                boundary: ReplayBoundary::ControlReturn { index: 0 },
                ..
            })
        ));
    }

    #[test]
    fn corrupted_control_order_sites_targets_arguments_and_parent_links_are_rejected() {
        for change in 0..8 {
            let mut record = callback_recording();
            match change {
                0 => record.commands[0].sequence += 1,
                1 => record.commands[0].location.pc.0 += 1,
                2 => {
                    let Action::CallGuest { callee, .. } = record.commands[0].action;
                    record.arena.values[callee] =
                        RecordedValue::Func(FuncRef::new(UnitId(0), FuncId(99)));
                }
                3 => {
                    let Action::CallGuest { ref args, .. } = record.commands[0].action;
                    record.arena.values[args.start] = RecordedValue::I64(99);
                }
                4 => {
                    let Action::CallGuest {
                        ref mut returned, ..
                    } = record.commands[0].action;
                    *returned = None;
                }
                5 => record.calls[0].sequence += 1,
                6 => {
                    let history = record.history.as_mut().unwrap();
                    let child = history
                        .steps
                        .iter_mut()
                        .find(|step| step.parent.is_some())
                        .unwrap();
                    child.parent = None;
                }
                7 => record.commands.clear(),
                _ => unreachable!(),
            }
            assert!(
                record.replay().is_err(),
                "changed control evidence {change} must diverge"
            );
        }
    }

    fn reason(record: &Recording) -> Divergence {
        let Err(ReplayError::Diverged {
            location: Some(_),
            reason,
            ..
        }) = record.replay()
        else {
            panic!("changed evidence must diverge during guest execution");
        };
        reason
    }

    #[test]
    fn changed_payload_budget_diagnostic_fields_are_rejected() {
        for field in 0..3 {
            let mut builder = ModuleBuilder::new();
            let mut body = Asm::new();
            body.set_register_types(vec![ValueType::Unit, ValueType::Bytes]);
            body.ret(Reg::EFFECT, &[Reg(1)]);
            builder
                .push_function_checked(
                    body,
                    FunctionSig {
                        arg_types: vec![ValueType::Bytes],
                        ret_types: vec![ValueType::Bytes],
                    },
                )
                .unwrap();
            let program = Arc::new(builder.build_verified().unwrap());
            let mut recorder = Recorder::new(Arc::clone(&program), RecordLimits::default());
            {
                let mut vm = Vm::new(
                    Echo,
                    Limits {
                        max_payload_work: 3,
                        ..Limits::default()
                    },
                );
                let unit = vm.install(program.clone()).unwrap();
                vm.run(
                    FuncRef::new(unit, FuncId(0)),
                    &[Value::Bytes(vec![1; 4])],
                    recorder.mask(),
                    Some(&mut recorder),
                )
            }
            .unwrap_err();
            let mut record = recorder.finish();
            assert!(matches!(record.replay(), Ok(ReplayOutcome::Trapped(_))));
            let Some(End::Trapped(TrapInfo {
                trap:
                    Trap::PayloadWorkExceeded {
                        limit,
                        used,
                        requested,
                    },
                ..
            })) = &mut record.end
            else {
                panic!("payload trap")
            };
            match field {
                0 => *limit += 1,
                1 => *used += 1,
                _ => *requested += 1,
            }
            assert_eq!(reason(&record), Divergence::Outcome);
        }
    }

    #[test]
    fn replay_computes_guest_result_instead_of_returning_saved_values() {
        let mut record = record(false, false);
        let root = record.candidate.as_ref().unwrap().1.start;
        record.arena.values[root] = RecordedValue::I64(99);
        assert_eq!(
            reason(&record),
            Divergence::Value {
                aggregate: None,
                index: 0
            }
        );
    }

    #[test]
    fn changed_host_arguments_imports_locations_and_counts_are_rejected() {
        let mut changed = record(true, false);
        let root = changed.calls[0].args.start;
        changed.arena.values[root] = RecordedValue::I64(99);
        assert_eq!(
            reason(&changed),
            Divergence::Value {
                aggregate: None,
                index: 0
            }
        );

        let mut changed = record(true, false);
        changed.calls[0].args = 0..0;
        assert_eq!(
            reason(&changed),
            Divergence::Arity {
                expected: 0,
                actual: 1
            }
        );

        let mut changed = record(true, false);
        changed.calls[0].import = HostSigId(99);
        assert_eq!(
            reason(&changed),
            Divergence::Import {
                expected: HostSigId(99),
                actual: HostSigId(0)
            }
        );

        let mut changed = record(true, false);
        let actual = changed.calls[0].location;
        changed.calls[0].location.pc.0 += 1;
        assert_eq!(
            reason(&changed),
            Divergence::Location {
                expected: changed.calls[0].location,
                actual: Some(actual)
            }
        );

        let mut changed = record(true, false);
        changed.calls.clear();
        assert_eq!(
            reason(&changed),
            Divergence::HostCalls {
                expected: 0,
                actual: 1
            }
        );

        let mut changed = record(true, false);
        let call = changed.calls.pop().unwrap();
        changed.calls.push(Call {
            sequence: call.sequence,
            work: call.work,
            constructed: call.constructed.clone(),
            frame: call.frame,
            location: call.location,
            import: call.import,
            args: call.args.clone(),
            outcome: CallOutcome::Failed(HostError::Failed),
        });
        changed.calls.push(call);
        assert_eq!(
            reason(&changed),
            Divergence::HostCalls {
                expected: 2,
                actual: 1
            }
        );
    }

    /// Keys every object by its handle.
    struct Keys;
    impl Host for Keys {
        fn call(
            &mut self,
            _: &str,
            _: SigHash,
            _: &[ValueRef<'_>],
            _: &mut [Value],
            _: HostContext<'_, '_>,
        ) -> Result<u64, HostError> {
            Err(HostError::UnknownSymbol)
        }
        fn object_key(&self, object: Obj) -> Option<u64> {
            Some(object.handle.0)
        }
    }

    /// A recording of `f(obj) = key(obj) + key(obj)`.
    fn keyed_recording() -> Recording {
        let object = ValueType::Obj(crate::module::HostTypeId(1));
        let mut builder = ModuleBuilder::new();
        let mut body = Asm::new();
        body.set_register_types(vec![
            ValueType::Unit,
            object,
            ValueType::U64,
            ValueType::U64,
        ]);
        body.obj_key(Reg(2), Reg(1))
            .obj_key(Reg(3), Reg(1))
            .u64_add(Reg(2), Reg(2), Reg(3))
            .ret(Reg::EFFECT, &[Reg(2)]);
        builder
            .push_function_checked(
                body,
                FunctionSig {
                    arg_types: vec![object],
                    ret_types: vec![ValueType::U64],
                },
            )
            .unwrap();
        let program = Arc::new(builder.build_verified().unwrap());
        let mut vm = Vm::new(Keys, Limits::default());
        let unit = vm.install(Arc::clone(&program)).unwrap();
        let mut recorder = Recorder::new(program, RecordLimits::default());
        let arg = Value::Obj(Obj {
            host_type: crate::module::HostTypeId(1),
            handle: crate::value::ObjHandle(4),
        });
        vm.run(
            FuncRef::new(unit, FuncId(0)),
            &[arg],
            recorder.mask(),
            Some(&mut recorder),
        )
        .unwrap();
        let recording = recorder.finish();
        assert!(recording.replay().is_ok());
        recording
    }

    /// A host whose objects have one field, which takes any `u64`.
    struct Cells(u64);
    impl Host for Cells {
        fn call(
            &mut self,
            _: &str,
            _: SigHash,
            _: &[ValueRef<'_>],
            _: &mut [Value],
            _: HostContext<'_, '_>,
        ) -> Result<u64, HostError> {
            Err(HostError::UnknownSymbol)
        }
        fn object_field(&self, _: Obj, field: u32) -> Option<Value> {
            (field == 0).then_some(Value::U64(self.0))
        }
        fn set_object_field(&mut self, _: Obj, field: u32, value: Value) -> bool {
            match (field, value) {
                (0, Value::U64(value)) => {
                    self.0 = value;
                    true
                }
                _ => false,
            }
        }
    }

    /// A recording of `f(obj) = { obj.0 := obj.0 + obj.0; obj.0 }`.
    fn field_recording() -> Recording {
        let object = ValueType::Obj(crate::module::HostTypeId(1));
        let mut builder = ModuleBuilder::new();
        let mut body = Asm::new();
        body.set_register_types(vec![ValueType::Unit, object, ValueType::U64]);
        body.obj_field(Reg(2), Reg(1), 0)
            .u64_add(Reg(2), Reg(2), Reg(2))
            .obj_set_field(Reg(1), 0, Reg(2))
            .obj_field(Reg(2), Reg(1), 0)
            .ret(Reg::EFFECT, &[Reg(2)]);
        builder
            .push_function_checked(
                body,
                FunctionSig {
                    arg_types: vec![object],
                    ret_types: vec![ValueType::U64],
                },
            )
            .unwrap();
        let program = Arc::new(builder.build_verified().unwrap());
        let mut vm = Vm::new(Cells(3), Limits::default());
        let unit = vm.install(Arc::clone(&program)).unwrap();
        let mut recorder = Recorder::new(program, RecordLimits::default());
        let arg = Value::Obj(Obj {
            host_type: crate::module::HostTypeId(1),
            handle: crate::value::ObjHandle(4),
        });
        let result = vm
            .run(
                FuncRef::new(unit, FuncId(0)),
                &[arg],
                recorder.mask(),
                Some(&mut recorder),
            )
            .unwrap();
        assert_eq!(result, [Value::U64(6)]);
        let recording = recorder.finish();
        assert!(recording.replay().is_ok());
        recording
    }

    #[test]
    fn changed_field_reads_and_stores_diverge_where_they_happen() {
        let diverged = |record: &Recording| match record.replay() {
            Err(ReplayError::Diverged {
                boundary, reason, ..
            }) => (boundary, reason),
            other => panic!("changed fields must diverge: {other:?}"),
        };
        // A recorded read of another value makes the replay store another value.
        let mut record = field_recording();
        record.object_values[0] = Value::U64(5);
        assert_eq!(
            diverged(&record),
            (
                ReplayBoundary::ObjectQuery { index: 1 },
                Divergence::ObjectField { query: 1 }
            )
        );
        // A store recorded into another field.
        let mut record = field_recording();
        record.queries[1].answer = ObjectAnswer::FieldSet {
            field: 1,
            value: 1,
            accepted: true,
        };
        assert_eq!(
            diverged(&record),
            (
                ReplayBoundary::ObjectQuery { index: 1 },
                Divergence::ObjectField { query: 1 }
            )
        );
    }

    #[test]
    fn changed_object_queries_diverge_where_they_are_read() {
        let diverged = |record: &Recording| match record.replay() {
            Err(ReplayError::Diverged {
                boundary, reason, ..
            }) => (boundary, reason),
            other => panic!("changed queries must diverge: {other:?}"),
        };

        // A query the replay makes beyond the record.
        let mut record = keyed_recording();
        record.queries.pop();
        assert_eq!(
            diverged(&record),
            (
                ReplayBoundary::ObjectQuery { index: 1 },
                Divergence::ObjectQueries {
                    expected: 1,
                    actual: 2
                }
            )
        );

        // A recorded query the replay never makes.
        let mut record = keyed_recording();
        let extra = record.queries[1];
        record.queries.push(extra);
        assert_eq!(
            diverged(&record),
            (
                ReplayBoundary::Completion,
                Divergence::ObjectQueries {
                    expected: 3,
                    actual: 2
                }
            )
        );

        // Another object at the same instruction.
        let mut record = keyed_recording();
        let actual = record.queries[0].object;
        record.queries[0].object.handle.0 += 1;
        assert_eq!(
            diverged(&record),
            (
                ReplayBoundary::ObjectQuery { index: 0 },
                Divergence::Object {
                    expected: record.queries[0].object,
                    actual
                }
            )
        );

        // The same object at another instruction.
        let mut record = keyed_recording();
        let actual = record.queries[1].location;
        record.queries[1].location.pc.0 += 1;
        assert_eq!(
            diverged(&record),
            (
                ReplayBoundary::ObjectQuery { index: 1 },
                Divergence::Location {
                    expected: record.queries[1].location,
                    actual: Some(actual)
                }
            )
        );
    }

    #[test]
    fn repeated_calls_at_one_instruction_report_the_exact_ordinal() {
        let mut builder = ModuleBuilder::new();
        let mut body = Asm::new();
        body.set_register_types(vec![
            ValueType::Unit,
            ValueType::I64,
            ValueType::I64,
            ValueType::I64,
            ValueType::Bool,
        ]);
        let import = builder.host_sig_for(
            "echo",
            HostSig {
                args: vec![ValueType::I64],
                rets: vec![ValueType::I64],
            },
        );
        let head = body.label();
        let exit = body.label();
        body.const_i64(Reg(1), 0)
            .const_i64(Reg(2), 1)
            .const_i64(Reg(3), 3);
        body.jmp(head);
        body.place(head).unwrap();
        body.host_call_sig_id(Reg::EFFECT, import, Reg::EFFECT, &[Reg(1)], &[Reg(1)]);
        body.i64_add(Reg(1), Reg(1), Reg(2))
            .i64_lt(Reg(4), Reg(1), Reg(3))
            .br(Reg(4), head, exit);
        body.place(exit).unwrap();
        body.ret(Reg::EFFECT, &[Reg(1)]);
        builder
            .push_function_checked(
                body,
                FunctionSig {
                    arg_types: vec![],
                    ret_types: vec![ValueType::I64],
                },
            )
            .unwrap();
        let program = Arc::new(builder.build_verified().unwrap());
        let mut recorder = Recorder::new(Arc::clone(&program), RecordLimits::default());
        {
            let mut vm = Vm::new(Echo, Limits::default());
            let unit = vm.install(program.clone()).unwrap();
            vm.run(
                FuncRef::new(unit, FuncId(0)),
                &[],
                recorder.mask(),
                Some(&mut recorder),
            )
        }
        .unwrap();
        let mut record = recorder.finish();
        assert_eq!(record.calls.len(), 3);
        let location = record.calls[0].location;
        assert!(record.calls.iter().all(|call| call.location == location));
        let root = record.calls[1].args.start;
        record.arena.values[root] = RecordedValue::I64(99);
        assert!(matches!(record.replay(), Err(ReplayError::Diverged {
            boundary: ReplayBoundary::HostCall { index: 1 },
            location: Some(actual),
            reason: Divergence::Value { aggregate: None, index: 0 },
        }) if actual == location));
    }

    fn thrown_record() -> Recording {
        let mut builder = ModuleBuilder::new();
        let failed = builder
            .declare_tag("failed", &[ValueType::I64.into()])
            .unwrap();
        let function = builder
            .declare_function(FunctionSig {
                arg_types: vec![ValueType::I64],
                ret_types: vec![],
            })
            .unwrap();
        let mut body = builder.function_asm(function).unwrap();
        builder.emit_throw(&mut body, failed, &[Reg(1)]).unwrap();
        builder.define_function(function, body).unwrap();
        let program = Arc::new(builder.build_verified().unwrap());
        let mut recorder = Recorder::new(Arc::clone(&program), RecordLimits::default());
        let error = {
            let mut vm = Vm::new(Echo, Limits::default());
            let unit = vm.install(program.clone()).unwrap();
            vm.run(
                FuncRef::new(unit, function),
                &[Value::I64(3)],
                recorder.mask(),
                Some(&mut recorder),
            )
        }
        .unwrap_err();
        assert!(matches!(error.trap, Trap::Uncaught(_)));
        recorder.finish()
    }

    #[test]
    fn changed_or_missing_catch_is_rejected() {
        let record = || {
            let mut builder = ModuleBuilder::new();
            let failed = builder
                .declare_tag("failed", &[ValueType::I64.into()])
                .unwrap();
            let function = builder
                .declare_function(FunctionSig {
                    arg_types: vec![ValueType::I64],
                    ret_types: vec![ValueType::I64],
                })
                .unwrap();
            let mut body = builder.function_asm(function).unwrap();
            let caught = body.alloc_register(ValueType::I64);
            let handler = body.block(&[caught]);
            body.begin_region(&[crate::asm::Catch::Tag(failed, handler)]);
            builder.emit_throw(&mut body, failed, &[Reg(1)]).unwrap();
            body.end_region();
            body.place(handler).unwrap();
            body.ret(Reg::EFFECT, &[caught]);
            builder.define_function(function, body).unwrap();
            let program = Arc::new(builder.build_verified().unwrap());
            let mut recorder = Recorder::new(Arc::clone(&program), RecordLimits::default());
            let result = {
                let mut vm = Vm::new(Echo, Limits::default());
                let unit = vm.install(program.clone()).unwrap();
                vm.run(
                    FuncRef::new(unit, function),
                    &[Value::I64(3)],
                    recorder.mask(),
                    Some(&mut recorder),
                )
            }
            .unwrap();
            assert_eq!(result, [Value::I64(3)]);
            recorder.finish()
        };
        assert!(matches!(record().replay(), Ok(ReplayOutcome::Returned(_))));
        let mut changed = record();
        let caught = changed.propagations[0].caught.as_mut().unwrap();
        caught.clause += 1;
        assert!(matches!(
            changed.replay(),
            Err(ReplayError::Diverged {
                boundary: ReplayBoundary::Caught { index: 0 },
                reason: Divergence::Outcome,
                ..
            })
        ));
        let mut missing = record();
        missing.propagations[0].caught = None;
        assert!(matches!(
            missing.replay(),
            Err(ReplayError::Diverged {
                boundary: ReplayBoundary::Caught { index: 0 },
                ..
            })
        ));
    }

    #[test]
    fn a_rethrow_must_link_to_its_recorded_original() {
        let record = || {
            let mut builder = ModuleBuilder::new();
            let failed = builder
                .declare_tag("failed", &[ValueType::I64.into()])
                .unwrap();
            let function = builder
                .declare_function(FunctionSig {
                    arg_types: vec![ValueType::I64],
                    ret_types: vec![],
                })
                .unwrap();
            let mut body = builder.function_asm(function).unwrap();
            let caught = body.alloc_register(ValueType::Exn);
            let handler = body.block(&[caught]);
            body.begin_region(&[crate::asm::Catch::AllRef(handler)]);
            builder.emit_throw(&mut body, failed, &[Reg(1)]).unwrap();
            body.end_region();
            body.place(handler).unwrap();
            body.throw_ref(Reg::EFFECT, caught);
            builder.define_function(function, body).unwrap();
            let program = Arc::new(builder.build_verified().unwrap());
            let mut recorder = Recorder::new(Arc::clone(&program), RecordLimits::default());
            let error = {
                let mut vm = Vm::new(Echo, Limits::default());
                let unit = vm.install(program.clone()).unwrap();
                vm.run(
                    FuncRef::new(unit, function),
                    &[Value::I64(3)],
                    recorder.mask(),
                    Some(&mut recorder),
                )
            }
            .unwrap_err();
            assert!(matches!(error.trap, Trap::Uncaught(_)));
            recorder.finish()
        };
        let original = record();
        assert_eq!((original.thrown.len(), original.propagations.len()), (1, 2));
        assert!(matches!(original.replay(), Ok(ReplayOutcome::Trapped(_))));
        let mut changed = record();
        changed.propagations[1].exception = 1;
        assert!(matches!(
            changed.replay(),
            Err(ReplayError::Diverged {
                boundary: ReplayBoundary::Rethrown { index: 1 },
                reason: Divergence::Outcome,
                ..
            })
        ));
    }

    #[test]
    fn changed_or_missing_thrown_payload_is_rejected() {
        let record = thrown_record();
        assert!(matches!(record.replay(), Ok(ReplayOutcome::Trapped(_))));

        let mut changed = thrown_record();
        let root = changed.thrown[0].values.start;
        changed.arena.values[root] = RecordedValue::I64(4);
        assert!(matches!(
            changed.replay(),
            Err(ReplayError::Diverged {
                boundary: ReplayBoundary::Thrown { index: 0 },
                reason: Divergence::Value {
                    aggregate: None,
                    index: 0
                },
                ..
            })
        ));

        let mut missing = thrown_record();
        missing.thrown.clear();
        missing.propagations.clear();
        assert_eq!(reason(&missing), Divergence::Outcome);
    }

    #[test]
    fn changed_or_missing_activation_provenance_is_rejected() {
        let mut changed = record(true, false);
        changed.frames[0].caller = Some(changed.calls[0].location);
        assert_eq!(reason(&changed), Divergence::CallStack);
        let mut changed = record(true, false);
        changed.calls[0].frame = None;
        assert_eq!(reason(&changed), Divergence::CallStack);
        let mut changed = record(true, false);
        changed.outcome_frame = None;
        assert_eq!(reason(&changed), Divergence::CallStack);
        let mut changed = record(true, false);
        changed.frames.push(changed.frames[0]);
        assert_eq!(reason(&changed), Divergence::CallStack);
    }

    #[test]
    fn equal_contents_do_not_hide_changed_graph_identity() {
        let mut record = record(true, true);
        let root = record.calls[0].args.start;
        let RecordedValue::Agg(original) = record.arena.values[root] else {
            panic!("aggregate root")
        };
        // A second root node has equal contents but is a different identity. It was not
        // supplied by the guest: the turn still binds the original root.
        let node = &record.arena.nodes[original.0 as usize];
        let duplicate = AggregateId(u32::try_from(record.arena.nodes.len()).unwrap());
        record.arena.nodes.push(crate::recording::values::Node {
            kind: node.kind,
            fields: node.fields.clone(),
            initial: true,
            created_offset: None,
        });
        record.arena.values[root] = RecordedValue::Agg(duplicate);
        assert_eq!(
            reason(&record),
            Divergence::Identity {
                aggregate: duplicate
            }
        );
    }
    #[test]
    fn changed_host_construction_evidence_cannot_hide_a_guest_budget_failure() {
        struct Produces;
        impl Host for Produces {
            fn call(
                &mut self,
                _: &str,
                _: SigHash,
                _: &[ValueRef<'_>],
                out: &mut [Value],
                mut cx: HostContext<'_, '_>,
            ) -> Result<u64, HostError> {
                out[0] = Value::Agg(cx.tuple_new(vec![Value::I64(42)])?);
                Ok(0)
            }
        }
        for remove_work in [false, true] {
            let mut b = ModuleBuilder::new();
            let entry = b
                .declare_function(FunctionSig {
                    arg_types: vec![],
                    ret_types: vec![ValueType::Agg],
                })
                .unwrap();
            let import = b.host_sig_for(
                "produce",
                HostSig {
                    args: vec![],
                    rets: vec![ValueType::Agg],
                },
            );
            let mut a = b.function_asm(entry).unwrap();
            let result = a.alloc_register(ValueType::Agg);
            let wrapper = a.alloc_register(ValueType::Agg);
            a.host_call_sig_id(Reg::EFFECT, import, Reg::EFFECT, &[], &[result])
                .tuple_new(wrapper, &[result])
                .ret(Reg::EFFECT, &[wrapper]);
            b.define_function(entry, a).unwrap();
            let program = Arc::new(b.build_verified().unwrap());
            let mut recorder = Recorder::new(program.clone(), RecordLimits::default());
            let error = {
                let mut vm = Vm::new(
                    Produces,
                    Limits {
                        max_aggregate_work: 2,
                        ..Limits::default()
                    },
                );
                let unit = vm.install(program.clone()).unwrap();
                vm.run(
                    FuncRef::new(unit, entry),
                    &[],
                    recorder.mask(),
                    Some(&mut recorder),
                )
            }
            .unwrap_err();
            assert!(matches!(error.trap, Trap::AggregateWorkExceeded { .. }));
            let mut recording = recorder.finish();
            assert!(matches!(
                recording.replay().unwrap(),
                ReplayOutcome::Trapped(_)
            ));
            if remove_work {
                recording.calls[0].work = crate::vm::DataWork::default();
            } else {
                recording.calls[0].constructed.clear();
            }
            assert!(
                recording.replay().is_err(),
                "altered work or missing host nodes must fail checked replay"
            );
        }
    }

    /// `f(x)` suspends `ask(x) -> i64` with no handler and returns the answer; the embedding
    /// answers `x + 1`.
    fn yielded_record() -> Recording {
        use crate::vm::{RunStatus, TurnOptions};
        let mut b = ModuleBuilder::new();
        let ask = b
            .declare_tag_with_results("ask", &[ValueType::I64.into()], &[ValueType::I64.into()])
            .unwrap();
        let f = b
            .declare_function(FunctionSig {
                arg_types: vec![ValueType::I64],
                ret_types: vec![ValueType::I64],
            })
            .unwrap();
        let mut asm = b.function_asm(f).unwrap();
        let x = b.argument(f, 0).unwrap();
        let answer = asm.alloc_register(ValueType::I64);
        asm.suspend(Reg::EFFECT, ask, Reg::EFFECT, &[x], &[answer]);
        asm.ret(Reg::EFFECT, &[answer]);
        b.define_function(f, asm).unwrap();
        let program = Arc::new(b.build_verified().unwrap());
        let mut recorder = Recorder::new(Arc::clone(&program), RecordLimits::default());
        let mut vm = Vm::new(Echo, Limits::default());
        let unit = vm.install(program).unwrap();
        let args = [Value::I64(4)];
        let mask = recorder.mask();
        let mut run = vm
            .start(
                FuncRef::new(unit, f),
                &args,
                TurnOptions::default()
                    .yield_suspensions()
                    .trace(mask, &mut recorder),
            )
            .unwrap();
        assert_eq!(run.drive(u64::MAX).unwrap(), RunStatus::AwaitingHandler);
        run.pending_suspension()
            .unwrap()
            .resume(vec![Value::I64(5)])
            .unwrap();
        assert_eq!(run.drive(u64::MAX).unwrap(), RunStatus::Complete);
        drop(run);
        recorder.finish()
    }

    #[test]
    fn changed_or_missing_yielded_suspensions_are_rejected() {
        let diverged = |record: &Recording| match record.replay() {
            Err(ReplayError::Diverged {
                boundary, reason, ..
            }) => (boundary, reason),
            other => panic!("expected divergence, got {other:?}"),
        };
        assert!(matches!(
            yielded_record().replay(),
            Ok(ReplayOutcome::Returned(values)) if values.values() == [Value::I64(5)]
        ));

        // The guest's payload is checked against the re-executed `suspend`.
        let mut changed = yielded_record();
        let payload = changed.suspensions[0].payload.start;
        changed.arena.values[payload] = RecordedValue::I64(99);
        assert_eq!(
            diverged(&changed),
            (
                ReplayBoundary::Suspension { index: 0 },
                Divergence::Value {
                    aggregate: None,
                    index: 0
                }
            )
        );

        // A changed tag or location names another suspension.
        let mut changed = yielded_record();
        changed.suspensions[0].tag = TagRef(99);
        assert!(matches!(
            diverged(&changed),
            (
                ReplayBoundary::Suspension { index: 0 },
                Divergence::Location { .. }
            )
        ));

        // Without recorded suspensions replay does not yield them, so the guest traps instead.
        let mut missing = yielded_record();
        missing.suspensions.clear();
        diverged(&missing);
        // A second yielded suspension the recording lacks is an extra one in replay.
        let mut extra = yielded_record();
        let mut copy = extra.suspensions[0].clone();
        copy.sequence += 1;
        extra.suspensions.push(copy);
        assert_eq!(
            diverged(&extra),
            (
                ReplayBoundary::Completion,
                Divergence::Suspensions {
                    expected: 2,
                    actual: 1
                }
            )
        );

        // A recorded answer is delivered again: a changed one changes the result.
        let mut changed = yielded_record();
        let Some(Answer::Resumed(values)) = &changed.suspensions[0].answer else {
            panic!("resumed answer");
        };
        let value = values.start;
        changed.arena.values[value] = RecordedValue::I64(6);
        assert!(matches!(
            diverged(&changed),
            (ReplayBoundary::ReturnCandidate, Divergence::Value { .. })
        ));
        // Discarding instead never re-enters the activations the recording saw resume.
        let mut discarded = yielded_record();
        discarded.suspensions[0].answer = Some(Answer::Discarded);
        assert!(matches!(
            diverged(&discarded),
            (ReplayBoundary::Completion, Divergence::CallStack)
        ));
    }
}
