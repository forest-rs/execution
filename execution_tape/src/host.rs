// Copyright 2026 the Execution Tape Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Host ABI for `execution_tape`.
//!
//! The VM delegates effectful operations to an embedder-provided [`Host`].
//! Host calls are identified by a stable symbol string plus a signature hash.

mod results;
pub(crate) use results::HostResults;

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt;

use crate::aggregates::{AggError, AggHeap, ValueSnapshot};
use crate::host_binding::HostImport;
use crate::module::{HostSigId, HostTypeId, Module, ValueType};
use crate::value::AggHandle;
use crate::value::AggType;
use crate::value::Closure;
use crate::value::Decimal;
use crate::value::Obj;
use crate::value::TagRef;
use crate::value::Value;

/// Sink for recording resource accesses during execution.
///
/// `Rc<RefCell<S>>` forwards reads and writes to a shared collector. Drain or inspect it between
/// execution calls, releasing all `RefCell` borrows before executing or retiring a turn.
///
/// This is an optional integration point intended for incremental execution systems (e.g.
/// `execution_graph`). Host calls receive the sink via [`HostContext`]. The VM also reports
/// direct object-field reads and accepted stores through [`ResourceKeyRef::ObjectField`].
///
/// ## Semantics
///
/// An [`AccessSink`] observes a *best-effort* stream of resource accesses during a run:
/// - [`AccessSink::read`] records a dependency (“this call’s result depended on that resource”).
/// - [`AccessSink::write`] records an invalidation source (“this call mutated that resource”).
///
/// Incremental executors use these events to decide what to re-run after external state changes:
/// a run that previously *read* a given key should be considered potentially stale after some run
/// *writes* the same key.
///
/// The core soundness contract is:
/// - If a host call’s output depends on some external state, it should record a `read(...)` for a
///   key that will also be used for future `write(...)` events when that external state changes.
///
/// If you record too few reads/writes, incremental execution may incorrectly reuse stale results
/// (unsound). If you record extra reads/writes, incremental execution may re-run more than
/// necessary (conservative but correct).
///
/// ## Choosing keys
///
/// [`ResourceKeyRef`] is intentionally small and allocation-free. If your sink needs ownership,
/// clone strings or intern structured keys on the sink side.
///
/// Good keys are:
/// - stable across program rebuilds that don’t change the underlying resource identity
/// - collision-resistant (especially for `u64`-based keys)
/// - scoped to a well-defined namespace so unrelated resources don’t alias
///
/// Avoid keys derived from VM register numbers, argument indices, or other incidental details:
/// those identities tend to shift as code changes, which makes caching/debugging brittle.
///
/// ## Example: recording host reads/writes
///
/// This example records a host call's external reads/writes without using `execution_graph` yet.
///
/// ```
/// extern crate alloc;
///
/// use alloc::collections::BTreeMap;
/// use alloc::vec;
/// use alloc::vec::Vec;
///
/// use execution_tape::asm::{Asm, FunctionSig, ModuleBuilder, Reg};
/// use execution_tape::host::{
///     sig_hash, AccessSink, Host, HostContext, HostError, HostSig, ResourceKeyRef, SigHash,
///     ValueRef,
/// };
/// use execution_tape::module::ValueType;
/// use execution_tape::trace::TraceMask;
/// use execution_tape::value::{FuncId, FuncRef, Value};
/// use execution_tape::vm::{Limits, Vm};
///
/// #[derive(Debug, Default)]
/// struct RecordingAccessSink {
///     reads: Vec<(SigHash, u64)>,
///     writes: Vec<(SigHash, u64)>,
/// }
///
/// impl AccessSink for RecordingAccessSink {
///     fn read(&mut self, key: ResourceKeyRef<'_>) {
///         if let ResourceKeyRef::HostState { op, key } = key {
///             self.reads.push((op, key));
///         }
///     }
///
///     fn write(&mut self, key: ResourceKeyRef<'_>) {
///         if let ResourceKeyRef::HostState { op, key } = key {
///             self.writes.push((op, key));
///         }
///     }
/// }
///
/// struct KvHost {
///     kv: BTreeMap<u64, i64>,
///     get_sig: SigHash,
///     set_sig: SigHash,
/// }
///
/// impl Host for KvHost {
///     fn call(
///         &mut self,
///         symbol: &str,
///         sig_hash: SigHash,
///         args: &[ValueRef<'_>],
///         rets: &mut [Value],
///         mut ctx: HostContext<'_, '_>,
///     ) -> Result<u64, HostError> {
///         match symbol {
///             "kv.get" => {
///                 if sig_hash != self.get_sig {
///                     return Err(HostError::SignatureMismatch);
///                 }
///                 let [ValueRef::U64(key)] = args else {
///                     return Err(HostError::Failed);
///                 };
///                 ctx.record_read(ResourceKeyRef::HostState {
///                     op: sig_hash,
///                     key: *key,
///                 });
///                 let v = *self.kv.get(key).unwrap_or(&0);
///                 rets[0] = Value::I64(v);
///                 Ok(0)
///             }
///             "kv.set" => {
///                 if sig_hash != self.set_sig {
///                     return Err(HostError::SignatureMismatch);
///                 }
///                 let [ValueRef::U64(key), ValueRef::I64(value)] = args else {
///                     return Err(HostError::Failed);
///                 };
///                 // Use the same `(op, key)` namespace as `kv.get` so this write invalidates
///                 // prior reads of the key.
///                 ctx.record_write(ResourceKeyRef::HostState {
///                     op: self.get_sig,
///                     key: *key,
///                 });
///                 self.kv.insert(*key, *value);
///                 rets[0] = Value::Unit;
///                 Ok(0)
///             }
///             _ => Err(HostError::UnknownSymbol),
///         }
///     }
/// }
///
/// // Module: v = kv.get(42); kv.set(42, v + 1); return v + 1
/// let get_sig = HostSig {
///     args: vec![ValueType::U64],
///     rets: vec![ValueType::I64],
/// };
/// let set_sig = HostSig {
///     args: vec![ValueType::U64, ValueType::I64],
///     rets: vec![ValueType::Unit],
/// };
/// let get_hash = sig_hash(&get_sig);
/// let set_hash = sig_hash(&set_sig);
///
/// let mut pb = ModuleBuilder::new();
/// let get_host = pb.host_sig_for("kv.get", get_sig);
/// let set_host = pb.host_sig_for("kv.set", set_sig);
///
/// let mut a = Asm::new();
/// a.set_register_types(vec![
///     ValueType::Unit, ValueType::U64, ValueType::I64,
///     ValueType::I64, ValueType::I64, ValueType::Unit,
/// ]);
/// a.const_u64(Reg(1), 42); // r1 = 42
/// a.host_call(Reg::EFFECT, get_host, Reg::EFFECT, &[Reg(1)], &[Reg(2)]); // r2 = kv.get(r1)
/// a.const_i64(Reg(3), 1); // r3 = 1
/// a.i64_add(Reg(4), Reg(2), Reg(3)); // r4 = r2 + r3
/// a.host_call(Reg::EFFECT, set_host, Reg::EFFECT, &[Reg(1), Reg(4)], &[Reg(5)]); // r5 = kv.set(r1, r4)
/// a.ret(Reg::EFFECT, &[Reg(4)]); // return r4
///
/// pb.push_function_checked(
///     a,
///     FunctionSig {
///         arg_types: vec![],
///         ret_types: vec![ValueType::I64],
///     },
/// )?;
/// let program = pb.build_verified()?;
///
/// let mut kv = BTreeMap::new();
/// kv.insert(42, 7);
/// let host = KvHost {
///     kv,
///     get_sig: get_hash,
///     set_sig: set_hash,
/// };
///
/// let mut vm = Vm::new(host, Limits::default());
/// let mut access = RecordingAccessSink::default();
///
/// let unit = vm.install(program).unwrap();
/// let mut out = Vec::new();
/// vm.run_into(
///     FuncRef::new(unit, FuncId(0)),
///     &[],
///     &mut out,
///     TraceMask::NONE,
///     None,
///     Some(&mut access),
/// )
/// .unwrap();
///
/// assert_eq!(out, vec![Value::I64(8)]);
/// assert_eq!(access.reads.len(), 1);
/// assert_eq!(access.writes.len(), 1);
/// # Ok::<(), execution_tape::asm::BuildError>(())
/// ```
pub trait AccessSink {
    /// Records a read of `key` (a dependency edge).
    fn read(&mut self, key: ResourceKeyRef<'_>);
    /// Records a write of `key` (an invalidation source).
    fn write(&mut self, key: ResourceKeyRef<'_>);
}

// Shared collectors can be owned by a turn and drained between graph task polls.
impl<S: AccessSink + ?Sized> AccessSink for alloc::rc::Rc<core::cell::RefCell<S>> {
    fn read(&mut self, key: ResourceKeyRef<'_>) {
        self.as_ref().borrow_mut().read(key);
    }
    fn write(&mut self, key: ResourceKeyRef<'_>) {
        self.as_ref().borrow_mut().write(key);
    }
}

/// Read-only VM context available during one host call.
///
/// A host context gives embedders access to VM-owned immutable data that cannot be represented by
/// [`ValueRef`] alone. In particular, aggregate arguments are passed as [`AggHandle`]s in
/// [`ValueRef::Agg`]; use [`Self::tuple_get`], [`Self::struct_get`], or [`Self::array_get`] to
/// read aggregate contents.
///
/// The context also carries the optional incremental-execution access sink for hosts whose results
/// depend on external state.
pub struct HostContext<'vm, 'access> {
    unit: &'vm crate::vm::Unit,
    program: &'vm Module,
    host_sig_id: HostSigId,
    aggregates: &'vm AggHeap,
    results: &'access mut HostResults,
    yield_requested: &'access mut bool,
    access: Option<&'access mut dyn AccessSink>,
}

impl fmt::Debug for HostContext<'_, '_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostContext")
            .field("module_name", &self.program.name())
            .field("host_sig_id", &self.host_sig_id)
            .field("aggregate_count", &self.aggregates.len_u32())
            .field("construction_work", &self.results.work)
            .field("has_access", &self.access.is_some())
            .finish()
    }
}

