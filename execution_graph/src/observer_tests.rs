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
    ExecutionGraph, FnExecutor, FnNode, GraphError, GraphObserver, NodeAccess, NodeId, NodeStatus,
    NodeTask, PublishView, ReportDetailMask, StepControl, TaskProgress,
};

#[derive(Debug, Clone, PartialEq, Eq)]
enum Event {
    Start(NodeId, u64),
    Publish {
        node: NodeId,
        attempt: u64,
        previous: Option<Vec<i64>>,
        next: Vec<i64>,
        changed: Vec<bool>,
        revision: u64,
    },
    CutOff(NodeId, u64),
    Waiting(NodeId, u64),
    Blocked(NodeId),
    Failed(NodeId),
}

#[derive(Default)]
struct RecordingObserver {
    events: Vec<Event>,
    budget: Option<usize>,
}

impl RecordingObserver {
    fn with_budget(budget: usize) -> Self {
        Self {
            events: Vec::new(),
            budget: Some(budget),
        }
    }
}

impl<E> GraphObserver<i64, E> for RecordingObserver {
    fn on_node_start(&mut self, node: NodeId, attempt: u64) {
        self.events.push(Event::Start(node, attempt));
    }

    fn on_node_publish(&mut self, node: NodeId, view: PublishView<'_, i64>) {
        self.events.push(Event::Publish {
            node,
            attempt: view.attempt,
            previous: view.previous.map(<[i64]>::to_vec),
            next: view.next.to_vec(),
            changed: view.changed.to_vec(),
            revision: view.revision,
        });
    }

    fn on_node_cut_off(&mut self, node: NodeId, revision: u64) {
        self.events.push(Event::CutOff(node, revision));
    }

    fn on_node_waiting(&mut self, node: NodeId, attempt: u64) {
        self.events.push(Event::Waiting(node, attempt));
    }

    fn on_node_blocked(&mut self, node: NodeId) {
        self.events.push(Event::Blocked(node));
    }

    fn on_node_failed(&mut self, node: NodeId, _error: &GraphError<E>) {
        self.events.push(Event::Failed(node));
    }

    fn should_continue(&mut self) -> StepControl {
        match self.budget.as_mut() {
            Some(0) => StepControl::Pause,
            Some(remaining) => {
                *remaining -= 1;
                StepControl::Continue
            }
            None => StepControl::Continue,
        }
    }
}

