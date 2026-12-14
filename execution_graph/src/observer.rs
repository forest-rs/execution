// Copyright 2026 the Execution Tape Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Streaming execution observation and cooperative stepping.
//!
//! [`GraphObserver`] lets embedders observe node lifecycle transitions and pause cleanly between
//! scheduled nodes (for example, to stay within a frame budget) without adding wall-clock timing
//! or UI dependencies to `execution_graph`. Passing [`NoGraphObserver`] monomorphizes away every
//! callback.

use crate::{GraphError, NodeId};

/// Controls whether a graph run continues to the next scheduled node or pauses cleanly.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum StepControl {
    /// Continue executing scheduled nodes.
    #[default]
    Continue,
    /// Halt the run cleanly before starting the next scheduled node.
    ///
    /// Unexecuted nodes stay pending. If a reader discovered a dynamic dependency,
    /// repeating the query can spend the next step on the producer, even after
    /// querying independent targets. Graph edits and reported host writes discard
    /// outstanding requests so the reader can discover its new dependencies.
    Pause,
}

/// Read-only view of a node publication delivered to [`GraphObserver::on_node_publish`].
///
/// Both `previous` (the values just replaced, when a committed cache existed prior to this
/// publication) and `next` (the newly committed outputs) are visible simultaneously alongside
/// per-output change flags, after the graph commit has completed.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct PublishView<'a, V> {
    /// One-based attempt number of this node that produced the publication.
    pub attempt: u64,
    /// Previously committed output values in declaration order, or `None` on first publication
    /// or after eviction.
    pub previous: Option<&'a [V]>,
    /// Newly validated output values in declaration order.
    pub next: &'a [V],
    /// Per-output change flags in declaration order (`true` when the output was newly published
    /// or differed from `previous` according to [`Executor::values_equal`](crate::Executor::values_equal)).
    pub changed: &'a [bool],
    /// Graph logical revision after publishing this node's outputs.
    pub revision: u64,
}

/// Streaming observer for graph execution events and cooperative stepping.
///
/// All methods have default no-op implementations (with [`Self::should_continue`] returning
/// [`StepControl::Continue`]). Using [`NoGraphObserver`] incurs zero runtime overhead.
pub trait GraphObserver<V, E> {
    /// Called immediately before a node body is executed or its active deferred task is polled.
    ///
    /// Nodes skipped by early cutoff or blocked before execution do not trigger this callback.
    #[inline]
    fn on_node_start(&mut self, node: NodeId, attempt: u64) {
        let _ = (node, attempt);
    }

    /// Called after a node validates and atomically commits its new outputs to the graph;
    /// `view.previous` borrows the just-replaced values for the duration of the callback.
    #[inline]
    fn on_node_publish(&mut self, node: NodeId, view: PublishView<'_, V>) {
        let _ = (node, view);
    }

    /// Called when a scheduled node is skipped by early cutoff.
    #[inline]
    fn on_node_cut_off(&mut self, node: NodeId, revision: u64) {
        let _ = (node, revision);
    }

    /// Called when a node's deferred task remains pending after being polled in this run.
    #[inline]
    fn on_node_waiting(&mut self, node: NodeId, attempt: u64) {
        let _ = (node, attempt);
    }

    /// Called when a node cannot execute because a prerequisite is still waiting or blocked.
    #[inline]
    fn on_node_blocked(&mut self, node: NodeId) {
        let _ = node;
    }

    /// Called when executing or validating `node` fails with `error`.
    #[inline]
    fn on_node_failed(&mut self, node: NodeId, error: &GraphError<E>) {
        let _ = (node, error);
    }

    /// Called before each runnable scheduled node to allow cooperative pausing.
    ///
    /// Returning [`StepControl::Pause`] halts the run cleanly before that node executes; all
    /// remaining work stays pending in the graph for a subsequent run.
    #[inline]
    fn should_continue(&mut self) -> StepControl {
        StepControl::Continue
    }
}

/// Zero-sized no-op [`GraphObserver`] used by unobserved run methods.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoGraphObserver;

impl<V, E> GraphObserver<V, E> for NoGraphObserver {}