impl<'vm, 'access> HostContext<'vm, 'access> {
    /// Creates a host context for one VM host call.
    pub(crate) fn new(
        unit: &'vm crate::vm::Unit,
        host_sig_id: HostSigId,
        aggregates: &'vm AggHeap,
        results: &'access mut HostResults,
        yield_requested: &'access mut bool,
        access: Option<&'access mut dyn AccessSink>,
    ) -> Self {
        Self {
            unit,
            program: unit.program.module(),
            host_sig_id,
            aggregates,
            results,
            yield_requested,
            access,
        }
    }

    /// Ask a resumable turn to return [`crate::vm::RunStatus::Yielded`] after
    /// this call succeeds and its results are admitted. The next instruction
    /// stays pending. Repeated requests on one call coalesce. A trap or throw
    /// takes precedence. Run-to-completion APIs such as [`crate::vm::Vm::run`]
    /// ignore scheduling requests.
    ///
    /// On a pending host call, the request follows that call across guest
    /// callbacks and saves until it completes. After successful completion,
    /// the next positive drive reports the yield without spending another
    /// instruction. Saving with [`crate::vm::Turn::finish`] after completion
    /// satisfies the request instead.
    pub fn request_yield(&mut self) {
        *self.yield_requested = true;
    }

    /// Retains borrowed values in an owned snapshot for use after this host call.
    ///
    /// Aggregate and closure-environment handles in call arguments are borrowed. The snapshot
    /// copies only their reachable graph, independently of the VM's run-local storage. Read it
    /// through [`ValueSnapshot::aggregates`], or import it into a destination heap before using
    /// its aggregate roots in another run. Host objects and function IDs retain their own domains.
    pub fn retain(&self, values: &[ValueRef<'_>]) -> Result<ValueSnapshot, AggError> {
        let values = values.iter().copied().map(ValueRef::to_value).collect();
        match &self.results.delta {
            Some(delta) => delta.snapshot(self.aggregates, values),
            None => self.aggregates.snapshot_owned(values),
        }
    }

    /// Returns the verified module being executed.
    #[must_use]
    pub fn module(&self) -> &Module {
        self.program
    }

    /// The VM tag the calling program's `tag` is bound to, for [`HostError::throw`].
    ///
    /// `None` if the program declares no such tag.
    #[must_use]
    pub fn tag(&self, tag: crate::module::TagId) -> Option<TagRef> {
        self.unit.tag(tag)
    }

    /// Returns the declared host import being called in [`Self::module`].
    ///
    /// The ID is local to that program. It allows a prepared host adapter to dispatch through
    /// an indexed binding table after checking program identity.
    #[must_use]
    pub fn host_sig_id(&self) -> HostSigId {
        self.host_sig_id
    }

    /// Returns the import in `surface` being called, with the same symbol and complete signature
    /// as [`Self::module`] declares for [`Self::host_sig_id`].
    ///
    /// A host that dispatches with `match` matches the result against the `const`s `surface` is
    /// built from, as patterns, so the symbols are written once, in the [`HostImport`]s.
    /// [`crate::verifier::VerifiedModule::check_host_calls`] checks a program against the same
    /// `surface` before it runs.
    ///
    /// The first call of an import from an installed unit scans `surface` in order, comparing
    /// each entry's symbol and signature with the call's, and the unit remembers where it found
    /// it. Later calls confirm that entry with an index and a pointer comparison, so their cost
    /// does not depend on the size of `surface`. Passing a surface that holds the import
    /// elsewhere scans again; one that does not hold it is scanned on every call.
    ///
    /// ```
    /// use execution_tape::asm::{FunctionSig, ModuleBuilder, Reg};
    /// use execution_tape::host::{Host, HostContext, HostError, SigHash, ValueRef};
    /// use execution_tape::host_binding::HostImport;
    /// use execution_tape::module::ValueType::{I64, Str};
    /// use execution_tape::trace::TraceMask;
    /// use execution_tape::value::{FuncRef, Value};
    /// use execution_tape::vm::{Limits, Vm};
    ///
    /// const ADD: HostImport = HostImport::new("counter.add", &[I64], &[I64]);
    /// const LOG: HostImport = HostImport::new("counter.log", &[Str], &[]);
    /// const SURFACE: [HostImport; 2] = [ADD, LOG];
    ///
    /// #[derive(Default)]
    /// struct Counter {
    ///     total: i64,
    ///     log: Vec<String>,
    /// }
    /// impl Host for Counter {
    ///     fn call(
    ///         &mut self,
    ///         _: &str,
    ///         _: SigHash,
    ///         args: &[ValueRef<'_>],
    ///         rets: &mut [Value],
    ///         ctx: HostContext<'_, '_>,
    ///     ) -> Result<u64, HostError> {
    ///         match (ctx.import_in(&SURFACE), args) {
    ///             (Some(ADD), [ValueRef::I64(n)]) => {
    ///                 self.total += n;
    ///                 rets[0] = Value::I64(self.total);
    ///             }
    ///             (Some(LOG), [ValueRef::Str(line)]) => self.log.push((*line).into()),
    ///             _ => return Err(HostError::UnknownSymbol),
    ///         }
    ///         Ok(0)
    ///     }
    /// }
    ///
    /// let mut pb = ModuleBuilder::new();
    /// let [add, log] = SURFACE.map(|import| pb.host_import(import));
    /// let entry = pb.declare_function(FunctionSig { arg_types: vec![I64], ret_types: vec![I64] })?;
    /// let n = pb.argument(entry, 0)?;
    /// let mut body = pb.function_asm(entry)?;
    /// let [] = pb.emit_call_with(&mut body, log, ("adding",))?;
    /// let [total] = pb.emit_call_with(&mut body, add, (n,))?;
    /// body.ret(Reg::EFFECT, &[total]);
    /// pb.define_function(entry, body)?;
    /// let program = pb.build_verified()?;
    /// program.check_host_calls(&SURFACE, |_| Ok::<(), &str>(()))?;
    ///
    /// let mut vm = Vm::new(Counter::default(), Limits::default());
    /// let unit = vm.install(program)?;
    /// let out = vm.run(FuncRef::new(unit, entry), &[Value::I64(5)], TraceMask::NONE, None)?;
    /// assert_eq!(out, [Value::I64(5)]);
    /// assert_eq!(vm.host().log, ["adding"]);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    #[must_use]
    pub fn import_in(&self, surface: &[HostImport]) -> Option<HostImport> {
        match self.unit.import_hint(self.host_sig_id) {
            Some(hint) => hint.resolve(surface, self.program, self.host_sig_id),
            None => HostImport::find(surface, self.program, self.host_sig_id),
        }
    }

    /// Returns the VM aggregate heap for reading aggregate argument contents.
    ///
    /// This base heap excludes staged host results. Use the context's aggregate accessors
    /// to read both arguments and newly constructed results. Borrowed aggregates stay immutable.
    #[must_use]
    pub fn aggregates(&self) -> &AggHeap {
        self.aggregates
    }

    /// Returns the kind and shape metadata for an aggregate.
    pub fn agg_type(&self, handle: AggHandle) -> Result<AggType, AggError> {
        let (heap, handle) = self.resolve(handle);
        heap.agg_type(handle)
    }

    /// Returns tuple element `index`.
    pub fn tuple_get(&self, tuple: AggHandle, index: usize) -> Result<Value, AggError> {
        let (heap, handle) = self.resolve(tuple);
        heap.tuple_get(handle, index)
    }

    /// Returns tuple element `index` as a borrowed VM value.
    pub fn tuple_get_ref(&self, tuple: AggHandle, index: usize) -> Result<ValueRef<'_>, AggError> {
        let (heap, handle) = self.resolve(tuple);
        heap.tuple_get_ref(handle, index).map(ValueRef::from_value)
    }

