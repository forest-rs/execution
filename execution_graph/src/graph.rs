// Copyright 2026 the Execution Tape Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Minimal execution graph with dirty-tracked incremental re-execution.

use core::fmt;

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;

use crate::nodes::Nodes;
use crate::tasks::{ActiveTask, Tasks};
use crate::{InputId, InputSource, NodeOutcome, NodeOutputs, NodeStatus, OutputId};
use crate::{NodeAttempt, TaskCancelReason, TaskEvent, TaskEventKind, TaskInfo};
use core::task::{Context, Poll, Waker};
use hashbrown::HashSet;
mod task_execution;

#[cfg(test)]
use crate::HostOpId;
use crate::access::{Access, AccessLog, NodeId, ResourceKey};
use crate::dirty::{DirtyEngine, DirtyKey};
use crate::dispatch::{Dispatcher, InlineDispatcher};
use crate::executor::Executor;
use crate::node_access::NodeAccess;
use crate::observer::{GraphObserver, NoGraphObserver, PublishView};
use crate::plan::{PlanScope, RunPlan, RunPlanTrace};
use crate::report::{NodeRunDetail, PendingInfo, ReportDetailMask, RunDetailReport, RunSummary};

/// Graph errors, parameterized by the executor's node error type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GraphError<E> {
    /// A node id was invalid.
    BadNodeId,
    /// A deferred poll unwound; this attempt was cancelled and cannot safely resume.
    TaskAbandoned {
        /// Attempt whose continuation was abandoned.
        id: NodeAttempt,
    },
    /// Outputs cannot be evicted while the node owns an active deferred task.
    NodeTaskActive {
        /// Node with an active deferred task.
        node: NodeId,
    },
    /// A node declared no output through which execution could be scheduled.
    NoOutputs,
    /// A requested dependency would create a cycle. The rejected dependencies are not installed.
    DependencyCycle {
        /// Output that would gain the dependency.
        from: ResourceKey,
        /// Resource that already depends on that output.
        to: ResourceKey,
    },
    /// A completed attempt still has unresolved graph-output reads.
    UnresolvedOutputReads {
        /// Reader that must explicitly yield before producers can run.
        node: NodeId,
        /// Producers requiring verification or execution.
        producers: Vec<NodeId>,
    },
    /// An attempt requested restart without requesting a pending producer.
    PendingWithoutReads {
        /// Offending computation.
        node: NodeId,
    },
    /// A pending attempt recorded host effects and cannot be replayed safely.
    PendingAfterWrite {
        /// Offending computation. Recorded writes remain invalidated.
        node: NodeId,
    },
    /// Runtime requests encountered an active reader, closing a dependency cycle.
    DynamicDependencyCycle {
        /// Active reader chain followed by the repeated node.
        path: Vec<NodeId>,
    },
    /// A node declared the same output name more than once.
    DuplicateOutput {
        /// The repeated output name.
        name: Box<str>,
    },
    /// A named node input does not exist.
    UnknownInput {
        /// Node whose input was requested.
        node: NodeId,
        /// Input name.
        name: Box<str>,
    },
    /// A named node output does not exist.
    UnknownOutput {
        /// Node whose output was requested.
        node: NodeId,
        /// Output name.
        name: Box<str>,
    },
    /// A positional input is outside the node's declared slots.
    UnknownInputId {
        /// Target node.
        node: NodeId,
        /// Requested input.
        input: InputId,
    },
    /// A positional output is outside the producer's declared slots.
    UnknownOutputId {
        /// Producer node.
        node: NodeId,
        /// Requested output.
        output: OutputId,
    },
    /// A required input binding was missing.
    MissingInput {
        /// Node that is missing the binding.
        node: NodeId,
        /// Input name.
        name: Box<str>,
    },
    /// A required upstream output was missing.
    MissingUpstreamOutput {
        /// Reader whose input could not be supplied.
        reader: NodeId,
        /// Upstream node, possibly removed.
        node: NodeId,
        /// Requested positional output.
        output: OutputId,
    },
    /// The node produced an unexpected number of outputs.
    BadOutputArity {
        /// Node that produced outputs.
        node: NodeId,
    },
    /// The executor rejected a node definition before it was added to the graph.
    InvalidNode(E),
    /// The executor failed while running a node.
    Node {
        /// Node being executed.
        node: NodeId,
        /// Executor failure.
        source: E,
    },
    /// A report-producing run failed after collecting a partial report.
    RunReportFailed {
        /// Original execution error.
        source: Box<Self>,
        /// Report rows collected for nodes that completed before the failure.
        partial_report: Box<RunDetailReport>,
    },
}

impl<E> GraphError<E> {
    /// Returns the partial report carried by a failed report-producing run, if present.
    #[must_use]
    pub fn partial_report(&self) -> Option<&RunDetailReport> {
        match self {
            Self::RunReportFailed { partial_report, .. } => Some(partial_report),
            _ => None,
        }
    }
}

impl<E: fmt::Display> fmt::Display for GraphError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnresolvedOutputReads { node, producers } => write!(
                f,
                "node {} completed with pending producers {producers:?}; return NodeOutcome::Pending from a restartable computation",
                node.as_u64()
            ),
            Self::PendingWithoutReads { node } => write!(
                f,
                "node {} requested restart without pending output reads",
                node.as_u64()
            ),
            Self::PendingAfterWrite { node } => write!(
                f,
                "node {} recorded host writes before suspending; resolve producers before effects",
                node.as_u64()
            ),
            Self::DynamicDependencyCycle { path } => write!(
                f,
                "dynamic dependency cycle {path:?}; remove a cyclic output read"
            ),
            Self::TaskAbandoned { id } => write!(
                f,
                "node {} attempt {} unwound during a task poll; its work was cancelled",
                id.node.as_u64(),
                id.attempt
            ),
            Self::NodeTaskActive { node } => write!(
                f,
                "node {} has an active deferred task; cancel or complete the task before evicting its outputs",
                node.as_u64()
            ),
            Self::BadNodeId => write!(f, "bad node id"),
            Self::NoOutputs => write!(
                f,
                "a node must declare at least one output; return a unit value to represent completion"
            ),
            Self::UnknownInputId { node, input } => write!(
                f,
                "unknown input slot: node={} input={}",
                node.as_u64(),
                input.index()
            ),
            Self::UnknownOutputId { node, output } => write!(
                f,
                "unknown output slot: node={} output={}",
                node.as_u64(),
                output.index()
            ),
            Self::DependencyCycle { from, to } => write!(
                f,
                "dependency cycle: {from:?} cannot depend on {to:?}; remove the cyclic connection"
            ),
            Self::DuplicateOutput { name } => write!(
                f,
                "duplicate node output name: {name}; output names must be unique within a node"
            ),
            Self::UnknownInput { node, name } => write!(
                f,
                "unknown node input: node={} input={name}; check the input_names passed to add_node(...)",
                node.as_u64()
            ),
            Self::UnknownOutput { node, name } => write!(
                f,
                "unknown node output: node={} output={name}; check the producer's output names",
                node.as_u64()
            ),
            Self::MissingInput { node, name } => {
                write!(
                    f,
                    "missing input binding: node={} input={name}; bind it with set_input_value(...) or connect an upstream output to this input",
                    node.as_u64()
                )
            }
            Self::MissingUpstreamOutput {
                reader,
                node,
                output,
            } => write!(
                f,
                "missing upstream output: reader={} upstream_node={} output={}; reconnect the input to a live producer",
                reader.as_u64(),
                node.as_u64(),
                output.index()
            ),
            Self::BadOutputArity { node } => {
                write!(
                    f,
                    "node produced unexpected output arity: node={}; produced value count must match the node's declared output names",
                    node.as_u64()
                )
            }
            Self::InvalidNode(source) => write!(f, "invalid node definition: {source}"),
            Self::Node { node, source } => {
                write!(f, "node execution failed: node={} {source}", node.as_u64())
            }
            Self::RunReportFailed {
                source,
                partial_report,
            } => write!(
                f,
                "graph run failed after collecting {} executed and {} cut-off report rows: {source}",
                partial_report.executed.len(),
                partial_report.cut_off.len()
            ),
        }
    }
}

impl<E: core::error::Error + 'static> core::error::Error for GraphError<E> {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::InvalidNode(source) | Self::Node { source, .. } => Some(source),
            Self::RunReportFailed { source, .. } => Some(source.as_ref()),
            _ => None,
        }
    }
}

pub(crate) enum NodeStep {
    Executed,
    CutOff,
    Pending(Vec<NodeId>),
    Waiting,
    Blocked,
}

/// Ownership returned by removing a node. Its identity is permanently retired.
#[derive(Debug)]
pub struct RemovedNode<X: Executor> {
    /// Removed executor body.
    pub body: X::Node,
    /// Last committed outputs, retained until the caller drops or retires them.
    pub outputs: NodeOutputs<X::Value>,
}

#[derive(Clone, Debug)]
pub(crate) enum Binding<V> {
    External {
        value: V,
        read_id: DirtyKey,
    },
    FromNode {
        node: NodeId,
        output: OutputId,
        read_id: DirtyKey,
    },
}

#[derive(Debug)]
pub(crate) struct Node<X: Executor> {
    pub(crate) id: NodeId,
    pub(crate) body: Option<X::Node>,
    pub(crate) label: Option<Box<str>>,
    pub(crate) input_names: Box<[Box<str>]>,
    pub(crate) inputs: Box<[Option<Binding<X::Value>>]>,
    pub(crate) output_ids: Box<[DirtyKey]>,
    pub(crate) outputs: NodeOutputs<X::Value>,
    pub(crate) last_access: Option<AccessLog>,
    pub(crate) last_read_ids: Box<[DirtyKey]>,
    pub(crate) deps_initialized: bool,
    pub(crate) run_count: u64,
    attempt_count: u64,
    verified_at: u64,
}

/// Incremental execution graph over the nodes of an [`Executor`].
///
/// The graph owns node identity, input bindings, dependency tracking, dirty propagation,
/// scheduling, and reporting. The executor owns node bodies and the values that flow between
/// them.
///
/// ## Semantics
///
/// - External inputs are identified by name. A node input binding with name `"foo"` will record
///   reads of [`ResourceKey::Input("foo")`](ResourceKey::Input) when executed.
/// - To invalidate an input, call [`ExecutionGraph::invalidate_input`] with the same name string
///   that was used when binding the value via [`ExecutionGraph::set_input_value`].
/// - Additional dependency reads/writes are recorded by the executor through the
///   [`NodeAccess`] it receives for each run.
/// - Dependencies are refined dynamically: after each run, each output key’s dependency set is
///   replaced with “all reads observed during that run, minus any key the node also wrote”. A node
///   is therefore never re-triggered by its own writes — a node that reads and writes the same key
///   (a read-modify-write) reaches a fixpoint — while *other* nodes that read the written key are
///   still invalidated. Because such a key is excluded from the writer's own dependency set, even
///   an external invalidation of it will not re-run that node: treat a key a node writes as an
///   output it owns, not an input. Binding edits install current authored prerequisites for
///   ordering and cycle checks until publication, retaining historical reads for invalidation.
/// - [`ExecutionGraph::run_all`] / [`ExecutionGraph::run_node`] execute dirty work and return a
///   cheap executed-node summary. With early cutoff (see [`Executor::values_equal`]), scheduled
///   nodes whose reads all turn out unchanged during the run are skipped and counted separately.
/// - If you need “why re-ran” data, use [`ExecutionGraph::run_all_with_report`] /
///   [`ExecutionGraph::run_node_with_report`] with an appropriate [`ReportDetailMask`].
///   Use [`ReportDetailMask::FULL`] for the full path-rich report.
///
/// ## Access log collection
///
/// Per-node access logs are **not** collected by default. Callers that need
/// [`node_last_access`](ExecutionGraph::node_last_access) must first call
/// [`set_collect_access_log(true)`](ExecutionGraph::set_collect_access_log).
#[derive(Debug)]
pub struct ExecutionGraph<X: Executor> {
    pub(crate) executor: X,
    dirty: DirtyEngine,
    pub(crate) nodes: Nodes<X>,
    scratch: Scratch<X::Value>,
    collect_access: bool,
    execution_attempts: u64,
    tasks: Tasks<X::Value, X::Error>,
    // Dynamic requests from paused or blocked readers. These are scheduling hints,
    // never committed edges. Edits can change even reads that have no key yet.
    pub(crate) pending_requests: BTreeMap<NodeId, Vec<NodeId>>,
}

#[derive(Debug)]
struct Scratch<V> {
    to_run: Vec<NodeId>,
    seen: HashSet<NodeId>,
    read_ids: Vec<DirtyKey>,
    write_ids: Vec<DirtyKey>,
    args: Vec<V>,
    outputs: Vec<V>,
    changed: Vec<bool>,
}

impl<V> Default for Scratch<V> {
    fn default() -> Self {
        Self {
            to_run: Vec::new(),
            seen: HashSet::new(),
            read_ids: Vec::new(),
            write_ids: Vec::new(),
            args: Vec::new(),
            outputs: Vec::new(),
            changed: Vec::new(),
        }
    }
}

impl<V> Scratch<V> {
    #[inline]
    fn start_drain(&mut self) {
        self.to_run.clear();
        debug_assert!(
            self.seen.is_empty(),
            "previous plan must release visited nodes"
        );
    }

    fn take_node(&mut self, node: NodeId) -> bool {
        if !self.seen.insert(node) {
            return false;
        }
        self.to_run.push(node);
        true
    }

    /// Canonicalizes `read_ids` in place into the set of dependencies the caller will install for
    /// this node's outputs (via [`DirtyEngine::set_dependencies`]); this method does not touch the
    /// dirty engine itself.
    ///
    /// Reads are sorted and deduped to set semantics, so access emission order does not cause
    /// spurious dependency-set "changes" across runs. Any key the node also *wrote* this run is
    /// then removed from `read_ids`: the write already marked that key dirty (so *other* nodes
    /// that read it are still invalidated), but a node must not depend on — and so be re-triggered
    /// by — its own writes, or a read-modify-write node would never reach a fixpoint.
    #[inline]
    fn finalize_node_deps(&mut self) {
        self.read_ids.sort_unstable();
        self.read_ids.dedup();
        if !self.write_ids.is_empty() {
            self.write_ids.sort_unstable();
            self.write_ids.dedup();
            let write_ids = &self.write_ids;
            self.read_ids
                .retain(|id| write_ids.binary_search(id).is_err());
        }
    }
}

impl<X: Executor> ExecutionGraph<X> {
    /// Creates an empty graph that runs its nodes with `executor`.
    #[must_use]
    pub fn new(executor: X) -> Self {
        Self {
            executor,
            dirty: DirtyEngine::new(),
            nodes: Nodes::new(),
            scratch: Scratch::default(),
            collect_access: false,
            execution_attempts: 0,
            tasks: Tasks::default(),
            pending_requests: BTreeMap::new(),
        }
    }

    /// Returns the executor.
    #[must_use]
    #[inline]
    pub fn executor(&self) -> &X {
        &self.executor
    }

    /// Returns the executor mutably.
    ///
    /// Changing executor state here does not mark anything dirty; use
    /// [`invalidate`](ExecutionGraph::invalidate) with the keys the executor reports for that
    /// state.
    #[inline]
    pub fn executor_mut(&mut self) -> &mut X {
        self.pending_requests.clear();
        &mut self.executor
    }

    /// Enables or disables collection of per-node access logs.
    ///
    /// When enabled, each node's full [`AccessLog`] (bindings, executor accesses, output writes)
    /// is stored after execution and can be retrieved with [`ExecutionGraph::node_last_access`].
    /// When disabled (the default), the access log is not built, eliminating significant per-run
    /// allocation overhead.
    pub fn set_collect_access_log(&mut self, collect: bool) {
        self.collect_access = collect;
    }

    /// Returns the most recent access log for `node`, if access log collection is enabled.
    ///
    /// Returns `None` if the node has not been run or if access log collection was disabled
    /// during the last run.
    #[must_use]
    #[inline]
    pub fn node_last_access(&self, node: NodeId) -> Option<&AccessLog> {
        let index = usize::try_from(node.as_u64()).ok()?;
        self.nodes.get(index)?.last_access.as_ref()
    }

    /// Sets an advisory debug label for `node`.
    ///
    /// Labels do not affect scheduling, dependency keys, or graph identity. They are intended for
    /// reports and DOT output, where a domain name is easier to read than a raw [`NodeId`].
    ///
    /// Returns [`GraphError::BadNodeId`] for an unknown node.
    pub fn set_node_label(
        &mut self,
        node: NodeId,
        label: impl Into<Box<str>>,
    ) -> Result<(), GraphError<X::Error>> {
        let index = usize::try_from(node.as_u64()).map_err(|_| GraphError::BadNodeId)?;
        let Some(n) = self.nodes.get_mut(index) else {
            return Err(GraphError::BadNodeId);
        };
        n.label = Some(label.into());
        Ok(())
    }

    /// Clears the advisory debug label for `node`.
    ///
    /// Returns [`GraphError::BadNodeId`] for an unknown node.
    pub fn clear_node_label(&mut self, node: NodeId) -> Result<(), GraphError<X::Error>> {
        let index = usize::try_from(node.as_u64()).map_err(|_| GraphError::BadNodeId)?;
        let Some(n) = self.nodes.get_mut(index) else {
            return Err(GraphError::BadNodeId);
        };
        n.label = None;
        Ok(())
    }

    /// Returns the advisory debug label for `node`, if one was set.
    #[must_use]
    #[inline]
    pub fn node_label(&self, node: NodeId) -> Option<&str> {
        let index = usize::try_from(node.as_u64()).ok()?;
        self.nodes.get(index)?.label.as_deref()
    }

    /// Returns the executor's advisory description of `node`, if it provides one.
    #[must_use]
    #[inline]
    pub fn node_description(&self, node: NodeId) -> Option<alloc::string::String> {
        let index = usize::try_from(node.as_u64()).ok()?;
        self.executor
            .describe(self.nodes.get(index)?.body.as_ref()?)
    }

    /// Iterates over all live node identities in the graph in unspecified order.
    #[inline]
    pub fn nodes(&self) -> impl Iterator<Item = NodeId> {
        self.nodes.iter().map(|n| n.id)
    }

    /// Borrows the executor-defined body of `node`, if `node` exists.
    #[must_use]
    #[inline]
    pub fn node_body(&self, node: NodeId) -> Option<&X::Node> {
        let index = usize::try_from(node.as_u64()).ok()?;
        self.nodes.get(index)?.body.as_ref()
    }

    /// Returns the declared input port names of `node` in positional ([`InputId`]) order.
    #[must_use]
    #[inline]
    pub fn node_input_names(&self, node: NodeId) -> Option<&[Box<str>]> {
        let index = usize::try_from(node.as_u64()).ok()?;
        Some(&self.nodes.get(index)?.input_names)
    }

    /// Returns the declared output port names of `node` in positional ([`OutputId`]) order.
    #[must_use]
    #[inline]
    pub fn node_output_names(&self, node: NodeId) -> Option<&[Box<str>]> {
        let index = usize::try_from(node.as_u64()).ok()?;
        Some(&self.nodes.get(index)?.outputs.names)
    }

    /// Returns deduplicated consumer nodes that currently depend on `(node, output)` in ascending
    /// [`NodeId`] order.
    ///
    /// This reflects the graph's reverse dependency index, which includes both committed readers
    /// and pending authored wiring until replaced by publication. Returns `None` if `node` or
    /// `output` does not exist.
    #[must_use]
    pub fn node_consumers(
        &self,
        node: NodeId,
        output: OutputId,
    ) -> Option<impl Iterator<Item = NodeId>> {
        let index = usize::try_from(node.as_u64()).ok()?;
        let output_key = *self
            .nodes
            .get(index)?
            .output_ids
            .get(output.index() as usize)?;
        let mut consumers: Vec<NodeId> = self
            .dirty
            .consumers(output_key)
            .iter()
            .filter_map(|&key| match self.dirty.key(key) {
                ResourceKey::NodeOutput { node: consumer, .. } => Some(*consumer),
                _ => None,
            })
            .collect();
        consumers.sort_unstable();
        consumers.dedup();
        Some(consumers.into_iter())
    }

    /// Returns the graph's monotonic logical revision counter.
    ///
    /// Starts at `0` and advances whenever an external input or host resource is invalidated or a
    /// node publishes a changed output.
    #[must_use]
    #[inline]
    pub fn revision(&self) -> u64 {
        self.dirty.revision()
    }

    pub(crate) fn last_external_change(&self) -> u64 {
        self.dirty.last_external_change
    }

    /// Returns the logical revision at which `node` was last published or verified by early
    /// cutoff.
    ///
    /// Returns `Some(0)` for a live node that has not yet published, and `None` if `node` does
    /// not exist.
    #[must_use]
    #[inline]
    pub fn node_verified_at(&self, node: NodeId) -> Option<u64> {
        let index = usize::try_from(node.as_u64()).ok()?;
        Some(self.nodes.get(index)?.verified_at)
    }

    /// Returns the logical revision at which `(node, output)` last published a changed value.
    ///
    /// Returns `Some(0)` for a declared output that has never published a value, and `None` if
    /// `node` or `output` does not exist.
    #[must_use]
    #[inline]
    pub fn output_changed_at(&self, node: NodeId, output: OutputId) -> Option<u64> {
        let index = usize::try_from(node.as_u64()).ok()?;
        let output_key = *self
            .nodes
            .get(index)?
            .output_ids
            .get(output.index() as usize)?;
        Some(self.dirty.changed_at(output_key))
    }

