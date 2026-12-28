// Copyright 2026 the Execution Tape Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Cooperative debugger control over ordinary VM turns.

use super::{ActivationId, Host, RunStatus, TraceLocation, TrapInfo, Turn};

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
    /// The requested activation was already absent at entry. Nothing ran.
    InactiveActivation,
    /// Normal turn status. [`RunStatus::Suspended`] means the quantum expired.
    Status(RunStatus),
}

impl<H: Host> Turn<'_, H> {
    /// Runs at most `quantum` instructions, stopping at a breakpoint or step boundary.
    ///
    /// Checks `breakpoint` after each instruction, before executing the next one,
    /// including at the end of the quantum. This skips the initial location once
    /// so continuing from a breakpoint makes progress. A match wins over a step.
    /// Use the full unit, function and PC to distinguish installed copies.
    ///
    /// A terminal result, trap or pending request takes precedence. A zero quantum
    /// only observes the current status. For unrestricted runs use [`Self::drive`],
    /// which can process an entire quantum without checking each boundary.
    pub fn drive_until(
        &mut self,
        quantum: u64,
        mode: &StepMode,
        mut breakpoint: impl FnMut(TraceLocation) -> bool,
    ) -> Result<DebugStop, TrapInfo> {
        let status = self.drive(0)?;
        if quantum == 0 || status != RunStatus::Suspended {
            return Ok(DebugStop::Status(status));
        }
        if let StepMode::Over(id) | StepMode::Out(id) = mode
            && self.inspect().index(id).is_none()
        {
            return Ok(DebugStop::InactiveActivation);
        }
        for _ in 0..quantum {
            let status = self.drive(1)?;
            if status != RunStatus::Suspended {
                return Ok(DebugStop::Status(status));
            }
            let view = self.inspect();
            let leaf = view.frames().next().expect("suspended guest frame");
            if breakpoint(leaf.location) {
                return Ok(DebugStop::Breakpoint(leaf.location));
            }
            let reached = match mode {
                StepMode::Continue => false,
                StepMode::Into => true,
                StepMode::Over(id) if leaf.activation == *id => true,
                StepMode::Over(id) | StepMode::Out(id) => view.index(id).is_none(),
            };
            if reached {
                return Ok(DebugStop::Step(leaf.location));
            }
        }
        Ok(DebugStop::Status(RunStatus::Suspended))
    }
}