    /// Returns tuple length.
    pub fn tuple_len(&self, tuple: AggHandle) -> Result<usize, AggError> {
        let (heap, handle) = self.resolve(tuple);
        heap.tuple_len(handle)
    }

    /// Returns struct field `field_index`.
    pub fn struct_get(&self, st: AggHandle, field_index: usize) -> Result<Value, AggError> {
        let (heap, handle) = self.resolve(st);
        heap.struct_get(handle, field_index)
    }

    /// Returns struct field `field_index` as a borrowed VM value.
    pub fn struct_get_ref(
        &self,
        st: AggHandle,
        field_index: usize,
    ) -> Result<ValueRef<'_>, AggError> {
        let (heap, handle) = self.resolve(st);
        heap.struct_get_ref(handle, field_index)
            .map(ValueRef::from_value)
    }

    /// Returns struct field count.
    pub fn struct_field_count(&self, st: AggHandle) -> Result<usize, AggError> {
        let (heap, handle) = self.resolve(st);
        heap.struct_field_count(handle)
    }

    /// Returns array element `index`.
    pub fn array_get(&self, arr: AggHandle, index: usize) -> Result<Value, AggError> {
        let (heap, handle) = self.resolve(arr);
        heap.array_get(handle, index)
    }

    /// Returns array element `index` as a borrowed VM value.
    pub fn array_get_ref(&self, arr: AggHandle, index: usize) -> Result<ValueRef<'_>, AggError> {
        let (heap, handle) = self.resolve(arr);
        heap.array_get_ref(handle, index).map(ValueRef::from_value)
    }

    /// Returns array length.
    pub fn array_len(&self, arr: AggHandle) -> Result<usize, AggError> {
        let (heap, handle) = self.resolve(arr);
        heap.array_len(handle)
    }

    /// Returns the access sink, when the caller is collecting incremental-execution accesses.
    pub fn access(&mut self) -> Option<&mut (dyn AccessSink + '_)> {
        self.access
            .as_mut()
            .map(|access| &mut **access as &mut dyn AccessSink)
    }

    /// Records a read access if an access sink is present.
    pub fn record_read(&mut self, key: ResourceKeyRef<'_>) {
        if let Some(access) = self.access() {
            access.read(key);
        }
    }

    /// Records a write access if an access sink is present.
    pub fn record_write(&mut self, key: ResourceKeyRef<'_>) {
        if let Some(access) = self.access() {
            access.write(key);
        }
    }
}

