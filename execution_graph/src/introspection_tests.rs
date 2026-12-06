// Copyright 2026 the Execution Tape Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

extern crate std;

use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::Cell;
use core::task::{Context, Poll};

use crate::{
    ExecutionGraph, Executor, FnExecutor, FnNode, GraphError, NodeAccess, NodeId, NodeOutcome,
    NodeStatus, NodeTask, OutputId, ReportDetailMask, ResourceKey,
};

#[derive(Debug, Clone, PartialEq, Eq)]
struct TaggedNode {
    tag: &'static str,
    delta: i64,
}

#[derive(Debug, Default)]
struct TaggedExecutor {
    cutoff: bool,
}

impl Executor for TaggedExecutor {
    type Value = i64;
    type Node = TaggedNode;
    type Error = &'static str;

    fn execute(
        &mut self,
        node: &mut Self::Node,
        inputs: &[Self::Value],
        outputs: &mut Vec<Self::Value>,
        _access: &mut NodeAccess<'_, Self::Value>,
    ) -> Result<NodeOutcome<Self::Value, Self::Error>, Self::Error> {
        let sum: i64 = inputs.iter().copied().sum();
        outputs.push(sum + node.delta);
        Ok(NodeOutcome::Complete)
    }

    fn values_equal(&self, previous: &Self::Value, next: &Self::Value) -> bool {
        self.cutoff && previous == next
    }
}

#[derive(Debug)]
struct GateTask {
    ready: Rc<Cell<Option<i64>>>,
}

impl NodeTask<i64, &'static str> for GateTask {
    fn poll(
        &mut self,
        _cx: &mut Context<'_>,
        outputs: &mut Vec<i64>,
        _access: &mut NodeAccess<'_, i64>,
    ) -> Poll<Result<(), &'static str>> {
        match self.ready.take() {
            Some(v) => {
                outputs.push(v);
                Poll::Ready(Ok(()))
            }
            None => Poll::Pending,
        }
    }
}

#[test]
fn topology_and_metadata_queries_reflect_live_nodes_and_ports() {
    let mut graph = ExecutionGraph::new(TaggedExecutor::default());
    let a = graph
        .add_node(
            TaggedNode {
                tag: "source",
                delta: 1,
            },
            vec!["x".into(), "y".into()],
            vec!["sum".into()],
        )
        .unwrap();
    let b = graph
        .add_node(
            TaggedNode {
                tag: "sink",
                delta: 2,
            },
            vec!["in".into()],
            vec!["out_a".into(), "out_b".into()],
        )
        .unwrap();

    let mut live: Vec<NodeId> = graph.nodes().collect();
    live.sort_unstable();
    assert_eq!(live, vec![a, b]);

    assert_eq!(
        graph.node_body(a),
        Some(&TaggedNode {
            tag: "source",
            delta: 1,
        })
    );
    assert_eq!(
        graph.node_body(b),
        Some(&TaggedNode {
            tag: "sink",
            delta: 2,
        })
    );
    assert_eq!(graph.node_body(NodeId::new(99)), None);

    assert_eq!(
        graph.node_input_names(a),
        Some(&["x".into(), "y".into()][..])
    );
    assert_eq!(graph.node_output_names(a), Some(&["sum".into()][..]));
    assert_eq!(
        graph.node_output_names(b),
        Some(&["out_a".into(), "out_b".into()][..])
    );
    assert_eq!(graph.node_input_names(NodeId::new(99)), None);
    assert_eq!(graph.node_output_names(NodeId::new(99)), None);

    graph.remove_node(a).unwrap();
    let live_after: Vec<NodeId> = graph.nodes().collect();
    assert_eq!(live_after, vec![b]);
    assert_eq!(graph.node_body(a), None);
    assert_eq!(graph.node_input_names(a), None);
    assert_eq!(graph.node_output_names(a), None);
}