    /// Explains why `node` is currently pending without executing any work.
    ///
    /// Returns `None` if `node` does not exist or is currently clean ([`NodeStatus::Current`]).
    #[must_use]
    pub fn explain_pending(&self, node: NodeId) -> Option<PendingInfo> {
        let index = usize::try_from(node.as_u64()).ok()?;
        let n = self.nodes.get(index)?;
        let pending_key = n
            .output_ids
            .iter()
            .copied()
            .find(|&key| self.dirty.is_pending(key))?;
        let because_of = self.dirty.key(pending_key).clone();
        let why_path = self.dirty.explain_path(pending_key).unwrap_or_default();
        let forced = n.output_ids.iter().any(|&key| self.dirty.is_forced(key));
        Some(PendingInfo {
            because_of,
            why_path,
            forced,
        })
    }

    /// Returns the upstream nodes currently holding active deferred tasks that block `node`, in
    /// ascending [`NodeId`] order.
    ///
    /// This follows outstanding dynamic requests as well as committed dependencies.
    /// A request alone does not change [`Self::node_dependencies`].
    ///
    /// Returns `Some` with an empty iterator when `node` exists and is not blocked by any
    /// upstream waiting task (including when `node` is [`NodeStatus::Current`] or is itself
    /// waiting only on external work). Returns `None` if `node` does not exist.
    #[must_use]
    pub fn node_blockers(&self, node: NodeId) -> Option<impl Iterator<Item = NodeId>> {
        let n = self.nodes.get(usize::try_from(node.as_u64()).ok()?)?;
        let mut blockers = Vec::new();
        if !self.tasks.active.is_empty()
            && (self.tasks.active.contains_key(&node)
                || n.output_ids.iter().any(|&key| self.dirty.is_pending(key)))
        {
            let mut visited = HashSet::new();
            let mut stack = Vec::new();
            self.push_pending_upstream(node, node, &mut stack);
            while let Some(curr) = stack.pop() {
                if !visited.insert(curr) {
                    continue;
                }
                if self.tasks.active.contains_key(&curr) {
                    blockers.push(curr);
                }
                self.push_pending_upstream(curr, node, &mut stack);
            }
            blockers.sort_unstable();
        }
        Some(blockers.into_iter())
    }

    fn is_node_pending(&self, node: NodeId) -> bool {
        usize::try_from(node.as_u64())
            .ok()
            .and_then(|idx| self.nodes.get(idx))
            .is_some_and(|n| n.output_ids.iter().any(|&key| self.dirty.is_pending(key)))
    }

    fn push_pending_upstream(&self, node: NodeId, target: NodeId, stack: &mut Vec<NodeId>) {
        if let Some(n) = usize::try_from(node.as_u64())
            .ok()
            .and_then(|idx| self.nodes.get(idx))
        {
            for &dep in self.dirty.effective_dependencies(n.output_ids[0]) {
                if let ResourceKey::NodeOutput { node: producer, .. } = self.dirty.key(dep)
                    && *producer != target
                    && self.is_node_pending(*producer)
                {
                    stack.push(*producer);
                }
            }
        }
        let task = self.tasks.active.get(&node);
        let requests = task
            .map(|task| &task.requested)
            .or_else(|| self.pending_requests.get(&node));
        if let Some(producers) = requests {
            for &producer in producers {
                if producer != target && self.is_node_pending(producer) {
                    stack.push(producer);
                }
            }
        }
        if let Some(task) = task {
            for &dep in task.reads.keys() {
                if let ResourceKey::NodeOutput { node: producer, .. } = self.dirty.key(dep)
                    && *producer != target
                    && self.is_node_pending(*producer)
                {
                    stack.push(*producer);
                }
            }
        }
    }

    fn has_node_blocker(&self, node: NodeId) -> bool {
        if self.tasks.active.is_empty() {
            return false;
        }
        let mut visited = HashSet::new();
        let mut stack = Vec::new();
        self.push_pending_upstream(node, node, &mut stack);
        while let Some(curr) = stack.pop() {
            if !visited.insert(curr) {
                continue;
            }
            if self.tasks.active.contains_key(&curr) {
                return true;
            }
            self.push_pending_upstream(curr, node, &mut stack);
        }
        false
    }

    /// Adds a node and returns its [`NodeId`].
    ///
    /// `input_names` names the node's positional inputs; the executor receives bound values in
    /// this order. `output_names` names the values the executor must produce, in order. Both are
    /// part of the dependency key space: inputs are bound by name and outputs are wired by name.
    ///
    /// Returns [`GraphError::NoOutputs`] if no outputs are declared, or
    /// [`GraphError::DuplicateOutput`] if an output name repeats. Scheduling is driven by outputs;
    /// computations without a result must declare and produce a unit-valued completion output.
    /// Duplicate input names are permitted and alias one binding.
    pub fn add_node(
        &mut self,
        body: X::Node,
        input_names: Vec<Box<str>>,
        output_names: Vec<Box<str>>,
    ) -> Result<NodeId, GraphError<X::Error>> {
        if output_names.is_empty() {
            return Err(GraphError::NoOutputs);
        }
        let node = self.nodes.next_id();

        let mut seen: BTreeSet<&str> = BTreeSet::new();
        for name in &output_names {
            if !seen.insert(name.as_ref()) {
                return Err(GraphError::DuplicateOutput { name: name.clone() });
            }
        }

        self.pending_requests.clear();
        // Intern output keys once at node creation time.
        let mut output_ids: Vec<DirtyKey> = Vec::with_capacity(output_names.len());
        for slot in 0..output_names.len() {
            let id = self.dirty.intern(ResourceKey::node_output(
                node,
                OutputId::new(u32::try_from(slot).expect("too many outputs")),
            ));
            self.dirty.mark_dirty(id);
            output_ids.push(id);
        }

        let input_count = input_names.len();

        let n = Node {
            id: node,
            body: Some(body),
            label: None,
            input_names: input_names.into_boxed_slice(),
            inputs: alloc::vec![None; input_count].into_boxed_slice(),
            output_ids: output_ids.into_boxed_slice(),
            outputs: NodeOutputs {
                names: output_names.into_boxed_slice(),
                values: Box::default(),
            },
            last_access: None,
            last_read_ids: Box::default(),
            deps_initialized: false,
            run_count: 0,
            attempt_count: 0,
            verified_at: 0,
        };

        self.nodes.push(n);
        Ok(node)
    }

    /// Binds a named input to a concrete value.
    ///
    /// The `name` is part of the dependency key space. If you later want to trigger re-execution
    /// of nodes that read this input, call [`ExecutionGraph::invalidate_input`] with the same
    /// `name` string.
    ///
    /// If a node declares duplicate input names (for example `["x", "x"]`), those slots are
    /// treated as aliases: setting `"x"` binds all matching slots.
    ///
    /// Rebinding a slot to a different key (for example from a `connect`ed output to an external
    /// value) rewires the node as [`ExecutionGraph::connect`] does: its outputs are marked dirty,
    /// so the next run executes it with the new binding and never cuts it off, and
    /// `invalidate_input(name)` reaches it even before it has read `name`. Setting a new value
    /// under the same key does not by itself schedule the node; invalidate the input to do that.
    ///
    /// Returns [`GraphError::BadNodeId`] for an unknown node or [`GraphError::UnknownInput`] for
    /// an input name that was not declared when the node was added.
    pub fn set_input_value(
        &mut self,
        node: NodeId,
        name: impl Into<Box<str>>,
        value: X::Value,
    ) -> Result<(), GraphError<X::Error>> {
        let name: Box<str> = name.into();
        let index = usize::try_from(node.as_u64()).map_err(|_| GraphError::BadNodeId)?;
        let n = self.nodes.get(index).ok_or(GraphError::BadNodeId)?;
        let slots: Vec<_> = n
            .input_names
            .iter()
            .enumerate()
            .filter(|(_, candidate)| candidate.as_ref() == name.as_ref())
            .map(|(slot, _)| slot)
            .collect();
        if slots.is_empty() {
            return Err(GraphError::UnknownInput { node, name });
        }
        let read_id = self.intern_input_id(&name);
        for slot in slots {
            self.bind(
                node,
                slot,
                Some(Binding::External {
                    value: value.clone(),
                    read_id,
                }),
            )?;
        }
        Ok(())
    }

    /// Resolves a declared input name to its first positional slot.
    pub fn input_id(&self, node: NodeId, name: &str) -> Result<InputId, GraphError<X::Error>> {
        let n = self
            .nodes
            .get(usize::try_from(node.as_u64()).map_err(|_| GraphError::BadNodeId)?)
            .ok_or(GraphError::BadNodeId)?;
        let slot = n
            .input_names
            .iter()
            .position(|candidate| candidate.as_ref() == name)
            .ok_or_else(|| GraphError::UnknownInput {
                node,
                name: name.into(),
            })?;
        Ok(InputId::new(u32::try_from(slot).expect("too many inputs")))
    }

    /// Resolves a declared output name to its positional ID.
    pub fn output_id(&self, node: NodeId, name: &str) -> Result<OutputId, GraphError<X::Error>> {
        let n = self
            .nodes
            .get(usize::try_from(node.as_u64()).map_err(|_| GraphError::BadNodeId)?)
            .ok_or(GraphError::BadNodeId)?;
        let slot = n
            .outputs
            .names
            .iter()
            .position(|candidate| candidate.as_ref() == name)
            .ok_or_else(|| GraphError::UnknownOutput {
                node,
                name: name.into(),
            })?;
        Ok(OutputId::new(
            u32::try_from(slot).expect("too many outputs"),
        ))
    }