/// A borrowed resource key used to model dependencies for incremental execution.
///
/// This type is intentionally small and allocation-free; sinks that need ownership should clone
/// the referenced strings.
///
/// ## Key kinds
///
/// - [`ResourceKeyRef::Input`] is for embedder-defined “semantic inputs”: values that are supplied
///   *from outside* the VM/host boundary (configuration, environment, request parameters, etc.).
///   The string is an embedder-chosen stable name.
///
/// - [`ResourceKeyRef::HostState`] is the main “precise” form for host-managed state.
///   It is explicitly namespaced by a stable [`SigHash`] chosen by the host, so unrelated state
///   domains can reuse the same numeric `key` without colliding. The `key: u64` should identify
///   *which* piece of state was consulted/mutated for that namespace (often a stable hash of a
///   structured key, or an intern id managed by the embedder). Writes that should invalidate
///   previous reads must use the same `(op, key)` pair those reads recorded.
///
/// - [`ResourceKeyRef::ObjectField`] identifies one field by host type, handle and field
///   number. Use this key for host operations sharing state with direct field instructions.
///
/// - [`ResourceKeyRef::OpaqueHost`] is a conservative escape hatch for operations that depend on
///   (or mutate) host state but cannot (or choose not to) produce a more precise key.
///   Use it when the best you can say is “this call depends on *something* behind op X”.
///
///   The intended pattern is:
///   - record `read(OpaqueHost { op })` for calls whose outputs depend on opaque host state
///   - record `write(OpaqueHost { op })` for calls that may invalidate that opaque state
///
///   This is always safe (it may cause extra re-runs), and it provides a predictable stepping
///   stone until a host op can be keyed more precisely.
///
/// ## Read/write matching
///
/// Incremental systems treat keys as equal by simple structural equality. That means the
/// *caller* of [`AccessSink`] is responsible for consistency:
/// - If a later mutation should invalidate a prior dependency, they must use the same
///   `ResourceKeyRef` (same variant + same payload values).
/// - If you choose a `u64` hash key, collisions are “aliasing”: unrelated resources can spuriously
///   invalidate each other (conservative but may be costly). Prefer stable, collision-resistant
///   hashing or interning when it matters.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum ResourceKeyRef<'a> {
    /// An external input by name (e.g. environment, provided parameter, or named input binding).
    Input(&'a str),
    /// Host state consulted by an operation, with a key namespace local to the host op.
    HostState {
        /// Host operation identifier.
        op: SigHash,
        /// Opaque per-op key identifying the consulted state.
        key: u64,
    },
    /// A numbered field on one host object. The VM reports direct field instructions
    /// automatically. Host calls accessing the same state should report this same key.
    ObjectField {
        /// Object identity, including the host type.
        object: Obj,
        /// Field number in this object's layout.
        field: u32,
    },
    /// Conservative dependency for opaque host operations.
    OpaqueHost {
        /// Host operation identifier.
        op: SigHash,
    },
}

/// A host-call signature.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostSig {
    /// Argument value types.
    pub args: Vec<ValueType>,
    /// Return value types.
    pub rets: Vec<ValueType>,
}

/// A stable 64-bit signature hash.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SigHash(pub u64);

/// Computes a stable signature hash for `sig`.
///
/// v1 uses a fixed FNV-1a 64-bit hash over a canonical byte encoding.
#[must_use]
pub fn sig_hash(sig: &HostSig) -> SigHash {
    sig_hash_slices(&sig.args, &sig.rets)
}

/// Computes a stable signature hash from argument/return type slices.
#[must_use]
pub fn sig_hash_slices(args: &[ValueType], rets: &[ValueType]) -> SigHash {
    sig_hash_iter(args.iter(), rets.iter())
}