#[test]
fn publish_view_exposes_previous_next_and_changed_flags_and_report_mask() {
    let mut graph = ExecutionGraph::new(FnExecutor::<i64, ()>::new().with_value_eq(|a, b| a == b));
    let split = graph
        .add_node(
            FnNode::new(|inputs: &[i64], outputs, _| {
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
            FnNode::new(|inputs: &[i64], outputs, _| {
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

    // First run: previous is None, all outputs changed.
    let mut obs = RecordingObserver::default();
    let report = graph
        .run_all_observed_with_report(ReportDetailMask::CHANGED_OUTPUTS, &mut obs)
        .unwrap();
    assert_eq!(report.executed.len(), 2);
    assert_eq!(
        report.executed[0].changed_outputs.as_deref(),
        Some(&[true, true][..])
    );
    assert_eq!(
        report.executed[1].changed_outputs.as_deref(),
        Some(&[true][..])
    );
    assert_eq!(report.executed[0].because_of, None);
    assert_eq!(report.executed[0].why_path, None);

    assert!(matches!(
        &obs.events[..],
        [
            Event::Start(n0, 1),
            Event::Publish {
                node: p0,
                attempt: 1,
                previous: None,
                next,
                changed,
                ..
            },
            Event::Start(n1, 1),
            Event::Publish {
                node: p1,
                attempt: 1,
                previous: None,
                ..
            },
        ] if *n0 == split && *p0 == split && next == &[10, 15] && changed == &[true, true]
            && *n1 == clamped_reader && *p1 == clamped_reader
    ));

    // Second run: clamped stays 10 (changed=false), raw becomes 20 (changed=true), reader cuts off.
    graph.set_input_value(split, "x", 20).unwrap();
    graph.invalidate_input("x");
    obs.events.clear();

    let report2 = graph
        .run_all_observed_with_report(ReportDetailMask::FULL, &mut obs)
        .unwrap();
    assert_eq!(report2.executed.len(), 1);
    assert_eq!(report2.cut_off.len(), 1);
    assert_eq!(
        report2.executed[0].changed_outputs.as_deref(),
        Some(&[false, true][..])
    );
    assert_eq!(report2.cut_off[0].changed_outputs, None);

    let rev = graph.revision();
    assert_eq!(
        obs.events,
        vec![
            Event::Start(split, 2),
            Event::Publish {
                node: split,
                attempt: 2,
                previous: Some(vec![10, 15]),
                next: vec![10, 20],
                changed: vec![false, true],
                revision: rev,
            },
            Event::CutOff(clamped_reader, rev),
        ]
    );

    // After eviction, next publication sees previous == None and all outputs changed.
    graph.evict_node_outputs(split).unwrap().unwrap();
    obs.events.clear();
    graph.run_node_observed(split, &mut obs).unwrap();
    assert!(matches!(
        &obs.events[..],
        [
            Event::Start(n, 3),
            Event::Publish {
                node: p,
                attempt: 3,
                previous: None,
                next,
                changed,
                ..
            },
        ] if *n == split && *p == split && next == &[10, 20] && changed == &[true, true]
    ));
}

#[test]
fn frame_budget_pause_and_resume_completes_chain_incrementally() {
    let mut graph = ExecutionGraph::new(FnExecutor::<i64, ()>::new());
    let mut nodes = Vec::new();
    for i in 0..4 {
        let inputs = if i == 0 {
            vec!["x".into()]
        } else {
            vec!["prev".into()]
        };
        let n = graph
            .add_node(
                FnNode::new(|inputs: &[i64], outputs, _| {
                    outputs.push(inputs[0] + 1);
                    Ok(())
                }),
                inputs,
                vec!["out".into()],
            )
            .unwrap();
        if i == 0 {
            graph.set_input_value(n, "x", 0).unwrap();
        } else {
            graph.connect(nodes[i - 1], "out", n, "prev").unwrap();
        }
        nodes.push(n);
    }

    // Zero budget pauses before executing anything.
    let mut zero = RecordingObserver::with_budget(0);
    let s0 = graph.run_all_observed(&mut zero).unwrap();
    assert!(s0.paused, "zero budget should pause immediately");
    assert_eq!(s0.executed_nodes, 0);
    assert_eq!(s0.remaining_nodes, 4);
    assert!(
        zero.events.is_empty(),
        "no node should start on zero budget"
    );

    // Frame 1: budget of 2 executes n0 and n1, leaving n2 and n3 pending.
    let mut frame1 = RecordingObserver::with_budget(2);
    let dyn_obs: &mut dyn GraphObserver<i64, ()> = &mut frame1;
    let r1 = graph
        .run_nodes_observed_with_report(&[nodes[3]], ReportDetailMask::CHANGED_OUTPUTS, dyn_obs)
        .unwrap();
    assert!(r1.paused, "frame 1 should pause after 2 nodes");
    assert_eq!(r1.executed.len(), 2);
    assert_eq!(r1.remaining_nodes, 2);
    assert_eq!(graph.node_status(nodes[0]), Some(NodeStatus::Current));
    assert_eq!(graph.node_status(nodes[1]), Some(NodeStatus::Current));
    assert_eq!(graph.node_status(nodes[2]), Some(NodeStatus::NeverRun));
    assert_eq!(graph.node_status(nodes[3]), Some(NodeStatus::NeverRun));

    // Frame 2: budget of 2 finishes the remaining 2 nodes without pausing.
    let mut frame2 = RecordingObserver::with_budget(2);
    let s2 = graph.run_nodes_observed(&[nodes[3]], &mut frame2).unwrap();
    assert!(
        !s2.paused,
        "exact remaining budget should finish without pausing"
    );
    assert_eq!(s2.executed_nodes, 2);
    assert_eq!(s2.remaining_nodes, 0);
    assert_eq!(graph.node_outputs(nodes[3]).unwrap().get("out"), Some(&4));
}

#[derive(Debug)]
struct ProgressiveTask {
    stage: Rc<Cell<u64>>,
    total: u64,
    preview: Vec<i64>,
}

impl NodeTask<i64, &'static str> for ProgressiveTask {
    fn poll(
        &mut self,
        _cx: &mut Context<'_>,
        outputs: &mut Vec<i64>,
        _access: &mut NodeAccess<'_, i64>,
    ) -> Poll<Result<(), &'static str>> {
        let stage = self.stage.get();
        if stage >= self.total {
            outputs.push(i64::try_from(stage * 100).unwrap());
            return Poll::Ready(Ok(()));
        }
        self.preview.clear();
        self.preview.push(i64::try_from(stage * 100).unwrap());
        Poll::Pending
    }

    fn description(&self) -> Option<&str> {
        Some("progressive render")
    }

    fn progress(&self) -> Option<TaskProgress> {
        Some(TaskProgress::new(self.stage.get(), Some(self.total)))
    }

    fn provisional_outputs(&self) -> Option<&[i64]> {
        (!self.preview.is_empty()).then_some(self.preview.as_slice())
    }
}

#[test]
fn progressive_task_exposes_progress_provisional_outputs_and_observer_events() {
    let stage = Rc::new(Cell::new(1));
    let mut graph = ExecutionGraph::new(FnExecutor::<i64, &'static str>::new());
    let producer = graph
        .add_node(
            FnNode::deferred({
                let stage = Rc::clone(&stage);
                move |_, _| {
                    Ok(Box::new(ProgressiveTask {
                        stage: Rc::clone(&stage),
                        total: 3,
                        preview: Vec::new(),
                    }))
                }
            }),
            vec![],
            vec!["frame".into()],
        )
        .unwrap();
    let consumer = graph
        .add_node(
            FnNode::new(|inputs: &[i64], outputs, _| {
                outputs.push(inputs[0] + 1);
                Ok(())
            }),
            vec!["in".into()],
            vec!["final".into()],
        )
        .unwrap();
    graph.connect(producer, "frame", consumer, "in").unwrap();

    let mut obs = RecordingObserver::default();
    let s1 = graph.run_all_observed(&mut obs).unwrap();
    assert_eq!(s1.waiting_nodes, 1);
    assert_eq!(s1.blocked_nodes, 1);
    assert_eq!(
        obs.events,
        vec![
            Event::Start(producer, 1),
            Event::Waiting(producer, 1),
            Event::Blocked(consumer),
        ]
    );

    let info1 = graph.task_info(producer).unwrap();
    assert_eq!(info1.progress, Some(TaskProgress::new(1, Some(3))));
    assert_eq!(graph.task_provisional_outputs(producer), Some(&[100][..]));
    assert!(
        graph.node_outputs(producer).unwrap().is_empty(),
        "provisional outputs must not replace committed cache"
    );
    assert_eq!(graph.node_status(consumer), Some(NodeStatus::Blocked));

    // Advance stage to 2/3 and poll again.
    stage.set(2);
    obs.events.clear();
    graph.run_all_observed(&mut obs).unwrap();
    assert_eq!(
        obs.events,
        vec![
            Event::Start(producer, 1),
            Event::Waiting(producer, 1),
            Event::Blocked(consumer),
        ]
    );
    assert_eq!(
        graph.task_info(producer).unwrap().progress,
        Some(TaskProgress::new(2, Some(3)))
    );
    assert_eq!(graph.task_provisional_outputs(producer), Some(&[200][..]));

    // Complete stage 3/3: producer publishes final value and consumer executes.
    stage.set(3);
    obs.events.clear();
    let s3 = graph.run_all_observed(&mut obs).unwrap();
    assert_eq!(s3.executed_nodes, 2);
    assert!(graph.task_info(producer).is_none());
    assert_eq!(graph.task_provisional_outputs(producer), None);
    assert_eq!(
        graph.node_outputs(producer).unwrap().get("frame"),
        Some(&300)
    );
    assert_eq!(
        graph.node_outputs(consumer).unwrap().get("final"),
        Some(&301)
    );
    assert!(matches!(
        &obs.events[..],
        [
            Event::Start(p0, 1),
            Event::Publish {
                node: p1,
                attempt: 1,
                previous: None,
                next: p_next,
                ..
            },
            Event::Start(c0, 1),
            Event::Publish {
                node: c1,
                attempt: 1,
                previous: None,
                next: c_next,
                ..
            },
        ] if *p0 == producer && *p1 == producer && p_next == &[300]
            && *c0 == consumer && *c1 == consumer && c_next == &[301]
    ));
}

#[test]
fn observer_receives_failure() {
    let mut graph = ExecutionGraph::new(FnExecutor::<i64, &'static str>::new());
    let failing = graph
        .add_node(
            FnNode::new(|_, _, _| Err("boom")),
            vec![],
            vec!["out".into()],
        )
        .unwrap();

    let mut obs = RecordingObserver::default();
    let err = graph.run_node_observed(failing, &mut obs).unwrap_err();
    assert_eq!(
        err,
        GraphError::Node {
            node: failing,
            source: "boom",
        }
    );
    assert_eq!(
        obs.events,
        vec![Event::Start(failing, 1), Event::Failed(failing)]
    );
}

#[cfg(panic = "unwind")]
#[test]
fn abandoned_task_hides_progress_and_provisional_outputs() {
    #[derive(Debug)]
    struct PanickingTask {
        preview: [i64; 1],
    }

    impl NodeTask<i64, &'static str> for PanickingTask {
        fn poll(
            &mut self,
            _cx: &mut Context<'_>,
            _outputs: &mut Vec<i64>,
            _access: &mut NodeAccess<'_, i64>,
        ) -> Poll<Result<(), &'static str>> {
            panic!("simulated task unwind");
        }

        fn progress(&self) -> Option<TaskProgress> {
            Some(TaskProgress::new(1, Some(2)))
        }

        fn provisional_outputs(&self) -> Option<&[i64]> {
            Some(&self.preview)
        }
    }

    let mut graph = ExecutionGraph::new(FnExecutor::<i64, &'static str>::new());
    let panicker = graph
        .add_node(
            FnNode::deferred(|_, _| Ok(Box::new(PanickingTask { preview: [77] }))),
            vec![],
            vec!["out".into()],
        )
        .unwrap();

    let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = graph.run_node(panicker);
    }));
    assert!(unwind.is_err(), "panicking task should unwind");

    let info = graph.task_info(panicker).unwrap();
    assert!(info.abandoned, "unwound task must be marked abandoned");
    assert_eq!(
        info.progress, None,
        "abandoned task must not report progress"
    );
    assert_eq!(
        graph.task_provisional_outputs(panicker),
        None,
        "abandoned task must not expose provisional outputs"
    );
}

#[cfg(panic = "unwind")]
#[test]
fn panicking_on_node_publish_commits_sync_outputs_atomically() {
    struct PanicOnPublish(NodeId);

    impl<E> GraphObserver<i64, E> for PanicOnPublish {
        fn on_node_publish(&mut self, node: NodeId, view: PublishView<'_, i64>) {
            if node == self.0 {
                assert_eq!(view.previous, Some(&[10][..]));
                assert_eq!(view.next, &[20]);
                assert_eq!(view.changed, &[true]);
                panic!("observer panic in on_node_publish");
            }
        }
    }

    let mut graph = ExecutionGraph::new(FnExecutor::<i64, ()>::new().with_value_eq(|a, b| a == b));
    let producer = graph
        .add_node(
            FnNode::new(|inputs: &[i64], outputs, _| {
                outputs.push(inputs[0] * 2);
                Ok(())
            }),
            vec!["x".into()],
            vec!["out".into()],
        )
        .unwrap();
    let consumer = graph
        .add_node(
            FnNode::new(|inputs: &[i64], outputs, _| {
                outputs.push(inputs[0] + 1);
                Ok(())
            }),
            vec!["v".into()],
            vec!["out".into()],
        )
        .unwrap();

    graph.set_input_value(producer, "x", 5).unwrap();
    graph.connect(producer, "out", consumer, "v").unwrap();

    // Seed initial committed state: producer = 10, consumer = 11.
    graph.run_all().unwrap();
    assert_eq!(graph.node_outputs(producer).unwrap().get("out"), Some(&10));
    assert_eq!(graph.node_outputs(consumer).unwrap().get("out"), Some(&11));

    // Change input so producer recomputes to 20, but observer panics inside `on_node_publish`.
    graph.set_input_value(producer, "x", 10).unwrap();
    graph.invalidate_input("x");

    let mut panicker = PanicOnPublish(producer);
    let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = graph.run_all_observed(&mut panicker);
    }));
    assert!(unwind.is_err(), "on_node_publish panic should unwind");

    // Producer's new outputs and metadata must already be committed atomically.
    assert_eq!(graph.node_status(producer), Some(NodeStatus::Current));
    assert_eq!(graph.node_outputs(producer).unwrap().get("out"), Some(&20));
    assert_eq!(graph.node_run_count(producer), Some(2));
    assert_eq!(graph.node_verified_at(producer), Some(graph.revision()));
    assert_eq!(graph.node_status(consumer), Some(NodeStatus::Pending));

    // Running consumer must observe the newly committed value (20), never the stale value (10).
    let summary = graph.run_node(consumer).unwrap();
    assert_eq!(summary.executed_nodes, 1);
    assert_eq!(graph.node_status(consumer), Some(NodeStatus::Current));
    assert_eq!(graph.node_outputs(consumer).unwrap().get("out"), Some(&21));
}