    /// Borrows an input's current authored source, or `None` if it is unbound.
    ///
    /// This is distinct from [`Self::node_dependencies`], which describes the last successful
    /// execution. Rewiring can change this source while cached output values remain pending.
    /// Missing producers remain inspectable as [`InputSource::NodeOutput`].
    pub fn node_input_source(
        &self,
        node: NodeId,
        input: InputId,
    ) -> Result<Option<InputSource<'_, X::Value>>, GraphError<X::Error>> {
        self.validate_input(node, input)?;
        let n = &self.nodes[usize::try_from(node.as_u64()).expect("validated node id")];
        Ok(n.inputs[input.index() as usize]
            .as_ref()
            .map(|binding| match binding {
                Binding::External { value, read_id } => InputSource::External {
                    value,
                    key: self.dirty.key(*read_id),
                },
                Binding::FromNode { node, output, .. } => InputSource::NodeOutput {
                    node: *node,
                    output: *output,
                },
            }))
    }

    /// Clears one authored input without executing work or discarding cached outputs/history.
    ///
    /// The node becomes pending. Execution reports [`GraphError::MissingInput`] until that slot
    /// is rebound. Use [`Self::input_id`] to resolve a named slot. Clearing an unbound slot is a
    /// no-op; duplicate input names still identify separate positional slots here.
    ///
    /// ```rust
    /// use execution_graph::{ExecutionGraph, FnExecutor, FnNode, GraphError, InputSource};
    ///
    /// let mut graph = ExecutionGraph::new(FnExecutor::<i64, ()>::new());
    /// let reader = graph.add_node(
    ///     FnNode::new(|inputs, outputs, _| { outputs.push(inputs[0]); Ok(()) }),
    ///     vec!["value".into()], vec!["out".into()],
    /// ).unwrap();
    /// let input = graph.input_id(reader, "value").unwrap();
    /// graph.set_input_value(reader, "value", 7).unwrap();
    /// graph.run_node(reader).unwrap();
    /// let old_reads: Vec<_> = graph.node_dependencies(reader).unwrap().cloned().collect();
    ///
    /// graph.clear_input(reader, input).unwrap();
    /// assert!(graph.node_input_source(reader, input).unwrap().is_none());
    /// assert_eq!(graph.node_dependencies(reader).unwrap().cloned().collect::<Vec<_>>(), old_reads);
    /// assert_eq!(graph.node_outputs(reader).unwrap().get("out"), Some(&7));
    /// assert!(matches!(graph.run_node(reader), Err(GraphError::MissingInput { .. })));
    ///
    /// graph.set_input_value(reader, "value", 9).unwrap();
    /// assert!(matches!(graph.node_input_source(reader, input).unwrap(),
    ///     Some(InputSource::External { value: &9, .. })));
    /// graph.run_node(reader).unwrap();
    /// assert_eq!(graph.node_outputs(reader).unwrap().get("out"), Some(&9));
    /// ```
    pub fn clear_input(
        &mut self,
        node: NodeId,
        input: InputId,
    ) -> Result<(), GraphError<X::Error>> {
        self.validate_input(node, input)?;
        self.bind(node, input.index() as usize, None)
    }

    /// Returns the declared name of a positional input, if the node and slot exist.
    pub fn input_name(&self, node: NodeId, input: InputId) -> Option<&str> {
        self.nodes
            .get(usize::try_from(node.as_u64()).ok()?)?
            .input_names
            .get(input.index() as usize)
            .map(Box::as_ref)
    }

    /// Returns the declared name of a positional output, if the node and slot exist.
    pub fn output_name(&self, node: NodeId, output: OutputId) -> Option<&str> {
        self.nodes
            .get(usize::try_from(node.as_u64()).ok()?)?
            .outputs
            .names
            .get(output.index() as usize)
            .map(Box::as_ref)
    }

    /// Reports live graph counts and reusable slot capacities, excluding executor-owned storage.
    ///
    /// Counts are computed on request, not collected on the execution path. Capacities describe
    /// reusable slots rather than bytes; they let callers verify bounded storage during churn.
    pub fn storage_stats(&self) -> crate::GraphStorageStats {
        let (resources, dependencies, pending_outputs, resource_capacity, dependency_capacity) =
            self.dirty.stats();
        crate::GraphStorageStats {
            nodes: self.nodes.len(),
            resources,
            dependencies,
            pending_outputs,
            node_capacity: self.nodes.capacity(),
            resource_capacity,
            dependency_capacity,
        }
    }

    /// Binds one positional input to an integer-identified external resource.
    ///
    /// `key` belongs to the global `ResourceKey::InputId` namespace; `input` is only a node-local
    /// slot. Rebinding schedules the node. Updating a value under the same key requires a
    /// subsequent `invalidate(ResourceKey::InputId(key))`, just like named external inputs.
    pub fn set_input_value_by_id(
        &mut self,
        node: NodeId,
        input: InputId,
        key: u64,
        value: X::Value,
    ) -> Result<(), GraphError<X::Error>> {
        self.validate_input(node, input)?;
        let read_id = self.dirty.intern(ResourceKey::InputId(key));
        self.bind(
            node,
            input.index() as usize,
            Some(Binding::External { value, read_id }),
        )
    }

    /// Connects named ports. Duplicate target input names bind all matching slots.
    ///
    /// Rejects invalid nodes, unknown names, and dependency cycles without changing wiring.
    pub fn connect(
        &mut self,
        from: NodeId,
        output: impl Into<Box<str>>,
        to: NodeId,
        input: impl Into<Box<str>>,
    ) -> Result<(), GraphError<X::Error>> {
        let output = self.output_id(from, &output.into())?;
        let input: Box<str> = input.into();
        let n = self
            .nodes
            .get(usize::try_from(to.as_u64()).map_err(|_| GraphError::BadNodeId)?)
            .ok_or(GraphError::BadNodeId)?;
        let slots: Vec<_> = n
            .input_names
            .iter()
            .enumerate()
            .filter(|(_, name)| name.as_ref() == input.as_ref())
            .map(|(slot, _)| InputId::new(u32::try_from(slot).unwrap()))
            .collect();
        if slots.is_empty() {
            return Err(GraphError::UnknownInput {
                node: to,
                name: input,
            });
        }
        for slot in slots {
            self.connect_by_id(from, output, to, slot)?;
        }
        Ok(())
    }

    /// Connects positional ports without string lookup. Names remain available for diagnostics.
    pub fn connect_by_id(
        &mut self,
        from: NodeId,
        output: OutputId,
        to: NodeId,
        input: InputId,
    ) -> Result<(), GraphError<X::Error>> {
        self.validate_input(to, input)?;
        let n = self
            .nodes
            .get(usize::try_from(from.as_u64()).map_err(|_| GraphError::BadNodeId)?)
            .ok_or(GraphError::BadNodeId)?;
        let read_id = *n
            .output_ids
            .get(output.index() as usize)
            .ok_or(GraphError::UnknownOutputId { node: from, output })?;
        self.bind(
            to,
            input.index() as usize,
            Some(Binding::FromNode {
                node: from,
                output,
                read_id,
            }),
        )
    }

    fn validate_input(&self, node: NodeId, input: InputId) -> Result<(), GraphError<X::Error>> {
        let n = self
            .nodes
            .get(usize::try_from(node.as_u64()).map_err(|_| GraphError::BadNodeId)?)
            .ok_or(GraphError::BadNodeId)?;
        if input.index() as usize >= n.inputs.len() {
            return Err(GraphError::UnknownInputId { node, input });
        }
        Ok(())
    }

    fn bind(
        &mut self,
        node: NodeId,
        slot: usize,
        binding: Option<Binding<X::Value>>,
    ) -> Result<(), GraphError<X::Error>> {
        let index = usize::try_from(node.as_u64()).unwrap();
        let n = &self.nodes[index];
        let rebound = match (&n.inputs[slot], &binding) {
            (None, None) => false,
            (
                Some(Binding::External { read_id: old, .. }),
                Some(Binding::External { read_id, .. }),
            ) if old == read_id => false,
            _ => true,
        };
        if rebound {
            let mut reads = Vec::with_capacity(n.inputs.len());
            for (candidate_slot, current) in n.inputs.iter().enumerate() {
                let current = if candidate_slot == slot {
                    binding.as_ref()
                } else {
                    current.as_ref()
                };
                let key = match current {
                    Some(Binding::External { read_id, .. }) => Some(*read_id),
                    // Broken producer identities remain bindings, but their retired physical
                    // resource slots must never become prerequisites of an unrelated node.
                    Some(Binding::FromNode { node, output, .. }) => usize::try_from(node.as_u64())
                        .ok()
                        .and_then(|index| self.nodes.get(index))
                        .and_then(|producer| producer.output_ids.get(output.index() as usize))
                        .copied(),
                    None => None,
                };
                if let Some(key) = key {
                    reads.push(key);
                }
            }
            reads.sort_unstable();
            reads.dedup();
            let result = if n.run_count == 0 {
                // Before first publication there is no history to retain or overlay to allocate.
                self.dirty.set_dependencies(&n.output_ids, &reads)
            } else {
                self.dirty.set_prospective(&n.output_ids, &reads)
            };
            result.map_err(|(from, to)| GraphError::DependencyCycle { from, to })?;
            let n = &mut self.nodes[index];
            n.deps_initialized = false;
            for &key in &n.output_ids {
                self.dirty.mark_dirty(key);
            }
        }
        self.tasks
            .cancel(node, TaskCancelReason::Rebound, &mut self.dirty);
        self.pending_requests.clear();
        self.nodes[index].inputs[slot] = binding;
        self.dirty.collect_unused();
        Ok(())
    }

    /// Marks an input key dirty (propagating to dependents after dependencies are established).
    ///
    /// This marks `ResourceKey::Input(name)` dirty. For incremental scheduling to work, `name`
    /// must match the binding name used by [`ExecutionGraph::set_input_value`] (and present in a
    /// node's `input_names` list).
    #[inline]
    pub fn invalidate_input(&mut self, name: impl AsRef<str>) {
        self.invalidate(ResourceKey::input(name.as_ref()));
    }

    /// Marks `key` dirty.
    ///
    /// This is the general invalidation mechanism: you can invalidate external inputs
    /// ([`ResourceKey::Input`]), executor-managed state ([`ResourceKey::HostState`]), or
    /// conservative opaque state ([`ResourceKey::OpaqueHost`]). Invalidating a declared output
    /// forces its producer and marks every sibling output pending: execution publishes them
    /// together. Readers still use per-output equality for cutoff after that execution.
    #[inline]
    pub fn invalidate(&mut self, key: ResourceKey) {
        self.pending_requests.clear();
        if let Some(id) = self.dirty.lookup(&key) {
            if let ResourceKey::NodeOutput { node, .. } = key {
                self.tasks
                    .cancel(node, TaskCancelReason::Invalidated, &mut self.dirty);
                // Execution publishes all of a producer's outputs. Every sibling must become
                // pending so its readers cannot return a cache without verifying the producer.
                for &output in &self.nodes[usize::try_from(node.as_u64()).unwrap()].output_ids {
                    self.dirty.mark_dirty(output);
                }
            } else {
                self.dirty.mark_dirty(id);
            }
        }
        self.cancel_changed_tasks();
    }

    /// Invalidates a batch of resource keys. Duplicate roots are processed once.
    ///
    /// Unknown or unread resources require no work. Numeric input keys and named input keys
    /// occupy distinct namespaces; positional input IDs never act as external resource keys.
    pub fn invalidate_many(&mut self, keys: impl IntoIterator<Item = ResourceKey>) {
        self.pending_requests.clear();
        let mut ids = Vec::new();
        for key in keys {
            if let Some(id) = self.dirty.lookup(&key) {
                if let ResourceKey::NodeOutput { node, .. } = key {
                    self.tasks
                        .cancel(node, TaskCancelReason::Invalidated, &mut self.dirty);
                    ids.extend_from_slice(
                        &self.nodes[usize::try_from(node.as_u64()).unwrap()].output_ids,
                    );
                } else {
                    ids.push(id);
                }
            }
        }
        ids.sort_unstable();
        ids.dedup();
        for id in ids {
            self.dirty.mark_dirty(id);
        }
        self.cancel_changed_tasks();
    }

    fn intern_input_id(&mut self, name: &str) -> DirtyKey {
        self.dirty.intern(ResourceKey::input(name))
    }

    /// Removes a node, retiring its identity and reclaiming its body and graph storage.
    ///
    /// Readers of its outputs become dirty; their bound references remain explicit and fail with
    /// `MissingUpstreamOutput` until repaired. A replacement node receives a new identity.
    /// Returned outputs stay owned by the caller, allowing host-owned values to be retired safely.
    pub fn remove_node(&mut self, node: NodeId) -> Result<RemovedNode<X>, GraphError<X::Error>> {
        let index = usize::try_from(node.as_u64()).map_err(|_| GraphError::BadNodeId)?;
        self.nodes.get(index).ok_or(GraphError::BadNodeId)?;
        self.tasks
            .cancel(node, TaskCancelReason::Removed, &mut self.dirty);
        let mut readers: Vec<_> = self.tasks.active.iter().filter_map(|(&reader, task)| {
            (task.reads.keys().any(|&key| matches!(self.dirty.key(key), ResourceKey::NodeOutput { node: producer, .. } if *producer == node)) || task.requested.contains(&node)).then_some(reader)
        }).collect();
        readers.sort_unstable();
        for reader in readers {
            self.tasks
                .cancel(reader, TaskCancelReason::Removed, &mut self.dirty);
        }
        self.pending_requests.clear();
        let n = self.nodes.remove(index).expect("validated node");
        for &id in &n.output_ids {
            self.dirty.mark_dirty(id);
            let readers = self.dirty.remove(id);
            for key in readers {
                if let ResourceKey::NodeOutput { node: reader, .. } = self.dirty.key(key) {
                    let reader = usize::try_from(reader.as_u64()).unwrap();
                    if let Some(reader) = self.nodes.get_mut(reader) {
                        reader.last_read_ids = reader
                            .last_read_ids
                            .iter()
                            .copied()
                            .filter(|&key| key != id)
                            .collect();
                        reader.deps_initialized = false;
                    }
                }
                self.dirty.mark_dirty(key);
            }
        }
        self.dirty.collect_unused();
        Ok(RemovedNode {
            body: n.body.expect("idle node body"),
            outputs: n.outputs,
        })
    }

    /// Returns the most recent outputs for `node`, if present.
    #[must_use]
    #[inline]
    pub fn node_outputs(&self, node: NodeId) -> Option<&NodeOutputs<X::Value>> {
        let index = usize::try_from(node.as_u64()).ok()?;
        Some(&self.nodes.get(index)?.outputs)
    }

    /// Evicts the cached output values for `node`, returning ownership so the caller can drop or
    /// recycle them.
    ///
    /// Eviction is policy-free: the graph never chooses *when* or *what* to evict. When cached
    /// values exist, this clears `node`'s output cache and marks all of its output keys pending
    /// (and forced) so future demand recomputes `node` on demand. Input bindings, advisory labels,
    /// declared port names, committed dependencies, and run/attempt counts are preserved.
    ///
    /// Because the evicted previous values are no longer retained by the graph, `node`'s next
    /// publication treats every output as changed; retained downstream caches can still stop
    /// further propagation via early cutoff once they verify their own outputs.
    ///
    /// Returns `Ok(None)` if `node` exists and has no cached output values (for example, before
    /// its first publication or if already evicted). Returns [`GraphError::BadNodeId`] if `node`
    /// does not exist, or [`GraphError::NodeTaskActive`] if `node` currently owns an active
    /// deferred task (call [`Self::cancel_task`] first to discard active work before evicting).
    pub fn evict_node_outputs(
        &mut self,
        node: NodeId,
    ) -> Result<Option<NodeOutputs<X::Value>>, GraphError<X::Error>> {
        let index = usize::try_from(node.as_u64()).map_err(|_| GraphError::BadNodeId)?;
        if self.nodes.get(index).is_none() {
            return Err(GraphError::BadNodeId);
        }
        if self.tasks.active.contains_key(&node) {
            return Err(GraphError::NodeTaskActive { node });
        }
        let n = &mut self.nodes[index];
        if n.outputs.values.is_empty() {
            return Ok(None);
        }
        self.pending_requests.clear();
        let evicted = NodeOutputs {
            names: n.outputs.names.clone(),
            values: core::mem::take(&mut n.outputs.values),
        };
        for &id in &n.output_ids {
            self.dirty.mark_dirty(id);
        }
        Ok(Some(evicted))
    }

    /// Returns cache freshness, or `Waiting` / `Blocked` when deferred work is in progress.
    ///
    /// This reflects changes reported to the graph. Unreported external mutations cannot be
    /// detected. `node_outputs` always exposes the last committed cache, even while pending.
    pub fn node_status(&self, node: NodeId) -> Option<NodeStatus> {
        let n = self.nodes.get(usize::try_from(node.as_u64()).ok()?)?;
        if self.tasks.active.contains_key(&node) {
            return Some(NodeStatus::Waiting);
        }
        let pending = n.output_ids.iter().any(|&key| self.dirty.is_pending(key));
        if pending && self.has_node_blocker(node) {
            return Some(NodeStatus::Blocked);
        }
        Some(if n.run_count == 0 {
            NodeStatus::NeverRun
        } else if pending {
            NodeStatus::Pending
        } else {
            NodeStatus::Current
        })
    }

    /// Inspects the last successful execution's committed read set, without access logging.
    ///
    /// Before first publication this is empty. Tentative reads and conservative construction
    /// edges are excluded, as are resources also written by that execution. Removed output
    /// keys are retired; retained bindings still diagnose their missing producers when queried.
    pub fn node_dependencies(&self, node: NodeId) -> Option<impl Iterator<Item = &ResourceKey>> {
        let n = self.nodes.get(usize::try_from(node.as_u64()).ok()?)?;
        Some(n.last_read_ids.iter().map(|&key| self.dirty.key(key)))
    }

    /// Executor invocations, including suspended and failed attempts. Cutoff is not an attempt.
    pub fn node_attempt_count(&self, node: NodeId) -> Option<u64> {
        self.nodes
            .get(usize::try_from(node.as_u64()).ok()?)
            .map(|n| n.attempt_count)
    }

    /// Returns the number of successful publications by `node`.
    #[must_use]
    #[inline]
    pub fn node_run_count(&self, node: NodeId) -> Option<u64> {
        let index = usize::try_from(node.as_u64()).ok()?;
        Some(self.nodes.get(index)?.run_count)
    }

    fn plan_all(&mut self) -> RunPlan {
        self.plan_all_report(ReportDetailMask::NONE)
    }

    fn plan_all_report(&mut self, detail_mask: ReportDetailMask) -> RunPlan {
        let keys = self.dirty.schedule(None);
        self.build_plan_from_keys(PlanScope::All, keys, detail_mask)
    }

    fn plan_within_dependencies_of(
        &mut self,
        node: NodeId,
    ) -> Result<RunPlan, GraphError<X::Error>> {
        self.plan_within_dependencies_of_report(node, ReportDetailMask::NONE)
    }

    pub(crate) fn plan_within_dependencies_of_report(
        &mut self,
        node: NodeId,
        detail: ReportDetailMask,
    ) -> Result<RunPlan, GraphError<X::Error>> {
        let index = usize::try_from(node.as_u64()).map_err(|_| GraphError::BadNodeId)?;
        let n = self.nodes.get(index).ok_or(GraphError::BadNodeId)?;
        let keys = self.dirty.schedule(Some(n.output_ids.as_ref()));
        Ok(self.build_plan_from_keys(PlanScope::WithinDependenciesOf(node), keys, detail))
    }

    fn plan_within_dependencies_of_many_report(
        &mut self,
        targets: &[NodeId],
        detail: ReportDetailMask,
    ) -> Result<RunPlan, GraphError<X::Error>> {
        for &node in targets {
            let index = usize::try_from(node.as_u64()).map_err(|_| GraphError::BadNodeId)?;
            self.nodes.get(index).ok_or(GraphError::BadNodeId)?;
        }
        if targets.is_empty() || self.dirty.is_clean() {
            return Ok(RunPlan::within_dependencies_of_many(Vec::new()));
        }
        let mut roots = Vec::new();
        for &node in targets {
            let n = &self.nodes[usize::try_from(node.as_u64()).expect("validated node id")];
            roots.extend_from_slice(&n.output_ids);
        }
        let keys = self.dirty.schedule(Some(&roots));
        Ok(self.build_plan_from_keys(PlanScope::WithinDependenciesOfMany, keys, detail))
    }

    fn build_plan_from_keys(
        &mut self,
        scope: PlanScope,
        keys: Vec<DirtyKey>,
        detail: ReportDetailMask,
    ) -> RunPlan {
        self.scratch.start_drain();
        let needs_trace = detail.contains(ReportDetailMask::BECAUSE_OF)
            || detail.contains(ReportDetailMask::WHY_PATH)
            || detail.contains(ReportDetailMask::NODE_LABEL);
        let mut reports = Vec::new();
        for key in keys {
            let ResourceKey::NodeOutput { node, .. } = self.dirty.key(key) else {
                continue;
            };
            let node = *node;
            if !self.scratch.take_node(node) {
                continue;
            }
            if needs_trace {
                let trace = detail.contains(ReportDetailMask::WHY_PATH);
                reports.push(Self::report_node_detail(
                    &self.nodes,
                    node,
                    detail.contains(ReportDetailMask::NODE_LABEL),
                    detail
                        .contains(ReportDetailMask::BECAUSE_OF)
                        .then(|| self.dirty.key(key).clone()),
                    trace.then(|| self.dirty.explain_path(key).unwrap_or_default()),
                    trace.then_some(true),
                ));
            }
        }
        // Remove only the nodes visited by this plan. HashSet::clear would reset its entire
        // retained control table after every tiny edit following a large cold traversal.
        for node in &self.scratch.to_run {
            self.scratch.seen.remove(node);
        }
        let nodes = core::mem::take(&mut self.scratch.to_run);
        let plan = match scope {
            PlanScope::All => RunPlan::all(nodes),
            PlanScope::WithinDependenciesOf(node) => RunPlan::within_dependencies_of(node, nodes),
            PlanScope::WithinDependenciesOfMany => RunPlan::within_dependencies_of_many(nodes),
        };
        if needs_trace {
            plan.with_trace(RunPlanTrace::from_reports(reports))
                .with_detail(detail)
        } else {
            plan.with_detail(detail)
        }
    }

    #[inline]
    fn report_node_detail(
        nodes: &Nodes<X>,
        node: NodeId,
        collect_label: bool,
        because_of: Option<ResourceKey>,
        why_path: Option<Vec<ResourceKey>>,
        why_path_traced: Option<bool>,
    ) -> NodeRunDetail {
        NodeRunDetail {
            node,
            node_label: Self::report_node_label(nodes, node, collect_label),
            because_of,
            why_path,
            why_path_traced,
            changed_outputs: None,
        }
    }

    #[inline]
    fn report_node_label(nodes: &Nodes<X>, node: NodeId, collect_label: bool) -> Option<Box<str>> {
        if !collect_label {
            return None;
        }
        let index = usize::try_from(node.as_u64()).ok()?;
        nodes.get(index)?.label.clone()
    }

    #[inline]
    fn run_plan_observed<O: GraphObserver<X::Value, X::Error> + ?Sized>(
        &mut self,
        plan: RunPlan,
        observer: &mut O,
    ) -> Result<RunSummary, GraphError<X::Error>> {
        let mut dispatcher = InlineDispatcher;
        dispatcher.dispatch(self, plan, observer)
    }

    /// Executes a pre-built run plan and returns traced reporting data if attached.
    #[inline]
    fn run_plan_observed_with_report<O: GraphObserver<X::Value, X::Error> + ?Sized>(
        &mut self,
        plan: RunPlan,
        observer: &mut O,
    ) -> Result<RunDetailReport, GraphError<X::Error>> {
        let mut dispatcher = InlineDispatcher;
        dispatcher.dispatch_with_report(self, plan, observer)
    }

    /// Runs all currently dirty work in dependency order and returns a cheap summary.
    ///
    /// Execution is fail-fast: if a node errors, the run stops and returns that error, but the
    /// dirty state of any not-yet-executed scheduled work is preserved so a subsequent run
    /// re-attempts it.
    pub fn run_all(&mut self) -> Result<RunSummary, GraphError<X::Error>> {
        self.run_all_observed(&mut NoGraphObserver)
    }

    /// Runs all currently dirty work while delivering lifecycle callbacks to `observer` and
    /// honoring cooperative [`StepControl::Pause`](crate::StepControl::Pause) requests.
    pub fn run_all_observed<O: GraphObserver<X::Value, X::Error> + ?Sized>(
        &mut self,
        observer: &mut O,
    ) -> Result<RunSummary, GraphError<X::Error>> {
        if self.dirty.is_clean() {
            return Ok(RunSummary::default());
        }
        let plan = self.plan_all();
        self.run_plan_observed(plan, observer)
    }

    /// Runs all currently dirty work and returns a structured report.
    ///
    /// Detail payloads are selected by `detail_mask`; this keeps heavy cause-path construction
    /// opt-in. Use [`ReportDetailMask::FULL`] for the full path-rich report.
    ///
    /// If execution fails after some nodes complete, this returns
    /// [`GraphError::RunReportFailed`] with the original error and the partial report.
    pub fn run_all_with_report(
        &mut self,
        detail_mask: ReportDetailMask,
    ) -> Result<RunDetailReport, GraphError<X::Error>> {
        self.run_all_observed_with_report(detail_mask, &mut NoGraphObserver)
    }

    /// Runs all currently dirty work with `observer` and returns a structured report.
    ///
    /// If execution fails after some nodes complete, this returns
    /// [`GraphError::RunReportFailed`] with the original error and the partial report.
    pub fn run_all_observed_with_report<O: GraphObserver<X::Value, X::Error> + ?Sized>(
        &mut self,
        detail_mask: ReportDetailMask,
        observer: &mut O,
    ) -> Result<RunDetailReport, GraphError<X::Error>> {
        let plan = self.plan_all_report(detail_mask);
        self.run_plan_observed_with_report(plan, observer)
    }

    /// Runs the subgraph needed to (re)compute `node`, executing only what is currently dirty.
    ///
    /// Scheduling visits pending dependencies of the requested outputs, without scanning unrelated
    /// dirty work. Pending consumers outside this scope retain their original cause paths.
    /// Every output of an executed node is published together; readers of its other outputs
    /// remain pending and compare their observed revisions on a later query.
    ///
    /// Early cutoff works across scoped calls: pending readers whose inputs did not change can
    /// verify their cached result without executing. Host writes observed by a successful reader
    /// do not trigger that reader again on a subsequent query.
    ///
    /// Execution is fail-fast: if a node errors, the run stops and returns that error, but the
    /// dirty state of not-yet-executed work in the closure is preserved for a subsequent run.
    pub fn run_node(&mut self, node: NodeId) -> Result<RunSummary, GraphError<X::Error>> {
        self.run_node_observed(node, &mut NoGraphObserver)
    }

    /// Runs the subgraph needed to (re)compute `node` while observing execution with `observer`.
    pub fn run_node_observed<O: GraphObserver<X::Value, X::Error> + ?Sized>(
        &mut self,
        node: NodeId,
        observer: &mut O,
    ) -> Result<RunSummary, GraphError<X::Error>> {
        let plan = self.plan_within_dependencies_of(node)?;
        self.run_plan_observed(plan, observer)
    }

    /// Runs the subgraph needed to (re)compute `node` and returns a structured report.
    ///
    /// Detail payloads are selected by `detail_mask`; this keeps heavy cause-path construction
    /// opt-in. Use [`ReportDetailMask::FULL`] for the full path-rich report.
    ///
    /// If execution fails after some nodes complete, this returns
    /// [`GraphError::RunReportFailed`] with the original error and the partial report.
    pub fn run_node_with_report(
        &mut self,
        node: NodeId,
        detail_mask: ReportDetailMask,
    ) -> Result<RunDetailReport, GraphError<X::Error>> {
        self.run_node_observed_with_report(node, detail_mask, &mut NoGraphObserver)
    }

    /// Runs the subgraph needed to (re)compute `node` with `observer` and returns a structured
    /// report.
    ///
    /// If execution fails after some nodes complete, this returns
    /// [`GraphError::RunReportFailed`] with the original error and the partial report.
    pub fn run_node_observed_with_report<O: GraphObserver<X::Value, X::Error> + ?Sized>(
        &mut self,
        node: NodeId,
        detail_mask: ReportDetailMask,
        observer: &mut O,
    ) -> Result<RunDetailReport, GraphError<X::Error>> {
        let plan = self.plan_within_dependencies_of_report(node, detail_mask)?;
        self.run_plan_observed_with_report(plan, observer)
    }

    /// Runs the combined dependency closure of `targets`, executing only what is currently dirty.
    ///
    /// Shared upstream dependencies are scheduled and executed once in a single deterministic
    /// pass, while unrelated dirty work outside the union of target closures remains pending.
    /// Duplicate target IDs are deduplicated. Returns [`GraphError::BadNodeId`] without executing
    /// any work if any entry in `targets` does not refer to a live node.
    pub fn run_nodes(&mut self, targets: &[NodeId]) -> Result<RunSummary, GraphError<X::Error>> {
        self.run_nodes_observed(targets, &mut NoGraphObserver)
    }

    /// Runs the combined dependency closure of `targets` while observing execution with
    /// `observer`.
    pub fn run_nodes_observed<O: GraphObserver<X::Value, X::Error> + ?Sized>(
        &mut self,
        targets: &[NodeId],
        observer: &mut O,
    ) -> Result<RunSummary, GraphError<X::Error>> {
        let plan = self.plan_within_dependencies_of_many_report(targets, ReportDetailMask::NONE)?;
        self.run_plan_observed(plan, observer)
    }

    /// Runs the combined dependency closure of `targets` and returns a structured report.
    ///
    /// Detail payloads are selected by `detail_mask`. Shared upstream dependencies appear at most
    /// once in the report. Returns [`GraphError::BadNodeId`] without executing any work if any
    /// entry in `targets` does not refer to a live node.
    ///
    /// If execution fails after some nodes complete, this returns
    /// [`GraphError::RunReportFailed`] with the original error and the partial report.
    pub fn run_nodes_with_report(
        &mut self,
        targets: &[NodeId],
        detail_mask: ReportDetailMask,
    ) -> Result<RunDetailReport, GraphError<X::Error>> {
        self.run_nodes_observed_with_report(targets, detail_mask, &mut NoGraphObserver)
    }

    /// Runs the combined dependency closure of `targets` with `observer` and returns a structured
    /// report.
    ///
    /// If execution fails after some nodes complete, this returns
    /// [`GraphError::RunReportFailed`] with the original error and the partial report.
    pub fn run_nodes_observed_with_report<O: GraphObserver<X::Value, X::Error> + ?Sized>(
        &mut self,
        targets: &[NodeId],
        detail_mask: ReportDetailMask,
        observer: &mut O,
    ) -> Result<RunDetailReport, GraphError<X::Error>> {
        let plan = self.plan_within_dependencies_of_many_report(targets, detail_mask)?;
        self.run_plan_observed_with_report(plan, observer)
    }

    pub(crate) fn execution_attempts(&self) -> u64 {
        self.execution_attempts
    }

    pub(crate) fn last_changed_outputs(&self) -> &[bool] {
        &self.scratch.changed
    }

    /// Internal dispatch hook: executes one already-scheduled node, unless it is cut off.
    ///
    /// Distinguishes publication, cutoff, and an explicit request to update producers before
    /// retrying. Pending attempts do not install values or dependencies.
    #[inline]
    pub(crate) fn execute_scheduled_node<O: GraphObserver<X::Value, X::Error> + ?Sized>(
        &mut self,
        node: NodeId,
        observer: &mut O,
    ) -> Result<NodeStep, GraphError<X::Error>> {
        if let Some(task) = self.tasks.active.get(&node) {
            if task.poisoned {
                let id = task.id;
                self.tasks
                    .cancel(node, TaskCancelReason::Abandoned, &mut self.dirty);
                return Err(GraphError::TaskAbandoned { id });
            }
            if let Some(key) = task.changed(&self.dirty) {
                let resource = self.dirty.key(key).clone();
                self.tasks
                    .cancel(node, TaskCancelReason::Changed(resource), &mut self.dirty);
                // A producer may have changed while this query resolved provisional reads.
                // Do not automatically restart an effectful body inside the same query.
                self.tasks.waker.wake_by_ref();
                return Ok(NodeStep::Blocked);
            }
        }
        if !self.tasks.active.is_empty() {
            let n = &self.nodes[usize::try_from(node.as_u64()).expect("validated node id")];
            if self.dirty.effective_dependencies(n.output_ids[0]).iter().any(|&key| {
                matches!(self.dirty.key(key), ResourceKey::NodeOutput { node: producer, .. } if self.nodes[usize::try_from(producer.as_u64()).unwrap()].output_ids.iter().any(|&id| self.dirty.is_pending(id)))
            }) { return Ok(NodeStep::Blocked); }
        }
        if self.tasks.active.contains_key(&node) {
            return self.poll_task(node, observer, true);
        }
        if self.is_cut_off(node) {
            let n = &mut self.nodes[usize::try_from(node.as_u64()).expect("validated node id")];
            self.dirty.complete(&n.output_ids);
            let revision = self.dirty.revision();
            n.verified_at = revision;
            observer.on_node_cut_off(node, revision);
            return Ok(NodeStep::CutOff);
        }
        self.run_node_internal(node, observer)
    }

    /// Returns whether scheduled `node` can be skipped because none of its causes changed.
    #[inline]
    fn is_cut_off(&self, node: NodeId) -> bool {
        let n = &self.nodes[usize::try_from(node.as_u64()).expect("validated node id")];
        n.deps_initialized
            && n.run_count > 0
            && !n.output_ids.iter().any(|&key| self.dirty.is_forced(key))
            && !n
                .last_read_ids
                .iter()
                .any(|&key| self.dirty.changed_since(key, n.verified_at))
    }

    /// A failed attempt is explicitly retryable. Unexecuted work already remains pending.
    pub(crate) fn remark_scheduled_dirty(&mut self, nodes: &[NodeId]) {
        if let Some(&node) = nodes.first() {
            for &key in
                &self.nodes[usize::try_from(node.as_u64()).expect("validated node id")].output_ids
            {
                self.dirty.mark_dirty(key);
            }
        }
    }

    pub(crate) fn reclaim_schedule_buffer(&mut self, mut buf: Vec<NodeId>) {
        buf.clear();
        self.scratch.to_run = buf;
    }

    fn run_node_internal<O: GraphObserver<X::Value, X::Error> + ?Sized>(
        &mut self,
        node: NodeId,
        observer: &mut O,
    ) -> Result<NodeStep, GraphError<X::Error>> {
        let node_index = usize::try_from(node.as_u64()).map_err(|_| GraphError::BadNodeId)?;
        let Some(n) = self.nodes.get(node_index) else {
            return Err(GraphError::BadNodeId);
        };

        let collect_access = self.collect_access;
        let observed_at = self.dirty.revision();

        // Build args and (optionally) access log. Take the buffers out of scratch so the
        // remaining scratch fields can be borrowed disjointly by the executor's `NodeAccess`.
        let mut args = core::mem::take(&mut self.scratch.args);
        args.clear();
        let mut outputs = core::mem::take(&mut self.scratch.outputs);
        outputs.clear();
        let mut log = collect_access.then(AccessLog::new);

        self.scratch.read_ids.clear();
        self.scratch.write_ids.clear();

        for (slot, name) in n.input_names.iter().enumerate() {
            let b = n.inputs.get(slot).and_then(Option::as_ref).ok_or_else(|| {
                GraphError::MissingInput {
                    node,
                    name: name.clone(),
                }
            })?;

            match b {
                Binding::External { value: v, read_id } => {
                    self.scratch.read_ids.push(*read_id);
                    if let Some(log) = log.as_mut() {
                        log.push(Access::Read(self.dirty.key(*read_id).clone()));
                    }
                    args.push(v.clone());
                }
                Binding::FromNode {
                    node: up,
                    output,
                    read_id,
                } => {
                    let up_index =
                        usize::try_from(up.as_u64()).map_err(|_| GraphError::BadNodeId)?;
                    let Some(up_node) = self.nodes.get(up_index) else {
                        return Err(GraphError::MissingUpstreamOutput {
                            reader: node,
                            node: *up,
                            output: *output,
                        });
                    };
                    let v = up_node.outputs.get_by_id(*output).ok_or_else(|| {
                        GraphError::MissingUpstreamOutput {
                            reader: node,
                            node: *up,
                            output: *output,
                        }
                    })?;
                    self.scratch.read_ids.push(*read_id);
                    if let Some(log) = log.as_mut() {
                        log.push(Access::Read(ResourceKey::node_output(*up, *output)));
                    }
                    args.push(v.clone());
                }
            }
        }

        self.nodes[node_index].attempt_count = self.nodes[node_index]
            .attempt_count
            .checked_add(1)
            .expect("node attempt identity exhausted");
        let attempt = self.nodes[node_index].attempt_count;
        self.execution_attempts = self.execution_attempts.saturating_add(1);
        // Notify the observer before taking the node body so an unwinding callback cannot lose it.
        observer.on_node_start(node, attempt);

        // Temporarily move the body out so output inspection can borrow all node metadata
        // without reentrant execution or aliased mutable borrows.
        let mut body = self.nodes[node_index].body.take().expect("idle node body");
        let mut pending = Vec::new();
        let result = {
            let mut access = NodeAccess::new(
                node,
                attempt,
                &mut self.dirty,
                &mut self.scratch.read_ids,
                &mut self.scratch.write_ids,
                log.as_mut(),
                &self.nodes,
                &mut pending,
            );
            self.executor
                .execute(&mut body, &args, &mut outputs, &mut access)
        };

        self.nodes[node_index].body = Some(body);

        // Reuse capacity without keeping the attempt's input values alive while idle.
        args.clear();
        self.scratch.args = args;

        let outcome = match result {
            Ok(outcome) => outcome,
            Err(source) => {
                outputs.clear();
                self.scratch.outputs = outputs;
                self.dirty.collect_unused();
                return Err(GraphError::Node { node, source });
            }
        };

        match outcome {
            NodeOutcome::Deferred(task) => {
                let id = NodeAttempt { node, attempt };
                let mut task = ActiveTask {
                    id,
                    task,
                    reads: BTreeMap::new(),
                    writes: BTreeSet::new(),
                    outputs,
                    log,
                    polls: 0,
                    poisoned: false,
                    requested: Vec::new(),
                };
                task.observe(
                    &self.scratch.read_ids,
                    &self.scratch.write_ids,
                    observed_at,
                    &mut self.dirty,
                );
                task.requested = pending;
                self.tasks.active.insert(node, task);
                self.tasks.event(id, TaskEventKind::Started);
                self.poll_task(node, observer, false)
            }
            NodeOutcome::Pending => {
                self.finish_attempt(node, outputs, log, pending, true, None, observer)
            }
            NodeOutcome::Complete => {
                self.finish_attempt(node, outputs, log, pending, false, None, observer)
            }
        }
    }

    fn finish_attempt<O: GraphObserver<X::Value, X::Error> + ?Sized>(
        &mut self,
        node: NodeId,
        mut outputs: Vec<X::Value>,
        mut log: Option<AccessLog>,
        mut pending: Vec<NodeId>,
        restart: bool,
        task_id: Option<NodeAttempt>,
        observer: &mut O,
    ) -> Result<NodeStep, GraphError<X::Error>> {
        let node_index = usize::try_from(node.as_u64()).expect("validated node");
        // A later host write may invalidate a producer that was current when read. Never
        // publish a result based on that cached value as if it were a fresh graph read.
        for &key in &self.scratch.read_ids {
            if let ResourceKey::NodeOutput { node: producer, .. } = self.dirty.key(key) {
                let producer = *producer;
                let n = &self.nodes[usize::try_from(producer.as_u64()).unwrap()];
                if n.output_ids.iter().any(|&id| self.dirty.is_pending(id))
                    && !pending.contains(&producer)
                {
                    pending.push(producer);
                }
            }
        }
        if restart || !pending.is_empty() {
            outputs.clear();
            self.scratch.outputs = outputs;
            self.dirty.collect_unused();
            if !self.scratch.write_ids.is_empty() {
                return Err(GraphError::PendingAfterWrite { node });
            }
            if !restart {
                return Err(GraphError::UnresolvedOutputReads {
                    node,
                    producers: pending,
                });
            }
            if pending.is_empty() {
                return Err(GraphError::PendingWithoutReads { node });
            }
            return Ok(NodeStep::Pending(pending));
        }

        // Map outputs.
        if outputs.len() != self.nodes[node_index].outputs.names.len() {
            outputs.clear();
            self.scratch.outputs = outputs;
            self.dirty.collect_unused();
            return Err(GraphError::BadOutputArity { node });
        }

        // Refine this node's dependency set from the reads observed during the run (dedup to set
        // semantics, then drop any key the node also wrote — see `Scratch::finalize_node_deps`).
        self.scratch.finalize_node_deps();

        let deps_changed = !self.nodes[node_index].deps_initialized
            || self.nodes[node_index].last_read_ids.as_ref() != self.scratch.read_ids;
        if deps_changed {
            if let Err((from, to)) = self
                .dirty
                .set_dependencies(&self.nodes[node_index].output_ids, &self.scratch.read_ids)
            {
                outputs.clear();
                self.scratch.outputs = outputs;
                self.dirty.collect_unused();
                return Err(GraphError::DependencyCycle { from, to });
            }
            self.nodes[node_index].last_read_ids = self.scratch.read_ids.clone().into_boxed_slice();
            self.nodes[node_index].deps_initialized = true;
        }

        // Compare and atomically commit all graph state before notifying the observer so an
        // unwinding callback cannot leave clean dirty keys paired with stale cached values.
        // After swapping, `n.outputs.values` holds the new outputs and `outputs` holds any
        // replaced previous values (or is empty on first publication / after eviction).
        let revision = {
            let n = &mut self.nodes[node_index];
            self.scratch.changed.clear();
            for (slot, value) in outputs.iter().enumerate() {
                if let Some(log) = log.as_mut() {
                    log.push(Access::Write(self.dirty.key(n.output_ids[slot]).clone()));
                }
                let changed = n
                    .outputs
                    .values
                    .get(slot)
                    .is_none_or(|old| !self.executor.values_equal(old, value));
                self.scratch.changed.push(changed);
                self.dirty.publish(n.output_ids[slot], changed);
            }
            if n.outputs.values.len() == outputs.len() {
                for (old, new) in n.outputs.values.iter_mut().zip(&mut outputs) {
                    core::mem::swap(old, new);
                }
            } else {
                n.outputs.values = outputs.drain(..).collect();
            }
            let revision = self.dirty.revision();
            n.verified_at = revision;
            n.last_access = log;
            n.run_count = n.run_count.saturating_add(1);
            revision
        };

        self.dirty.collect_unused();
        if let Some(id) = task_id {
            self.tasks.event(id, TaskEventKind::Published);
        }

        let previous = (!outputs.is_empty()).then_some(outputs.as_slice());
        {
            let n = &self.nodes[node_index];
            observer.on_node_publish(
                node,
                PublishView {
                    attempt: n.attempt_count,
                    previous,
                    next: &n.outputs.values,
                    changed: &self.scratch.changed,
                    revision,
                },
            );
        }

        outputs.clear();
        self.scratch.outputs = outputs;

        Ok(NodeStep::Executed)
    }
}