pub(crate) fn sig_hash_iter<'a>(
    args: impl ExactSizeIterator<Item = &'a ValueType>,
    rets: impl ExactSizeIterator<Item = &'a ValueType>,
) -> SigHash {
    const PREFIX: &[u8] = b"execution_tape:v1\0";
    let mut h = Fnv1a64::new();
    h.update(PREFIX);

    h.update(&encode_u32(u32::try_from(args.len()).unwrap_or(u32::MAX)));
    for t in args {
        hash_value_type(&mut h, *t);
    }
    h.update(&encode_u32(u32::try_from(rets.len()).unwrap_or(u32::MAX)));
    for t in rets {
        hash_value_type(&mut h, *t);
    }

    SigHash(h.finish())
}

/// Errors a host call can return.
///
/// Use [`Self::custom`] to preserve an owned domain error in the VM result. Detailed failures
/// can be recovered by downcasting the error source; they need no host-side last-error channel.
/// [`Self::throw`] is not a failure: it raises a guest exception at the calling instruction.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum HostError {
    /// The symbol is unknown to the host.
    UnknownSymbol,
    /// The signature hash does not match what the host expects for the symbol.
    SignatureMismatch,
    /// A prepared host binding was invoked with a different program.
    ProgramMismatch,
    /// The host failed during execution without additional detail.
    Failed,
    /// An owned, typed operation failure. Clones share the immutable error payload.
    Custom(Arc<dyn core::error::Error + Send + Sync>),
    /// Raise a guest exception at the `host_call` instead of returning results.
    ///
    /// Protected regions around the call can catch it, exactly as if the guest had executed
    /// `throw`. The payload is checked against the tag; a wrong tag, arity or kind traps.
    Throw(Box<HostThrow>),
}

/// A guest exception raised by a host call: a VM tag and its payload, in tag order.
///
/// Aggregate payload values may be built with the call's [`HostContext`]; they are adopted
/// like returned values. Other handles must belong to the calling turn.
#[derive(Clone, Debug)]
pub struct HostThrow {
    /// The raised VM tag: one the host defined with [`crate::vm::Vm::define_tag`], or a
    /// program's tag found through [`crate::vm::Units::tag`].
    pub tag: TagRef,
    /// Payload values in tag order.
    pub payload: Vec<Value>,
}

impl HostError {
    /// Preserves a host-owned failure for recovery through the ordinary VM result.
    ///
    /// The error must own its data so it stays valid after host state or the VM is dropped.
    /// Use [`core::error::Error::source`] and `downcast_ref` to recover its concrete type.
    #[must_use]
    pub fn custom(error: impl core::error::Error + Send + Sync + 'static) -> Self {
        Self::Custom(Arc::new(error))
    }

    /// Raises `tag` with `payload` as a guest exception at the calling `host_call`.
    #[must_use]
    pub fn throw(tag: TagRef, payload: Vec<Value>) -> Self {
        Self::Throw(Box::new(HostThrow { tag, payload }))
    }
}

impl fmt::Display for HostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownSymbol => write!(f, "unknown host symbol"),
            Self::SignatureMismatch => write!(f, "host signature mismatch"),
            Self::ProgramMismatch => write!(f, "host binding program mismatch"),
            Self::Failed => write!(f, "host call failed"),
            Self::Custom(error) => error.fmt(f),
            Self::Throw(thrown) => write!(
                f,
                "host raised tag#{} with {} payload values",
                thrown.tag.0,
                thrown.payload.len()
            ),
        }
    }
}