#[test]
fn node_consumers_deduplicates_multi_output_readers_and_validates_ports() {
    let mut graph = ExecutionGraph::new(FnExecutor::<i64, ()>::new());
    let producer = graph
        .add_node(
            FnNode::new(|inputs, outputs, _| {
                outputs.push(inputs[0]);
                outputs.push(inputs[0] * 10);
                Ok(())
            }),
            vec!["x".into()],
            vec!["a".into(), "b".into()],
        )
        .unwrap();
    let multi_out_consumer = graph
        .add_node(
            FnNode::new(|inputs, outputs, _| {
                outputs.push(inputs[0] + 1);
                outputs.push(inputs[0] + 2);
                outputs.push(inputs[0] + 3);
                Ok(())
            }),
            vec!["v".into()],
            vec!["o0".into(), "o1".into(), "o2".into()],
        )
        .unwrap();
    let second_consumer = graph
        .add_node(
            FnNode::new(|inputs, outputs, _| {
                outputs.push(inputs[0] * 2);
                Ok(())
            }),
            vec!["v".into()],
            vec!["o".into()],
        )
        .unwrap();

    graph.set_input_value(producer, "x", 5).unwrap();
    graph
        .connect(producer, "a", multi_out_consumer, "v")
        .unwrap();
    graph.connect(producer, "a", second_consumer, "v").unwrap();

    let consumers_a: Vec<NodeId> = graph
        .node_consumers(producer, OutputId::new(0))
        .unwrap()
        .collect();
    assert_eq!(consumers_a, vec![multi_out_consumer, second_consumer]);

    let consumers_b: Vec<NodeId> = graph
        .node_consumers(producer, OutputId::new(1))
        .unwrap()
        .collect();
    assert!(consumers_b.is_empty(), "output b has no consumers");

    assert!(
        graph.node_consumers(producer, OutputId::new(2)).is_none(),
        "out-of-range output slot should return None"
    );
    assert!(
        graph
            .node_consumers(NodeId::new(99), OutputId::new(0))
            .is_none(),
        "unknown node should return None"
    );

    graph.run_all().unwrap();
    let consumers_after_run: Vec<NodeId> = graph
        .node_consumers(producer, OutputId::new(0))
        .unwrap()
        .collect();
    assert_eq!(
        consumers_after_run,
        vec![multi_out_consumer, second_consumer]
    );

    graph.remove_node(multi_out_consumer).unwrap();
    let consumers_after_remove: Vec<NodeId> = graph
        .node_consumers(producer, OutputId::new(0))
        .unwrap()
        .collect();
    assert_eq!(consumers_after_remove, vec![second_consumer]);
}

#[test]
fn revision_and_freshness_stamps_track_changes_and_cutoff() {
    let mut graph = ExecutionGraph::new(FnExecutor::<i64, ()>::new().with_value_eq(|a, b| a == b));
    let split = graph
        .add_node(
            FnNode::new(|inputs: &[i64], outputs, _| {
                // `clamped` stays constant while `raw` follows input.
                outputs.push(inputs[0].min(10));
                outputs.push(inputs[0]);
                Ok(())
            }),
            vec!["x".into()],
            vec!["clamped".into(), "raw".into()],
        )
        .unwrap();
    let clamped_reader = graph
        .add_node(
            FnNode::new(|inputs, outputs, _| {
                outputs.push(inputs[0] + 1);
                Ok(())
            }),
            vec!["v".into()],
            vec!["out".into()],
        )
        .unwrap();

    graph.set_input_value(split, "x", 15).unwrap();
    graph
        .connect(split, "clamped", clamped_reader, "v")
        .unwrap();

    assert_eq!(graph.revision(), 0);
    assert_eq!(graph.node_verified_at(split), Some(0));
    assert_eq!(graph.output_changed_at(split, OutputId::new(0)), Some(0));
    assert_eq!(graph.output_changed_at(split, OutputId::new(1)), Some(0));
    assert_eq!(graph.node_verified_at(NodeId::new(42)), None);
    assert_eq!(graph.output_changed_at(split, OutputId::new(2)), None);

    graph.run_all().unwrap();
    let rev_after_first = graph.revision();
    assert!(rev_after_first > 0, "first publication advances revision");
    let clamped_changed_first = graph.output_changed_at(split, OutputId::new(0)).unwrap();
    let raw_changed_first = graph.output_changed_at(split, OutputId::new(1)).unwrap();
    let reader_verified_first = graph.node_verified_at(clamped_reader).unwrap();
    let reader_changed_first = graph
        .output_changed_at(clamped_reader, OutputId::new(0))
        .unwrap();
    assert!(clamped_changed_first > 0, "clamped published at rev > 0");
    assert!(raw_changed_first > 0, "raw published at rev > 0");
    assert_eq!(reader_verified_first, rev_after_first);

    // Update input from 15 to 20: `clamped` stays 10, `raw` changes to 20, `clamped_reader` cuts off.
    graph.set_input_value(split, "x", 20).unwrap();
    graph.invalidate_input("x");
    assert!(
        graph.revision() > rev_after_first,
        "invalidating external input advances revision"
    );

    let summary = graph.run_all().unwrap();
    assert_eq!(summary.executed_nodes, 1);
    assert_eq!(summary.cut_off_nodes, 1);

    assert_eq!(
        graph.output_changed_at(split, OutputId::new(0)),
        Some(clamped_changed_first),
        "unchanged output keeps previous changed_at stamp"
    );
    assert!(
        graph.output_changed_at(split, OutputId::new(1)).unwrap() > raw_changed_first,
        "changed output advances changed_at stamp"
    );
    assert!(
        graph.node_verified_at(clamped_reader).unwrap() > reader_verified_first,
        "cut-off node advances verified_at stamp"
    );
    assert_eq!(
        graph.output_changed_at(clamped_reader, OutputId::new(0)),
        Some(reader_changed_first),
        "cut-off node keeps its output changed_at stamp"
    );
}