#[cfg(panic = "unwind")]
#[test]
fn panicking_on_node_publish_commits_deferred_task_outputs_atomically() {
    use crate::TaskEventKind;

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

    struct PanicOnPublish(NodeId);

    impl<E> GraphObserver<i64, E> for PanicOnPublish {
        fn on_node_publish(&mut self, node: NodeId, view: PublishView<'_, i64>) {
            if node == self.0 {
                assert_eq!(view.previous, Some(&[10][..]));
                assert_eq!(view.next, &[30]);
                assert_eq!(view.changed, &[true]);
                panic!("observer panic on deferred publish");
            }
        }
    }

    let gate = Rc::new(Cell::new(Some(10)));
    let mut graph = ExecutionGraph::new(FnExecutor::<i64, &'static str>::new());
    graph.set_collect_task_events(true);

    let producer = graph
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
    let consumer = graph
        .add_node(
            FnNode::new(|inputs: &[i64], outputs, _| {
                outputs.push(inputs[0] + 5);
                Ok(())
            }),
            vec!["v".into()],
            vec!["out".into()],
        )
        .unwrap();
    graph.connect(producer, "out", consumer, "v").unwrap();

    // First run publishes 10 -> 15.
    graph.run_all().unwrap();
    assert_eq!(graph.node_outputs(consumer).unwrap().get("out"), Some(&15));
    let _ = graph.take_task_events();

    // Invalidate producer and start a waiting deferred task.
    graph.invalidate(crate::ResourceKey::node_output(
        producer,
        crate::OutputId::new(0),
    ));
    let waiting = graph.run_all().unwrap();
    assert_eq!(waiting.waiting_nodes, 1);
    assert_eq!(graph.node_status(producer), Some(NodeStatus::Waiting));

    // Provide the new result and let `on_node_publish` panic during task completion.
    gate.set(Some(30));
    let mut panicker = PanicOnPublish(producer);
    let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = graph.run_all_observed(&mut panicker);
    }));
    assert!(unwind.is_err(), "deferred on_node_publish should unwind");

    // Task must be finalized and the new output committed atomically.
    assert!(
        graph.task_info(producer).is_none(),
        "completed task must not remain active after publish unwind"
    );
    assert_eq!(graph.node_status(producer), Some(NodeStatus::Current));
    assert_eq!(graph.node_outputs(producer).unwrap().get("out"), Some(&30));
    assert_eq!(graph.node_run_count(producer), Some(2));
    assert_eq!(graph.node_verified_at(producer), Some(graph.revision()));
    let events = graph.take_task_events();
    assert!(
        events
            .iter()
            .any(|event| event.id.node == producer && event.kind == TaskEventKind::Published),
        "published task event must be recorded before observer callback"
    );

    // Consumer must observe the newly committed value (30 -> 35), never the stale cache (10).
    let recovery = graph.run_node(consumer).unwrap();
    assert_eq!(recovery.executed_nodes, 1);
    assert_eq!(graph.node_status(consumer), Some(NodeStatus::Current));
    assert_eq!(graph.node_outputs(consumer).unwrap().get("out"), Some(&35));
}