#[cfg(test)]
#[path = "cutoff_tests.rs"]
mod cutoff_tests;

#[cfg(test)]
#[path = "publication_tests.rs"]
mod publication_tests;

#[cfg(all(test, feature = "tape"))]
mod tape_tests {
    extern crate std;

    use super::*;
    use crate::TapeValue;
    use crate::access::HostOpId;
    use crate::tape::{TapeError, TapeExecutor};
    use alloc::string::ToString;
    use alloc::sync::Arc;
    use alloc::vec;
    use execution_tape::asm::{Asm, FunctionSig, ProgramBuilder, Reg};
    use execution_tape::host::Host;
    use execution_tape::host::{HostContext, HostError, SigHash, ValueRef};
    use execution_tape::host::{HostSig, ResourceKeyRef, sig_hash};
    use execution_tape::program::ValueType;
    use execution_tape::value::{FuncId, Value};
    use execution_tape::verifier::VerifiedProgram;
    use execution_tape::vm::Limits;
    use execution_tape::vm::Trap;
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::rc::Rc;

    #[derive(Debug, Default)]
    struct HostNoop;

    impl Host for HostNoop {
        fn call(
            &mut self,
            _symbol: &str,
            _sig_hash: SigHash,
            _args: &[ValueRef<'_>],
            _rets: &mut [Value],
            _ctx: HostContext<'_, '_>,
        ) -> Result<u64, HostError> {
            Err(HostError::UnknownSymbol)
        }
    }

    /// A no-input program that traps at runtime (divide-by-zero).
    fn trap_program() -> (Arc<VerifiedProgram>, FuncId) {
        let mut pb = ProgramBuilder::new();
        let mut a = Asm::new();
        a.set_register_types(vec![
            ValueType::Unit,
            ValueType::I64,
            ValueType::I64,
            ValueType::I64,
        ]);
        a.const_i64(Reg(1), 1);
        a.const_i64(Reg(2), 0);
        a.i64_div(Reg(3), Reg(1), Reg(2));
        a.ret(Reg::EFFECT, &[Reg(3)]);
        let f = pb
            .push_function_checked(
                a,
                FunctionSig {
                    arg_types: vec![],
                    ret_types: vec![ValueType::I64],
                },
            )
            .unwrap();
        pb.set_function_output_name(f, 0, "value").unwrap();
        (Arc::new(pb.build_verified().unwrap()), f)
    }

    /// A no-input program returning the constant `v` as output "value".
    fn const_program(v: i64) -> (Arc<VerifiedProgram>, FuncId) {
        let mut pb = ProgramBuilder::new();
        let mut a = Asm::new();
        a.set_register_types(vec![ValueType::Unit, ValueType::I64]);
        a.const_i64(Reg(1), v);
        a.ret(Reg::EFFECT, &[Reg(1)]);
        let f = pb
            .push_function_checked(
                a,
                FunctionSig {
                    arg_types: vec![],
                    ret_types: vec![ValueType::I64],
                },
            )
            .unwrap();
        pb.set_function_output_name(f, 0, "value").unwrap();
        (Arc::new(pb.build_verified().unwrap()), f)
    }

    #[test]
    fn node_labels_are_advisory_metadata() {
        let (prog, entry) = const_program(7);
        let mut g = ExecutionGraph::new(TapeExecutor::new(HostNoop, Limits::default()));
        let node = g.add_tape_node(prog, entry, vec![]).unwrap();

        assert_eq!(g.node_label(node), None);
        g.set_node_label(node, "total").unwrap();
        assert_eq!(g.node_label(node), Some("total"));
        g.clear_node_label(node).unwrap();
        assert_eq!(g.node_label(node), None);

        assert!(matches!(
            g.set_node_label(NodeId::new(99), "missing"),
            Err(GraphError::BadNodeId)
        ));
        assert!(matches!(
            g.clear_node_label(NodeId::new(99)),
            Err(GraphError::BadNodeId)
        ));
    }

    #[test]
    fn graph_error_display_includes_actionable_context() {
        let bad_entry =
            GraphError::InvalidNode(TapeError::BadEntryFunc { func: FuncId(99) }).to_string();
        assert!(bad_entry.contains("f99"));
        assert!(bad_entry.contains("not in the node program"));

        let bad_arity = GraphError::InvalidNode(TapeError::BadInputArity {
            func: FuncId(1),
            expected: 2,
            actual: 1,
        })
        .to_string();
        assert!(bad_arity.contains("entry=f1"));
        assert!(bad_arity.contains("expected 2 inputs"));
        assert!(bad_arity.contains("got 1"));

        let unknown_input = GraphError::<TapeError>::UnknownInput {
            node: NodeId::new(5),
            name: "qty".into(),
        }
        .to_string();
        assert!(unknown_input.contains("node=5"));
        assert!(unknown_input.contains("input=qty"));
        assert!(unknown_input.contains("add_node"));

        let unknown_output = GraphError::<TapeError>::UnknownOutput {
            node: NodeId::new(6),
            name: "subtotal".into(),
        }
        .to_string();
        assert!(unknown_output.contains("node=6"));
        assert!(unknown_output.contains("output=subtotal"));
        assert!(unknown_output.contains("output names"));

        let missing_input = GraphError::<TapeError>::MissingInput {
            node: NodeId::new(7),
            name: "subtotal".into(),
        }
        .to_string();
        assert!(missing_input.contains("node=7"));
        assert!(missing_input.contains("input=subtotal"));
        assert!(missing_input.contains("set_input_value"));
        assert!(missing_input.contains("connect"));

        let missing_output = GraphError::<TapeError>::MissingUpstreamOutput {
            reader: NodeId::new(4),
            node: NodeId::new(3),
            output: OutputId::new(0),
        }
        .to_string();
        assert!(missing_output.contains("upstream_node=3"));
        assert!(missing_output.contains("output=0"));
        assert!(missing_output.contains("reconnect"));

        let strict = GraphError::Node {
            node: NodeId::new(11),
            source: TapeError::StrictDepsViolation {
                symbol: "read_price".into(),
                sig_hash: SigHash(42),
            },
        }
        .to_string();
        assert!(strict.contains("node=11"));
        assert!(strict.contains("host_call=read_price"));
        assert!(strict.contains("recorded no access keys"));
        assert!(strict.contains("cannot know what invalidates it"));

        let partial_report = RunDetailReport {
            executed: vec![NodeRunDetail {
                node: NodeId::new(1),
                node_label: Some("subtotal".into()),
                because_of: Some(ResourceKey::node_output(NodeId::new(1), OutputId::new(0))),
                why_path: None,
                why_path_traced: None,
                changed_outputs: None,
            }],
            cut_off: Vec::new(),
            ..RunDetailReport::default()
        };
        let wrapped = GraphError::<TapeError>::RunReportFailed {
            source: Box::new(GraphError::MissingInput {
                node: NodeId::new(2),
                name: "tax".into(),
            }),
            partial_report: Box::new(partial_report),
        };
        let wrapped_display = wrapped.to_string();
        assert!(wrapped_display.contains("1 executed and 0 cut-off report rows"));
        assert!(wrapped_display.contains("missing input binding"));
        assert_eq!(wrapped.partial_report().unwrap().executed.len(), 1);
    }

    #[test]
    fn rerun_without_invalidation_does_not_reexecute() {
        // Node A: returns constant 7 (named output "value").
        let mut pb = ProgramBuilder::new();
        let mut a = Asm::new();
        a.set_register_types(vec![ValueType::Unit, ValueType::I64]);
        a.const_i64(Reg(1), 7);
        a.ret(Reg::EFFECT, &[Reg(1)]);
        let a_node = pb
            .push_function_checked(
                a,
                FunctionSig {
                    arg_types: vec![],
                    ret_types: vec![ValueType::I64],
                },
            )
            .unwrap();
        pb.set_function_output_name(a_node, 0, "value").unwrap();

        let a_prog = Arc::new(pb.build_verified().unwrap());

        let mut g = ExecutionGraph::new(TapeExecutor::new(HostNoop, Limits::default()));
        let na = g.add_tape_node(a_prog, a_node, vec![]).unwrap();
        g.run_all().unwrap();
        let first = g.node_run_count(na).unwrap();
        g.run_all().unwrap();
        let second = g.node_run_count(na).unwrap();
        assert_eq!(first, 1);
        assert_eq!(second, 1);
    }

    #[test]
    fn run_node_leaves_unrelated_dirty_work_dirty() {
        fn make_identity_program(output_name: &str) -> (Arc<VerifiedProgram>, FuncId) {
            let mut pb = ProgramBuilder::new();
            let mut a = Asm::new();
            a.set_register_types(vec![ValueType::Unit, ValueType::I64]);
            a.ret(Reg::EFFECT, &[Reg(1)]);
            let f = pb
                .push_function_checked(
                    a,
                    FunctionSig {
                        arg_types: vec![ValueType::I64],
                        ret_types: vec![ValueType::I64],
                    },
                )
                .unwrap();
            pb.set_function_output_name(f, 0, output_name).unwrap();
            (Arc::new(pb.build_verified().unwrap()), f)
        }

        let mut g = ExecutionGraph::new(TapeExecutor::new(HostNoop, Limits::default()));
        let (a_prog, a_entry) = make_identity_program("value");
        let (b_prog, b_entry) = make_identity_program("value");

        // Target chain: A -> B
        let na = g.add_tape_node(a_prog, a_entry, vec!["a".into()]).unwrap();
        let nb = g.add_tape_node(b_prog, b_entry, vec!["b".into()]).unwrap();
        g.set_input_value(na, "a", Value::I64(1).into()).unwrap();
        g.connect(na, "value", nb, "b").unwrap();

        // Many unrelated chains: X_i -> Y_i
        let mut unrelated_leaves: Vec<NodeId> = Vec::new();
        for i in 0..32_u64 {
            let (x_prog, x_entry) = make_identity_program("value");
            let (y_prog, y_entry) = make_identity_program("value");
            let nx = g.add_tape_node(x_prog, x_entry, vec!["x".into()]).unwrap();
            let ny = g.add_tape_node(y_prog, y_entry, vec!["y".into()]).unwrap();
            g.set_input_value(
                nx,
                "x",
                Value::I64(10 + i64::try_from(i).unwrap_or(i64::MAX)).into(),
            )
            .unwrap();
            g.connect(nx, "value", ny, "y").unwrap();
            unrelated_leaves.push(ny);
        }

        g.run_all().unwrap();
        assert_eq!(g.node_run_count(nb), Some(1));
        for &ny in &unrelated_leaves {
            assert_eq!(g.node_run_count(ny), Some(1));
        }

        // Dirty target chain and all unrelated chains.
        g.set_input_value(na, "a", Value::I64(2).into()).unwrap();
        g.invalidate_input("a");

        // This invalidates the shared input key for all unrelated chains. The key property we
        // care about is that `run_node(nb)` must not drain or run unrelated dirty work.
        g.invalidate_input("x");

        // Run only the A->B closure; unrelated chains should remain dirty and not execute.
        g.run_node(nb).unwrap();
        assert_eq!(
            g.node_outputs(nb)
                .unwrap()
                .get("value")
                .map(TapeValue::value),
            Some(&Value::I64(2))
        );
        assert_eq!(g.node_run_count(nb), Some(2));
        for &ny in &unrelated_leaves {
            assert_eq!(g.node_run_count(ny), Some(1));
        }

        // Unrelated dirty work should still be present.
        g.run_all().unwrap();
        for &ny in &unrelated_leaves {
            assert_eq!(g.node_run_count(ny), Some(2));
        }
    }

