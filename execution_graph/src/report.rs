// Copyright 2026 the Execution Tape Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Structured execution reporting.
//!
//! This module provides small, allocation-based report types intended for debugging and
//! instrumentation. Formatting and UI are left to embedders.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::ops::{BitAnd, BitAndAssign, BitOr, BitOrAssign};

use crate::{NodeId, ResourceKey};

/// Cheap run summary for incremental execution.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct RunSummary {
    /// Number of successful node publications during the run. Suspended attempts and cutoff are not included;
    /// see [`Self::cut_off_nodes`].
    pub executed_nodes: usize,
    /// Executor invocations, including attempts suspended for dynamic reads.
    pub execution_attempts: usize,
    /// Suspensions requesting pending producers, without publishing a result.
    pub suspended_attempts: usize,
    /// Number of scheduled nodes skipped by early cutoff: nothing they read changed during the
    /// period since their last verification (see [`Executor::values_equal`](crate::Executor::values_equal)).
    pub cut_off_nodes: usize,
    /// Owned continuation polls, including polls that finish or fail.
    pub task_polls: usize,
    /// Nodes that kept an owned continuation waiting at the end of their query visit.
    pub waiting_nodes: usize,
    /// Nodes not executed because a prerequisite still had unpublished work.
    pub blocked_nodes: usize,
    /// Whether the run halted cleanly before completing the plan because the observer returned
    /// [`StepControl::Pause`](crate::StepControl::Pause).
    pub paused: bool,
    /// Number of scheduled nodes left unexecuted when [`Self::paused`] is `true` (`0` otherwise).
    pub remaining_nodes: usize,
}

/// Bitmask that controls which optional fields are populated in [`NodeRunDetail`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReportDetailMask(u8);

impl ReportDetailMask {
    /// No optional fields.
    pub const NONE: Self = Self(0);
    /// Include the immediate dirty key that scheduled the node.
    pub const BECAUSE_OF: Self = Self(1 << 0);
    /// Include one plausible cause path from dirty root to output key.
    ///
    /// This does not imply [`ReportDetailMask::BECAUSE_OF`]. Use
    /// [`ReportDetailMask::FULL`] or combine masks when both fields are needed.
    pub const WHY_PATH: Self = Self(1 << 1);
    /// Include the node's advisory debug label, if one was set.
    pub const NODE_LABEL: Self = Self(1 << 2);
    /// Include per-output change flags for executed nodes.
    pub const CHANGED_OUTPUTS: Self = Self(1 << 3);
    /// Include all optional fields.
    pub const FULL: Self =
        Self(Self::BECAUSE_OF.0 | Self::WHY_PATH.0 | Self::NODE_LABEL.0 | Self::CHANGED_OUTPUTS.0);

    /// Returns a mask with the bits from `self` and `other`.
    #[must_use]
    #[inline]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Returns a mask with only the bits common to `self` and `other`.
    #[must_use]
    #[inline]
    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    /// Returns `true` if this mask contains every bit in `other`.
    #[must_use]
    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    /// Returns `true` if this mask does not request any detail fields.
    #[must_use]
    #[inline]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

impl Default for ReportDetailMask {
    #[inline]
    fn default() -> Self {
        Self::NONE
    }
}

impl BitOr for ReportDetailMask {
    type Output = Self;

    #[inline]
    fn bitor(self, rhs: Self) -> Self::Output {
        self.union(rhs)
    }
}

impl BitOrAssign for ReportDetailMask {
    #[inline]
    fn bitor_assign(&mut self, rhs: Self) {
        *self = self.union(rhs);
    }
}

impl BitAnd for ReportDetailMask {
    type Output = Self;

    #[inline]
    fn bitand(self, rhs: Self) -> Self::Output {
        self.intersection(rhs)
    }
}

impl BitAndAssign for ReportDetailMask {
    #[inline]
    fn bitand_assign(&mut self, rhs: Self) {
        *self = self.intersection(rhs);
    }
}

/// Per-node detail record with optional payloads controlled by [`ReportDetailMask`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct NodeRunDetail {
    /// Node whose publication or cutoff this row describes.
    pub node: NodeId,
    /// Advisory debug label for [`NodeRunDetail::node`].
    ///
    /// This is populated when the report mask contains [`ReportDetailMask::NODE_LABEL`] and the
    /// node has a label.
    pub node_label: Option<Box<str>>,
    /// The (graph-local) key whose dirtiness caused this node to be scheduled.
    pub because_of: Option<ResourceKey>,
    /// One plausible cause path from a dirty root to the output key for this node.
    ///
    /// The vector is ordered from root to leaf (inclusive). If tracing cannot reconstruct a path,
    /// this falls back to a one-key path containing the scheduled key; check
    /// [`NodeRunDetail::why_path_traced`] to distinguish that fallback from a traced one-key path.
    pub why_path: Option<Vec<ResourceKey>>,
    /// Whether [`NodeRunDetail::why_path`] came from the dirty-engine trace.
    ///
    /// This is `Some(true)` for a recorded cause path and `None` when paths were not requested.
    /// Lightweight cause links survive scoped calls even when an earlier call did not request
    /// a report. Consumers should still handle `Some(false)` for reports without an exact path.
    pub why_path_traced: Option<bool>,
    /// Per-output change flags for executed nodes when [`ReportDetailMask::CHANGED_OUTPUTS`] is
    /// requested; `None` when not requested or for cut-off nodes.
    pub changed_outputs: Option<Box<[bool]>>,
}