#[cfg(panic = "unwind")]
#[test]
fn panicking_on_node_start_preserves_node_body_for_retry() {
    struct PanicOnStart;

    impl<E> GraphObserver<i64, E> for PanicOnStart {
        fn on_node_start(&mut self, _node: NodeId, _attempt: u64) {
            panic!("observer panic in on_node_start");
        }
    }

    let mut graph = ExecutionGraph::new(FnExecutor::<i64, ()>::new());
    let node = graph
        .add_node(
            FnNode::new(|inputs: &[i64], outputs, _| {
                outputs.push(inputs[0] * 3);
                Ok(())
            }),
            vec!["x".into()],
            vec!["out".into()],
        )
        .unwrap();
    graph.set_input_value(node, "x", 7).unwrap();

    let mut panicker = PanicOnStart;
    let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = graph.run_node_observed(node, &mut panicker);
    }));
    assert!(unwind.is_err(), "on_node_start panic should unwind");

    // Node body must still be present and the node must remain pending/runnable.
    assert!(
        graph.node_body(node).is_some(),
        "node body must not be lost when on_node_start panics"
    );
    assert_eq!(graph.node_status(node), Some(NodeStatus::NeverRun));
    assert_eq!(graph.node_run_count(node), Some(0));

    // Retrying with a healthy observer executes and publishes cleanly.
    let mut obs = RecordingObserver::default();
    let summary = graph.run_node_observed(node, &mut obs).unwrap();
    assert_eq!(summary.executed_nodes, 1);
    assert_eq!(graph.node_status(node), Some(NodeStatus::Current));
    assert_eq!(graph.node_outputs(node).unwrap().get("out"), Some(&21));
    assert_eq!(graph.node_run_count(node), Some(1));
    assert!(matches!(
        &obs.events[..],
        [
            Event::Start(n, 2),
            Event::Publish {
                node: p,
                attempt: 2,
                previous: None,
                next,
                ..
            },
        ] if *n == node && *p == node && next == &[21]
    ));
}