impl core::error::Error for HostError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Custom(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

/// A borrowed host-call argument value.
///
/// This is a view into VM registers to avoid cloning alloc-backed values (e.g. bytes/strings) just
/// to pass them to the host.
#[derive(Copy, Clone, Debug, PartialEq)]
pub enum ValueRef<'a> {
    /// `()`.
    Unit,
    /// Boolean.
    Bool(bool),
    /// Signed 64-bit integer.
    I64(i64),
    /// Unsigned 64-bit integer.
    U64(u64),
    /// 64-bit float.
    F64(f64),
    /// Signed 32-bit integer.
    I32(i32),
    /// Unsigned 32-bit integer.
    U32(u32),
    /// 32-bit float.
    F32(f32),
    /// Decimal borrowed from its owning register or value.
    Decimal(&'a Decimal),
    /// Byte string.
    Bytes(&'a [u8]),
    /// UTF-8 string.
    Str(&'a str),
    /// Host object.
    Obj(Obj),
    /// Aggregate handle (tuple/struct/array).
    Agg(AggHandle),
    /// Function reference, qualified with its unit.
    Func(crate::value::FuncRef),
    /// Closure reference (function + captured environment).
    Closure(Closure),
}

impl<'a> ValueRef<'a> {
    /// Borrows an owned [`Value`] as a [`ValueRef`].
    #[must_use]
    pub fn from_value(value: &'a Value) -> Self {
        match value {
            Value::Unit => Self::Unit,
            Value::Bool(v) => Self::Bool(*v),
            Value::I64(v) => Self::I64(*v),
            Value::U64(v) => Self::U64(*v),
            Value::F64(v) => Self::F64(*v),
            Value::I32(v) => Self::I32(*v),
            Value::U32(v) => Self::U32(*v),
            Value::F32(v) => Self::F32(*v),
            Value::Decimal(v) => Self::Decimal(v),
            Value::Bytes(v) => Self::Bytes(v.as_slice()),
            Value::Str(v) => Self::Str(v.as_str()),
            Value::Obj(v) => Self::Obj(*v),
            Value::Agg(v) => Self::Agg(*v),
            Value::Func(v) => Self::Func(*v),
            Value::Closure(v) => Self::Closure(*v),
        }
    }

    /// Converts this borrowed view into an owned [`Value`].
    ///
    /// This allocates for bytes/strings and is mainly intended for tests and simple hosts.
    /// Aggregate and closure-environment handles are copied without retaining their data; use
    /// [`HostContext::retain`] for storage that must survive the host call.
    #[must_use]
    pub fn to_value(self) -> Value {
        match self {
            Self::Unit => Value::Unit,
            Self::Bool(b) => Value::Bool(b),
            Self::I64(i) => Value::I64(i),
            Self::U64(u) => Value::U64(u),
            Self::F64(f) => Value::F64(f),
            Self::I32(i) => Value::I32(i),
            Self::U32(u) => Value::U32(u),
            Self::F32(f) => Value::F32(f),
            Self::Decimal(d) => Value::Decimal(*d),
            Self::Bytes(b) => Value::Bytes(b.to_vec()),
            Self::Str(s) => Value::Str(s.into()),
            Self::Obj(o) => Value::Obj(o),
            Self::Agg(h) => Value::Agg(h),
            Self::Func(f) => Value::Func(f),
            Self::Closure(c) => Value::Closure(c),
        }
    }

    /// Returns the corresponding value type tag.
    #[must_use]
    pub fn value_type(self) -> ValueType {
        match self {
            Self::Unit => ValueType::Unit,
            Self::Bool(_) => ValueType::Bool,
            Self::I64(_) => ValueType::I64,
            Self::U64(_) => ValueType::U64,
            Self::F64(_) => ValueType::F64,
            Self::I32(_) => ValueType::I32,
            Self::U32(_) => ValueType::U32,
            Self::F32(_) => ValueType::F32,
            Self::Decimal(_) => ValueType::Decimal,
            Self::Bytes(_) => ValueType::Bytes,
            Self::Str(_) => ValueType::Str,
            Self::Obj(o) => ValueType::Obj(o.host_type),
            Self::Agg(_) => ValueType::Agg,
            Self::Func(_) => ValueType::Func,
            Self::Closure(_) => ValueType::Closure,
        }
    }
}

/// The exact import a yielding turn is about to call.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct HostCallInfo<'a> {
    /// Module declaring this operation.
    pub module: &'a Module,
    /// Import index within that module.
    pub id: HostSigId,
    /// Resolved operation name.
    pub symbol: &'a str,
    /// Declared signature hash.
    pub sig_hash: SigHash,
}

/// Host call interface.
///
/// The interpreter provides:
/// - the resolved `symbol` string (via
///   [`Module::symbol_str`])
/// - the signature hash (a [`SigHash`]) carried in bytecode
/// - argument values as `args`
/// - a pre-sized `rets` slice (one slot per declared return value, pre-filled with
///   [`Value::Unit`])
/// - a [`HostContext`] for immutable inputs, staged aggregate results and optional access recording
///
/// The host writes return values into `rets` and returns an optional additional fuel charge
/// (charged by the VM). Every slot in `rets` whose declared type is not `Unit` **must** be
/// written; unwritten slots will fail the VM's post-call type check.
pub trait Host {
    /// Performs a host call.
    ///
    /// `rets` is pre-sized by the VM to match the declared return count and pre-filled with
    /// [`Value::Unit`]. The host must overwrite each slot with the correct return value.
    /// Aggregate and closure-environment argument handles are borrowed for this call. Use
    /// [`HostContext::retain`] to keep their data afterward. Returning a borrowed argument in
    /// `rets` is supported; the VM retains it if it remains reachable from the run's outputs.
    ///
    /// If [`HostContext::access`] is present, the host should record any external reads and
    /// writes that are relevant for incremental execution.
    fn call(
        &mut self,
        symbol: &str,
        sig_hash: SigHash,
        args: &[ValueRef<'_>],
        rets: &mut [Value],
        ctx: HostContext<'_, '_>,
    ) -> Result<u64, HostError>;

    /// Whether calls to this module and import are synchronous, answered by
    /// [`Self::call`] where they execute, even in a turn that yields host calls.
    ///
    /// A turn started with [`TurnOptions::yield_host_calls`] stops at every other host call and
    /// hands it to the embedding as a [`PendingHostCall`]. A synchronous call can request a yield after
    /// returning through [`HostContext::request_yield`]. It cannot suspend the computation or call back into the guest, since
    /// [`Self::call`] has no way to do either; it returns, throws or fails like any call made
    /// through [`Self::call`]. It spends the same fuel, host-call allowance and aggregate and
    /// payload work as the same call yielded and dispatched with [`PendingHostCall::dispatch`],
    /// and observers and recordings see the same events, so replay delivers its recorded
    /// outcome like any other host call's.
    ///
    /// Mark the imports an embedding would only ever dispatch, such as conversions and other
    /// leaf operations, so they skip the round trip through the embedding's driver.
    ///
    /// A yielding turn asks the VM's current host at each host call it makes, before admitting
    /// it as a request, so the answer may change between calls and follows
    /// [`crate::vm::Vm::replace_host`]. Either answer runs the same call, so it changes only who
    /// answers it, never what the guest observes. Turns that do not yield host calls, and
    /// [`crate::vm::Vm::run`], call every import through [`Self::call`] anyway. A wrapper host
    /// that forwards [`Self::call`] should forward this too; by default no import is
    /// synchronous. [`crate::host_binding::HostFunctions::mark_synchronous`] marks imports of a
    /// [`crate::host_binding::BoundHost`].
    ///
    /// [`TurnOptions::yield_host_calls`]: crate::vm::TurnOptions::yield_host_calls
    /// [`PendingHostCall`]: crate::vm::PendingHostCall
    /// [`PendingHostCall::dispatch`]: crate::vm::PendingHostCall::dispatch
    fn is_synchronous(&self, _import: HostCallInfo<'_>) -> bool {
        false
    }

    /// The key of `object` that `obj.key` reads, or `None` when the host has none for it.
    ///
    /// A key is whatever `u64` the embedding dispatches on, such as the object's class. Guests
    /// compare keys with ordinary `u64` instructions, so `obj.key` followed by `u64.eq` and
    /// `br` tests an object's class without a host call. The VM calls this directly: there is
    /// no symbol, argument marshalling, host-call allowance or request, and the instruction
    /// costs one unit of fuel like any other.
    ///
    /// The answer must depend only on the object, and must stay the same for as long as the
    /// object lives: guests and embeddings keep keys and compare them later, as a guarded link
    /// does, and no resource access is recorded for a key. A language that redefines a class
    /// gives the redefined class's new instances a new key and leaves existing ones theirs.
    /// The VM does not check any of this. The answer also must not depend on who asks, so a
    /// host that wraps another should forward this. Recordings capture each answer and replay
    /// delivers it again, so replay does not need the host.
    ///
    /// `None` makes `obj.key` trap with [`Trap::NoObjectKey`]: the verifier proved the register
    /// holds an object of the host type, so an object without a key is a stale handle or a
    /// host that does not key that type, and a sentinel would quietly send every test down its
    /// "no" branch instead. A host whose objects may legitimately lack a key returns a key of
    /// its own choosing for them. By default no object has a key;
    /// [`BoundHost::with_object_key`](crate::host_binding::BoundHost::with_object_key) answers
    /// for a bound host.
    ///
    /// [`Trap::NoObjectKey`]: crate::vm::Trap::NoObjectKey
    fn object_key(&self, object: Obj) -> Option<u64> {
        let _ = object;
        None
    }

    /// `object` as an object of host type `to`, for `obj.convert`, or `None` when the host
    /// has no such conversion for it.
    ///
    /// A conversion changes an object's representation, not its identity: unboxing a boxed
    /// value to the object it holds, boxing it again, or viewing an object through another
    /// host type. A guest that knows an object's key, from `obj.key`, can convert it to the
    /// type a method expects without a host call. Like [`Self::object_key`], the VM calls this
    /// directly, for one unit of fuel; the answer must depend only on the object and `to`, and
    /// stay the same for as long as the object lives, since no resource access is recorded for
    /// it. Recordings keep it and replay delivers it, and a host that wraps another should
    /// forward this.
    ///
    /// `None`, or an object whose host type is not `to`, makes `obj.convert` trap with
    /// [`Trap::NoObjectConversion`], for the same reason a missing key traps: guests test what
    /// they convert first. A conversion that must allocate or fail recoverably belongs in a
    /// host call instead. By default nothing converts;
    /// [`BoundHost::with_object_conversion`](crate::host_binding::BoundHost::with_object_conversion)
    /// answers for a bound host.
    ///
    /// [`Trap::NoObjectConversion`]: crate::vm::Trap::NoObjectConversion
    fn convert_object(&self, object: Obj, to: HostTypeId) -> Option<Obj> {
        let _ = (object, to);
        None
    }

    /// Calls `read` with the bytes of `object` that `obj.bytes_len`, `obj.bytes_get`,
    /// `obj.utf8_next` and `obj.utf8_prev` read, or with `None` when the host exposes none for
    /// it, and returns what `read` returns.
    ///
    /// Guest code reads a host-owned buffer, such as a string's UTF-8, without a host call per
    /// byte. Like [`Self::object_key`], the VM calls this directly, once per instruction, for
    /// one unit of fuel, and `read` is that instruction's work on the bytes. The borrow ends
    /// when `read` returns, so the VM cannot keep the slice past the instruction: guests hold
    /// offsets, never pointers, and a host may move or compact its buffers between
    /// instructions, as a moving collector does. A host that keeps its state behind a
    /// `RefCell` or lock borrows it around `read`. `read` does not call the host, but value
    /// observers of [`ValueEvent::ObjectBytes`](crate::trace::ValueEvent::ObjectBytes) run inside it, while that borrow is held, so a
    /// trace sink that shares the host's state must not borrow it mutably there.
    ///
    /// The bytes must depend only on the object and the host's state, and must not change
    /// while the object lives: a guest may read a length once and index later, or keep an
    /// offset it found valid, so a host whose objects can change exposes immutable snapshots
    /// or nothing. The VM does not check this, but it checks every index against the slice it
    /// is given, so a host that breaks the rule gives guests wrong bytes or traps, never memory
    /// unsafety. A host that wraps another should forward this.
    ///
    /// Recordings copy an object's bytes at its first read and replay reads the copy, so replay
    /// does not need the host. Later reads of the object are not recorded until host code the
    /// recording sees runs, because a guest can only receive a handle the host freed and reused
    /// through such host code, or through `obj.convert`, which recordings also account for.
    /// After either, the next read is recorded again. A host that changes a live object's
    /// bytes, which this contract forbids, can get replays that diverge.
    ///
    /// The method requires `Self: Sized` so that `dyn Host` stays usable; a trait object has
    /// no object bytes.
    ///
    /// `None` makes the instruction trap with [`Trap::NoObjectBytes`]: as with a missing key,
    /// the verifier proved the register holds an object, so an object without bytes is a stale
    /// handle or a host that does not expose that type. A host whose objects may legitimately
    /// lack bytes passes an empty slice for them. By default no object has bytes;
    /// [`BoundHost::with_object_bytes`] answers for a bound host.
    ///
    /// [`Trap::NoObjectBytes`]: crate::vm::Trap::NoObjectBytes
    /// [`BoundHost::with_object_bytes`]: crate::host_binding::BoundHost::with_object_bytes
    fn object_bytes<R>(&self, object: Obj, read: impl FnOnce(Option<&[u8]>) -> R) -> R
    where
        Self: Sized,
    {
        let _ = object;
        read(None)
    }

    /// The value `object` holds in field `field`, which `obj.field` reads, or `None` when it
    /// has no such field.
    ///
    /// A field is whatever the embedding numbers in its objects, such as an instance's slots,
    /// and holds an inline value ([`ValueType::is_inline`]): a scalar, a host object or a
    /// function reference, nothing the VM's heaps hold. A guest reads it without a host call:
    /// like [`Self::object_key`], the VM calls this directly, for one unit of fuel, with no
    /// symbol, marshalling, host-call allowance or request, even in a turn that yields host
    /// calls. The answer must depend only on the object, the field and the host's state; the
    /// VM checks that it has the destination register's type, host type included, and traps
    /// with [`Trap::TypeMismatch`] otherwise.
    ///
    /// An attached access sink receives a [`ResourceKeyRef::ObjectField`] read. If fields
    /// alias or depend on other state, use host calls to report those dependencies too.
    /// Recordings capture each answer and replay delivers it
    /// again, so replay does not need the host. A host that wraps another should forward this.
    ///
    /// `None` makes `obj.field` trap with [`Trap::NoObjectField`]: the compiler that emitted
    /// the read knows the object's layout, so a missing field is a stale handle or a wrong
    /// layout. By default no object has fields;
    /// [`BoundHost::with_object_fields`] answers for a bound host.
    ///
    /// [`ValueType::is_inline`]: crate::module::ValueType::is_inline
    /// [`Trap::TypeMismatch`]: crate::vm::Trap::TypeMismatch
    /// [`Trap::NoObjectField`]: crate::vm::Trap::NoObjectField
    /// [`BoundHost::with_object_fields`]: crate::host_binding::BoundHost::with_object_fields
    fn object_field(&self, object: Obj, field: u32) -> Option<Value> {
        let _ = (object, field);
        None
    }

    /// Stores `value` in field `field` of `object` for `obj.set_field`, returning whether it
    /// did: `false` when the object has no such field or the field cannot hold the value.
    ///
    /// The value is inline, as [`Self::object_field`]'s are, so the host keeps nothing the VM
    /// must keep alive. The VM calls this directly, like [`Self::object_field`], for one unit
    /// of fuel and no host call, even in a turn that yields host calls. It is the host's own
    /// store, and does whatever the host does when it stores into an object: a host that logs
    /// stores to undo them, or tells a collector about them, does so here too, exactly as it
    /// would for a store a host call made. A successful store reports a
    /// [`ResourceKeyRef::ObjectField`] write to an attached access sink, even if a later
    /// instruction traps.
    ///
    /// Recordings capture each store with its value and answer, and replay checks that the
    /// guest stores the same value in the same field and answers it again without the host.
    /// A host that wraps another should forward this.
    ///
    /// `false` makes `obj.set_field` trap with [`Trap::NoObjectField`]. By default no object
    /// has fields; [`BoundHost::with_object_fields`] answers for a bound host.
    ///
    /// [`Trap::NoObjectField`]: crate::vm::Trap::NoObjectField
    /// [`BoundHost::with_object_fields`]: crate::host_binding::BoundHost::with_object_fields
    fn set_object_field(&mut self, object: Obj, field: u32, value: Value) -> bool {
        let _ = (object, field, value);
        false
    }
}

#[derive(Copy, Clone, Debug)]
struct Fnv1a64(u64);

impl Fnv1a64 {
    const OFFSET: u64 = 0xcbf29ce484222325;
    const PRIME: u64 = 0x100000001b3;

    fn new() -> Self {
        Self(Self::OFFSET)
    }

    fn update(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= u64::from(b);
            self.0 = self.0.wrapping_mul(Self::PRIME);
        }
    }

    fn finish(self) -> u64 {
        self.0
    }
}

fn encode_u32(v: u32) -> [u8; 4] {
    v.to_le_bytes()
}

fn encode_value_type_tag(t: ValueType) -> u8 {
    match t {
        ValueType::Unit => 0,
        ValueType::Bool => 1,
        ValueType::I64 => 2,
        ValueType::U64 => 3,
        ValueType::F64 => 4,
        ValueType::Decimal => 5,
        ValueType::Bytes => 6,
        ValueType::Str => 7,
        ValueType::Obj(_) => 8,
        ValueType::Agg => 9,
        ValueType::Func => 10,
        ValueType::Closure => 11,
        ValueType::Exn => 12,
        ValueType::I32 => 13,
        ValueType::U32 => 14,
        ValueType::F32 => 15,
        ValueType::Cont => 16,
    }
}

fn hash_value_type(h: &mut Fnv1a64, t: ValueType) {
    h.update(&[encode_value_type_tag(t)]);
    if let ValueType::Obj(host_type) = t {
        h.update(&host_type.0.to_le_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn retained_arguments_are_independent_of_the_source_heap() {
        let mut heap = AggHeap::new();
        let mut units = crate::vm::UnitTable::default();
        let unit = units
            .install(
                Arc::new(crate::asm::ModuleBuilder::new().build_verified().unwrap()),
                &mut heap,
                &[],
            )
            .unwrap();
        let unit = units.unit(unit);
        let root = heap
            .tuple_new(alloc::vec![Value::Str("retained".into())])
            .unwrap();
        let mut results = HostResults::new(
            crate::vm::DataWork::default(),
            crate::vm::DataWork::default(),
        );
        let mut requested = false;
        let snapshot = HostContext::new(
            unit,
            HostSigId(0),
            &heap,
            &mut results,
            &mut requested,
            None,
        )
        .retain(&[ValueRef::Agg(root)])
        .unwrap();
        heap.clear();
        let Value::Agg(root) = snapshot.values()[0] else {
            unreachable!()
        };
        assert_eq!(
            snapshot.aggregates().tuple_get(root, 0),
            Ok(Value::Str("retained".into()))
        );
    }

    #[test]
    fn sig_hash_is_stable_for_same_sig() {
        let s1 = HostSig {
            args: vec![ValueType::I64, ValueType::Bool],
            rets: vec![ValueType::U64],
        };
        let s2 = s1.clone();
        assert_eq!(sig_hash(&s1), sig_hash(&s2));
    }

    #[test]
    fn sig_hash_changes_when_sig_changes() {
        let a = HostSig {
            args: vec![ValueType::I64],
            rets: vec![ValueType::U64],
        };
        let b = HostSig {
            args: vec![ValueType::I64, ValueType::Bool],
            rets: vec![ValueType::U64],
        };
        assert_ne!(sig_hash(&a), sig_hash(&b));
    }

    #[test]
    fn sig_hash_distinguishes_func_and_closure_types() {
        let func_sig = HostSig {
            args: vec![ValueType::Func],
            rets: vec![ValueType::Unit],
        };
        let closure_sig = HostSig {
            args: vec![ValueType::Closure],
            rets: vec![ValueType::Unit],
        };
        assert_ne!(sig_hash(&func_sig), sig_hash(&closure_sig));
    }
}