/// Detail report for a graph run.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct RunDetailReport {
    /// Nodes whose owned continuation remained pending during this query.
    pub waiting: Vec<NodeId>,
    /// Nodes blocked by pending prerequisite outputs.
    pub blocked: Vec<NodeId>,
    /// Owned continuation polls during this query.
    pub task_polls: usize,
    /// Per-node detail records in execution order.
    pub executed: Vec<NodeRunDetail>,
    /// Executor invocations, including suspended attempts and the failing attempt, if any.
    pub execution_attempts: usize,
    /// Suspensions requesting pending producers, without publishing a result.
    pub suspended_attempts: usize,
    /// Scheduled nodes skipped by early cutoff, in schedule order.
    ///
    /// Each record carries the same optional detail as an executed one; its cause path shows
    /// how the node was scheduled, and early cutoff then found that nothing it read changed.
    pub cut_off: Vec<NodeRunDetail>,
    /// Whether the run halted cleanly before completing the plan because the observer returned
    /// [`StepControl::Pause`](crate::StepControl::Pause).
    pub paused: bool,
    /// Number of scheduled nodes left unexecuted when [`Self::paused`] is `true` (`0` otherwise).
    pub remaining_nodes: usize,
}

#[cfg(test)]
mod tests {
    use super::ReportDetailMask;

    #[test]
    fn report_detail_mask_composes_with_methods_and_operators() {
        const FULL_FROM_UNION: ReportDetailMask = ReportDetailMask::BECAUSE_OF
            .union(ReportDetailMask::WHY_PATH)
            .union(ReportDetailMask::NODE_LABEL)
            .union(ReportDetailMask::CHANGED_OUTPUTS);

        assert_eq!(ReportDetailMask::default(), ReportDetailMask::NONE);
        assert!(ReportDetailMask::NONE.is_empty());
        assert_eq!(FULL_FROM_UNION, ReportDetailMask::FULL);
        assert_eq!(
            ReportDetailMask::BECAUSE_OF
                | ReportDetailMask::WHY_PATH
                | ReportDetailMask::NODE_LABEL
                | ReportDetailMask::CHANGED_OUTPUTS,
            ReportDetailMask::FULL
        );
        assert_eq!(
            ReportDetailMask::FULL & ReportDetailMask::BECAUSE_OF,
            ReportDetailMask::BECAUSE_OF
        );

        let mut mask = ReportDetailMask::BECAUSE_OF;
        mask |= ReportDetailMask::WHY_PATH;
        assert_eq!(
            mask,
            ReportDetailMask::BECAUSE_OF | ReportDetailMask::WHY_PATH
        );
        mask |= ReportDetailMask::NODE_LABEL;
        mask |= ReportDetailMask::CHANGED_OUTPUTS;
        assert_eq!(mask, ReportDetailMask::FULL);
        mask &= ReportDetailMask::WHY_PATH;
        assert_eq!(mask, ReportDetailMask::WHY_PATH);
    }
}

/// Live graph counts and reusable storage capacities. No executor payload bytes are inferred.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GraphStorageStats {
    /// Live computation nodes.
    pub nodes: usize,
    /// Live interned resource keys, including outputs.
    pub resources: usize,
    /// Directed output-to-resource edges, including the union of committed reads and pending
    /// authored wiring. Shared edges are counted once.
    pub dependencies: usize,
    /// Output keys awaiting execution or verification.
    pub pending_outputs: usize,
    /// Allocated node slots, including reusable spare capacity.
    pub node_capacity: usize,
    /// Allocated resource slots, including reusable spare capacity.
    pub resource_capacity: usize,
    /// Allocated dependency-key slots, including reusable ranges. Each edge is stored in
    /// forward and reverse lists. Slots are reused after replacement or removal.
    pub dependency_capacity: usize,
}

/// Pre-run diagnostic describing why a node is currently pending.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct PendingInfo {
    /// Pending output key of the node from which this explanation was traced.
    pub because_of: ResourceKey,
    /// One plausible cause path from the dirty root to [`Self::because_of`] (inclusive).
    pub why_path: Vec<ResourceKey>,
    /// Whether the node is forced to execute rather than eligible for early cutoff.
    ///
    /// A node is forced before its first publication, after rewiring, after direct invalidation
    /// of its outputs, after output eviction, or after a failed execution.
    pub forced: bool,
}

impl PendingInfo {
    /// Returns the root dirty key that started the cause path, if present.
    #[must_use]
    #[inline]
    pub fn root_cause(&self) -> Option<&ResourceKey> {
        self.why_path.first()
    }
}

/// Freshness of a node's graph-owned output cache relative to reported mutations.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NodeStatus {
    /// An owned continuation is held; cached outputs have not been replaced.
    /// Inspect `task_info` for poll counts and abandonment after unwinding.
    Waiting,
    /// Pending work cannot complete yet because at least one upstream prerequisite holds an
    /// active deferred task. Inspect [`ExecutionGraph::node_blockers`](crate::ExecutionGraph::node_blockers)
    /// for the blocking upstream nodes.
    Blocked,
    /// No successful publication yet; the node is awaiting its first execution.
    NeverRun,
    /// A cache exists, but execution or verification is required before using it as current.
    Pending,
    /// The last committed outputs have been verified against reported changes.
    Current,
}
