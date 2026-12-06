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
    ExecutionGraph, FnExecutor, FnNode, GraphError, InputId, InputSource, NodeAccess, NodeId,
    NodeOutcome, NodeStatus, NodeTask, OutputId, OutputReadError, ResourceKey,
};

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
fn evict_and_recompute_preserves_metadata_and_releases_buffers() {
    let mut graph = ExecutionGraph::new(FnExecutor::<Rc<Vec<u8>>, ()>::new());
    let producer = graph
        .add_node(
            FnNode::new(|inputs: &[Rc<Vec<u8>>], outputs, _| {
                let mut buf = (*inputs[0]).clone();
                buf.push(42);
                outputs.push(Rc::new(buf));
                Ok(())
            }),
            vec!["seed".into()],
            vec!["payload".into()],
        )
        .unwrap();
    let consumer = graph
        .add_node(
            FnNode::new(|inputs: &[Rc<Vec<u8>>], outputs, _| {
                outputs.push(Rc::new(vec![u8::try_from(inputs[0].len()).unwrap()]));
                Ok(())
            }),
            vec!["in".into()],
            vec!["len".into()],
        )
        .unwrap();

    graph.set_node_label(producer, "heavy-producer").unwrap();
    graph
        .set_input_value(producer, "seed", Rc::new(vec![1, 2, 3]))
        .unwrap();
    graph.connect(producer, "payload", consumer, "in").unwrap();

    graph.run_all().unwrap();
    let weak_payload = Rc::downgrade(
        graph
            .node_outputs(producer)
            .unwrap()
            .get("payload")
            .unwrap(),
    );
    assert_eq!(weak_payload.strong_count(), 1);
    let committed_deps: Vec<ResourceKey> = graph
        .node_dependencies(producer)
        .unwrap()
        .cloned()
        .collect();

    let evicted = graph
        .evict_node_outputs(producer)
        .unwrap()
        .expect("populated node should return evicted outputs");
    assert_eq!(
        evicted.get("payload").map(|v| v.as_slice()),
        Some(&[1, 2, 3, 42][..])
    );
    assert_eq!(evicted.values().len(), 1);

    // Graph no longer holds the buffer; dropping the returned NodeOutputs frees it immediately.
    assert!(
        graph.node_outputs(producer).unwrap().is_empty(),
        "cached outputs should be empty after eviction"
    );
    assert_eq!(weak_payload.strong_count(), 1);
    let owned_values = evicted.into_values();
    drop(owned_values);
    assert_eq!(
        weak_payload.strong_count(),
        0,
        "dropping evicted outputs releases the payload buffer"
    );

    // Evicting again is an idempotent no-op returning Ok(None).
    assert!(graph.evict_node_outputs(producer).unwrap().is_none());

    // Bindings, label, declared names, dependencies, and run_count are preserved.
    assert_eq!(graph.node_label(producer), Some("heavy-producer"));
    assert_eq!(
        graph.node_output_names(producer),
        Some(&["payload".into()][..])
    );
    assert_eq!(graph.node_run_count(producer), Some(1));
    assert_eq!(
        graph
            .node_dependencies(producer)
            .unwrap()
            .cloned()
            .collect::<Vec<_>>(),
        committed_deps
    );
    assert!(matches!(
        graph.node_input_source(producer, InputId::new(0)).unwrap(),
        Some(InputSource::External { .. })
    ));

    // Status and pre-run explanation show producer is forced-pending and consumer is pending.
    assert_eq!(graph.node_status(producer), Some(NodeStatus::Pending));
    assert_eq!(graph.node_status(consumer), Some(NodeStatus::Pending));
    assert!(
        graph.explain_pending(producer).unwrap().forced,
        "evicted producer is forced to recompute"
    );
    assert!(
        !graph.explain_pending(consumer).unwrap().forced,
        "downstream consumer remains eligible for cutoff"
    );

    // Downstream demand recomputes producer on demand and populates fresh outputs.
    let summary = graph.run_node(consumer).unwrap();
    assert_eq!(summary.executed_nodes, 2);
    assert_eq!(graph.node_run_count(producer), Some(2));
    assert_eq!(graph.node_status(producer), Some(NodeStatus::Current));
    assert_eq!(graph.node_status(consumer), Some(NodeStatus::Current));
    assert_eq!(
        graph
            .node_outputs(producer)
            .unwrap()
            .get("payload")
            .map(|v| v.as_slice()),
        Some(&[1, 2, 3, 42][..])
    );
    assert_eq!(
        graph
            .node_outputs(consumer)
            .unwrap()
            .get("len")
            .map(|v| v.as_slice()),
        Some(&[4][..])
    );
}