#[test]
fn explain_pending_reports_pre_run_why_paths_and_forced_flags() {
    let mut graph = ExecutionGraph::new(FnExecutor::<i64, ()>::new());
    let a = graph
        .add_node(
            FnNode::new(|inputs, outputs, _| {
                outputs.push(inputs[0] + 1);
                Ok(())
            }),
            vec!["x".into()],
            vec!["out".into()],
        )
        .unwrap();
    let b = graph
        .add_node(
            FnNode::new(|inputs, outputs, _| {
                outputs.push(inputs[0] * 2);
                Ok(())
            }),
            vec!["v".into()],
            vec!["out".into()],
        )
        .unwrap();

    graph.set_input_value(a, "x", 3).unwrap();
    graph.connect(a, "out", b, "v").unwrap();

    let initial_b = graph
        .explain_pending(b)
        .expect("unrun node should explain why it is pending");
    assert!(initial_b.forced, "never-run node is forced");
    assert_eq!(
        initial_b.because_of,
        ResourceKey::node_output(b, OutputId::new(0))
    );
    assert_eq!(
        initial_b.why_path,
        vec![ResourceKey::node_output(b, OutputId::new(0))]
    );

    graph.run_all().unwrap();
    assert_eq!(graph.explain_pending(a), None);
    assert_eq!(graph.explain_pending(b), None);
    assert_eq!(graph.explain_pending(NodeId::new(99)), None);

    graph.set_input_value(a, "x", 4).unwrap();
    graph.invalidate_input("x");

    let pending_a = graph
        .explain_pending(a)
        .expect("a should be pending after input invalidation");
    assert!(!pending_a.forced, "propagated invalidation is not forced");
    assert_eq!(pending_a.root_cause(), Some(&ResourceKey::input("x")));
    assert_eq!(
        pending_a.why_path,
        vec![
            ResourceKey::input("x"),
            ResourceKey::node_output(a, OutputId::new(0)),
        ]
    );

    let pending_b = graph
        .explain_pending(b)
        .expect("b should be pending transitively");
    assert!(!pending_b.forced, "transitive invalidation is not forced");
    assert_eq!(pending_b.root_cause(), Some(&ResourceKey::input("x")));
    assert_eq!(
        pending_b.why_path,
        vec![
            ResourceKey::input("x"),
            ResourceKey::node_output(a, OutputId::new(0)),
            ResourceKey::node_output(b, OutputId::new(0)),
        ]
    );

    // Direct output invalidation marks the producer forced.
    graph.run_all().unwrap();
    graph.invalidate(ResourceKey::node_output(a, OutputId::new(0)));
    let forced_a = graph.explain_pending(a).unwrap();
    assert!(
        forced_a.forced,
        "direct output invalidation forces producer"
    );
    let propagated_b = graph.explain_pending(b).unwrap();
    assert!(!propagated_b.forced, "consumer remains eligible for cutoff");
    assert_eq!(
        propagated_b.root_cause(),
        Some(&ResourceKey::node_output(a, OutputId::new(0)))
    );
}

