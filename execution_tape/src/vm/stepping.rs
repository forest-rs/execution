// Copyright 2026 the Execution Tape Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Cooperative debugger control over ordinary VM turns.

use super::{ActivationId, Host, RunStatus, TraceLocation, TrapInfo, Turn};

/// Whether a debugger still needs to see the boundary before executing it.
/// This follows the computation across saves, including after a yielded call.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Boundary {
    #[default]
    Entry,
    Advanced,
    /// An over/out step paused for a request. Delivery can unwind its target
    /// before the debugger runs again. The ordinal belongs to this stack.
    Waiting(u64),
    Checked,
}

/// Motion requested by a debugger. Keep the same mode across bounded slices.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StepMode {
    /// Continue until the predicate matches or the scheduler must regain control.
    Continue,
    /// Stop at the next guest instruction, entering any callee.
    Into,
    /// Stop when this activation is again innermost or leaves the active stack.
    Over(ActivationId),
    /// Stop when this activation leaves the active stack, including a tail replacement,
    /// exception unwind or stack switch.
    Out(ActivationId),
}

/// Why [`Turn::drive_until`] returned. Locations identify the next instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DebugStop {
    /// A breakpoint matched before executing this instruction.
    Breakpoint(TraceLocation),
    /// The requested step reached this instruction.
    Step(TraceLocation),
    /// The activation is absent and no step for it was waiting on a request. Nothing ran.
    InactiveActivation,
    /// Normal turn status. [`RunStatus::Suspended`] means the quantum expired.
    Status(RunStatus),
}

impl<H: Host> Turn<'_, H> {
    /// Runs at most `quantum` instructions, stopping at a breakpoint or step boundary.
    ///
    /// A new turn offers its entry to `breakpoint` before executing anything.
    /// A boundary is offered once, including at the end of a quantum or after a
    /// pending call completes. Continuing from a breakpoint therefore makes
    /// progress, even on a self-loop. A breakpoint wins over a step.
    /// [`RunStatus::Yielded`] ends the current motion. A new step starts at the
    /// instruction after the host call, where a breakpoint can still stop it.
    ///
    /// A zero quantum only observes status. Use [`Self::drive`] to continue
    /// without inspecting each boundary when there are no breakpoints.
    pub fn drive_until(
        &mut self,
        quantum: u64,
        mode: &StepMode,
        breakpoint: impl FnMut(TraceLocation) -> bool,
    ) -> Result<DebugStop, TrapInfo> {
        self.drive_until_matching(quantum, mode, breakpoint, |_| true)
    }

    /// Like [`Self::drive_until`], with an independent predicate for source steps.
    ///
    /// For [`StepMode::Into`] and [`StepMode::Over`], `step_at` can skip unmapped
    /// instructions and locations still on the original source line. Use the
    /// location's unit, function and PC with your frontend's source map. Leaving
    /// the selected activation always completes an over or out step. Breakpoints
    /// still apply inside skipped lines and callees. Retain the same step mode
    /// and source origin across quantum expiry or a pending request.
    pub fn drive_until_matching(
        &mut self,
        quantum: u64,
        mode: &StepMode,
        mut breakpoint: impl FnMut(TraceLocation) -> bool,
        mut step_at: impl FnMut(TraceLocation) -> bool,
    ) -> Result<DebugStop, TrapInfo> {
        let status = self.drive(0)?;
        if quantum == 0 || status != RunStatus::Suspended {
            return Ok(DebugStop::Status(status));
        }
        if self.continuation.stack.control.yield_requested {
            return self.drive(quantum).map(DebugStop::Status);
        }
        if let StepMode::Over(id) | StepMode::Out(id) = mode
            && self.inspect().index(id).is_none()
            && !(self.continuation.stack.control.boundary == Boundary::Waiting(id.ordinal())
                && self.inspect().owns_activation(id))
        {
            return Ok(DebugStop::InactiveActivation);
        }
        let mut remaining = quantum;
        loop {
            let boundary = self.continuation.stack.control.boundary;
            if boundary != Boundary::Checked {
                let leaf = self
                    .inspect()
                    .frames()
                    .next()
                    .expect("suspended guest frame");
                let hit = breakpoint(leaf.location);
                let step = !hit
                    && matches!(boundary, Boundary::Advanced | Boundary::Waiting(_))
                    && match mode {
                        StepMode::Continue => false,
                        StepMode::Into => step_at(leaf.location),
                        StepMode::Over(id) if leaf.activation == *id => step_at(leaf.location),
                        StepMode::Over(id) | StepMode::Out(id) => {
                            self.inspect().index(id).is_none()
                        }
                    };
                self.continuation.stack.control.boundary = Boundary::Checked;
                if hit {
                    return Ok(DebugStop::Breakpoint(leaf.location));
                }
                if step {
                    return Ok(DebugStop::Step(leaf.location));
                }
            }
            if remaining == 0 {
                return Ok(DebugStop::Status(RunStatus::Suspended));
            }
            let status = self.drive(1)?;
            if status != RunStatus::Suspended {
                if matches!(
                    status,
                    RunStatus::AwaitingHost
                        | RunStatus::AwaitingHandler
                        | RunStatus::CallbackReturned
                ) && let StepMode::Over(id) | StepMode::Out(id) = mode
                {
                    self.continuation.stack.control.boundary = Boundary::Waiting(id.ordinal());
                }
                return Ok(DebugStop::Status(status));
            }
            self.continuation.stack.control.boundary = Boundary::Advanced;
            remaining -= 1;
        }
    }
}