#[test]
fn evict_with_early_cutoff_recomputes_evicted_node_and_cuts_off_unchanged_downstream() {
    let mut graph = ExecutionGraph::new(FnExecutor::<i64, ()>::new().with_value_eq(|a, b| a == b));
    let a = graph
        .add_node(
            FnNode::new(|inputs: &[i64], outputs, _| {
                outputs.push(inputs[0] * 2);
                Ok(())
            }),
            vec!["x".into()],
            vec!["out".into()],
        )
        .unwrap();
    let b = graph
        .add_node(
            FnNode::new(|inputs: &[i64], outputs, _| {
                outputs.push(inputs[0] + 1);
                Ok(())
            }),
            vec!["v".into()],
            vec!["out".into()],
        )
        .unwrap();
    let c = graph
        .add_node(
            FnNode::new(|inputs: &[i64], outputs, _| {
                outputs.push(inputs[0] * 10);
                Ok(())
            }),
            vec!["v".into()],
            vec!["out".into()],
        )
        .unwrap();

    graph.set_input_value(a, "x", 5).unwrap();
    graph.connect(a, "out", b, "v").unwrap();
    graph.connect(b, "out", c, "v").unwrap();

    graph.run_all().unwrap();
    assert_eq!(graph.node_outputs(c).unwrap().get("out"), Some(&110));

    // Evicting `a` discards `a`'s old cache so `a` must recompute and publish as changed,
    // `b` verifies against its retained cache (11 == 11), and `c` is cut off.
    let evicted_a = graph.evict_node_outputs(a).unwrap().unwrap();
    assert_eq!(evicted_a.get("out"), Some(&10));

    let summary = graph.run_node(c).unwrap();
    assert_eq!(summary.executed_nodes, 2);
    assert_eq!(summary.cut_off_nodes, 1);
    assert_eq!(graph.node_run_count(a), Some(2));
    assert_eq!(graph.node_run_count(b), Some(2));
    assert_eq!(graph.node_run_count(c), Some(1));
    assert_eq!(graph.node_status(c), Some(NodeStatus::Current));

    // Evicting middle node `b` leaves `a` untouched (Current) while recomputing `b` and `c`.
    let evicted_b = graph.evict_node_outputs(b).unwrap().unwrap();
    assert_eq!(evicted_b.get("out"), Some(&11));
    assert_eq!(graph.node_status(a), Some(NodeStatus::Current));

    let summary_mid = graph.run_node(c).unwrap();
    assert_eq!(summary_mid.executed_nodes, 2);
    assert_eq!(graph.node_run_count(a), Some(2));
    assert_eq!(graph.node_run_count(b), Some(3));
    assert_eq!(graph.node_run_count(c), Some(2));
}

#[test]
fn evict_while_waiting_is_rejected_without_disturbing_active_task() {
    let gate = Rc::new(Cell::new(Some(10)));
    let mut graph = ExecutionGraph::new(FnExecutor::<i64, &'static str>::new());
    let node = graph
        .add_node(
            FnNode::deferred({
                let gate = Rc::clone(&gate);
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

    // First run completes immediately so the node has a committed cache.
    graph.run_all().unwrap();
    assert_eq!(graph.node_outputs(node).unwrap().get("out"), Some(&10));

    // Invalidate and re-run with gate empty so the node owns an active waiting task.
    graph.invalidate(ResourceKey::node_output(node, OutputId::new(0)));
    let summary = graph.run_all().unwrap();
    assert_eq!(summary.waiting_nodes, 1);
    assert_eq!(graph.node_status(node), Some(NodeStatus::Waiting));

    // Evicting while waiting is rejected cleanly; task and cached output remain intact.
    assert_eq!(
        graph.evict_node_outputs(node).unwrap_err(),
        GraphError::NodeTaskActive { node }
    );
    assert_eq!(graph.node_status(node), Some(NodeStatus::Waiting));
    assert_eq!(graph.node_outputs(node).unwrap().get("out"), Some(&10));

    // After cancelling the active task, eviction succeeds.
    assert!(graph.cancel_task(node).unwrap());
    let evicted = graph.evict_node_outputs(node).unwrap().unwrap();
    assert_eq!(evicted.get("out"), Some(&10));
    assert!(graph.node_outputs(node).unwrap().is_empty());
}

#[test]
fn evict_unrun_and_invalid_nodes_behave_cleanly() {
    let mut graph = ExecutionGraph::new(FnExecutor::<i64, ()>::new());
    let unrun = graph
        .add_node(
            FnNode::new(|_, outputs, _| {
                outputs.push(7);
                Ok(())
            }),
            vec![],
            vec!["out".into()],
        )
        .unwrap();

    assert!(graph.evict_node_outputs(unrun).unwrap().is_none());
    assert_eq!(graph.node_status(unrun), Some(NodeStatus::NeverRun));

    assert_eq!(
        graph.evict_node_outputs(NodeId::new(999)).unwrap_err(),
        GraphError::BadNodeId
    );

    graph.remove_node(unrun).unwrap();
    assert_eq!(
        graph.evict_node_outputs(unrun).unwrap_err(),
        GraphError::BadNodeId
    );
}

#[test]
fn dynamic_reader_recomputes_evicted_producer_on_demand() {
    let mut graph = ExecutionGraph::new(FnExecutor::<i64, OutputReadError>::new());
    let parent = graph
        .add_node(
            FnNode::new(|_, outputs, _| {
                outputs.push(21);
                Ok(())
            }),
            vec![],
            vec!["out".into()],
        )
        .unwrap();
    let child = graph
        .add_node(
            FnNode::restartable(move |_, outputs, access| {
                let Some(v) = access.read_node_output(parent, OutputId::new(0))? else {
                    return Ok(NodeOutcome::Pending);
                };
                outputs.push(v * 2);
                Ok(NodeOutcome::Complete)
            }),
            vec![],
            vec!["out".into()],
        )
        .unwrap();

    graph.run_node(child).unwrap();
    assert_eq!(graph.node_outputs(child).unwrap().get("out"), Some(&42));

    graph.evict_node_outputs(parent).unwrap().unwrap();
    let summary = graph.run_node(child).unwrap();
    assert_eq!(summary.executed_nodes, 2);
    assert_eq!(graph.node_outputs(parent).unwrap().get("out"), Some(&21));
    assert_eq!(graph.node_outputs(child).unwrap().get("out"), Some(&42));
}