#[test]
fn node_blockers_and_blocked_status_track_waiting_upstream_tasks() {
    let gate_a = Rc::new(Cell::new(None));
    let gate_b = Rc::new(Cell::new(None));
    let mut graph = ExecutionGraph::new(FnExecutor::<i64, &'static str>::new());

    let wait_a = graph
        .add_node(
            FnNode::deferred({
                let gate = Rc::clone(&gate_a);
                move |_, _| {
                    Ok(Box::new(GateTask {
                        ready: Rc::clone(&gate),
                    }))
                }
            }),
            vec![],
            vec!["out".into()],
        )
        .unwrap();
    let wait_b = graph
        .add_node(
            FnNode::deferred({
                let gate = Rc::clone(&gate_b);
                move |_, _| {
                    Ok(Box::new(GateTask {
                        ready: Rc::clone(&gate),
                    }))
                }
            }),
            vec![],
            vec!["out".into()],
        )
        .unwrap();
    let join = graph
        .add_node(
            FnNode::new(|inputs, outputs, _| {
                outputs.push(inputs[0] + inputs[1]);
                Ok(())
            }),
            vec!["a".into(), "b".into()],
            vec!["sum".into()],
        )
        .unwrap();
    let downstream = graph
        .add_node(
            FnNode::new(|inputs, outputs, _| {
                outputs.push(inputs[0] * 3);
                Ok(())
            }),
            vec!["sum".into()],
            vec!["scaled".into()],
        )
        .unwrap();
    let independent = graph
        .add_node(
            FnNode::new(|_, outputs, _| {
                outputs.push(99);
                Ok(())
            }),
            vec![],
            vec!["out".into()],
        )
        .unwrap();

    graph.connect(wait_a, "out", join, "a").unwrap();
    graph.connect(wait_b, "out", join, "b").unwrap();
    graph.connect(join, "sum", downstream, "sum").unwrap();

    // Before running, no tasks are active so nothing is blocked yet.
    assert_eq!(graph.node_status(join), Some(NodeStatus::NeverRun));
    assert!(
        graph.node_blockers(join).unwrap().next().is_none(),
        "no blockers before any task is active"
    );
    assert!(
        graph.node_blockers(NodeId::new(999)).is_none(),
        "unknown node returns None"
    );

    let summary = graph.run_all().unwrap();
    assert_eq!(summary.waiting_nodes, 2);
    assert_eq!(summary.blocked_nodes, 2);
    assert_eq!(summary.executed_nodes, 1);

    assert_eq!(graph.node_status(wait_a), Some(NodeStatus::Waiting));
    assert_eq!(graph.node_status(wait_b), Some(NodeStatus::Waiting));
    assert_eq!(graph.node_status(join), Some(NodeStatus::Blocked));
    assert_eq!(graph.node_status(downstream), Some(NodeStatus::Blocked));
    assert_eq!(graph.node_status(independent), Some(NodeStatus::Current));

    assert!(
        graph.node_blockers(wait_a).unwrap().next().is_none(),
        "waiting root has no upstream blockers"
    );
    assert_eq!(
        graph.node_blockers(join).unwrap().collect::<Vec<_>>(),
        vec![wait_a, wait_b]
    );
    assert_eq!(
        graph.node_blockers(downstream).unwrap().collect::<Vec<_>>(),
        vec![wait_a, wait_b]
    );
    assert!(
        graph.node_blockers(independent).unwrap().next().is_none(),
        "current independent node has no blockers"
    );

    // Completing wait_a leaves only wait_b blocking join and downstream.
    gate_a.set(Some(10));
    graph.run_node(wait_a).unwrap();
    assert_eq!(graph.node_status(wait_a), Some(NodeStatus::Current));
    assert_eq!(
        graph.node_blockers(downstream).unwrap().collect::<Vec<_>>(),
        vec![wait_b]
    );
    assert_eq!(graph.node_status(downstream), Some(NodeStatus::Blocked));

    // Rewiring join's `b` input away from wait_b unblocks join and downstream immediately.
    graph.set_input_value(join, "b", 5).unwrap();
    assert_eq!(graph.node_status(join), Some(NodeStatus::NeverRun));
    assert_eq!(graph.node_status(downstream), Some(NodeStatus::NeverRun));
    assert!(
        graph.node_blockers(downstream).unwrap().next().is_none(),
        "rewired graph is no longer blocked by wait_b"
    );

    graph.run_node(downstream).unwrap();
    assert_eq!(graph.node_status(downstream), Some(NodeStatus::Current));
    assert_eq!(
        graph.node_outputs(downstream).unwrap().get("scaled"),
        Some(&45)
    );
    // wait_b is still waiting independently until cancelled or completed.
    assert_eq!(graph.node_status(wait_b), Some(NodeStatus::Waiting));
    graph.cancel_task(wait_b).unwrap();
    assert_eq!(graph.node_status(wait_b), Some(NodeStatus::NeverRun));
}

#[test]
fn run_nodes_demands_union_closure_deduplicates_shared_upstream_and_validates_targets() {
    let mut graph = ExecutionGraph::new(FnExecutor::<i64, ()>::new());
    let shared = graph
        .add_node(
            FnNode::new(|inputs, outputs, _| {
                outputs.push(inputs[0] * 2);
                Ok(())
            }),
            vec!["x".into()],
            vec!["out".into()],
        )
        .unwrap();
    let left = graph
        .add_node(
            FnNode::new(|inputs, outputs, _| {
                outputs.push(inputs[0] + 1);
                Ok(())
            }),
            vec!["v".into()],
            vec!["out".into()],
        )
        .unwrap();
    let right = graph
        .add_node(
            FnNode::new(|inputs, outputs, _| {
                outputs.push(inputs[0] + 2);
                Ok(())
            }),
            vec!["v".into()],
            vec!["out".into()],
        )
        .unwrap();
    let unrelated = graph
        .add_node(
            FnNode::new(|inputs, outputs, _| {
                outputs.push(inputs[0] + 100);
                Ok(())
            }),
            vec!["u".into()],
            vec!["out".into()],
        )
        .unwrap();

    graph.set_node_label(shared, "shared").unwrap();
    graph.set_node_label(left, "left").unwrap();
    graph.set_node_label(right, "right").unwrap();

    graph.set_input_value(shared, "x", 10).unwrap();
    graph.connect(shared, "out", left, "v").unwrap();
    graph.connect(shared, "out", right, "v").unwrap();
    graph.set_input_value(unrelated, "u", 1).unwrap();

    // Empty slice does nothing.
    let empty_summary = graph.run_nodes(&[]).unwrap();
    assert_eq!(empty_summary.executed_nodes, 0);
    assert_eq!(graph.node_run_count(shared), Some(0));

    // Invalid target fails before executing anything.
    assert_eq!(
        graph.run_nodes(&[left, NodeId::new(999)]),
        Err(GraphError::BadNodeId)
    );
    assert_eq!(graph.node_run_count(shared), Some(0));
    assert_eq!(graph.node_run_count(left), Some(0));

    // Running [left, right, left] executes shared once, plus left and right, leaving unrelated untouched.
    let report = graph
        .run_nodes_with_report(&[left, right, left], ReportDetailMask::FULL)
        .unwrap();
    assert_eq!(report.executed.len(), 3);
    assert_eq!(report.executed[0].node, shared);
    assert_eq!(report.executed[0].node_label.as_deref(), Some("shared"));
    assert_eq!(graph.node_run_count(shared), Some(1));
    assert_eq!(graph.node_run_count(left), Some(1));
    assert_eq!(graph.node_run_count(right), Some(1));
    assert_eq!(graph.node_run_count(unrelated), Some(0));
    assert_eq!(graph.node_status(unrelated), Some(NodeStatus::NeverRun));
    assert_eq!(graph.node_outputs(left).unwrap().get("out"), Some(&21));
    assert_eq!(graph.node_outputs(right).unwrap().get("out"), Some(&22));

    // Clean re-query runs nothing.
    let clean = graph.run_nodes(&[left, right]).unwrap();
    assert_eq!(clean.executed_nodes, 0);
    assert_eq!(graph.node_status(unrelated), Some(NodeStatus::NeverRun));

    // Invalidating shared input and demanding only [right] updates shared + right, leaving left pending.
    graph.set_input_value(shared, "x", 20).unwrap();
    graph.invalidate_input("x");
    let partial = graph.run_nodes(&[right]).unwrap();
    assert_eq!(partial.executed_nodes, 2);
    assert_eq!(graph.node_outputs(right).unwrap().get("out"), Some(&42));
    assert_eq!(graph.node_status(left), Some(NodeStatus::Pending));
    assert_eq!(graph.node_status(unrelated), Some(NodeStatus::NeverRun));
}
