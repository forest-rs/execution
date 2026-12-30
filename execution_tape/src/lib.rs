// Copyright 2026 the Execution Tape Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

// After you edit the crate's doc comment, regenerate README.md by running:
// cargo rdme --workspace-project=execution_tape --heading-base-level=0

//! Portable, verifiable bytecode container and typed register VM.
//!
//! `execution_tape` is the low-level execution layer for already-lowered programs. It owns the
//! portable program format, verifier, register VM, host-call ABI, aggregate values, tracing hooks,
//! and disassembly tools. It does not own language semantics, graph authoring, or host object
//! lifetimes.
//!
//! The crate is `no_std + alloc` by default. The `std` feature is currently reserved for
//! integrations that need standard-library support.
//!
//! ## Quick Start
//!
//! Build, verify, and run a one-function program:
//!
//! ```rust
//! extern crate alloc;
//!
//! use alloc::vec;
//!
//! use execution_tape::asm::{FunctionSig, ModuleBuilder, Reg};
//! use execution_tape::host::{Host, HostContext, HostError, SigHash, ValueRef};
//! use execution_tape::module::ValueType;
//! use execution_tape::trace::TraceMask;
//! use execution_tape::value::Value;
//! use execution_tape::vm::{Limits, Vm};
//!
//! struct NoHost;
//!
//! impl Host for NoHost {
//!     fn call(
//!         &mut self,
//!         _symbol: &str,
//!         _sig_hash: SigHash,
//!         _args: &[ValueRef<'_>],
//!         _rets: &mut [Value],
//!         _ctx: HostContext<'_, '_>,
//!     ) -> Result<u64, HostError> {
//!         Err(HostError::UnknownSymbol)
//!     }
//! }
//!
//! fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     let mut builder = ModuleBuilder::new();
//!     builder.set_module_name("add_one");
//!     let entry = builder.declare_function(FunctionSig {
//!         arg_types: vec![ValueType::I64],
//!         ret_types: vec![ValueType::I64],
//!     })?;
//!     let mut asm = builder.function_asm(entry)?;
//!     let one = asm.alloc_register(ValueType::I64);
//!     let result = asm.alloc_register(ValueType::I64);
//!     asm.const_i64(one, 1).i64_add(result, Reg(1), one).ret(Reg::EFFECT, &[result]);
//!     builder.define_function(entry, asm)?;
//!     builder.set_function_input_name(entry, 0, "x")?;
//!     builder.set_function_output_name(entry, 0, "y")?;
//!
//!     builder.set_entry(entry)?;
//!     let program = builder.build_verified()?;
//!     let mut vm = Vm::new(NoHost, Limits::default());
//!     let unit = vm.install(program)?;
//!     let entry = vm.units().entry(unit).expect("declared entry");
//!     let out = vm.run(entry, &[Value::I64(41)], TraceMask::NONE, None)?;
//!     assert_eq!(out, vec![Value::I64(42)]);
//!     Ok(())
//! }
//! ```
//!
//! Execution always enters code installed in the VM. [`Vm::install`](vm::Vm::install) gives a
//! verified module a [`UnitId`](value::UnitId) in that VM, and a [`FuncRef`](value::FuncRef)
//! names one function of one unit. Install a program once and run it as often as needed: every
//! install creates a new unit, and the VM retains every installed unit until it is dropped.
//! [`Vm::units`](vm::Vm::units) reports what is installed.
//!
//! For repeated execution, keep a result `Vec`, clear it between runs and call
//! [`Vm::run_into`](vm::Vm::run_into), which appends to it. The VM keeps its own execution state
//! between runs, so nothing else needs to be kept to reuse allocations. Results append in
//! return-signature order; a trap preserves the buffer's original contents. Aggregate results
//! belong to the VM heap and stay valid until an explicit collection.
//!
//! A [`module::Module`] is the portable output of one compilation. A
//! [`verifier::VerifiedModule`] pairs it with prepared code. Each installation
//! gives that code a separate unit identity, link table and local tags. Globals
//! belong to one computation within one unit, even when units share code.
//!
//! ## Loading independent modules
//!
//! 1. For uploaded code, start with [`module::DecodeLimits::bounded`] and
//!    [`verifier::VerifyConfig::bounded`]. Pass them to [`module::Module::decode_with_limits`]
//!    and [`verifier::verify_module_owned`] respectively. Tune logical budgets with
//!    methods such as `with_max_bytes` and `with_max_work`. These presets are opt-in.
//! 2. Use [`verifier::VerifiedModule::interface`] to inspect exports, data, host
//!    operations, tags and guest imports. Debug names can be stripped. Only
//!    [`asm::ModuleBuilder::set_entry`] selects a default entry.
//! 3. Resolve host signatures with [`host_binding::HostFunctions::resolve`]. Bind
//!    callbacks separately. For each guest import, choose an installed function,
//!    for example via [`vm::Units::export`]. Preview the chosen links and targets
//!    with [`vm::Vm::check_guest_imports`] or pass them directly to
//!    [`vm::Vm::install_with_imports`]. Installation runs no code.
//! 4. Run the entry or a selected export. [`vm::Vm::relink`] affects future calls.
//!    Existing frames continue with the code they entered.
//!
//! Run `cargo run -p execution_tape_examples --bin modules` in the workspace to
//! replace a provider between two calls in a single computation.
//!
//! ## Sharing code and binding host operations
//!
//! Declare each operation once as a [`host_binding::HostImport`] constant. Pass it to
//! [`asm::ModuleBuilder::host_import`] in the compiler and [`host_binding::HostFunctions::implement`]
//! in the runtime. The same declaration supplies the symbol and argument and result types.
//!
//! Keep the result of `Arc::new(builder.build_verified()?)` with the entry function ID.
//! Borrow `program.module()` for disassembly and source maps. Bind once with
//! [`functions.bind(&program)`](host_binding::HostFunctions::bind), then create each VM with
//! [`bindings.with_state(state)`](host_binding::HostBindings::with_state). Install
//! `Arc::clone(&program)` once per VM. Bindings identify the original allocation, so a deep
//! clone of the verified module would need its own binding.
//!
//! Run `cargo run -p execution_tape_examples --bin bound_host` to see two VMs reuse the
//! same code and callbacks with independent counters.
//!
//! For runtime declarations, build a [`host_catalog::HostCatalog`] from the advertised
//! [`host_catalog::HostSpec`] overloads. For mixed dispatch, configure the external
//! catalog and callback with [`host_binding::HostFunctions::set_fallback`] before
//! calling `resolve` or `bind`. Native operations own all overloads of their names.
//! To validate separately, pass the resulting [`host_binding::HostFunctions::catalog`]
//! to [`verifier::VerifiedModule::check_host_catalog`]
//! before starting the guest. On failure, inspect `imports` for missing symbols,
//! expected and available signatures and reachable call sites. An unused declaration
//! can still fail validation. The separate `calls` list reports policy rejections
//! for imports that matched.
//!
//! ### Native libraries
//!
//! The VM loads tape bytecode. An embedding application can load a trusted shared library
//! with a C ABI and expose selected functions as host operations. Keep the library and its
//! resolved symbols alive in host state. A Rust [`host_binding::HostCallback`] converts
//! arguments and results between tape values and the library's types.
//!
//! Binding checks the tape import against the registered declaration. The adapter must
//! ensure the native calling convention, signature, buffer lifetimes and ownership agree
//! with the library. Native code runs with the host process's privileges, outside VM fuel
//! and memory limits.
//!
//! ## Hosts that borrow per-call state
//!
//! A host that holds a borrow, such as `&mut Context` for one request, cannot live in a VM that
//! outlasts the borrow. Rather than building a VM and reinstalling for every call, park the VM
//! around a host that owns nothing and use [`Vm::replace_host`](vm::Vm::replace_host) to lend it
//! the borrowing host for one call. The swap moves installed units and retained aggregates
//! without copying or reinstalling them, so a call costs about what it costs on a VM that owns
//! its host; a fresh VM and install per call costs several times more (see the `borrowed_host`
//! wind-tunnel bench).
//!
//! ```rust
//! # use execution_tape::asm::{FunctionSig, ModuleBuilder, Reg};
//! # use execution_tape::host::HostSig;
//! # use execution_tape::module::ValueType;
//! use execution_tape::host::{Host, HostContext, HostError, SigHash, ValueRef};
//! use execution_tape::trace::TraceMask;
//! use execution_tape::value::{FuncRef, Value};
//! use execution_tape::vm::{Limits, TrapInfo, Vm};
//!
//! /// State the embedding owns and lends for one call.
//! struct Request {
//!     events: Vec<i64>,
//! }
//!
//! /// Borrows the request while a call runs.
//! struct Lent<'r>(&'r mut Request);
//!
//! impl Host for Lent<'_> {
//!     fn call(
//!         &mut self,
//!         _symbol: &str,
//!         _sig_hash: SigHash,
//!         args: &[ValueRef<'_>],
//!         _rets: &mut [Value],
//!         _ctx: HostContext<'_, '_>,
//!     ) -> Result<u64, HostError> {
//!         let [ValueRef::I64(event)] = args else {
//!             return Err(HostError::Failed);
//!         };
//!         self.0.events.push(*event);
//!         Ok(0)
//!     }
//! }
//!
//! /// Holds the VM between calls; guest code never runs against it.
//! struct Parked;
//!
//! impl Host for Parked {
//!     fn call(
//!         &mut self,
//!         _symbol: &str,
//!         _sig_hash: SigHash,
//!         _args: &[ValueRef<'_>],
//!         _rets: &mut [Value],
//!         _ctx: HostContext<'_, '_>,
//!     ) -> Result<u64, HostError> {
//!         Err(HostError::UnknownSymbol)
//!     }
//! }
//!
//! /// A program installed once and run for many requests.
//! struct Runner {
//!     vm: Option<Vm<Parked>>,
//!     entry: FuncRef,
//!     out: Vec<Value>,
//! }
//!
//! impl Runner {
//!     fn run(&mut self, request: &mut Request, args: &[Value]) -> Result<(), TrapInfo> {
//!         // A panic mid-run leaves `vm` empty; rebuild the module after one.
//!         let parked = self.vm.take().expect("the module is not running");
//!         let (mut vm, idle) = parked.replace_host(Lent(request));
//!         self.out.clear();
//!         let result = vm.run_into(
//!             self.entry,
//!             args,
//!             &mut self.out,
//!             TraceMask::NONE,
//!             None,
//!             None,
//!         );
//!         self.vm = Some(vm.replace_host(idle).0);
//!         result
//!     }
//! }
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! # let mut builder = ModuleBuilder::new();
//! # let entry = builder.declare_function(FunctionSig {
//! #     arg_types: vec![ValueType::I64],
//! #     ret_types: vec![],
//! # })?;
//! # let emit = builder.host_sig_for("emit", HostSig { args: vec![ValueType::I64], rets: vec![] });
//! # let mut asm = builder.function_asm(entry)?;
//! # asm.host_call_sig_id(Reg::EFFECT, emit, Reg::EFFECT, &[Reg(1)], &[]).ret(Reg::EFFECT, &[]);
//! # builder.define_function(entry, asm)?;
//! # let program = builder.build_verified()?;
//! let mut vm = Vm::new(Parked, Limits::default());
//! let unit = vm.install(program)?;
//! let mut module = Runner {
//!     vm: Some(vm),
//!     entry: FuncRef::new(unit, entry),
//!     out: Vec::new(),
//! };
//! for event in [3, 5] {
//!     let mut request = Request { events: Vec::new() };
//!     module.run(&mut request, &[Value::I64(event)])?;
//!     assert_eq!(request.events, [event]);
//! }
//! # Ok(())
//! # }
//! ```
//!
//! The VM holds no reference to a host between runs, and a turn borrows the VM, so the
//! host can only change between runs. Object handles belong to the hosts: an
//! [`Obj`](value::Obj) that outlives a call, inside a retained aggregate or a value the
//! embedding kept, keeps its bits under the next host. Do not let handles that mean something
//! for one call only outlive it. Recordings treat handles as opaque and replay without a host.
//!
//! ## Nested Guest Contracts
//!
//! `ValueType` remains the storage/ABI kind. Intern shared compositional contracts when guest
//! arguments/results need richer structure, then use the ordinary function builder and VM:
//!
//! ```rust
//! use execution_tape::asm::{FunctionAbi, ModuleBuilder, Reg};
//! use execution_tape::contract::Contract;
//! use execution_tape::module::ValueType;
//! let mut builder = ModuleBuilder::new();
//! let integer = builder.contract(Contract::Kind(ValueType::I64)).unwrap();
//! let inner = builder.contract(Contract::Tuple(&[Some(integer)])).unwrap();
//! let outer = builder.contract(Contract::Tuple(&[Some(inner)])).unwrap();
//! let signature = FunctionAbi { args: vec![], rets: vec![outer.into()] };
//! # let _ = signature;
//! ```
//!
//! Constructors and projections preserve nested facts; direct calls propagate enforced result
//! contracts. Joins retain common structure. Opaque boundary values are checked before callee entry
//! or result installation, using a separate bounded contract-work budget. Contract inspection
//! borrows definitions without expanding shared graphs. `Contract::Function` and `Contract::Closure`
//! describe exact exposed signatures. Their argument/result contract IDs also author indirect calls
//! through `ModuleBuilder::call_sig(FunctionAbi { ... })`. `Kind(Func)` and `Kind(Closure)` remain
//! opaque; exact callable matching implements no variance or subtyping. Closure environment layouts
//! stay hidden from their exposed signature and are checked against the concrete body before use.
//!
//! Run `cargo run -p execution_tape_examples --bin nested_contracts` for a complete example.
//! Run `cargo run -p execution_tape_examples --bin typed_callable` for an indirect nested result.
//!
//! ## Source connections
//!
//! [`source::SourceMap`] owns optional frontend snapshots and exact instruction-to-source ranges.
//! When lowering a function, use [`asm::Asm::source`] to attribute subsequent instructions
//! and [`asm::Asm::clear_source`] for generated code. Collect [`asm::Asm::source_mappings`]
//! with the declared function ID before passing the body to `define_function`.
//!
//! Bind the map to the exact program and use [`source::BoundSources::lookup`] to borrow text
//! and line/byte coordinates. This preserves gaps. If your compiler records only changes
//! of source range, [`source::BoundSources::lookup_at_or_before`] returns the start location
//! and range of the preceding or current mapping in the same function. Structured bounded
//! context and a standalone sidecar codec are available in the same `no_std + alloc` module.
//! Source snapshots are frontend-owned metadata: ordinary verification/execution never retains
//! a map or performs source lookup. Observatory consumes this API for its terminal panels.
//!
//! ## Resource policy
//!
//! Unit/effect registers carry verifier facts without runtime payload storage. Their source
//! declarations and initialization/effect checks still apply. Unit-only moves, constants and
//! selects keep their instruction/fuel and observation boundaries; host/guest arguments and
//! results still require the declared kinds. Inspection counts Unit declarations separately
//! from the bytes occupied by payload-bearing register banks.
//!
//! [`vm::Limits`] separately bounds instruction fuel, call depth, host-call count, contract work,
//! and logical byte/string work. `max_payload_work` defaults to 64 MiB per run: copying operations
//! and owned result/aggregate-field materialization charge bytes before copying, while comparisons
//! and UTF-8 conversion charge their documented input work. Direct host-owned bytes/strings are
//! charged before adoption, after the host has already executed. Borrowed inputs and guest-call
//! transfers cost zero. The counter resets every run; scalar instructions have no payload debit.
//!
//! This is not a heap or process-memory limit. Storage of retained results, aggregate/frame storage,
//! arbitrary host effects/allocations, preparation, recording, and graph imports need their own
//! policies. Guest and `HostContext` tuple/struct/array construction share a separate
//! [`vm::Limits::max_aggregate_work`] budget (1,000,000 by default): one node plus its immediate
//! field count, charged before field allocation or payload copying. Empty nodes cost one;
//! nested handles do not traverse their contents. Staged host fields charge immediate payload
//! bytes before VM adoption, including work later discarded. The counter is shared across calls and
//! resets each run. Exhaustion reports [`vm::Trap::AggregateWorkExceeded`].
//! See [`vm::Limits::max_payload_work`] for exact byte/string charging rules and
//! [`vm::Trap::PayloadWorkExceeded`] for recoverable limit diagnostics.
//!
//! ## Inspecting Verifier Facts
//!
//! `ModuleAnalysis::new(&program, &config)` verifies a borrowed source once. When a prepared
//! program already exists, `ModuleAnalysis::from(&prepared)` reuses its proof. Request one
//! function, then query source PCs without retaining register snapshots at every instruction:
//!
//! ```rust
//! use execution_tape::asm::{Asm, FunctionSig, ModuleBuilder, Reg};
//! use execution_tape::module::ValueType;
//! use execution_tape::verifier::{ModuleAnalysis, ValueFact, VerifyConfig};
//! let mut body = Asm::new();
//! body.set_register_types(vec![ValueType::Unit, ValueType::I64, ValueType::Agg]);
//! body.const_i64(Reg(1), 42).tuple_new(Reg(2), &[Reg(1)]);
//! let pc = body.pc();
//! body.tuple_get(Reg(1), Reg(2), 0).ret(Reg::EFFECT, &[Reg(1)]);
//! let mut builder = ModuleBuilder::new();
//! let entry = builder.push_function_checked(body, FunctionSig {
//!     arg_types: vec![], ret_types: vec![ValueType::I64],
//! }).unwrap();
//! let program = builder.build_checked().unwrap();
//! let proof = ModuleAnalysis::new(&program, &VerifyConfig::default()).unwrap();
//! let mut function = proof.function(entry).unwrap();
//! let facts = function.instruction(pc).unwrap();
//! let aggregate = facts.register(Reg(2)).unwrap();
//! assert_eq!(aggregate.storage_kind, ValueType::Agg);
//! assert!(matches!(aggregate.before, ValueFact::Contract(_)));
//! ```
//!
//! Facts distinguish unreachable code, uninitialized registers, opaque kinds, and nested
//! contracts. IDs belong to the analysis's shared contract table. Origins identify arguments,
//! local defining instructions or incoming block facts. Incoming edges expose simultaneous
//! parameter bindings before their meet; external turn seeds are separate from CFG edges.
//! “After” means local source dataflow: calls assume successful callee return, while branches
//! precede their outgoing edge transfers. These facts are not runtime observations.
//! Ordinary verification, preparation and execution retain none of these facts.
//!
//! ## Core Pieces
//!
//! - `asm`: ergonomic builders for functions, call signatures, constants, host signatures, and
//!   bytecode emission.
//! - `contract`: shared compositional guest value contracts, authoring and borrowed kind views.
//! - `module`: serialized module model, type tables, constants, host signatures, and names.
//! - `verifier`: validation and lowering into an execution-ready `VerifiedModule`.
//! - `vm`: bounded interpreter for verified modules.
//! - `host`: host-call trait, borrowed argument views, aggregate readers, and access recording
//!   hooks.
//! - `trace`: profiling events and opt-in borrowed entry, host outcome and return-candidate
//!   values for recording and diagnostics.
//! - `recording`: owned bounded observations, instruction histories and checked replay.
//! - `disasm`: human-readable disassembly for verified modules.
//! - `math`: the floating-point operations the VM computes, as plain functions native code can
//!   call to get the same bits, including the `f32` and `f64` transcendentals pinned to `libm`.
//!
//! ## The pinned `libm`
//!
//! The math intrinsics are defined as the results of `libm` 0.2.16, so this crate depends on
//! `libm = "=0.2.16"`. Cargo builds one copy of each semver-compatible `libm` (every 0.2.x) per
//! dependency graph, so the pin applies to the whole build: a crate that asks for
//! `libm = "0.2"` gets 0.2.16, and one that requires a later 0.2 release fails to resolve
//! (Cargo reports the conflict with `=0.2.16`) instead of building a second copy. Moving to a
//! newer `libm` waits for an `execution_tape` release that moves the pin, which changes intrinsic
//! results and is called out in the changelog. The shared copy is also why native code calling
//! `libm` directly gets the same bits as a tape program. `math::LIBM_VERSION` names the pinned
//! release, for caches and fingerprints that must change when it does.
//!
//! ## Resumable execution
//!
//! `Vm::start` validates an entry and returns a [`vm::Turn`]: a lease on the VM, driving one
//! computation, that borrows its VM, inputs and optional observers. `Turn::drive` executes a
//! scheduling quantum at complete instruction boundaries. Fuel and data-work budgets accumulate
//! across quanta within a turn; a quantum is separate from these limits. Host calls run
//! synchronously by default. [`vm::Turn::finish`] ends the turn and publishes how it ended:
//!
//! ```
//! use execution_tape::{host::Host, value::{FuncRef, Value},
//!     vm::{RunStatus, TrapInfo, TurnOptions, TurnOutcome, Vm}};
//! fn scheduled<H: Host>(vm: &mut Vm<H>, entry: FuncRef, args: &[Value])
//!     -> Result<Vec<Value>, TrapInfo> {
//!     let mut turn = vm.start(entry, args, TurnOptions::default())?;
//!     while matches!(turn.drive(1024)?, RunStatus::Suspended | RunStatus::Yielded) {
//!         // Return control to the application's scheduler between quanta.
//!     }
//!     match turn.finish() {
//!         Ok(TurnOutcome::Returned(values)) => Ok(values),
//!         Ok(TurnOutcome::Trapped(trap)) => Err(trap),
//!         _ => unreachable!("a computation that stopped suspending returned or trapped"),
//!     }
//! }
//! ```
//!
//! `finish` is the only way to keep what a computation returned. Dropping a turn, even one whose
//! computation returned, discards everything it allocated; an unfinished computation is
//! cancelled. Host effects remain performed. Trace scopes close with `TraceOutcome::Cancelled`;
//! a cancelled recording is incomplete and cannot be replayed as a finished computation.
//! Logical profiling scopes include suspension time. Ordinary `run` and `run_into` remain
//! run-to-completion conveniences and use the unbounded dispatch specialization without
//! scheduling checks.
//!
//! A computation still running or waiting when its turn finishes is saved in the VM, and
//! [`vm::Vm::resume`] continues it in a later turn, with a fresh allowance. A stored task owns its
//! VM and keeps the computation there between polls, each turn borrowing the VM only while it
//! runs. [`vm::Vm::spawn`] saves a computation before it runs and [`vm::Vm::discard`] ends one;
//! [`vm::Limits`] bounds the frames and computations they keep. Shared collectors follow a
//! computation across the turns they are lent to:
//!
//! ```
//! use std::{cell::RefCell, rc::Rc};
//! use execution_tape::{host::Host, recording::Recorder, trace::TraceSink, value::Value,
//!     vm::{ComputationId, RunStatus, TrapInfo, TurnOptions, TurnOutcome, Vm}};
//!
//! /// A guest task: its VM, its saved computation and the evidence it collects.
//! struct Task<H: Host> {
//!     vm: Vm<H>,
//!     computation: ComputationId,
//!     capture: Rc<RefCell<Recorder>>,
//! }
//!
//! impl<H: Host> Task<H> {
//!     /// Runs one quantum; returns the outputs once the computation returns.
//!     fn poll(&mut self) -> Result<Option<Vec<Value>>, TrapInfo> {
//!         let mut capture = Rc::clone(&self.capture);
//!         let options = TurnOptions::default()
//!             .yield_host_calls()
//!             .trace(capture.mask(), &mut capture);
//!         let mut turn = self
//!             .vm
//!             .resume(self.computation, options)
//!             .expect("each poll resumes what the last one saved");
//!         if turn.drive(1024)? == RunStatus::AwaitingHost {
//!             turn.pending_host_call().expect("admitted host call").dispatch()?;
//!         }
//!         match turn.finish() {
//!             Ok(TurnOutcome::Returned(values)) => Ok(Some(values)),
//!             Ok(TurnOutcome::Trapped(trap)) => Err(trap),
//!             // Waiting: it stays in the VM for the next poll.
//!             Ok(TurnOutcome::Saved(id)) => {
//!                 self.computation = id;
//!                 Ok(None)
//!             }
//!             _ => unreachable!("a computation waiting between quanta saves"),
//!         }
//!     }
//! }
//! ```
//!
//! Shared trace/access collectors forward normal callbacks and filtering. Borrow them only
//! between execution calls, releasing all borrows before driving or finishing the turn.
//! Dropping a task drops its VM and the computations saved there; external collector handles
//! can retain the evidence. Raw aggregate/callable result IDs still need that VM/code owner:
//! explicitly snapshot or retain values before dropping it. A task does not make raw handles
//! portable or create a scheduler, worker thread or external effect rollback.
//!
//! ## Structured host results
//!
//! Hosts can use `HostContext::tuple_new`, `struct_new` and `array_new` to construct immutable
//! results while their input payloads borrow the original heap. The context's readers and
//! `retain` understand both domains; `aggregates()` exposes only the original base heap.
//!
//! ```
//! use execution_tape::{host::{HostContext, HostError}, value::Value};
//! fn loaded(mut context: HostContext<'_, '_>, bytes: Vec<u8>) -> Result<Value, HostError> {
//!     let size = bytes.len() as u64;
//!     let root = context.tuple_new(vec![Value::U64(size), Value::Bytes(bytes)])?;
//!     Ok(Value::Agg(root))
//! }
//! ```
//!
//! Successful host completion adopts only staged nodes reachable from raw return slots.
//! Return validation still runs afterward; a raw result is not proof of successful guest
//! installation. Errors and cancellation discard staging. Native effects remain performed.
//! A yielded request that reenters guest code first promotes all previous staging with unchanged
//! handles; unused promoted nodes remain until root commit/rollback, as described below.
//! Handles and nominal IDs belong to this computation and program; these constructors do not
//! make foreign handles portable. Use `retain` for results needed outside the host call.
//! After a turn finishes with returned values, `Vm::snapshot` copies them and what they reach,
//! keeping the VM's existing raw handles valid; `Vm::into_snapshot` consumes a VM instead and
//! moves the graph its values reach without copying payloads. Clone the entry program
//! (`Turn::module`) before finishing to retain the exact code domain for nominal/callable
//! snapshot IDs, even after the original lookup handle has been dropped.
//! Recordings preserve adopted node identities and all successful construction debits, so
//! replay restores rich results without repeating native work or replenishing guest budgets.
//!
//! ## Yielded host requests
//!
//! Opt into `TurnOptions::yield_host_calls()` to receive `RunStatus::AwaitingHost` after
//! a host instruction is admitted. `pending_host_call()` exclusively borrows that turn:
//! query its import, source location, borrowed arguments and aggregate context, then `dispatch`
//! through the existing host or `complete` with return slots and a fuel/error outcome. Stack
//! return arrays and reusable buffers work with the same ABI as `Host::call`.
//!
//! A host can keep imports it would only ever dispatch out of that round trip:
//! `Host::is_synchronous(import)` marks them, and the turn calls them inline through
//! `Host::call`. To return control once per frame, call [`host::HostContext::request_yield`]
//! from the frame operation. A successful return stops the turn at [`vm::RunStatus::Yielded`].
//! Drive again to continue without redispatching the call. Saving the turn after dispatch
//! also satisfies the yield. For registered imports, [`host_binding::HostFunctions::mark_synchronous`]
//! and [`host_binding::HostFunctions::mark_synchronous_by_signature`] select inline overloads.
//!
//! For asynchronous producers, `complete_with` keeps borrowed inputs alive across `await` and
//! tracks cancellation. This example delegates a one-string request to an embedding service:
//!
//! ```no_run
//! extern crate alloc;
//! use alloc::{string::String, vec};
//! use execution_tape::{host::{Host, HostError, ValueRef}, value::Value,
//!     vm::{Turn, TrapInfo}};
//! async fn answer<H: Host>(turn: &mut Turn<'_, H>,
//!     service: impl AsyncFnOnce(&str) -> Result<String, HostError>) -> Result<(), TrapInfo> {
//!     turn.pending_host_call().expect("AwaitingHost")
//!         .complete_with(async move |request| {
//!             let Some(ValueRef::Str(text)) = request.arguments().next() else {
//!                 return Err(HostError::SignatureMismatch);
//!             };
//!             let reply = service(text).await?;
//!             Ok((vec![Value::Str(reply)], 0))
//!         }).await
//! }
//! ```
//!
//! The embedding owns the async executor, message lookup, effects and external object retention.
//! Waiting spends no additional fuel or host-call count; completion validates the raw outcome
//! before continuing and does not execute the next guest instruction. Match every run status in
//! a yielding driver. A polled producer abandoned before completion cannot be
//! redispatched: driving reports `HostCallAbandoned` and recording remains incomplete.
//! Ordinary runs and `Host` implementations keep their existing signatures and behavior.
//!
//! ### Guest callbacks from a pending host request
//!
//! `PendingHostCall::call_guest` enters a function or closure in this computation's original
//! program/heap while retaining the admitted host instruction and its callers. Drive the same
//! turn with `drive`: the callback can yield further host requests, which can reenter
//! guest code in turn. When it returns, `drive` reports `RunStatus::CallbackReturned`: the
//! original request is pending again, with result slots available through
//! `callback_results`/`take_callback_results`. The embedding still chooses and supplies the
//! final host outcome. Callback and host result signatures are independent.
//!
//! ```no_run
//! use execution_tape::{host::Host, value::Value, vm::{Turn, TrapInfo}};
//! fn start_handler<H: Host>(run: &mut Turn<'_, H>, handler: Value,
//!     args: Vec<Value>) -> Result<(), TrapInfo> {
//!     run.pending_host_call().expect("AwaitingHost").call_guest(handler, args)
//! }
//! // Drive and handle nested host requests normally. Once `drive` reports `CallbackReturned`:
//! fn accept_handler<H: Host>(run: &mut Turn<'_, H>) -> Result<(), TrapInfo> {
//!     let mut request = run.pending_host_call().expect("original request restored");
//!     let mut results = request.take_callback_results().expect("handler returned");
//!     request.complete(&mut results, Ok(0)) // this example uses matching host/handler results
//! }
//! ```
//!
//! Active frame identities and source callers survive reentry. Closures use their concrete
//! body/environment contracts. All nested work shares the original hard budgets; each callback
//! spends one fuel unit, and moved immediate payload arguments are charged as host ingress.
//! Previously staged host aggregates are promoted with unchanged handles before reentry, so
//! callbacks and later host construction cannot reuse their staged identities. Even unused
//! promoted nodes remain until root commit/rollback; their existing work stays charged.
//! Aggregate, closure and function handles read from any request of a computation (arguments,
//! callback results and the values they reach) stay valid until the root commits or the
//! computation rolls back, so an embedding can keep them and pass them to later `call_guest` or
//! `complete` calls of the same computation.
//!
//! Invalid callback admission or return traps the whole computation. Dropping its turn cancels every
//! pending level without running guest code. Guest reentry does not capture a native Rust
//! stack or import another program's function, closure or nominal IDs. Synchronous `Host::call`
//! retains its existing interface; reentry uses the explicit yielded-request protocol.
//!
//! `ValueEvent::CallbackEnter`/`CallbackReturn` and ordinary call scopes describe actual guest
//! activity. Callback return is distinct from host completion and root publication. Recording
//! retains embedding callback commands, promoted staging and actual guest returns in observation
//! order. Checked replay runs those guest bodies again and verifies their results. Optional
//! instruction histories link callback attempts to the host instruction that remains pending.
//!
//! ### Exceptions and nonlocal exits
//!
//! Nonlocal control is a typed exception. `throw` raises a program tag with its payload, and a
//! host raises one at its `host_call` with `HostError::throw` (or `PendingHostCall::throw` for a
//! yielded request). Protected regions attach ordered `catch`/`catch_all` clauses to
//! instructions; the innermost catching clause receives the payload in a typed block, and every
//! activation, guest callback and pending host request in between is abandoned. `catch_ref` and
//! `catch_all_ref` also bind the exception as an `Exn` register, which `throw_ref` rethrows with
//! its original tag, payload and throw site, so cleanup is ordinary guest code that rethrows.
//! Traps, limits and cancellation are never caught and run no guest code. An exception nothing
//! catches ends the computation as `Trap::Uncaught` with a detached payload snapshot. Language
//! condition classes, handler selection and restart policy remain above the core VM.
//!
//! ### Stack switching
//!
//! One-shot continuations follow WebAssembly stack switching. `cont.new` wraps a function or
//! closure as an unstarted continuation in a `Cont` register, and `resume` runs it on top of the
//! resuming activation. `suspend` raises a tag to the nearest `on` clause protecting a `resume`
//! that runs it; the handler receives the payload and the suspended activations as a new
//! continuation, which a later `resume` continues with the tag's results. `resume_throw` raises
//! an exception at the suspension point instead, and `cont.bind` binds leading inputs.
//! Continuations are typed by call signatures, checked across units, consumed by use, and live
//! until resumed, released with `cont.drop`, or the computation ends; their frames count against
//! the call-depth limit meanwhile.
//! Generators, coroutines and resumable conditions are guest code on these primitives.
//!
//! A suspension that no `on` clause handles traps with `UnhandledSuspension`, unless the
//! turn opts into `TurnOptions::yield_suspensions()`. Then the embedding is the
//! handler of last resort: `drive` reports `RunStatus::AwaitingHandler`, and
//! `pending_suspension()` borrows the tag and payload. The embedding answers once, by resuming
//! with the tag's results, raising an exception at the `suspend`, or discarding the suspension,
//! which ends the computation with `UnhandledSuspension`. A REPL can answer a condition with a
//! restart this way, as often as the guest signals one:
//!
//! ```no_run
//! use execution_tape::{host::Host, value::Value, vm::{Turn, RunStatus, TrapInfo}};
//! fn drive<H: Host>(run: &mut Turn<'_, H>,
//!     choose: impl Fn(&str) -> Value) -> Result<(), TrapInfo> {
//!     loop {
//!         match run.drive(u64::MAX)? {
//!             RunStatus::Complete => return Ok(()),
//!             RunStatus::AwaitingHandler => {
//!                 let condition = run.pending_suspension().expect("waiting suspension");
//!                 let restart = choose(condition.tag_name());
//!                 condition.resume(vec![restart])?;
//!             }
//!             _ => {}
//!         }
//!     }
//! }
//! ```
//!
//! While it waits, the suspended frames stay inspectable and the embedding can install code or
//! use its host. A suspension inside a guest callback still traps with `SuspensionAcrossHost`.
//! Recordings retain each yielded suspension and its answer, and replay answers it again.
//!
//! ## Owned executable callables
//!
//! [`callable::Callable`] retains an exact prepared module and an optional independent closure
//! environment. Callable entry retains its code and arguments independently of the lookup
//! handle. Retain a closure a turn returned with `Vm::retain_callable`. That returned callable
//! survives its creator's frames and VM:
//!
//! ```no_run
//! use std::sync::Arc;
//! use execution_tape::{callable::Callable, host::Host, value::{FuncId, Value},
//!     verifier::VerifiedModule, vm::{RunStatus, TurnOptions, TurnOutcome, Vm}};
//! fn make_callback<H: Host>(vm: &mut Vm<H>, program: Arc<VerifiedModule>, factory: FuncId,
//!     args: Vec<Value>) -> Result<Callable, Box<dyn std::error::Error>> {
//!     let unit = vm.install(Arc::clone(&program))?;
//!     let factory = Callable::function(program, factory)?;
//!     let mut turn = vm.start(factory.at(unit), args, TurnOptions::default())?;
//!     while matches!(turn.drive(1024)?, RunStatus::Suspended | RunStatus::Yielded) {}
//!     let Ok(TurnOutcome::Returned(values)) = turn.finish() else {
//!         return Err("the factory did not return".into());
//!     };
//!     Ok(vm.retain_callable(&values[0])?)
//! }
//! ```
//!
//! Closure calls import captures transactionally, prepend the hidden environment, and check the
//! concrete body's contracts. Capture copies are admitted against aggregate/payload work limits
//! before allocation. The debit remains in effect across quanta
//! and checked replay. Cancellation/traps discard imports; success retains only returned roots.
//! `Callable::visit_objects` exposes captured object tokens for the host's own collector.
//! Captured environments remain immutable; shared mutable variables can refer to host-owned cells.
//! A callable pins code, without replacing running code or translating IDs across programs.
//!
//! [`callable::CodeSlot`] publishes replaceable bindings with exact exposed-signature checks.
//! `current()` returns an owned `CodeVersion` snapshot. A call started from that snapshot owns
//! its code, so replacement does not borrow or patch an active frame. Unchanged identities are
//! explicit no-ops; rejection retains both code owners and a structured signature difference.
//! Signature comparison is iterative/memoized and preserves module-local nominal identities.
//! The embedding owns class/selector lookup, synchronization, cache invalidation and host objects.
//!
//! ## Units and live replacement
//!
//! Independently compiled programs call each other in one computation through function values.
//! A [`FuncRef`](value::FuncRef) names a unit and a function of its program; `call.indirect` runs
//! the target's own unit, checking its exact contract signature, which every unit of a VM interns
//! the same way. Struct and array types are interned as heap shapes, so values keep their meaning
//! in every unit. Each activation keeps the unit it entered: installing replacement code changes
//! no running or suspended frame, and new calls reach new code only through the function values a
//! language hands out, for example from a host-owned method table, or through links.
//!
//! A link is a call target each unit owns and the embedding repoints. A program declares it with
//! `ModuleBuilder::declare_link(name, target)`, and `call.link` calls whatever the calling
//! unit's link names at that moment: its own `target` until [`Vm::relink`](vm::Vm::relink)
//! points it at a function of any unit with exactly the link's signature. A language that has
//! selected a method statically calls it directly, at about the cost of `call`, and repoints the
//! link when new code replaces the method; callers are not verified again, and activations that
//! already entered the old method keep it. While a computation waits at a host request or a
//! suspension, `relink` on the pending request does the same, so code installed mid-run takes
//! over the links of older units, including ones whose frames are suspended.
//! [`Units::links`](vm::Units::links) shows every unit's current targets.
//!
//! ```no_run
//! use execution_tape::{host::Host, module::LinkId, value::{FuncId, FuncRef, UnitId},
//!     vm::{RelinkError, Vm}};
//! fn take_over<H: Host>(vm: &mut Vm<H>, caller: UnitId, link: LinkId, newer: UnitId,
//!     method: FuncId) -> Result<(), RelinkError> {
//!     vm.relink(caller, link, FuncRef::new(newer, method))?;
//!     Ok(())
//! }
//! ```
//!
//! A method lookup can also answer a host request with a function value:
//!
//! ```no_run
//! use std::sync::Arc;
//! use execution_tape::{host::Host, value::{FuncId, FuncRef, Value}, verifier::VerifiedModule,
//!     vm::Turn};
//! fn answer_with_edit<H: Host>(run: &mut Turn<'_, H>, edited: Arc<VerifiedModule>,
//!     method: FuncId) -> Result<(), Box<dyn std::error::Error>> {
//!     let mut request = run.pending_host_call().expect("a yielded method lookup");
//!     // Frames already running the old method keep it; this lookup answers with the new one.
//!     let unit = request.install(edited)?;
//!     request.complete(&mut [Value::Func(FuncRef::new(unit, method))], Ok(0))?;
//!     Ok(())
//! }
//! ```
//!
//! Exceptions carry a VM `TagRef`. Each install of a program defines fresh tags for the tags it
//! declares, while tags it imports (`ModuleBuilder::import_tag`) bind at install to the tag the
//! embedding defined under that name with `Vm::define_tag`, provided the payloads agree. A
//! `catch tag` clause therefore catches every unit's throw of a tag its program imports, and a
//! tag the program cannot name reaches only `catch_all`.
//!
//! A recording follows execution into every unit. It snapshots the VM's installs and tag
//! definitions at entry and records installs made while the computation is suspended; replay
//! repeats them in a fresh VM and checks that each unit and tag keeps its `UnitId` or `TagRef`.
//!
//! ## Paused frames and host-object roots
//!
//! `Turn::inspect` borrows live state at a safe instruction boundary. Frames have
//! computation-scoped `ActivationId`s that remain stable across turns and reject foreign or
//! retired identities. Waiting callers point at their pending call instruction; their results
//! are not reported before the callee returns. Register queries retain declared kinds and
//! return explicit unavailability when initialization is not established. Source maps resolve
//! the same exact frame locations used by recording and disassembly.
//!
//! To inspect a paused PC or a rejected import site, select its function from the
//! verified module and call [`instruction_at(pc)`](verifier::VerifiedFunction::instruction_at).
//! A valid instruction can have no source span. For source breakpoints, test
//! [`starts_span`](verifier::InstructionInfo::starts_span) at each visited boundary.
//! A jump back to the first instruction of a span hits again even on a self-loop.
//!
//! Verification keeps, per function, which registers are definitely initialized at each block
//! entry and call-like instruction, so inspection never reanalyzes a function. A view maps a
//! function's registers to their banks only when one of its frames is queried.
//! `visit_objects` inventories conservative references in initialized registers, arguments,
//! pending callback results, outputs and all VM aggregate fields, including retained results and temporary nodes.
//! Registers include those of frames held by unresumed continuations, which `frames` does not list, and
//! an exception reference contributes its payload's objects. The
//! embedding collector must add its globals, snapshots and other external roots and trace its
//! own object graph. The VM does not choose collection, identity or relocation policy. Inspection
//! borrows prevent resumption or host mutation while those views are being read.
//!
//! ## Registered roots and explicit collection
//!
//! Runs only append to the aggregate heap and keep what their outputs reach, so a long-lived VM
//! accumulates results nobody needs any more. Register the values worth keeping with
//! [`Vm::root`](vm::Vm::root), which returns a [`RootedValues`](vm::RootedValues) handle, and
//! reclaim everything else with [`Vm::collect`](vm::Vm::collect). Collection never happens
//! implicitly; [`Vm::heap_stats`](vm::Vm::heap_stats) reports growth without walking the heap.
//!
//! Collection moves the aggregates that survive into a fresh handle window, so a raw handle
//! copied out of the VM before it names nothing afterwards: using it fails with
//! `AggError::BadHandle` rather than reading a survivor. Registered values are updated in
//! place; read them back with
//! [`Vm::resolve`](vm::Vm::resolve). Dropping a handle unregisters its values at the next
//! collection, and [`Vm::release`](vm::Vm::release) unregisters them at once.
//!
//! ```rust
//! # use execution_tape::host::{Host, HostContext, HostError, SigHash, ValueRef};
//! use execution_tape::value::Value;
//! use execution_tape::vm::{Limits, Vm};
//! # struct NoHost;
//! # impl Host for NoHost {
//! #     fn call(&mut self, _: &str, _: SigHash, _: &[ValueRef<'_>], _: &mut [Value],
//! #         _: HostContext<'_, '_>) -> Result<u64, HostError> {
//! #         Err(HostError::UnknownSymbol)
//! #     }
//! # }
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let mut vm = Vm::new(NoHost, Limits::default());
//! let heap = vm.aggregates_mut();
//! heap.tuple_new(vec![])?; // Nothing will keep this one.
//! let kept = heap.tuple_new(vec![Value::I64(42)])?;
//! let root = vm.root(vec![Value::Agg(kept)])?;
//!
//! let report = vm.collect()?;
//! assert_eq!((report.aggregates.live, report.aggregates.reclaimed), (1, 1));
//! let [Value::Agg(kept)] = vm.resolve(&root)? else { unreachable!() };
//! assert_eq!(vm.aggregates().tuple_get(*kept, 0)?, Value::I64(42));
//! # Ok(())
//! # }
//! ```
//!
//! A computation can be collected while it waits, between quanta or at a host request or
//! suspension, with [`Turn::collect`](vm::Turn::collect). Its arguments, outputs,
//! callback results and the reference registers of its active and held frames are roots, read
//! where verification establishes they hold values, as inspection reads them. A host request
//! holding aggregates its host built refuses a collection that would move them, since only the
//! host knows those handles; complete the request first. Recordings cannot replay across such a collection and report it
//! as incomplete; collecting between recorded runs is unaffected.
//!
//! ## Design Docs
//!
//! The repository-level design notes live outside the packaged crate:
//!
//! - <https://github.com/forest-rs/execution/blob/main/docs/overview.md>
//! - <https://github.com/forest-rs/execution/blob/main/docs/v1_spec.md>
//!
//! ## Examples
//!
//! Print disassembly for a small branching program:
//!
//! ```sh
//! cargo run -p execution_tape_examples --bin disasm
//! ```

#![no_std]

extern crate alloc;

pub mod aggregates;
pub(crate) mod analysis;
pub(crate) mod arena;
pub mod asm;
pub(crate) mod bytecode;
pub mod callable;
pub mod codec;
pub(crate) mod codec_primitives;
pub mod contract;
mod decimal;
pub mod disasm;
mod float;
pub mod format;
pub mod host;
pub mod host_binding;
pub mod host_catalog;
pub(crate) mod instr_operands;
pub mod kernel;
pub mod math;
pub mod module;
mod num32;
pub mod opcode;
pub mod program_memory;
pub mod recording;
mod register_operands;
pub mod source;
pub mod trace;
pub(crate) mod typed;
mod utf8;
pub mod value;
pub mod verifier;
pub mod vm;