    #[test]
    fn run_node_with_report_includes_cause_paths() {
        fn make_identity_program(output_name: &str) -> (Arc<VerifiedProgram>, FuncId) {
            let mut pb = ProgramBuilder::new();
            let mut a = Asm::new();
            a.set_register_types(vec![ValueType::Unit, ValueType::I64]);
            a.ret(Reg::EFFECT, &[Reg(1)]);
            let f = pb
                .push_function_checked(
                    a,
                    FunctionSig {
                        arg_types: vec![ValueType::I64],
                        ret_types: vec![ValueType::I64],
                    },
                )
                .unwrap();
            pb.set_function_output_name(f, 0, output_name).unwrap();
            (Arc::new(pb.build_verified().unwrap()), f)
        }

        let mut g = ExecutionGraph::new(TapeExecutor::new(HostNoop, Limits::default()));
        let (a_prog, a_entry) = make_identity_program("value");
        let (b_prog, b_entry) = make_identity_program("value");

        let na = g.add_tape_node(a_prog, a_entry, vec!["a".into()]).unwrap();
        let nb = g.add_tape_node(b_prog, b_entry, vec!["b".into()]).unwrap();
        g.set_input_value(na, "a", Value::I64(1).into()).unwrap();
        g.connect(na, "value", nb, "b").unwrap();

        g.run_all().unwrap();

        g.set_input_value(na, "a", Value::I64(2).into()).unwrap();
        g.invalidate_input("a");

        let r = g.run_node_with_report(nb, ReportDetailMask::FULL).unwrap();
        assert_eq!(r.executed.len(), 2);
        assert_eq!(r.executed[0].node, na);
        assert_eq!(r.executed[1].node, nb);

        assert_eq!(
            r.executed[0]
                .why_path
                .as_ref()
                .expect("full report should include why_path")
                .first(),
            Some(&ResourceKey::input("a"))
        );
        assert_eq!(
            r.executed[0]
                .why_path
                .as_ref()
                .expect("full report should include why_path")
                .last(),
            Some(&ResourceKey::node_output(na, OutputId::new(0)))
        );
        assert_eq!(r.executed[0].why_path_traced, Some(true));

        assert_eq!(
            r.executed[1]
                .why_path
                .as_ref()
                .expect("full report should include why_path")
                .first(),
            Some(&ResourceKey::input("a"))
        );
        assert_eq!(
            r.executed[1]
                .why_path
                .as_ref()
                .expect("full report should include why_path")
                .last(),
            Some(&ResourceKey::node_output(nb, OutputId::new(0)))
        );
        assert_eq!(r.executed[1].why_path_traced, Some(true));
    }

    #[test]
    fn run_all_counts_executed_nodes() {
        fn make_identity_program(output_name: &str) -> (Arc<VerifiedProgram>, FuncId) {
            let mut pb = ProgramBuilder::new();
            let mut a = Asm::new();
            a.set_register_types(vec![ValueType::Unit, ValueType::I64]);
            a.ret(Reg::EFFECT, &[Reg(1)]);
            let f = pb
                .push_function_checked(
                    a,
                    FunctionSig {
                        arg_types: vec![ValueType::I64],
                        ret_types: vec![ValueType::I64],
                    },
                )
                .unwrap();
            pb.set_function_output_name(f, 0, output_name).unwrap();
            (Arc::new(pb.build_verified().unwrap()), f)
        }

        let mut g = ExecutionGraph::new(TapeExecutor::new(HostNoop, Limits::default()));
        let (a_prog, a_entry) = make_identity_program("value");
        let (b_prog, b_entry) = make_identity_program("value");

        let na = g.add_tape_node(a_prog, a_entry, vec!["a".into()]).unwrap();
        let nb = g.add_tape_node(b_prog, b_entry, vec!["b".into()]).unwrap();
        g.set_input_value(na, "a", Value::I64(1).into()).unwrap();
        g.connect(na, "value", nb, "b").unwrap();

        let first = g.run_all().unwrap();
        assert_eq!(first.executed_nodes, 2);

        let second = g.run_all().unwrap();
        assert_eq!(second.executed_nodes, 0);
    }

    #[test]
    fn run_node_with_report_can_skip_why_paths() {
        fn make_identity_program(output_name: &str) -> (Arc<VerifiedProgram>, FuncId) {
            let mut pb = ProgramBuilder::new();
            let mut a = Asm::new();
            a.set_register_types(vec![ValueType::Unit, ValueType::I64]);
            a.ret(Reg::EFFECT, &[Reg(1)]);
            let f = pb
                .push_function_checked(
                    a,
                    FunctionSig {
                        arg_types: vec![ValueType::I64],
                        ret_types: vec![ValueType::I64],
                    },
                )
                .unwrap();
            pb.set_function_output_name(f, 0, output_name).unwrap();
            (Arc::new(pb.build_verified().unwrap()), f)
        }

        let mut g = ExecutionGraph::new(TapeExecutor::new(HostNoop, Limits::default()));
        let (a_prog, a_entry) = make_identity_program("value");
        let (b_prog, b_entry) = make_identity_program("value");

        let na = g.add_tape_node(a_prog, a_entry, vec!["a".into()]).unwrap();
        let nb = g.add_tape_node(b_prog, b_entry, vec!["b".into()]).unwrap();
        g.set_input_value(na, "a", Value::I64(1).into()).unwrap();
        g.connect(na, "value", nb, "b").unwrap();

        g.run_all().unwrap();
        g.set_input_value(na, "a", Value::I64(2).into()).unwrap();
        g.invalidate_input("a");

        let minimal = g.run_node_with_report(nb, ReportDetailMask::NONE).unwrap();
        assert_eq!(minimal.executed.len(), 2);
        for e in &minimal.executed {
            assert!(e.because_of.is_none());
            assert!(e.why_path.is_none());
            assert!(e.why_path_traced.is_none());
        }

        g.set_input_value(na, "a", Value::I64(3).into()).unwrap();
        g.invalidate_input("a");

        let because_only = g
            .run_node_with_report(nb, ReportDetailMask::BECAUSE_OF)
            .unwrap();
        assert_eq!(because_only.executed.len(), 2);
        for e in &because_only.executed {
            assert!(e.because_of.is_some());
            assert!(e.why_path.is_none());
            assert!(e.why_path_traced.is_none());
        }

        g.set_input_value(na, "a", Value::I64(4).into()).unwrap();
        g.invalidate_input("a");

        let why_only = g
            .run_node_with_report(nb, ReportDetailMask::WHY_PATH)
            .unwrap();
        assert_eq!(why_only.executed.len(), 2);
        for e in &why_only.executed {
            assert!(e.because_of.is_none());
            assert!(e.why_path.is_some());
            assert_eq!(e.why_path_traced, Some(true));
        }

        g.set_input_value(na, "a", Value::I64(5).into()).unwrap();
        g.invalidate_input("a");

        let full = g
            .run_node_with_report(
                nb,
                ReportDetailMask::BECAUSE_OF | ReportDetailMask::WHY_PATH,
            )
            .unwrap();
        assert_eq!(full.executed.len(), 2);
        for e in &full.executed {
            assert!(e.because_of.is_some());
            assert!(e.why_path.is_some());
            assert_eq!(e.why_path_traced, Some(true));
        }
    }

    #[test]
    fn run_node_with_report_includes_node_labels_when_requested() {
        fn make_identity_program(output_name: &str) -> (Arc<VerifiedProgram>, FuncId) {
            let mut pb = ProgramBuilder::new();
            let mut a = Asm::new();
            a.set_register_types(vec![ValueType::Unit, ValueType::I64]);
            a.ret(Reg::EFFECT, &[Reg(1)]);
            let f = pb
                .push_function_checked(
                    a,
                    FunctionSig {
                        arg_types: vec![ValueType::I64],
                        ret_types: vec![ValueType::I64],
                    },
                )
                .unwrap();
            pb.set_function_output_name(f, 0, output_name).unwrap();
            (Arc::new(pb.build_verified().unwrap()), f)
        }

        let mut g = ExecutionGraph::new(TapeExecutor::new(HostNoop, Limits::default()));
        let (a_prog, a_entry) = make_identity_program("value");
        let (b_prog, b_entry) = make_identity_program("value");

        let na = g.add_tape_node(a_prog, a_entry, vec!["a".into()]).unwrap();
        let nb = g.add_tape_node(b_prog, b_entry, vec!["b".into()]).unwrap();
        g.set_node_label(na, "source").unwrap();
        g.set_node_label(nb, "sink").unwrap();
        g.set_input_value(na, "a", Value::I64(1).into()).unwrap();
        g.connect(na, "value", nb, "b").unwrap();

        g.run_all().unwrap();
        g.set_input_value(na, "a", Value::I64(2).into()).unwrap();
        g.invalidate_input("a");

        let labels_only = g
            .run_node_with_report(nb, ReportDetailMask::NODE_LABEL)
            .unwrap();
        assert_eq!(labels_only.executed.len(), 2);
        assert_eq!(labels_only.executed[0].node, na);
        assert_eq!(
            labels_only.executed[0].node_label.as_deref(),
            Some("source")
        );
        assert!(labels_only.executed[0].because_of.is_none());
        assert!(labels_only.executed[0].why_path.is_none());
        assert!(labels_only.executed[0].why_path_traced.is_none());
        assert_eq!(labels_only.executed[1].node, nb);
        assert_eq!(labels_only.executed[1].node_label.as_deref(), Some("sink"));
        assert!(labels_only.executed[1].because_of.is_none());
        assert!(labels_only.executed[1].why_path.is_none());
        assert!(labels_only.executed[1].why_path_traced.is_none());

        g.set_input_value(na, "a", Value::I64(3).into()).unwrap();
        g.invalidate_input("a");

        let why_only = g
            .run_node_with_report(nb, ReportDetailMask::WHY_PATH)
            .unwrap();
        assert_eq!(why_only.executed.len(), 2);
        for e in &why_only.executed {
            assert!(e.node_label.is_none());
            assert!(e.because_of.is_none());
            assert!(e.why_path.is_some());
            assert_eq!(e.why_path_traced, Some(true));
        }
    }

