// Copyright 2026 the Execution Tape Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Ownership of compiled code's memory.

use core::mem::ManuallyDrop;

use cranelift_jit::JITModule;

/// A module whose code and data memory is freed when this is dropped.
///
/// Cranelift's own `JITModule` keeps its memory mapped forever when dropped, so that function
/// pointers taken from it stay valid. This takes ownership as soon as the module exists, so a
/// compilation that fails part way frees what it had mapped too. Whoever holds a function
/// pointer from the module must hold this, and stop calling the pointer, before dropping it.
pub(crate) struct CodeMemory(ManuallyDrop<JITModule>);

impl CodeMemory {
    pub(crate) fn new(module: JITModule) -> Self {
        Self(ManuallyDrop::new(module))
    }

    pub(crate) fn module(&mut self) -> &mut JITModule {
        &mut self.0
    }
}

impl Drop for CodeMemory {
    fn drop(&mut self) {
        #[expect(unsafe_code, reason = "freeing code memory")]
        // SAFETY: the module is taken only here. By this type's contract, no code from it is
        // running and no pointer into it is called after this.
        unsafe {
            ManuallyDrop::take(&mut self.0).free_memory();
        }
    }
}

// SAFETY: `JITModule` is `Send` but not `Sync`, because its symbol table is a `RefCell`. A
// shared `&CodeMemory` reaches nothing: the module is private and only `module` (which takes
// `&mut self`) and `drop` touch it. Sharing one across threads therefore shares no state; the
// finished code itself is immutable and Cranelift has made it visible to every core.
#[expect(unsafe_code, reason = "a shared reference reaches nothing")]
unsafe impl Sync for CodeMemory {}
