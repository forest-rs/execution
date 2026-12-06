// Copyright 2026 the Execution Tape Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Internal run-planning model for `execution_graph`.
//!
//! A [`RunPlan`] captures *what* should execute, while execution methods in `graph.rs` decide
//! *how* to execute it. This separation is intended to support future dispatcher/scheduler work
//! without changing public APIs.

use alloc::vec::Vec;
use hashbrown::HashMap;

use crate::access::NodeId;
use crate::report::NodeRunDetail;

/// Scope of scheduled work represented by a [`RunPlan`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum PlanScope {
    /// Plan produced from draining all affected dirty work.
    All,
    /// Plan produced from draining only within the dependency closure of `node`.
    WithinDependenciesOf(NodeId),
    /// Plan produced from draining within the dependency closure of multiple target nodes.
    WithinDependenciesOfMany,
}

/// Optional traced payload attached to a [`RunPlan`].
///
/// Reports occupy storage proportional to scheduled nodes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct RunPlanTrace {
    node_reports: HashMap<NodeId, NodeRunDetail>,
}

impl RunPlanTrace {
    pub(crate) fn from_reports(reports: Vec<NodeRunDetail>) -> Self {
        Self {
            node_reports: reports
                .into_iter()
                .map(|report| (report.node, report))
                .collect(),
        }
    }

    #[cfg(test)]
    pub(crate) fn from_node_reports(reports: Vec<Option<NodeRunDetail>>) -> Self {
        Self::from_reports(reports.into_iter().flatten().collect())
    }

    pub(crate) fn extend(&mut self, other: Self) {
        for (node, report) in other.node_reports {
            self.node_reports.entry(node).or_insert(report);
        }
    }

    /// Removes and returns the report for `node`, if present.
    #[inline]
    pub(crate) fn take_report_for(&mut self, node: NodeId) -> Option<NodeRunDetail> {
        self.node_reports.remove(&node)
    }
}

/// Internal planning artifact for a single graph run.
///
/// The plan records a deterministic node schedule plus optional traced cause metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RunPlan {
    scope: PlanScope,
    nodes: Vec<NodeId>,
    trace: Option<RunPlanTrace>,
    detail: crate::ReportDetailMask,
}

impl RunPlan {
    /// Creates a plan for "all dirty work" scope.
    #[must_use]
    #[inline]
    pub(crate) fn all(nodes: Vec<NodeId>) -> Self {
        Self {
            scope: PlanScope::All,
            nodes,
            trace: None,
            detail: crate::ReportDetailMask::NONE,
        }
    }

    /// Creates a plan for work within the dependency closure of `node`.
    #[must_use]
    #[inline]
    pub(crate) fn within_dependencies_of(node: NodeId, nodes: Vec<NodeId>) -> Self {
        Self {
            scope: PlanScope::WithinDependenciesOf(node),
            nodes,
            trace: None,
            detail: crate::ReportDetailMask::NONE,
        }
    }

    /// Creates a plan for work within the dependency closure of multiple targets.
    #[must_use]
    #[inline]
    pub(crate) fn within_dependencies_of_many(nodes: Vec<NodeId>) -> Self {
        Self {
            scope: PlanScope::WithinDependenciesOfMany,
            nodes,
            trace: None,
            detail: crate::ReportDetailMask::NONE,
        }
    }

    /// Attaches traced payload to the plan.
    #[must_use]
    #[inline]
    pub(crate) fn with_trace(mut self, trace: RunPlanTrace) -> Self {
        self.trace = Some(trace);
        self.detail = crate::ReportDetailMask::BECAUSE_OF
            | crate::ReportDetailMask::WHY_PATH
            | crate::ReportDetailMask::NODE_LABEL;
        self
    }

    pub(crate) fn with_detail(mut self, detail: crate::ReportDetailMask) -> Self {
        self.detail = detail;
        self
    }
    pub(crate) fn detail(&self) -> crate::ReportDetailMask {
        self.detail
    }

    /// Returns the planning scope.
    #[must_use]
    #[inline]
    pub(crate) fn scope(&self) -> PlanScope {
        self.scope
    }

    /// Drains scheduled nodes from the plan.
    #[must_use]
    #[inline]
    pub(crate) fn take_nodes(&mut self) -> Vec<NodeId> {
        core::mem::take(&mut self.nodes)
    }

    /// Drains traced payload from the plan.
    #[must_use]
    #[inline]
    pub(crate) fn take_trace(&mut self) -> Option<RunPlanTrace> {
        self.trace.take()
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::RunPlanTrace;
    use crate::access::{NodeId, ResourceKey};
    use crate::report::NodeRunDetail;

    #[test]
    fn run_plan_trace_take_report_for_is_one_shot_and_bounds_safe() {
        let node = NodeId::new(3);
        let report = NodeRunDetail {
            node,
            node_label: Some("report-node".into()),
            because_of: Some(ResourceKey::node_output(node, crate::OutputId::new(0))),
            why_path: Some(alloc::vec![ResourceKey::input("in")]),
            why_path_traced: Some(true),
            changed_outputs: None,
        };

        let mut trace =
            RunPlanTrace::from_node_reports(alloc::vec![None, None, None, Some(report.clone())]);

        assert_eq!(trace.take_report_for(node), Some(report));
        assert_eq!(trace.take_report_for(node), None);
        assert_eq!(trace.take_report_for(NodeId::new(99)), None);
        assert_eq!(trace.take_report_for(NodeId::new(u64::MAX)), None);
    }
}