    #[test]
    fn strict_deps_rejects_host_calls_without_accesses() {
        #[derive(Debug, Default)]
        struct HostNoAccess;

        impl Host for HostNoAccess {
            fn call(
                &mut self,
                symbol: &str,
                _sig_hash: SigHash,
                _args: &[ValueRef<'_>],
                rets: &mut [Value],
                _ctx: HostContext<'_, '_>,
            ) -> Result<u64, HostError> {
                if symbol != "no_access" {
                    return Err(HostError::UnknownSymbol);
                }
                rets[0] = Value::I64(7);
                Ok(0)
            }
        }

        let mut pb = ProgramBuilder::new();
        let host_sig = pb.host_sig_for(
            "no_access",
            HostSig {
                args: vec![ValueType::I64],
                rets: vec![ValueType::I64],
            },
        );

        let mut a = Asm::new();
        a.set_register_types(vec![ValueType::Unit, ValueType::I64, ValueType::I64]);
        a.const_i64(Reg(1), 42);
        a.host_call(Reg::EFFECT, host_sig, Reg::EFFECT, &[Reg(1)], &[Reg(2)]);
        a.ret(Reg::EFFECT, &[Reg(2)]);

        let f = pb
            .push_function_checked(
                a,
                FunctionSig {
                    arg_types: vec![],
                    ret_types: vec![ValueType::I64],
                },
            )
            .unwrap();
        pb.set_function_output_name(f, 0, "value").unwrap();

        let prog = Arc::new(pb.build_verified().unwrap());

        let mut g = ExecutionGraph::new(TapeExecutor::new(HostNoAccess, Limits::default()));
        let n = g.add_tape_node(prog, f, vec![]).unwrap();
        g.executor_mut().set_strict_deps(true);

        let Err(GraphError::Node {
            node,
            source:
                TapeError::StrictDepsViolation {
                    symbol,
                    sig_hash: actual_hash,
                },
        }) = g.run_all()
        else {
            panic!("expected a strict dependency violation");
        };
        assert_eq!(node, n);
        assert_eq!(symbol.as_ref(), "no_access");
        assert_eq!(
            actual_hash,
            sig_hash(&HostSig {
                args: vec![ValueType::I64],
                rets: vec![ValueType::I64]
            })
        );
    }

    #[test]
    fn strict_deps_rejects_host_call_whose_only_access_is_an_ignored_input_write() {
        // Writes to graph-owned Input keys are ignored (no dependency, no invalidation, no log).
        // In strict-deps mode such a write must NOT count as "this host call recorded an access":
        // a call whose only event is an ignored Input write reports nothing usable and must trip a
        // StrictDepsViolation, just like a call that records nothing at all.
        #[derive(Debug, Default)]
        struct InputWriteOnly;

        impl Host for InputWriteOnly {
            fn call(
                &mut self,
                symbol: &str,
                _sig_hash: SigHash,
                _args: &[ValueRef<'_>],
                rets: &mut [Value],
                mut ctx: HostContext<'_, '_>,
            ) -> Result<u64, HostError> {
                if symbol != "write_input" {
                    return Err(HostError::UnknownSymbol);
                }
                ctx.record_write(ResourceKeyRef::Input("x"));
                rets[0] = Value::I64(7);
                Ok(0)
            }
        }

        let mut pb = ProgramBuilder::new();
        let host_sig = pb.host_sig_for(
            "write_input",
            HostSig {
                args: vec![ValueType::I64],
                rets: vec![ValueType::I64],
            },
        );

        let mut a = Asm::new();
        a.set_register_types(vec![ValueType::Unit, ValueType::I64, ValueType::I64]);
        a.const_i64(Reg(1), 42);
        a.host_call(Reg::EFFECT, host_sig, Reg::EFFECT, &[Reg(1)], &[Reg(2)]);
        a.ret(Reg::EFFECT, &[Reg(2)]);

        let f = pb
            .push_function_checked(
                a,
                FunctionSig {
                    arg_types: vec![],
                    ret_types: vec![ValueType::I64],
                },
            )
            .unwrap();
        pb.set_function_output_name(f, 0, "value").unwrap();

        let prog = Arc::new(pb.build_verified().unwrap());

        let mut g = ExecutionGraph::new(TapeExecutor::new(InputWriteOnly, Limits::default()));
        let n = g.add_tape_node(prog, f, vec![]).unwrap();
        g.executor_mut().set_strict_deps(true);

        let Err(GraphError::Node {
            node,
            source:
                TapeError::StrictDepsViolation {
                    symbol,
                    sig_hash: actual_hash,
                },
        }) = g.run_all()
        else {
            panic!("expected a strict dependency violation");
        };
        assert_eq!(node, n);
        assert_eq!(symbol.as_ref(), "write_input");
        assert_eq!(
            actual_hash,
            sig_hash(&HostSig {
                args: vec![ValueType::I64],
                rets: vec![ValueType::I64]
            })
        );
    }

    #[test]
    fn run_all_errors_on_missing_input_binding() {
        let mut pb = ProgramBuilder::new();
        let mut a = Asm::new();
        a.set_register_types(vec![ValueType::Unit, ValueType::I64]);
        a.ret(Reg::EFFECT, &[Reg(1)]);
        let f = pb
            .push_function_checked(
                a,
                FunctionSig {
                    arg_types: vec![ValueType::I64],
                    ret_types: vec![ValueType::I64],
                },
            )
            .unwrap();
        pb.set_function_output_name(f, 0, "value").unwrap();
        let prog = Arc::new(pb.build_verified().unwrap());

        let mut g = ExecutionGraph::new(TapeExecutor::new(HostNoop, Limits::default()));
        let n = g.add_tape_node(prog, f, vec!["in".into()]).unwrap();

        assert!(
            matches!(g.run_all(), Err(GraphError::MissingInput { node, name }) if node == n && name.as_ref() == "in")
        );
    }

    #[test]
    fn run_all_preserves_vm_trap_info() {
        let (prog, f) = trap_program();

        let mut g = ExecutionGraph::new(TapeExecutor::new(HostNoop, Limits::default()));
        let n = g.add_tape_node(prog, f, vec![]).unwrap();

        let Err(GraphError::Node {
            node,
            source: TapeError::Trap(trap),
        }) = g.run_all()
        else {
            panic!("divide-by-zero should surface as a graph trap");
        };
        assert_eq!(node, n);
        assert_eq!(trap.func, f);
        assert!(matches!(trap.trap, Trap::DivByZero));
    }

    #[test]
    fn run_all_trap_keeps_independent_node_recoverable() {
        // node0 traps; node1 is an independent constant scheduled after it. A trap mid-pass must
        // not silently discard node1's pending dirty work.
        let (trap_prog, trap_f) = trap_program();
        let (const_prog, const_f) = const_program(42);

        let mut g = ExecutionGraph::new(TapeExecutor::new(HostNoop, Limits::default()));
        let node0 = g.add_tape_node(trap_prog, trap_f, vec![]).unwrap();
        let node1 = g.add_tape_node(const_prog, const_f, vec![]).unwrap();

        // node0 is scheduled first and traps; fail-fast leaves node1 unrun.
        assert!(matches!(g.run_all(), Err(GraphError::Node { .. })));
        assert_eq!(g.node_run_count(node0), Some(0));
        assert_eq!(
            g.node_run_count(node1),
            Some(0),
            "precondition: node1 must not have run in the trapping pass"
        );

        // node1's dirty state survived: a targeted re-run executes it and produces its value.
        let summary = g.run_node(node1).unwrap();
        assert_eq!(summary.executed_nodes, 1);
        assert_eq!(
            g.node_outputs(node1)
                .and_then(|o| o.get("value").map(TapeValue::value)),
            Some(&Value::I64(42))
        );
    }

    #[test]
    fn run_all_trap_does_not_remark_already_executed_nodes() {
        // Scheduled order is [node_a, node0, node_c]: node_a runs, node0 traps, node_c is unrun.
        // The fix must re-mark only the failed node and the unrun tail, never the node that
        // already executed successfully.
        let (a_prog, a_f) = const_program(7);
        let (trap_prog, trap_f) = trap_program();
        let (c_prog, c_f) = const_program(99);

        let mut g = ExecutionGraph::new(TapeExecutor::new(HostNoop, Limits::default()));
        let node_a = g.add_tape_node(a_prog, a_f, vec![]).unwrap();
        let _node0 = g.add_tape_node(trap_prog, trap_f, vec![]).unwrap();
        let node_c = g.add_tape_node(c_prog, c_f, vec![]).unwrap();

        assert!(matches!(g.run_all(), Err(GraphError::Node { .. })));
        assert_eq!(
            g.node_run_count(node_a),
            Some(1),
            "precondition: node_a must have executed before the trap"
        );

        // node_a already ran and must not have been re-marked, so a targeted re-run is a no-op.
        assert_eq!(g.run_node(node_a).unwrap().executed_nodes, 0);
        assert_eq!(g.node_run_count(node_a), Some(1));

        // node_c was unrun and re-marked, so it remains recoverable.
        assert_eq!(g.run_node(node_c).unwrap().executed_nodes, 1);
        assert_eq!(
            g.node_outputs(node_c)
                .and_then(|o| o.get("value").map(TapeValue::value)),
            Some(&Value::I64(99))
        );
    }

    #[test]
    fn run_node_trap_keeps_closure_sibling_recoverable() {
        // target depends on node0 (traps) and node_sib (independent constant). Running target's
        // closure traps on node0; node_sib must remain recoverable rather than being dropped.
        fn passthrough2_program() -> (Arc<VerifiedProgram>, FuncId) {
            let mut pb = ProgramBuilder::new();
            let mut a = Asm::new();
            a.set_register_types(vec![
                ValueType::Unit,
                ValueType::I64,
                ValueType::I64,
                ValueType::I64,
            ]);
            a.i64_add(Reg(3), Reg(1), Reg(2));
            a.ret(Reg::EFFECT, &[Reg(3)]);
            let f = pb
                .push_function_checked(
                    a,
                    FunctionSig {
                        arg_types: vec![ValueType::I64, ValueType::I64],
                        ret_types: vec![ValueType::I64],
                    },
                )
                .unwrap();
            pb.set_function_output_name(f, 0, "value").unwrap();
            (Arc::new(pb.build_verified().unwrap()), f)
        }

        let (trap_prog, trap_f) = trap_program();
        let (sib_prog, sib_f) = const_program(42);
        let (tgt_prog, tgt_f) = passthrough2_program();

        let mut g = ExecutionGraph::new(TapeExecutor::new(HostNoop, Limits::default()));
        let node0 = g.add_tape_node(trap_prog, trap_f, vec![]).unwrap();
        let node_sib = g.add_tape_node(sib_prog, sib_f, vec![]).unwrap();
        let target = g
            .add_tape_node(tgt_prog, tgt_f, vec!["x".into(), "y".into()])
            .unwrap();
        g.connect(node0, "value", target, "x").unwrap();
        g.connect(node_sib, "value", target, "y").unwrap();

        // node0 is scheduled before node_sib inside target's closure and traps.
        assert!(matches!(g.run_node(target), Err(GraphError::Node { .. })));
        assert_eq!(
            g.node_run_count(node_sib),
            Some(0),
            "precondition: node_sib must not have run in the trapping pass"
        );

        // node_sib's dirty state survived the closure trap and re-runs cleanly.
        let summary = g.run_node(node_sib).unwrap();
        assert_eq!(summary.executed_nodes, 1);
        assert_eq!(
            g.node_outputs(node_sib)
                .and_then(|o| o.get("value").map(TapeValue::value)),
            Some(&Value::I64(42))
        );
    }

    #[test]
    fn graph_builder_errors_on_bad_entry_func() {
        let mut pb = ProgramBuilder::new();
        let mut a = Asm::new();
        a.set_register_types(vec![ValueType::Unit]);
        a.ret(Reg::EFFECT, &[]);
        pb.push_function_checked(
            a,
            FunctionSig {
                arg_types: vec![],
                ret_types: vec![],
            },
        )
        .unwrap();
        let prog = Arc::new(pb.build_verified().unwrap());

        let mut g = ExecutionGraph::new(TapeExecutor::new(HostNoop, Limits::default()));
        assert!(matches!(
            g.add_tape_node(prog, FuncId(99), vec![]),
            Err(GraphError::InvalidNode(TapeError::BadEntryFunc {
                func: FuncId(99)
            }))
        ));
    }

    #[test]
    fn graph_builder_errors_on_input_arity_mismatch() {
        let mut pb = ProgramBuilder::new();
        let mut a = Asm::new();
        a.set_register_types(vec![ValueType::Unit, ValueType::I64]);
        a.ret(Reg::EFFECT, &[Reg(1)]);
        let f = pb
            .push_function_checked(
                a,
                FunctionSig {
                    arg_types: vec![ValueType::I64],
                    ret_types: vec![ValueType::I64],
                },
            )
            .unwrap();
        let prog = Arc::new(pb.build_verified().unwrap());

        let mut g = ExecutionGraph::new(TapeExecutor::new(HostNoop, Limits::default()));
        assert!(
            matches!(g.add_tape_node(prog, f, vec![]), Err(GraphError::InvalidNode(TapeError::BadInputArity { func, expected: 1, actual: 0 })) if func == f)
        );
    }

    #[test]
    fn set_input_value_errors_on_unknown_input() {
        let mut pb = ProgramBuilder::new();
        let mut a = Asm::new();
        a.set_register_types(vec![ValueType::Unit, ValueType::I64]);
        a.ret(Reg::EFFECT, &[Reg(1)]);
        let f = pb
            .push_function_checked(
                a,
                FunctionSig {
                    arg_types: vec![ValueType::I64],
                    ret_types: vec![ValueType::I64],
                },
            )
            .unwrap();
        let prog = Arc::new(pb.build_verified().unwrap());

        let mut g = ExecutionGraph::new(TapeExecutor::new(HostNoop, Limits::default()));
        let n = g.add_tape_node(prog, f, vec!["qty".into()]).unwrap();

        assert!(
            matches!(g.set_input_value(n, "unit_price", Value::I64(10).into()), Err(GraphError::UnknownInput { node, name }) if node == n && name.as_ref() == "unit_price")
        );
    }

    #[test]
    fn connect_errors_on_unknown_names() {
        fn make_const_program(output_name: &str, v: i64) -> (Arc<VerifiedProgram>, FuncId) {
            let mut pb = ProgramBuilder::new();
            let mut a = Asm::new();
            a.set_register_types(vec![ValueType::Unit, ValueType::I64]);
            a.const_i64(Reg(1), v);
            a.ret(Reg::EFFECT, &[Reg(1)]);
            let f = pb
                .push_function_checked(
                    a,
                    FunctionSig {
                        arg_types: vec![],
                        ret_types: vec![ValueType::I64],
                    },
                )
                .unwrap();
            pb.set_function_output_name(f, 0, output_name).unwrap();
            (Arc::new(pb.build_verified().unwrap()), f)
        }

        fn make_identity_program(output_name: &str) -> (Arc<VerifiedProgram>, FuncId) {
            let mut pb = ProgramBuilder::new();
            let mut a = Asm::new();
            a.set_register_types(vec![ValueType::Unit, ValueType::I64]);
            a.ret(Reg::EFFECT, &[Reg(1)]);
            let f = pb
                .push_function_checked(
                    a,
                    FunctionSig {
                        arg_types: vec![ValueType::I64],
                        ret_types: vec![ValueType::I64],
                    },
                )
                .unwrap();
            pb.set_function_output_name(f, 0, output_name).unwrap();
            (Arc::new(pb.build_verified().unwrap()), f)
        }

        let (a_prog, a_entry) = make_const_program("value", 7);
        let (b_prog, b_entry) = make_identity_program("value");

        let mut g = ExecutionGraph::new(TapeExecutor::new(HostNoop, Limits::default()));
        let na = g.add_tape_node(a_prog, a_entry, vec![]).unwrap();
        let nb = g.add_tape_node(b_prog, b_entry, vec!["x".into()]).unwrap();

        assert!(
            matches!(g.connect(na, "does_not_exist", nb, "x"), Err(GraphError::UnknownOutput { node, name }) if node == na && name.as_ref() == "does_not_exist")
        );

        assert!(
            matches!(g.connect(na, "value", nb, "does_not_exist"), Err(GraphError::UnknownInput { node, name }) if node == nb && name.as_ref() == "does_not_exist")
        );
    }

    #[test]
    fn invalidating_host_state_reruns_dependent_nodes() {
        #[derive(Clone)]
        struct KvHost {
            kv: Rc<RefCell<BTreeMap<u64, i64>>>,
            get_sig: SigHash,
        }

        impl Host for KvHost {
            fn call(
                &mut self,
                symbol: &str,
                sig_hash: SigHash,
                args: &[ValueRef<'_>],
                rets: &mut [Value],
                mut ctx: HostContext<'_, '_>,
            ) -> Result<u64, HostError> {
                if symbol != "kv.get" {
                    return Err(HostError::UnknownSymbol);
                }
                if sig_hash != self.get_sig {
                    return Err(HostError::SignatureMismatch);
                }
                let [ValueRef::U64(key)] = args else {
                    return Err(HostError::Failed);
                };
                ctx.record_read(ResourceKeyRef::HostState {
                    op: sig_hash,
                    key: *key,
                });
                let v = *self.kv.borrow().get(key).unwrap_or(&0);
                rets[0] = Value::I64(v);
                Ok(0)
            }
        }

        // Program: return kv.get(1)
        let get_sig = HostSig {
            args: vec![ValueType::U64],
            rets: vec![ValueType::I64],
        };
        let get_hash = sig_hash(&get_sig);

        let mut pb = ProgramBuilder::new();
        let get_host = pb.host_sig_for("kv.get", get_sig);

        let mut a = Asm::new();
        a.set_register_types(vec![ValueType::Unit, ValueType::U64, ValueType::I64]);
        a.const_u64(Reg(1), 1);
        a.host_call(Reg::EFFECT, get_host, Reg::EFFECT, &[Reg(1)], &[Reg(2)]);
        a.ret(Reg::EFFECT, &[Reg(2)]);

        let f = pb
            .push_function_checked(
                a,
                FunctionSig {
                    arg_types: vec![],
                    ret_types: vec![ValueType::I64],
                },
            )
            .unwrap();
        pb.set_function_output_name(f, 0, "value").unwrap();
        let prog = Arc::new(pb.build_verified().unwrap());

        let kv = Rc::new(RefCell::new(BTreeMap::new()));
        kv.borrow_mut().insert(1, 7);
        let host = KvHost {
            kv: kv.clone(),
            get_sig: get_hash,
        };

        let mut g = ExecutionGraph::new(TapeExecutor::new(host, Limits::default()));
        let n = g.add_tape_node(prog, f, vec![]).unwrap();

        g.run_all().unwrap();
        assert_eq!(
            g.node_outputs(n)
                .unwrap()
                .get("value")
                .map(TapeValue::value),
            Some(&Value::I64(7))
        );
        assert_eq!(g.node_run_count(n), Some(1));

        // No invalidation => no additional work.
        g.run_all().unwrap();
        assert_eq!(g.node_run_count(n), Some(1));

        // Mutate host state out-of-band and invalidate the corresponding key.
        kv.borrow_mut().insert(1, 8);
        g.invalidate(ResourceKey::host_state(HostOpId::new(get_hash.0), 1));
        g.run_all().unwrap();

        assert_eq!(
            g.node_outputs(n)
                .unwrap()
                .get("value")
                .map(TapeValue::value),
            Some(&Value::I64(8))
        );
        assert_eq!(g.node_run_count(n), Some(2));
    }

    #[test]
    fn host_write_invalidates_prior_readers_of_same_key() {
        #[derive(Clone)]
        struct KvHost {
            kv: Rc<RefCell<BTreeMap<u64, i64>>>,
            get_sig: SigHash,
            set_sig: SigHash,
        }

        impl Host for KvHost {
            fn call(
                &mut self,
                symbol: &str,
                sig_hash: SigHash,
                args: &[ValueRef<'_>],
                rets: &mut [Value],
                mut ctx: HostContext<'_, '_>,
            ) -> Result<u64, HostError> {
                match symbol {
                    "kv.get" => {
                        if sig_hash != self.get_sig {
                            return Err(HostError::SignatureMismatch);
                        }
                        let [ValueRef::U64(key)] = args else {
                            return Err(HostError::Failed);
                        };
                        ctx.record_read(ResourceKeyRef::HostState {
                            op: self.get_sig,
                            key: *key,
                        });
                        let v = *self.kv.borrow().get(key).unwrap_or(&0);
                        rets[0] = Value::I64(v);
                        Ok(0)
                    }
                    "kv.set" => {
                        if sig_hash != self.set_sig {
                            return Err(HostError::SignatureMismatch);
                        }
                        let [ValueRef::U64(key), ValueRef::I64(value)] = args else {
                            return Err(HostError::Failed);
                        };
                        self.kv.borrow_mut().insert(*key, *value);
                        // Use the reader's key namespace so this write invalidates prior reads.
                        ctx.record_write(ResourceKeyRef::HostState {
                            op: self.get_sig,
                            key: *key,
                        });
                        rets[0] = Value::Unit;
                        Ok(0)
                    }
                    _ => Err(HostError::UnknownSymbol),
                }
            }
        }

        let get_sig = HostSig {
            args: vec![ValueType::U64],
            rets: vec![ValueType::I64],
        };
        let set_sig = HostSig {
            args: vec![ValueType::U64, ValueType::I64],
            rets: vec![ValueType::Unit],
        };
        let get_hash = sig_hash(&get_sig);
        let set_hash = sig_hash(&set_sig);

        let mut get_builder = ProgramBuilder::new();
        let get_host = get_builder.host_sig_for("kv.get", get_sig);
        let mut get_asm = Asm::new();
        get_asm.set_register_types(vec![ValueType::Unit, ValueType::U64, ValueType::I64]);
        get_asm.const_u64(Reg(1), 1);
        get_asm.host_call(Reg::EFFECT, get_host, Reg::EFFECT, &[Reg(1)], &[Reg(2)]);
        get_asm.ret(Reg::EFFECT, &[Reg(2)]);
        let get_entry = get_builder
            .push_function_checked(
                get_asm,
                FunctionSig {
                    arg_types: vec![],
                    ret_types: vec![ValueType::I64],
                },
            )
            .unwrap();
        get_builder
            .set_function_output_name(get_entry, 0, "value")
            .unwrap();
        let get_prog = Arc::new(get_builder.build_verified().unwrap());

        let mut set_builder = ProgramBuilder::new();
        let set_host = set_builder.host_sig_for("kv.set", set_sig);
        let mut set_asm = Asm::new();
        set_asm.set_register_types(vec![
            ValueType::Unit,
            ValueType::U64,
            ValueType::I64,
            ValueType::Unit,
        ]);
        set_asm.const_u64(Reg(1), 1);
        set_asm.const_i64(Reg(2), 8);
        set_asm.host_call(
            Reg::EFFECT,
            set_host,
            Reg::EFFECT,
            &[Reg(1), Reg(2)],
            &[Reg(3)],
        );
        set_asm.ret(Reg::EFFECT, &[Reg(3)]);
        let set_entry = set_builder
            .push_function_checked(
                set_asm,
                FunctionSig {
                    arg_types: vec![],
                    ret_types: vec![ValueType::Unit],
                },
            )
            .unwrap();
        set_builder
            .set_function_output_name(set_entry, 0, "done")
            .unwrap();
        let set_prog = Arc::new(set_builder.build_verified().unwrap());

        let kv = Rc::new(RefCell::new(BTreeMap::new()));
        kv.borrow_mut().insert(1, 7);
        let host = KvHost {
            kv,
            get_sig: get_hash,
            set_sig: set_hash,
        };

        let mut g = ExecutionGraph::new(TapeExecutor::new(host, Limits::default()));
        let reader = g.add_tape_node(get_prog, get_entry, vec![]).unwrap();

        g.run_all().unwrap();
        assert_eq!(
            g.node_outputs(reader)
                .unwrap()
                .get("value")
                .map(TapeValue::value),
            Some(&Value::I64(7))
        );
        assert_eq!(g.node_run_count(reader), Some(1));

        let writer = g.add_tape_node(set_prog, set_entry, vec![]).unwrap();
        g.run_node(writer).unwrap();
        assert_eq!(g.node_run_count(reader), Some(1));

        g.run_all().unwrap();
        assert_eq!(
            g.node_outputs(reader)
                .unwrap()
                .get("value")
                .map(TapeValue::value),
            Some(&Value::I64(8))
        );
        assert_eq!(g.node_run_count(reader), Some(2));
    }

    #[test]
    fn node_that_reads_and_writes_same_key_reaches_fixpoint() {
        // A single node whose host call both reads and writes the SAME host-state key
        // (a read-modify-write). The write marks the key dirty so other readers would be
        // invalidated, but the node must not invalidate *itself*: excluding self-written keys
        // from its own dependency set keeps it convergent. Without that exclusion the node
        // re-runs on every run_all() forever (run_count would grow 1, 2, 3, ...).
        #[derive(Clone)]
        struct BumpHost {
            kv: Rc<RefCell<BTreeMap<u64, i64>>>,
            sig: SigHash,
        }

        impl Host for BumpHost {
            fn call(
                &mut self,
                symbol: &str,
                sig_hash: SigHash,
                args: &[ValueRef<'_>],
                rets: &mut [Value],
                mut ctx: HostContext<'_, '_>,
            ) -> Result<u64, HostError> {
                if symbol != "kv.bump" {
                    return Err(HostError::UnknownSymbol);
                }
                if sig_hash != self.sig {
                    return Err(HostError::SignatureMismatch);
                }
                let [ValueRef::U64(key)] = args else {
                    return Err(HostError::Failed);
                };
                // Read the current value (records a dependency on the key)...
                ctx.record_read(ResourceKeyRef::HostState {
                    op: self.sig,
                    key: *key,
                });
                let next = self.kv.borrow().get(key).unwrap_or(&0) + 1;
                self.kv.borrow_mut().insert(*key, next);
                // ...then write the bumped value back under the SAME key.
                ctx.record_write(ResourceKeyRef::HostState {
                    op: self.sig,
                    key: *key,
                });
                rets[0] = Value::I64(next);
                Ok(0)
            }
        }

        let bump_sig = HostSig {
            args: vec![ValueType::U64],
            rets: vec![ValueType::I64],
        };
        let bump_hash = sig_hash(&bump_sig);

        let mut pb = ProgramBuilder::new();
        let bump_host = pb.host_sig_for("kv.bump", bump_sig);
        let mut asm = Asm::new();
        asm.set_register_types(vec![ValueType::Unit, ValueType::U64, ValueType::I64]);
        asm.const_u64(Reg(1), 1);
        asm.host_call(Reg::EFFECT, bump_host, Reg::EFFECT, &[Reg(1)], &[Reg(2)]);
        asm.ret(Reg::EFFECT, &[Reg(2)]);
        let entry = pb
            .push_function_checked(
                asm,
                FunctionSig {
                    arg_types: vec![],
                    ret_types: vec![ValueType::I64],
                },
            )
            .unwrap();
        pb.set_function_output_name(entry, 0, "value").unwrap();
        let prog = Arc::new(pb.build_verified().unwrap());

        let kv = Rc::new(RefCell::new(BTreeMap::new()));
        let host = BumpHost { kv, sig: bump_hash };

        let mut g = ExecutionGraph::new(TapeExecutor::new(host, Limits::default()));
        let n = g.add_tape_node(prog, entry, vec![]).unwrap();

        g.run_all().unwrap();
        assert_eq!(g.node_run_count(n), Some(1));
        assert_eq!(
            g.node_outputs(n)
                .unwrap()
                .get("value")
                .map(TapeValue::value),
            Some(&Value::I64(1))
        );

        // No external invalidation between calls: the node's own write must not re-trigger it,
        // so repeated run_all() calls are no-ops and the bumped value stays put.
        g.run_all().unwrap();
        g.run_all().unwrap();
        assert_eq!(
            g.node_run_count(n),
            Some(1),
            "a node that reads and writes the same key must not re-run itself"
        );
        assert_eq!(
            g.node_outputs(n)
                .unwrap()
                .get("value")
                .map(TapeValue::value),
            Some(&Value::I64(1))
        );
    }

    #[test]
    fn host_write_to_input_key_does_not_drop_graph_input_dependency() {
        // A host call writes a graph `Input` key whose name matches the node's own input binding.
        // `Input` keys are graph-owned, so the write must be ignored — otherwise it would intern
        // to the same id as the binding dependency and the self-write filter would strip it,
        // leaving the node stale after a later `invalidate_input`.
        struct PublishHost;

        impl Host for PublishHost {
            fn call(
                &mut self,
                symbol: &str,
                _sig_hash: SigHash,
                args: &[ValueRef<'_>],
                rets: &mut [Value],
                mut ctx: HostContext<'_, '_>,
            ) -> Result<u64, HostError> {
                if symbol != "publish" {
                    return Err(HostError::UnknownSymbol);
                }
                let [ValueRef::I64(v)] = args else {
                    return Err(HostError::Failed);
                };
                // Host misuses a graph-owned Input key as a write target.
                ctx.record_write(ResourceKeyRef::Input("x"));
                rets[0] = Value::I64(*v);
                Ok(0)
            }
        }

        let publish_sig = HostSig {
            args: vec![ValueType::I64],
            rets: vec![ValueType::I64],
        };

        let mut pb = ProgramBuilder::new();
        let publish = pb.host_sig_for("publish", publish_sig);
        let mut asm = Asm::new();
        asm.set_register_types(vec![ValueType::Unit, ValueType::I64, ValueType::I64]);
        asm.host_call(Reg::EFFECT, publish, Reg::EFFECT, &[Reg(1)], &[Reg(2)]);
        asm.ret(Reg::EFFECT, &[Reg(2)]);
        let entry = pb
            .push_function_checked(
                asm,
                FunctionSig {
                    arg_types: vec![ValueType::I64],
                    ret_types: vec![ValueType::I64],
                },
            )
            .unwrap();
        pb.set_function_output_name(entry, 0, "value").unwrap();
        let prog = Arc::new(pb.build_verified().unwrap());

        let mut g = ExecutionGraph::new(TapeExecutor::new(PublishHost, Limits::default()));
        let n = g.add_tape_node(prog, entry, vec!["x".into()]).unwrap();
        g.set_input_value(n, "x", Value::I64(1).into()).unwrap();

        g.run_all().unwrap();
        assert_eq!(g.node_run_count(n), Some(1));
        assert_eq!(
            g.node_outputs(n)
                .unwrap()
                .get("value")
                .map(TapeValue::value),
            Some(&Value::I64(1))
        );

        // The host's Input-key write is ignored, so the node keeps its "x" binding dependency:
        // changing and invalidating "x" must still rerun the node and refresh its output.
        g.set_input_value(n, "x", Value::I64(2).into()).unwrap();
        g.invalidate_input("x");
        g.run_all().unwrap();
        assert_eq!(
            g.node_run_count(n),
            Some(2),
            "graph input dependency must survive a host write to the same Input key"
        );
        assert_eq!(
            g.node_outputs(n)
                .unwrap()
                .get("value")
                .map(TapeValue::value),
            Some(&Value::I64(2))
        );
    }

    #[test]
    fn host_read_order_changes_do_not_change_last_read_ids() {
        #[derive(Clone)]
        struct FlippingReadHost {
            flip: Rc<RefCell<bool>>,
            op_sig: SigHash,
        }

        impl Host for FlippingReadHost {
            fn call(
                &mut self,
                symbol: &str,
                sig_hash: SigHash,
                _args: &[ValueRef<'_>],
                rets: &mut [Value],
                mut ctx: HostContext<'_, '_>,
            ) -> Result<u64, HostError> {
                if symbol != "flip.reads" {
                    return Err(HostError::UnknownSymbol);
                }
                if sig_hash != self.op_sig {
                    return Err(HostError::SignatureMismatch);
                }

                let mut flip = self.flip.borrow_mut();
                let (a, b) = if *flip {
                    (2_u64, 1_u64)
                } else {
                    (1_u64, 2_u64)
                };
                *flip = !*flip;

                ctx.record_read(ResourceKeyRef::HostState {
                    op: sig_hash,
                    key: a,
                });
                ctx.record_read(ResourceKeyRef::HostState {
                    op: sig_hash,
                    key: b,
                });
                rets[0] = Value::I64(0);
                Ok(0)
            }
        }

        let host_sig = HostSig {
            args: vec![],
            rets: vec![ValueType::I64],
        };
        let op_hash = sig_hash(&host_sig);

        let mut pb = ProgramBuilder::new();
        let op = pb.host_sig_for("flip.reads", host_sig);
        let mut a = Asm::new();
        a.set_register_types(vec![ValueType::Unit, ValueType::I64]);
        a.host_call(Reg::EFFECT, op, Reg::EFFECT, &[], &[Reg(1)]);
        a.ret(Reg::EFFECT, &[Reg(1)]);
        let f = pb
            .push_function_checked(
                a,
                FunctionSig {
                    arg_types: vec![],
                    ret_types: vec![ValueType::I64],
                },
            )
            .unwrap();
        pb.set_function_output_name(f, 0, "value").unwrap();
        let prog = Arc::new(pb.build_verified().unwrap());

        let mut g = ExecutionGraph::new(TapeExecutor::new(
            FlippingReadHost {
                flip: Rc::new(RefCell::new(false)),
                op_sig: op_hash,
            },
            Limits::default(),
        ));
        let n = g.add_tape_node(prog, f, vec![]).unwrap();

        g.run_all().unwrap();
        let first_ids = g.nodes[usize::try_from(n.as_u64()).unwrap()]
            .last_read_ids
            .clone();

        g.invalidate(ResourceKey::host_state(HostOpId::new(op_hash.0), 1));
        g.run_all().unwrap();
        let second_ids = g.nodes[usize::try_from(n.as_u64()).unwrap()]
            .last_read_ids
            .clone();

        assert_eq!(first_ids, second_ids);
    }

    #[test]
    fn invalidating_opaque_host_reruns_dependent_nodes() {
        #[derive(Clone)]
        struct KvHost {
            kv: Rc<RefCell<BTreeMap<u64, i64>>>,
            get_sig: SigHash,
        }

        impl Host for KvHost {
            fn call(
                &mut self,
                symbol: &str,
                sig_hash: SigHash,
                args: &[ValueRef<'_>],
                rets: &mut [Value],
                mut ctx: HostContext<'_, '_>,
            ) -> Result<u64, HostError> {
                if symbol != "kv.get" {
                    return Err(HostError::UnknownSymbol);
                }
                if sig_hash != self.get_sig {
                    return Err(HostError::SignatureMismatch);
                }
                let [ValueRef::U64(key)] = args else {
                    return Err(HostError::Failed);
                };
                ctx.record_read(ResourceKeyRef::OpaqueHost { op: sig_hash });
                let v = *self.kv.borrow().get(key).unwrap_or(&0);
                rets[0] = Value::I64(v);
                Ok(0)
            }
        }

        // Program: return kv.get(1)
        let get_sig = HostSig {
            args: vec![ValueType::U64],
            rets: vec![ValueType::I64],
        };
        let get_hash = sig_hash(&get_sig);

        let mut pb = ProgramBuilder::new();
        let get_host = pb.host_sig_for("kv.get", get_sig);

        let mut a = Asm::new();
        a.set_register_types(vec![ValueType::Unit, ValueType::U64, ValueType::I64]);
        a.const_u64(Reg(1), 1);
        a.host_call(Reg::EFFECT, get_host, Reg::EFFECT, &[Reg(1)], &[Reg(2)]);
        a.ret(Reg::EFFECT, &[Reg(2)]);

        let f = pb
            .push_function_checked(
                a,
                FunctionSig {
                    arg_types: vec![],
                    ret_types: vec![ValueType::I64],
                },
            )
            .unwrap();
        pb.set_function_output_name(f, 0, "value").unwrap();
        let prog = Arc::new(pb.build_verified().unwrap());

        let kv = Rc::new(RefCell::new(BTreeMap::new()));
        kv.borrow_mut().insert(1, 7);
        let host = KvHost {
            kv: kv.clone(),
            get_sig: get_hash,
        };

        let mut g = ExecutionGraph::new(TapeExecutor::new(host, Limits::default()));
        let n = g.add_tape_node(prog, f, vec![]).unwrap();

        g.run_all().unwrap();
        assert_eq!(
            g.node_outputs(n)
                .unwrap()
                .get("value")
                .map(TapeValue::value),
            Some(&Value::I64(7))
        );
        assert_eq!(g.node_run_count(n), Some(1));

        // Mutate host state out-of-band and invalidate the conservative opaque key.
        kv.borrow_mut().insert(1, 8);
        g.invalidate_tape_key(ResourceKeyRef::OpaqueHost { op: get_hash });
        g.run_all().unwrap();

        assert_eq!(
            g.node_outputs(n)
                .unwrap()
                .get("value")
                .map(TapeValue::value),
            Some(&Value::I64(8))
        );
        assert_eq!(g.node_run_count(n), Some(2));
    }

    #[test]
    fn invalidating_an_input_reruns_transitive_dependents_only_when_needed() {
        fn make_identity_program(output_name: &str) -> (Arc<VerifiedProgram>, FuncId) {
            let mut pb = ProgramBuilder::new();
            let mut a = Asm::new();
            a.set_register_types(vec![ValueType::Unit, ValueType::I64]);
            a.ret(Reg::EFFECT, &[Reg(1)]);
            let f = pb
                .push_function_checked(
                    a,
                    FunctionSig {
                        arg_types: vec![ValueType::I64],
                        ret_types: vec![ValueType::I64],
                    },
                )
                .unwrap();
            pb.set_function_output_name(f, 0, output_name).unwrap();
            (Arc::new(pb.build_verified().unwrap()), f)
        }

        let (a_prog, a_entry) = make_identity_program("value");
        let (b_prog, b_entry) = make_identity_program("value");
        let (c_prog, c_entry) = make_identity_program("value");

        let mut g = ExecutionGraph::new(TapeExecutor::new(HostNoop, Limits::default()));
        let na = g.add_tape_node(a_prog, a_entry, vec!["in".into()]).unwrap();
        let nb = g.add_tape_node(b_prog, b_entry, vec!["x".into()]).unwrap();
        let nc = g.add_tape_node(c_prog, c_entry, vec!["y".into()]).unwrap();

        g.set_input_value(na, "in", Value::I64(7).into()).unwrap();
        g.connect(na, "value", nb, "x").unwrap();
        g.connect(nb, "value", nc, "y").unwrap();

        g.run_all().unwrap();
        assert_eq!(
            g.node_outputs(nc)
                .unwrap()
                .get("value")
                .map(TapeValue::value),
            Some(&Value::I64(7))
        );
        assert_eq!(g.node_run_count(na), Some(1));
        assert_eq!(g.node_run_count(nb), Some(1));
        assert_eq!(g.node_run_count(nc), Some(1));

        // No invalidation => no additional work.
        g.run_all().unwrap();
        assert_eq!(g.node_run_count(na), Some(1));
        assert_eq!(g.node_run_count(nb), Some(1));
        assert_eq!(g.node_run_count(nc), Some(1));

        // Change the external input and invalidate its key.
        g.set_input_value(na, "in", Value::I64(8).into()).unwrap();
        g.invalidate_input("in");
        g.run_all().unwrap();

        assert_eq!(
            g.node_outputs(nc)
                .unwrap()
                .get("value")
                .map(TapeValue::value),
            Some(&Value::I64(8))
        );
        assert_eq!(g.node_run_count(na), Some(2));
        assert_eq!(g.node_run_count(nb), Some(2));
        assert_eq!(g.node_run_count(nc), Some(2));
    }

    #[test]
    fn first_run_sync_clears_conservative_deps_for_zero_read_node() {
        fn make_identity_program(output_name: &str) -> (Arc<VerifiedProgram>, FuncId) {
            let mut pb = ProgramBuilder::new();
            let mut a = Asm::new();
            a.set_register_types(vec![ValueType::Unit, ValueType::I64]);
            a.ret(Reg::EFFECT, &[Reg(1)]);
            let f = pb
                .push_function_checked(
                    a,
                    FunctionSig {
                        arg_types: vec![ValueType::I64],
                        ret_types: vec![ValueType::I64],
                    },
                )
                .unwrap();
            pb.set_function_output_name(f, 0, output_name).unwrap();
            (Arc::new(pb.build_verified().unwrap()), f)
        }

        fn make_const_program(output_name: &str, v: i64) -> (Arc<VerifiedProgram>, FuncId) {
            let mut pb = ProgramBuilder::new();
            let mut a = Asm::new();
            a.set_register_types(vec![ValueType::Unit, ValueType::I64]);
            a.const_i64(Reg(1), v);
            a.ret(Reg::EFFECT, &[Reg(1)]);
            let f = pb
                .push_function_checked(
                    a,
                    FunctionSig {
                        arg_types: vec![],
                        ret_types: vec![ValueType::I64],
                    },
                )
                .unwrap();
            pb.set_function_output_name(f, 0, output_name).unwrap();
            (Arc::new(pb.build_verified().unwrap()), f)
        }

        let (a_prog, a_entry) = make_identity_program("value");
        let (b_prog, b_entry) = make_const_program("value", 9);

        let mut g = ExecutionGraph::new(TapeExecutor::new(HostNoop, Limits::default()));
        let na = g.add_tape_node(a_prog, a_entry, vec!["in".into()]).unwrap();
        let nb = g.add_tape_node(b_prog, b_entry, vec![]).unwrap();

        // Seed the same conservative dirty edge that `connect` creates before dynamic access
        // refinement, but keep B input-free so its first run observes zero reads.
        let na_index = usize::try_from(na.as_u64()).unwrap();
        let nb_index = usize::try_from(nb.as_u64()).unwrap();
        let src = g.nodes[na_index].output_ids[0];
        let dst = g.nodes[nb_index].output_ids[0];
        g.dirty.set_dependencies(&[dst], &[src]).unwrap();
        g.dirty.mark_dirty(dst);
        g.set_input_value(na, "in", Value::I64(1).into()).unwrap();

        g.run_all().unwrap();
        assert_eq!(g.node_run_count(na), Some(1));
        assert_eq!(g.node_run_count(nb), Some(1));

        // If conservative deps were not replaced on first run, this would spuriously rerun B.
        g.set_input_value(na, "in", Value::I64(2).into()).unwrap();
        g.invalidate_input("in");
        g.run_all().unwrap();

        assert_eq!(g.node_run_count(na), Some(2));
        assert_eq!(g.node_run_count(nb), Some(1));
    }

    #[test]
    fn run_node_errors_on_bad_node_id() {
        let mut g = ExecutionGraph::new(TapeExecutor::new(HostNoop, Limits::default()));
        assert!(matches!(
            g.run_node(NodeId::new(999)),
            Err(GraphError::BadNodeId)
        ));
    }

    #[test]
    fn duplicate_input_names_alias_same_binding() {
        let mut pb = ProgramBuilder::new();
        let mut a = Asm::new();
        a.set_register_types(vec![ValueType::Unit, ValueType::I64, ValueType::I64]);
        // Return arg1 where both args are named "x". If aliasing is broken, run fails with
        // MissingInput for the second slot.
        a.ret(Reg::EFFECT, &[Reg(1)]);
        let f = pb
            .push_function_checked(
                a,
                FunctionSig {
                    arg_types: vec![ValueType::I64, ValueType::I64],
                    ret_types: vec![ValueType::I64],
                },
            )
            .unwrap();
        pb.set_function_output_name(f, 0, "value").unwrap();
        let prog = Arc::new(pb.build_verified().unwrap());

        let mut g = ExecutionGraph::new(TapeExecutor::new(HostNoop, Limits::default()));
        let n = g
            .add_tape_node(prog, f, vec!["x".into(), "x".into()])
            .unwrap();
        g.set_input_value(n, "x", Value::I64(7).into()).unwrap();

        g.run_all().unwrap();
        assert_eq!(
            g.node_outputs(n)
                .unwrap()
                .get("value")
                .map(TapeValue::value),
            Some(&Value::I64(7))
        );
    }

    #[test]
    fn node_last_access_returns_some_when_collection_enabled() {
        // A constant node with no inputs (zero reads, output writes only).
        // Nodes with zero outputs cannot be tested here because they have no dirty keys
        // and are never scheduled by plan_all.
        let mut pb = ProgramBuilder::new();
        let mut a = Asm::new();
        a.set_register_types(vec![ValueType::Unit, ValueType::I64]);
        a.const_i64(Reg(1), 42);
        a.ret(Reg::EFFECT, &[Reg(1)]);
        let f = pb
            .push_function_checked(
                a,
                FunctionSig {
                    arg_types: vec![],
                    ret_types: vec![ValueType::I64],
                },
            )
            .unwrap();
        pb.set_function_output_name(f, 0, "value").unwrap();
        let prog = Arc::new(pb.build_verified().unwrap());

        let mut g = ExecutionGraph::new(TapeExecutor::new(HostNoop, Limits::default()));
        g.set_collect_access_log(true);
        let n = g.add_tape_node(prog, f, vec![]).unwrap();
        g.run_all().unwrap();

        let log = g.node_last_access(n);
        assert!(
            log.is_some(),
            "access log should be Some when collection is enabled"
        );
    }

    #[test]
    fn node_last_access_returns_none_after_collection_disabled_rerun() {
        fn make_identity_program(output_name: &str) -> (Arc<VerifiedProgram>, FuncId) {
            let mut pb = ProgramBuilder::new();
            let mut a = Asm::new();
            a.set_register_types(vec![ValueType::Unit, ValueType::I64]);
            a.ret(Reg::EFFECT, &[Reg(1)]);
            let f = pb
                .push_function_checked(
                    a,
                    FunctionSig {
                        arg_types: vec![ValueType::I64],
                        ret_types: vec![ValueType::I64],
                    },
                )
                .unwrap();
            pb.set_function_output_name(f, 0, output_name).unwrap();
            (Arc::new(pb.build_verified().unwrap()), f)
        }

        let (prog, entry) = make_identity_program("value");
        let mut g = ExecutionGraph::new(TapeExecutor::new(HostNoop, Limits::default()));
        let n = g.add_tape_node(prog, entry, vec!["in".into()]).unwrap();
        g.set_input_value(n, "in", Value::I64(1).into()).unwrap();

        // Run with collection enabled — should produce a log.
        g.set_collect_access_log(true);
        g.run_all().unwrap();
        assert!(g.node_last_access(n).is_some());

        // Disable collection, rerun — stale log must be cleared.
        g.set_collect_access_log(false);
        g.set_input_value(n, "in", Value::I64(2).into()).unwrap();
        g.invalidate_input("in");
        g.run_all().unwrap();
        assert!(
            g.node_last_access(n).is_none(),
            "stale access log should be cleared after rerun with collection disabled"
        );
    }

    #[test]
    fn in_place_output_update_preserves_values_across_reruns() {
        fn make_identity_program(output_name: &str) -> (Arc<VerifiedProgram>, FuncId) {
            let mut pb = ProgramBuilder::new();
            let mut a = Asm::new();
            a.set_register_types(vec![ValueType::Unit, ValueType::I64]);
            a.ret(Reg::EFFECT, &[Reg(1)]);
            let f = pb
                .push_function_checked(
                    a,
                    FunctionSig {
                        arg_types: vec![ValueType::I64],
                        ret_types: vec![ValueType::I64],
                    },
                )
                .unwrap();
            pb.set_function_output_name(f, 0, output_name).unwrap();
            (Arc::new(pb.build_verified().unwrap()), f)
        }

        let (prog, entry) = make_identity_program("value");
        let mut g = ExecutionGraph::new(TapeExecutor::new(HostNoop, Limits::default()));
        let n = g.add_tape_node(prog, entry, vec!["in".into()]).unwrap();

        // First run populates the output map.
        g.set_input_value(n, "in", Value::I64(10).into()).unwrap();
        g.run_all().unwrap();
        assert_eq!(
            g.node_outputs(n)
                .unwrap()
                .get("value")
                .map(TapeValue::value),
            Some(&Value::I64(10))
        );

        // Second run uses in-place update path.
        g.set_input_value(n, "in", Value::I64(20).into()).unwrap();
        g.invalidate_input("in");
        g.run_all().unwrap();
        assert_eq!(
            g.node_outputs(n)
                .unwrap()
                .get("value")
                .map(TapeValue::value),
            Some(&Value::I64(20))
        );

        // Third run confirms stability.
        g.set_input_value(n, "in", Value::I64(30).into()).unwrap();
        g.invalidate_input("in");
        g.run_all().unwrap();
        assert_eq!(
            g.node_outputs(n)
                .unwrap()
                .get("value")
                .map(TapeValue::value),
            Some(&Value::I64(30))
        );
        assert_eq!(g.node_run_count(n), Some(3));
    }
}

#[cfg(test)]
mod native_tests {
    extern crate std;

    use alloc::rc::Rc;
    use alloc::string::ToString;
    use alloc::vec;
    use core::cell::Cell;
    use core::convert::Infallible;

    use super::*;
    use crate::native::{FnExecutor, FnNode};

    type Graph = ExecutionGraph<FnExecutor<i64, &'static str>>;

    fn const_node(value: i64) -> FnNode<i64, &'static str> {
        FnNode::new(move |_inputs, outputs, _access| {
            outputs.push(value);
            Ok(())
        })
    }

    fn sum_node() -> FnNode<i64, &'static str> {
        FnNode::new(|inputs, outputs, _access| {
            outputs.push(inputs.iter().sum());
            Ok(())
        })
    }

    #[test]
    fn closures_run_in_dependency_order_and_only_when_dirty() {
        let mut g = Graph::new(FnExecutor::new());
        let a = g
            .add_node(const_node(2), vec![], vec!["value".into()])
            .unwrap();
        let b = g
            .add_node(
                sum_node(),
                vec!["lhs".into(), "rhs".into()],
                vec!["sum".into()],
            )
            .unwrap();
        g.set_input_value(b, "rhs", 40).unwrap();
        g.connect(a, "value", b, "lhs").unwrap();

        assert_eq!(g.run_all().unwrap().executed_nodes, 2);
        assert_eq!(g.node_outputs(b).unwrap().get("sum"), Some(&42));
        assert_eq!(g.run_all().unwrap().executed_nodes, 0);

        g.set_input_value(b, "rhs", 41).unwrap();
        g.invalidate_input("rhs");
        let report = g.run_all_with_report(ReportDetailMask::FULL).unwrap();
        assert_eq!(report.executed.len(), 1);
        assert_eq!(report.executed[0].node, b);
        assert_eq!(
            report.executed[0].because_of,
            Some(ResourceKey::node_output(b, OutputId::new(0)))
        );
        assert_eq!(g.node_outputs(b).unwrap().get("sum"), Some(&43));
        assert_eq!(g.node_run_count(a), Some(1));
    }

    #[test]
    fn executor_errors_are_wrapped_with_the_node_id() {
        let mut g = Graph::new(FnExecutor::new());
        let ok = g
            .add_node(const_node(1), vec![], vec!["value".into()])
            .unwrap();
        let failing = g
            .add_node(
                FnNode::new(|_inputs, _outputs, _access| Err("boom")),
                vec![],
                vec!["value".into()],
            )
            .unwrap();

        let err = g.run_all().unwrap_err();
        assert_eq!(
            err,
            GraphError::Node {
                node: failing,
                source: "boom",
            }
        );
        assert!(err.to_string().contains("node execution failed"));
        assert!(err.to_string().contains("boom"));

        // The failed node's pending work survives for a later run; the healthy node ran once.
        assert_eq!(g.node_run_count(ok), Some(1));
        assert_eq!(g.node_run_count(failing), Some(0));
        assert!(matches!(g.run_all(), Err(GraphError::Node { .. })));
        assert_eq!(g.node_run_count(ok), Some(1));
    }

    #[test]
    fn output_arity_is_checked_against_declared_names() {
        let mut g = Graph::new(FnExecutor::new());
        let n = g
            .add_node(const_node(1), vec![], vec!["a".into(), "b".into()])
            .unwrap();
        assert_eq!(g.run_all(), Err(GraphError::BadOutputArity { node: n }));
        assert_eq!(g.node_run_count(n), Some(0));
        assert!(g.node_outputs(n).unwrap().is_empty());
    }

    #[test]
    fn duplicate_output_names_are_rejected() {
        let mut g = Graph::new(FnExecutor::new());
        assert_eq!(
            g.add_node(const_node(1), vec![], vec!["a".into(), "a".into()])
                .unwrap_err(),
            GraphError::DuplicateOutput { name: "a".into() }
        );
        assert!(g.node_outputs(NodeId::new(0)).is_none());
    }

    #[test]
    fn node_access_reads_make_executor_state_invalidatable() {
        let rate = Rc::new(Cell::new(10));
        let op = HostOpId::new(7);
        const RATE_KEY: u64 = 3;

        let mut g = Graph::new(FnExecutor::new());
        let captured = rate.clone();
        let scaled = g
            .add_node(
                FnNode::named("scaled", move |inputs, outputs, access| {
                    access.read_host_state(op, RATE_KEY);
                    outputs.push(inputs[0] * captured.get());
                    Ok(())
                }),
                vec!["x".into()],
                vec!["value".into()],
            )
            .unwrap();
        let untouched = g
            .add_node(const_node(5), vec![], vec!["value".into()])
            .unwrap();
        g.set_input_value(scaled, "x", 2).unwrap();
        g.set_collect_access_log(true);

        g.run_all().unwrap();
        assert_eq!(g.node_outputs(scaled).unwrap().get("value"), Some(&20));
        assert_eq!(
            g.node_last_access(scaled).unwrap().as_slice(),
            &[
                Access::Read(ResourceKey::input("x")),
                Access::Read(ResourceKey::host_state(op, RATE_KEY)),
                Access::Write(ResourceKey::node_output(scaled, OutputId::new(0))),
            ]
        );

        // Mutating executor state without invalidation is invisible to the graph, by design.
        rate.set(100);
        assert_eq!(g.run_all().unwrap().executed_nodes, 0);

        g.invalidate(ResourceKey::host_state(op, RATE_KEY));
        let report = g.run_all_with_report(ReportDetailMask::FULL).unwrap();
        assert_eq!(report.executed.len(), 1);
        assert_eq!(report.executed[0].node, scaled);
        assert_eq!(
            report.executed[0].why_path.as_deref(),
            Some(
                &[
                    ResourceKey::host_state(op, RATE_KEY),
                    ResourceKey::node_output(scaled, OutputId::new(0)),
                ][..]
            )
        );
        assert_eq!(g.node_outputs(scaled).unwrap().get("value"), Some(&200));
        assert_eq!(g.node_run_count(untouched), Some(1));
        assert_eq!(g.node_description(scaled).as_deref(), Some("scaled"));
    }

    #[test]
    fn node_access_writes_invalidate_other_readers_but_not_the_writer() {
        let op = HostOpId::new(1);
        let mut g = ExecutionGraph::new(FnExecutor::<i64, Infallible>::new());
        let reader = g
            .add_node(
                FnNode::new(move |_inputs, outputs, access| {
                    access.read_opaque_host(op);
                    outputs.push(1);
                    Ok(())
                }),
                vec![],
                vec!["value".into()],
            )
            .unwrap();
        let writer = g
            .add_node(
                FnNode::new(move |_inputs, outputs, access| {
                    access.read_opaque_host(op);
                    access.write_opaque_host(op);
                    outputs.push(2);
                    Ok(())
                }),
                vec![],
                vec!["value".into()],
            )
            .unwrap();

        g.run_all().unwrap();
        assert_eq!(g.node_run_count(reader), Some(1));
        assert_eq!(g.node_run_count(writer), Some(1));

        // The writer dirtied the opaque key during the first run: the reader re-runs, the
        // read-modify-write node has reached its fixpoint.
        g.run_all().unwrap();
        assert_eq!(g.node_run_count(reader), Some(2));
        assert_eq!(g.node_run_count(writer), Some(1));
        assert_eq!(g.run_all().unwrap().executed_nodes, 0);
    }

    #[test]
    fn node_access_input_reads_join_the_named_input_key_space() {
        let mut g = ExecutionGraph::new(FnExecutor::<i64, Infallible>::new());
        let n = g
            .add_node(
                FnNode::new(|_inputs, outputs, access| {
                    access.read_input("ambient");
                    outputs.push(0);
                    Ok(())
                }),
                vec![],
                vec!["value".into()],
            )
            .unwrap();

        g.run_all().unwrap();
        g.invalidate_input("unrelated");
        assert_eq!(g.run_all().unwrap().executed_nodes, 0);
        g.invalidate_input("ambient");
        assert_eq!(g.run_all().unwrap().executed_nodes, 1);
        assert_eq!(g.node_run_count(n), Some(2));
    }

    /// `a` and `b` both read input `x`; `c` reads `a.value`, and `e` reads `a.value` too.
    fn shared_input_graph(g: &mut Graph) -> [NodeId; 4] {
        let a = g
            .add_node(sum_node(), vec!["x".into()], vec!["value".into()])
            .unwrap();
        let b = g
            .add_node(sum_node(), vec!["x".into()], vec!["value".into()])
            .unwrap();
        let c = g
            .add_node(sum_node(), vec!["v".into()], vec!["value".into()])
            .unwrap();
        let e = g
            .add_node(sum_node(), vec!["v".into()], vec!["value".into()])
            .unwrap();
        g.set_input_value(a, "x", 1).unwrap();
        g.set_input_value(b, "x", 1).unwrap();
        g.connect(a, "value", c, "v").unwrap();
        g.connect(a, "value", e, "v").unwrap();
        [a, b, c, e]
    }

    fn output(g: &Graph, node: NodeId) -> i64 {
        *g.node_outputs(node).unwrap().get("value").unwrap()
    }

    #[test]
    fn run_node_keeps_work_for_dependents_outside_the_closure() {
        let mut g = Graph::new(FnExecutor::new());
        let [a, b, c, e] = shared_input_graph(&mut g);
        g.run_all().unwrap();

        g.set_input_value(a, "x", 2).unwrap();
        g.set_input_value(b, "x", 2).unwrap();
        g.invalidate_input("x");
        // Runs `a` and `c`. `b` shares the invalidated input and `e` reads the recomputed
        // `a.value`; both lie outside `c`'s closure and must stay pending.
        assert_eq!(g.run_node(c).unwrap().executed_nodes, 2);
        assert_eq!(g.run_all().unwrap().executed_nodes, 2);
        for node in [a, b, c, e] {
            assert_eq!(output(&g, node), 2);
        }
        for (node, runs) in [(a, 2), (b, 2), (c, 2), (e, 2)] {
            assert_eq!(g.node_run_count(node), Some(runs));
        }
    }

    #[test]
    fn traced_run_node_keeps_work_for_dependents_outside_the_closure() {
        let mut g = Graph::new(FnExecutor::new());
        let [a, b, c, e] = shared_input_graph(&mut g);
        g.run_all().unwrap();

        g.set_input_value(a, "x", 2).unwrap();
        g.set_input_value(b, "x", 2).unwrap();
        g.invalidate_input("x");
        g.run_node_with_report(c, ReportDetailMask::FULL).unwrap();
        assert_eq!(g.run_all().unwrap().executed_nodes, 2);
        assert_eq!(output(&g, b), 2);
        assert_eq!(output(&g, e), 2);
    }

    fn why_path(report: &RunDetailReport, node: NodeId) -> (Vec<ResourceKey>, Option<bool>) {
        let row = report
            .executed
            .iter()
            .find(|row| row.node == node)
            .expect("node ran");
        (
            row.why_path.clone().expect("full report has why_path"),
            row.why_path_traced,
        )
    }

    #[test]
    fn retained_work_is_explained_from_its_real_root() {
        let mut g = Graph::new(FnExecutor::new());
        let [a, b, c, e] = shared_input_graph(&mut g);
        g.run_all().unwrap();

        g.set_input_value(a, "x", 2).unwrap();
        g.set_input_value(b, "x", 2).unwrap();
        g.invalidate_input("x");
        g.run_node_with_report(c, ReportDetailMask::FULL).unwrap();
        let report = g.run_all_with_report(ReportDetailMask::FULL).unwrap();
        assert_eq!(report.executed.len(), 2);
        let x = ResourceKey::input("x");
        let a_value = ResourceKey::node_output(a, OutputId::new(0));
        assert_eq!(
            why_path(&report, b),
            (
                vec![x.clone(), ResourceKey::node_output(b, OutputId::new(0))],
                Some(true)
            )
        );
        assert_eq!(
            why_path(&report, e),
            (
                vec![x, a_value, ResourceKey::node_output(e, OutputId::new(0))],
                Some(true)
            )
        );
    }

    #[test]
    fn retained_work_after_an_untraced_scoped_run_keeps_its_cause() {
        let mut g = Graph::new(FnExecutor::new());
        let [a, b, c, e] = shared_input_graph(&mut g);
        g.run_all().unwrap();

        g.set_input_value(a, "x", 2).unwrap();
        g.set_input_value(b, "x", 2).unwrap();
        g.invalidate_input("x");
        g.run_node(c).unwrap();
        let report = g.run_all_with_report(ReportDetailMask::FULL).unwrap();
        // Lightweight cause links survive even when the earlier run did not request a report.
        assert_eq!(
            why_path(&report, e),
            (
                vec![
                    ResourceKey::input("x"),
                    ResourceKey::node_output(a, OutputId::new(0)),
                    ResourceKey::node_output(e, OutputId::new(0))
                ],
                Some(true)
            )
        );
        assert_eq!(why_path(&report, b).1, Some(true));
    }

    #[test]
    fn chained_scoped_runs_keep_the_original_root() {
        // x -> a -> t1; a -> b -> t2; b -> q. The first scoped run retains `b`; the second
        // consumes that mark and retains `q`, which must still be explained from `x`.
        let mut g = Graph::new(FnExecutor::new());
        let a = g
            .add_node(sum_node(), vec!["x".into()], vec!["value".into()])
            .unwrap();
        let reader = |g: &mut Graph, from: NodeId| {
            let node = g
                .add_node(sum_node(), vec!["v".into()], vec!["value".into()])
                .unwrap();
            g.connect(from, "value", node, "v").unwrap();
            node
        };
        g.set_input_value(a, "x", 1).unwrap();
        let t1 = reader(&mut g, a);
        let b = reader(&mut g, a);
        let t2 = reader(&mut g, b);
        let q = reader(&mut g, b);
        g.run_all().unwrap();

        g.set_input_value(a, "x", 2).unwrap();
        g.invalidate_input("x");
        g.run_node_with_report(t1, ReportDetailMask::FULL).unwrap();
        g.run_node_with_report(t2, ReportDetailMask::FULL).unwrap();
        let report = g.run_all_with_report(ReportDetailMask::FULL).unwrap();
        assert_eq!(report.executed.len(), 1);
        assert_eq!(
            why_path(&report, q),
            (
                vec![
                    ResourceKey::input("x"),
                    ResourceKey::node_output(a, OutputId::new(0)),
                    ResourceKey::node_output(b, OutputId::new(0)),
                    ResourceKey::node_output(q, OutputId::new(0)),
                ],
                Some(true)
            )
        );
        assert_eq!(output(&g, q), 2);
    }

    #[test]
    fn run_node_keeps_readers_of_the_target_and_transitive_chains_pending() {
        // x -> a -> t (target); t.value -> r (reader of the target's own output);
        // a.value -> p -> q (a chain behind the closure boundary).
        let mut g = Graph::new(FnExecutor::new());
        let a = g
            .add_node(sum_node(), vec!["x".into()], vec!["value".into()])
            .unwrap();
        let t = g
            .add_node(sum_node(), vec!["v".into()], vec!["value".into()])
            .unwrap();
        let r = g
            .add_node(sum_node(), vec!["v".into()], vec!["value".into()])
            .unwrap();
        let p = g
            .add_node(sum_node(), vec!["v".into()], vec!["value".into()])
            .unwrap();
        let q = g
            .add_node(sum_node(), vec!["v".into()], vec!["value".into()])
            .unwrap();
        g.set_input_value(a, "x", 1).unwrap();
        g.connect(a, "value", t, "v").unwrap();
        g.connect(t, "value", r, "v").unwrap();
        g.connect(a, "value", p, "v").unwrap();
        g.connect(p, "value", q, "v").unwrap();
        g.run_all().unwrap();

        g.set_input_value(a, "x", 5).unwrap();
        g.invalidate_input("x");
        assert_eq!(g.run_node(t).unwrap().executed_nodes, 2);
        assert_eq!(g.run_all().unwrap().executed_nodes, 3);
        for node in [a, t, r, p, q] {
            assert_eq!(output(&g, node), 5);
            assert_eq!(g.node_run_count(node), Some(2));
        }
    }

    #[test]
    fn multi_output_nodes_straddling_the_closure_run_once() {
        // `m` has outputs `in` (read by the target) and `out` (read by `o`); both depend on
        // `x`, so `m.out` is a dependent of the drained `x` outside the closure. The scoped run
        // recomputes `m.out` already, so the retained mark moves to its reader `o`, and the
        // next run runs only `o`.
        let mut g = Graph::new(FnExecutor::new());
        let m = g
            .add_node(
                FnNode::new(|inputs, outputs, _access| {
                    let x: i64 = inputs.iter().sum();
                    outputs.push(x);
                    outputs.push(x * 10);
                    Ok(())
                }),
                vec!["x".into()],
                vec!["in".into(), "out".into()],
            )
            .unwrap();
        let t = g
            .add_node(sum_node(), vec!["v".into()], vec!["value".into()])
            .unwrap();
        let o = g
            .add_node(sum_node(), vec!["v".into()], vec!["value".into()])
            .unwrap();
        g.set_input_value(m, "x", 1).unwrap();
        g.connect(m, "in", t, "v").unwrap();
        g.connect(m, "out", o, "v").unwrap();
        g.run_all().unwrap();

        g.set_input_value(m, "x", 2).unwrap();
        g.invalidate_input("x");
        assert_eq!(g.run_node(t).unwrap().executed_nodes, 2);
        assert_eq!(g.run_all().unwrap().executed_nodes, 1);
        assert_eq!(output(&g, t), 2);
        assert_eq!(output(&g, o), 20);
        assert_eq!(g.node_run_count(m), Some(2));
    }
}

/// Mixed-executor test: one graph whose nodes are either native closures or tape programs.
#[cfg(all(test, feature = "tape"))]
mod mixed_tests {
    extern crate std;

    use alloc::string::String;
    use alloc::sync::Arc;
    use alloc::vec;

    use execution_tape::asm::{Asm, FunctionSig, ProgramBuilder, Reg};
    use execution_tape::host::{Host, HostContext, HostError, SigHash, ValueRef};
    use execution_tape::program::ValueType;
    use execution_tape::value::Value;
    use execution_tape::vm::Limits;

    use super::*;
    use crate::TapeValue;
    use crate::executor::Executor;
    use crate::native::{FnExecutor, FnNode};
    use crate::node_access::NodeAccess;
    use crate::tape::{TapeError, TapeExecutor, TapeNode};

    #[derive(Debug)]
    struct HostNoop;

    impl Host for HostNoop {
        fn call(
            &mut self,
            _symbol: &str,
            _sig_hash: SigHash,
            _args: &[ValueRef<'_>],
            _rets: &mut [Value],
            _ctx: HostContext<'_, '_>,
        ) -> Result<u64, HostError> {
            Err(HostError::UnknownSymbol)
        }
    }

    #[derive(Debug)]
    enum MixedNode {
        Native(FnNode<TapeValue, TapeError>),
        Tape(TapeNode),
    }

    #[derive(Debug)]
    struct MixedExecutor {
        native: FnExecutor<TapeValue, TapeError>,
        tape: TapeExecutor<HostNoop>,
    }

    impl Executor for MixedExecutor {
        type Value = TapeValue;
        type Node = MixedNode;
        type Error = TapeError;

        fn execute(
            &mut self,
            node: &mut Self::Node,
            inputs: &[Self::Value],
            outputs: &mut Vec<Self::Value>,
            access: &mut NodeAccess<'_, Self::Value>,
        ) -> Result<NodeOutcome<Self::Value, Self::Error>, Self::Error> {
            match node {
                MixedNode::Native(body) => self.native.execute(body, inputs, outputs, access),
                MixedNode::Tape(body) => self.tape.execute(body, inputs, outputs, access),
            }
        }

        fn describe(&self, node: &Self::Node) -> Option<String> {
            match node {
                MixedNode::Native(body) => self.native.describe(body),
                MixedNode::Tape(body) => self.tape.describe(body),
            }
        }
    }

    #[test]
    fn dynamic_reads_compose_with_bound_native_and_tape_inputs() {
        let mut pb = ProgramBuilder::new();
        let mut asm = Asm::new();
        asm.set_register_types(vec![ValueType::Unit, ValueType::I64, ValueType::I64]);
        asm.i64_add(Reg(2), Reg(1), Reg(1));
        asm.ret(Reg::EFFECT, &[Reg(2)]);
        let entry = pb
            .push_function_checked(
                asm,
                FunctionSig {
                    arg_types: vec![ValueType::I64],
                    ret_types: vec![ValueType::I64],
                },
            )
            .unwrap();
        pb.set_function_output_name(entry, 0, "out").unwrap();
        let program = Arc::new(pb.build_verified().unwrap());
        let mut g = ExecutionGraph::new(MixedExecutor {
            native: FnExecutor::new(),
            tape: TapeExecutor::new(HostNoop, Limits::default()),
        });
        let source = g
            .add_node(
                MixedNode::Native(FnNode::new(|inputs, outputs, _| {
                    outputs.extend_from_slice(inputs);
                    Ok(())
                })),
                vec!["x".into()],
                vec!["out".into()],
            )
            .unwrap();
        g.set_input_value(source, "x", Value::I64(2).into())
            .unwrap();
        let double = g
            .add_node(
                MixedNode::Tape(TapeNode::new(program.clone(), entry).unwrap()),
                vec!["x".into()],
                vec!["out".into()],
            )
            .unwrap();
        g.connect(source, "out", double, "x").unwrap();
        let increment = g
            .add_node(
                MixedNode::Native(FnNode::<TapeValue, TapeError>::restartable(
                    move |_, outputs, access| {
                        let Some(value) = access
                            .read_node_output(double, OutputId::new(0))
                            .expect("live declared tape output")
                        else {
                            return Ok(NodeOutcome::Pending);
                        };
                        let Value::I64(value) = value.value() else {
                            unreachable!("typed tape output")
                        };
                        outputs.push(Value::I64(value + 1).into());
                        Ok(NodeOutcome::Complete)
                    },
                )),
                vec![],
                vec!["out".into()],
            )
            .unwrap();
        let result = g
            .add_node(
                MixedNode::Tape(TapeNode::new(program, entry).unwrap()),
                vec!["x".into()],
                vec!["out".into()],
            )
            .unwrap();
        g.connect(increment, "out", result, "x").unwrap();
        let summary = g.run_node(result).unwrap();
        assert_eq!((summary.executed_nodes, summary.execution_attempts), (4, 5));
        assert_eq!(
            g.node_outputs(result)
                .unwrap()
                .get("out")
                .map(TapeValue::value),
            Some(&Value::I64(10))
        );
        g.set_input_value(source, "x", Value::I64(3).into())
            .unwrap();
        g.invalidate_input("x");
        assert_eq!(g.run_node(result).unwrap().executed_nodes, 4);
        assert_eq!(
            g.node_outputs(result)
                .unwrap()
                .get("out")
                .map(TapeValue::value),
            Some(&Value::I64(14))
        );
    }

    #[test]
    fn native_and_tape_nodes_share_one_graph() {
        // Tape: fn double(x: i64) -> i64 { x + x }
        let mut pb = ProgramBuilder::new();
        let mut a = Asm::new();
        a.set_register_types(vec![ValueType::Unit, ValueType::I64, ValueType::I64]);
        a.i64_add(Reg(2), Reg(1), Reg(1));
        a.ret(Reg::EFFECT, &[Reg(2)]);
        let entry = pb
            .push_function_checked(
                a,
                FunctionSig {
                    arg_types: vec![ValueType::I64],
                    ret_types: vec![ValueType::I64],
                },
            )
            .unwrap();
        pb.set_function_output_name(entry, 0, "doubled").unwrap();
        let program = Arc::new(pb.build_verified().unwrap());
        let tape_node = TapeNode::new(program, entry).unwrap();

        let mut g = ExecutionGraph::new(MixedExecutor {
            native: FnExecutor::new(),
            tape: TapeExecutor::new(HostNoop, Limits::default()),
        });
        let output_names = tape_node.output_names();
        let double = g
            .add_node(MixedNode::Tape(tape_node), vec!["x".into()], output_names)
            .unwrap();
        let increment = g
            .add_node(
                MixedNode::Native(FnNode::<TapeValue, TapeError>::named(
                    "increment",
                    |inputs, outputs, _access| {
                        let Value::I64(v) = inputs[0].value() else {
                            unreachable!("tape output is typed i64");
                        };
                        outputs.push(Value::I64(v + 1).into());
                        Ok(())
                    },
                )),
                vec!["value".into()],
                vec!["result".into()],
            )
            .unwrap();
        g.set_input_value(double, "x", Value::I64(20).into())
            .unwrap();
        g.connect(double, "doubled", increment, "value").unwrap();

        assert_eq!(g.run_all().unwrap().executed_nodes, 2);
        assert_eq!(
            g.node_outputs(increment)
                .unwrap()
                .get("result")
                .map(TapeValue::value),
            Some(&Value::I64(41))
        );
        assert_eq!(g.node_description(increment).as_deref(), Some("increment"));
        assert_eq!(g.node_description(double).as_deref(), Some("entry=f0"));

        g.set_input_value(double, "x", Value::I64(21).into())
            .unwrap();
        g.invalidate_input("x");
        assert_eq!(g.run_all().unwrap().executed_nodes, 2);
        assert_eq!(
            g.node_outputs(increment)
                .unwrap()
                .get("result")
                .map(TapeValue::value),
            Some(&Value::I64(43))
        );
    }
}
