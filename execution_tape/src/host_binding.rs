// Copyright 2026 the Execution Tape Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Validate host imports once, then dispatch through a module-local callback table.
//!
//! [`HostFunctions`] owns operation definitions. Binding checks every declared import against
//! full argument/return types and produces immutable [`HostBindings`], with one callback table
//! per bound program, so units installed from any bound program can call the same host. Each
//! [`BoundHost`] supplies independent mutable state while sharing those tables. The ordinary
//! [`Host`] ABI, VM return validation, fuel charging, tracing, and access recording continue to
//! apply.
//!
//! [`HostFunctions::bind_checked`] also hands every host call's statically known arguments to an
//! embedder check, so constant arguments such as names are validated before anything runs.
//! [`VerifiedModule::check_host_calls`] runs the same checks against a list of [`HostImport`]s,
//! for a host that dispatches without registered callbacks. For declarations loaded at
//! runtime use [`VerifiedModule::check_host_catalog`] with an owned [`HostCatalog`].

mod resolution;
pub use resolution::{HostResolution, HostRoute, ResolvedImport};

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt;
use core::sync::atomic::{AtomicUsize, Ordering};

use crate::host::{
    Host, HostContext, HostError, HostSig, SigHash, ValueRef, sig_hash, sig_hash_slices,
};
use crate::host_catalog::HostCatalog;
use crate::module::{HostSigId, HostTypeId, Module, Pc, SpanId, ValueType};
use crate::trace::CodeLocation;
use crate::value::{FuncId, Obj, Value};
use crate::verifier::{HostCallSite, VerifiedModule, write_location};

/// A host operation's symbol and complete signature, declared once and shared by the program
/// that imports it and the host that implements it, so the two cannot drift.
///
/// A `const` declares it; [`ModuleBuilder::host_import`] adds it to a program's import table,
/// [`HostFunctions::implement`] registers its callback, and [`HostCallSite::calls`] recognizes
/// its calls in a link check.
///
/// The `const`s are also patterns. A host that dispatches with `match` rather than registered
/// callbacks resolves each call with [`HostContext::import_in`], and a link check each call site
/// with [`HostCallSite::import_in`], then matches the result against the same `const`s, which
/// compares the symbol and the complete signature. No separate symbol strings are needed.
///
/// ```
/// use std::sync::Arc;
///
/// use execution_tape::asm::{FunctionSig, ModuleBuilder, Reg};
/// use execution_tape::host::{HostContext, HostError, ValueRef};
/// use execution_tape::host_binding::{HostFunctions, HostImport};
/// use execution_tape::module::ValueType;
/// use execution_tape::value::Value;
///
/// const LOG: HostImport = HostImport::new("app.log", &[ValueType::Str], &[]);
///
/// fn log(lines: &mut Vec<String>, args: &[ValueRef<'_>], _: &mut [Value], _: HostContext<'_, '_>) -> Result<u64, HostError> {
///     let [ValueRef::Str(line)] = args else { return Err(HostError::Failed) };
///     lines.push((*line).into());
///     Ok(0)
/// }
/// let mut functions = HostFunctions::new();
/// functions.implement(LOG, log)?;
///
/// let mut pb = ModuleBuilder::new();
/// let entry = pb.declare_function(FunctionSig { arg_types: vec![], ret_types: vec![] })?;
/// let mut body = pb.function_asm(entry)?;
/// let log_import = pb.host_import(LOG);
/// let [] = pb.emit_call_with(&mut body, log_import, ("hello",))?;
/// body.ret(Reg::EFFECT, &[]);
/// pb.define_function(entry, body)?;
/// let program = Arc::new(pb.build_verified()?);
/// functions.bind(&program)?;
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
///
/// [`ModuleBuilder::host_import`]: crate::asm::ModuleBuilder::host_import
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct HostImport {
    symbol: &'static str,
    args: &'static [ValueType],
    rets: &'static [ValueType],
}

impl HostImport {
    /// Declares `symbol` with argument and return types.
    #[must_use]
    pub const fn new(
        symbol: &'static str,
        args: &'static [ValueType],
        rets: &'static [ValueType],
    ) -> Self {
        Self { symbol, args, rets }
    }

    /// The host symbol.
    #[must_use]
    pub const fn symbol(&self) -> &'static str {
        self.symbol
    }

    /// The argument types.
    #[must_use]
    pub const fn args(&self) -> &'static [ValueType] {
        self.args
    }

    /// The return types.
    #[must_use]
    pub const fn rets(&self) -> &'static [ValueType] {
        self.rets
    }

    /// Returns `true` when `program` declares this as its import `id`: the same symbol and
    /// complete signature.
    pub(crate) fn is_declared_as(&self, program: &Module, id: HostSigId) -> bool {
        let Some(entry) = program.host_sigs.get(id.0 as usize) else {
            return false;
        };
        program.symbol_str(entry.symbol).ok() == Some(self.symbol)
            && program.host_sig_args(entry).ok() == Some(self.args)
            && program.host_sig_rets(entry).ok() == Some(self.rets)
    }

    /// Returns the import in `surface` that `program` declares as its import `id`.
    pub(crate) fn find(surface: &[Self], program: &Module, id: HostSigId) -> Option<Self> {
        Self::position(surface, program, id).map(|index| surface[index])
    }

    /// Returns the index in `surface` of the import `program` declares as its import `id`.
    fn position(surface: &[Self], program: &Module, id: HostSigId) -> Option<usize> {
        surface
            .iter()
            .position(|import| import.is_declared_as(program, id))
    }

    /// The addresses and lengths of the symbol, arguments and returns.
    ///
    /// They are `'static` shared data, which is never freed or changed, so two imports with the
    /// same identity have the same contents. Equal contents can still differ in identity.
    fn identity(&self) -> [usize; 6] {
        [
            self.symbol.as_ptr().addr(),
            self.symbol.len(),
            self.args.as_ptr().addr(),
            self.args.len(),
            self.rets.as_ptr().addr(),
            self.rets.len(),
        ]
    }

    /// The complete signature, as [`HostFunctions::register`] and
    /// [`ModuleBuilder::host_sig_for`](crate::asm::ModuleBuilder::host_sig_for) take it.
    #[must_use]
    pub fn signature(&self) -> HostSig {
        HostSig {
            args: self.args.to_vec(),
            rets: self.rets.to_vec(),
        }
    }
}

/// Where one import of an installed unit was last found in a host's surface.
///
/// [`HostContext::import_in`] scans the surface the first time the unit calls the import, then
/// confirms the entry at the remembered index by its identity, with no scan and no string
/// comparison. An entry that is not the one remembered (another surface, another order, or
/// equal imports stored elsewhere) is looked up by scanning again, and the result remembered.
///
/// Every word is written only from an entry already compared in full with the declaration, so
/// even interleaved updates can confirm only an entry with that symbol and signature.
#[derive(Debug)]
pub(crate) struct ImportHint {
    /// Index of the entry in the surface it was found in; `usize::MAX` before the first call.
    index: AtomicUsize,
    /// [`HostImport::identity`] of the entry; zero, which no symbol address is, before then.
    identity: [AtomicUsize; 6],
}

impl Default for ImportHint {
    fn default() -> Self {
        Self {
            index: AtomicUsize::new(usize::MAX),
            identity: Default::default(),
        }
    }
}

impl ImportHint {
    /// Returns the import in `surface` that `program` declares as its import `id`, the program
    /// whose unit owns this hint.
    pub(crate) fn resolve(
        &self,
        surface: &[HostImport],
        program: &Module,
        id: HostSigId,
    ) -> Option<HostImport> {
        if let Some(entry) = surface.get(self.index.load(Ordering::Relaxed))
            && self
                .identity
                .iter()
                .zip(entry.identity())
                .all(|(word, value)| word.load(Ordering::Relaxed) == value)
        {
            return Some(*entry);
        }
        let index = HostImport::position(surface, program, id)?;
        let entry = surface[index];
        self.index.store(index, Ordering::Relaxed);
        for (word, value) in self.identity.iter().zip(entry.identity()) {
            word.store(value, Ordering::Relaxed);
        }
        Some(entry)
    }
}

/// A host operation with mutable per-instance state and the ordinary host ABI.
pub type HostCallback<S> =
    fn(&mut S, &[ValueRef<'_>], &mut [Value], HostContext<'_, '_>) -> Result<u64, HostError>;

/// A host's answer to `obj.key` for one object, from its per-instance state
/// ([`Host::object_key`]).
pub type ObjectKeyCallback<S> = fn(&S, Obj) -> Option<u64>;

/// A host's answer to `obj.convert` for one object and destination host type, from its
/// per-instance state ([`Host::convert_object`]).
pub type ObjectConversionCallback<S> = fn(&S, Obj, HostTypeId) -> Option<Obj>;

/// A host's answer to `obj.bytes_len` and `obj.bytes_get` for one object, borrowed from its
/// per-instance state ([`Host::object_bytes`]).
pub type ObjectBytesCallback<S> = fn(&S, Obj) -> Option<&[u8]>;

/// A host's answer to `obj.field` for one object and field, from its per-instance state
/// ([`Host::object_field`]).
pub type ObjectFieldCallback<S> = fn(&S, Obj, u32) -> Option<Value>;

/// A host's store for `obj.set_field` into one object's field, in its per-instance state
/// ([`Host::set_object_field`]).
pub type SetObjectFieldCallback<S> = fn(&mut S, Obj, u32, Value) -> bool;

struct Operation<S> {
    signature: HostSig,
    callback: HostCallback<S>,
    synchronous: bool,
}

type Overloads<S> = BTreeMap<SigHash, Operation<S>>;

/// Host operation definitions, supporting multiple signatures for one symbol.
///
/// Registration rejects duplicate signatures and hash collisions. Binding snapshots callback
/// choices; later registration does not change existing bindings. Rebind to adopt a new set of
/// implementations. No host state or program reference is retained by this registry.
pub struct HostFunctions<S> {
    operations: BTreeMap<Box<str>, Overloads<S>>,
    fallback: Option<(HostCatalog, HostCallback<S>)>,
}

impl<S> Default for HostFunctions<S> {
    fn default() -> Self {
        Self::new()
    }
}

impl<S> fmt::Debug for HostFunctions<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostFunctions")
            .field("symbol_count", &self.operations.len())
            .finish_non_exhaustive()
    }
}

impl<S> HostFunctions<S> {
    /// Creates an empty operation registry.
    #[must_use]
    pub fn new() -> Self {
        Self {
            operations: BTreeMap::new(),
            fallback: None,
        }
    }

    /// Registers one implementation, rejecting duplicates or collisions before replacement.
    pub fn register(
        &mut self,
        symbol: impl Into<Box<str>>,
        signature: HostSig,
        callback: HostCallback<S>,
    ) -> Result<(), RegistrationError> {
        let hash = sig_hash(&signature);
        self.insert(symbol.into(), hash, signature, callback)
    }

    /// Registers the implementation of `import`, as [`Self::register`] does with its symbol and
    /// signature.
    pub fn implement(
        &mut self,
        import: HostImport,
        callback: HostCallback<S>,
    ) -> Result<(), RegistrationError> {
        self.register(import.symbol, import.signature(), callback)
    }

    /// Marks the registered implementation of `import` synchronous: a turn that yields host
    /// calls still calls it inline through a [`BoundHost`] ([`Host::is_synchronous`]).
    ///
    /// Returns whether `import` is registered. Bindings made earlier keep their marks.
    pub fn mark_synchronous(&mut self, import: HostImport) -> bool {
        self.mark_synchronous_parts(import.symbol, import.args, import.rets)
    }

    /// Marks one exact overload registered with [`Self::register`] for inline dispatch,
    /// as [`Self::mark_synchronous`] does for a static import.
    ///
    /// Returns false for missing or delegated signatures. Existing bindings keep
    /// their original dispatch policy.
    pub fn mark_synchronous_by_signature(&mut self, symbol: &str, signature: &HostSig) -> bool {
        self.mark_synchronous_parts(symbol, &signature.args, &signature.rets)
    }

    fn mark_synchronous_parts(
        &mut self,
        symbol: &str,
        args: &[ValueType],
        rets: &[ValueType],
    ) -> bool {
        let Some(operation) = self
            .operations
            .get_mut(symbol)
            .and_then(|overloads| overloads.get_mut(&sig_hash_slices(args, rets)))
            .filter(|op| op.signature.args == args && op.signature.rets == rets)
        else {
            return false;
        };
        operation.synchronous = true;
        true
    }

    fn insert(
        &mut self,
        symbol: Box<str>,
        hash: SigHash,
        signature: HostSig,
        callback: HostCallback<S>,
    ) -> Result<(), RegistrationError> {
        if let Some(previous) = self
            .operations
            .get(symbol.as_ref())
            .and_then(|s| s.get(&hash))
        {
            return Err(if previous.signature == signature {
                RegistrationError::DuplicateSignature {
                    symbol,
                    sig_hash: hash,
                }
            } else {
                RegistrationError::HashCollision {
                    symbol,
                    sig_hash: hash,
                }
            });
        }
        self.operations.entry(symbol).or_default().insert(
            hash,
            Operation {
                signature,
                callback,
                synchronous: false,
            },
        );
        Ok(())
    }

    /// Snapshots the signatures that can bind, including delegated operations
    /// whose names have no native owner. Use [`Self::resolve`] for per-import routes.
    /// Adding declarations to this standalone catalog does not register callbacks.
    #[must_use]
    pub fn catalog(&self) -> HostCatalog {
        let mut catalog = HostCatalog::new();
        for (symbol, overloads) in &self.operations {
            for op in overloads.values() {
                catalog.push(crate::host_catalog::HostSpec::new(
                    symbol.as_ref(),
                    &op.signature.args,
                    &op.signature.rets,
                ));
            }
        }
        if let Some((external, _)) = &self.fallback {
            catalog.extend(
                external
                    .iter()
                    .filter(|spec| !self.operations.contains_key(&spec.symbol))
                    .cloned(),
            );
        }
        catalog
    }

    /// Validates every declared import, including unused imports, before producing bindings.
    ///
    /// Failures contain all missing symbols and full-signature mismatches in import-ID order.
    /// Success owns a callback table and shares `program`; the registry may then be dropped.
    /// Binding performs no host calls and needs no mutable host state. Units installed from this
    /// same allocation dispatch through the table, so install `program` itself.
    pub fn bind(&self, program: &Arc<VerifiedModule>) -> Result<HostBindings<S>, BindingError> {
        Ok(HostBindings {
            tables: Arc::from([self.table(program)?]),
        })
    }

    /// Binds `program` as [`Self::bind`] does, and also passes every reachable host call to
    /// `check` with the arguments known before the program runs.
    ///
    /// This is where an embedder validates constant arguments, such as names, against its own
    /// schema, so a wrong one is rejected at load rather than when the call executes. Only facts
    /// true on every path reach `check`; see [`VerifiedModule::host_call_sites`]. Calls to an
    /// import that fails to bind are not checked. Failures contain every rejected import and
    /// every rejected call, each call with its location and `check`'s message.
    /// [`VerifiedModule::check_host_calls`] runs the same checks against declared imports,
    /// without callbacks.
    ///
    /// ```
    /// use std::sync::Arc;
    ///
    /// use execution_tape::asm::{FunctionSig, ModuleBuilder, Reg};
    /// use execution_tape::host::{HostContext, HostError, HostSig, ValueRef};
    /// use execution_tape::host_binding::HostFunctions;
    /// use execution_tape::module::ValueType;
    /// use execution_tape::value::Value;
    ///
    /// fn set(_: &mut (), _: &[ValueRef<'_>], _: &mut [Value], _: HostContext<'_, '_>) -> Result<u64, HostError> {
    ///     Ok(0)
    /// }
    /// let signature = HostSig { args: vec![ValueType::Str, ValueType::F32], rets: vec![] };
    /// let mut functions = HostFunctions::new();
    /// functions.register("settings.set", signature.clone(), set)?;
    ///
    /// let mut pb = ModuleBuilder::new();
    /// let import = pb.host_sig_for("settings.set", signature);
    /// let entry = pb.declare_function(FunctionSig { arg_types: vec![ValueType::F32], ret_types: vec![] })?;
    /// let mut body = pb.function_asm(entry)?;
    /// let value = pb.argument(entry, 0)?;
    /// let [] = pb.emit_call_with(&mut body, import, ("rustiness", value))?;
    /// body.ret(Reg::EFFECT, &[]);
    /// pb.define_function(entry, body)?;
    /// let program = Arc::new(pb.build_verified()?);
    ///
    /// let schema = ["age", "wetness"];
    /// let error = functions
    ///     .bind_checked(&program, |site| match (site.symbol(), site.arg(0)) {
    ///         ("settings.set", Some(ValueRef::Str(name))) if !schema.contains(&name) => {
    ///             Err(format!("nothing named {name:?}"))
    ///         }
    ///         ("settings.set", None) => Err("the name must be a constant".into()),
    ///         _ => Ok(()),
    ///     })
    ///     .unwrap_err();
    /// assert_eq!(
    ///     error.to_string(),
    ///     "1 host call rejected; function #0, pc 3, host call settings.set: nothing named \"rustiness\""
    /// );
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn bind_checked<E: fmt::Display>(
        &self,
        program: &Arc<VerifiedModule>,
        check: impl FnMut(&HostCallSite<'_>) -> Result<(), E>,
    ) -> Result<HostBindings<S>, BindingError> {
        Ok(HostBindings {
            tables: Arc::from([self.checked_table(program, check)?]),
        })
    }

    fn checked_table<E: fmt::Display>(
        &self,
        module: &Arc<VerifiedModule>,
        check: impl FnMut(&HostCallSite<'_>) -> Result<(), E>,
    ) -> Result<Table<S>, BindingError> {
        let table = self.raw_table(module);
        let (table, mut error) = match table {
            Ok(table) => (Some(table), BindingError::default()),
            Err(error) => (None, error),
        };
        error.calls = check_calls(module, &mut error.imports, check);
        match table {
            Some(table) if error.calls.is_empty() => Ok(table),
            _ => Err(error),
        }
    }

    fn table(&self, module: &Arc<VerifiedModule>) -> Result<Table<S>, BindingError> {
        self.raw_table(module).map_err(|mut error| {
            check_calls(module, &mut error.imports, |_| Ok::<(), &str>(()));
            error
        })
    }

    fn raw_table(&self, module: &Arc<VerifiedModule>) -> Result<Table<S>, BindingError> {
        let callbacks = resolve_imports(module.module(), |symbol, hash, args, rets| {
            self.select(symbol, hash, args, rets)
                .map(|(callback, route)| {
                    (
                        callback,
                        matches!(route, HostRoute::Native { synchronous: true }),
                    )
                })
        })?;
        Ok(Table {
            program: module.clone(),
            callbacks: callbacks.into_boxed_slice(),
        })
    }
}

impl VerifiedModule {
    /// Checks every import against `imports` and passes every reachable host call to `check`,
    /// as [`HostFunctions::bind_checked`] does, without registering callbacks.
    ///
    /// Each declared import, including unused ones, must be one of `imports`: the same symbol
    /// and complete signature. This is the link check for a host that dispatches on its own,
    /// such as one matching [`HostContext::import_in`] against the same `imports`. Failures
    /// contain every rejected import and every rejected call, as [`BindingError`]s from binding
    /// do; calls to a rejected import are not checked.
    ///
    /// ```
    /// use execution_tape::asm::{FunctionSig, ModuleBuilder, Reg};
    /// use execution_tape::host::ValueRef;
    /// use execution_tape::host_binding::HostImport;
    /// use execution_tape::module::ValueType;
    ///
    /// const SET: HostImport = HostImport::new("settings.set", &[ValueType::Str], &[]);
    /// const SURFACE: [HostImport; 1] = [SET];
    ///
    /// let mut pb = ModuleBuilder::new();
    /// let set = pb.host_import(SET);
    /// let entry = pb.declare_function(FunctionSig { arg_types: vec![], ret_types: vec![] })?;
    /// let mut body = pb.function_asm(entry)?;
    /// let [] = pb.emit_call_with(&mut body, set, ("rustiness",))?;
    /// body.ret(Reg::EFFECT, &[]);
    /// pb.define_function(entry, body)?;
    /// let program = pb.build_verified()?;
    ///
    /// let error = program
    ///     .check_host_calls(&SURFACE, |site| match (site.import_in(&SURFACE), site.arg(0)) {
    ///         (Some(SET), Some(ValueRef::Str("age" | "wetness"))) => Ok(()),
    ///         (Some(SET), _) => Err("not a setting"),
    ///         _ => Ok(()),
    ///     })
    ///     .unwrap_err();
    /// assert_eq!(error.calls[0].message.as_ref(), "not a setting");
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn check_host_calls<E: fmt::Display>(
        &self,
        imports: &[HostImport],
        check: impl FnMut(&HostCallSite<'_>) -> Result<(), E>,
    ) -> Result<(), BindingError> {
        self.check_surface(|| imports.iter().map(|i| (i.symbol, i.args, i.rets)), check)
    }

    /// Validates imports against signatures supplied at runtime, without registering callbacks.
    /// A flat catalog has no native ownership policy. For a mixed registry, configure
    /// [`HostFunctions::set_fallback`] first, then inspect [`HostFunctions::catalog`]
    /// or [`HostFunctions::resolve`].
    ///
    /// This is the owned-declaration counterpart of [`Self::check_host_calls`]. Each
    /// import must match a symbol, argument types and result types exactly. Overloads
    /// are allowed. Repeated declarations have no effect on acceptance. Diagnostics
    /// list all available signatures in catalog order, including duplicates.
    ///
    /// Missing or mismatched imports include their reachable [`ImportError::sites`].
    /// Only calls with valid imports reach `check`. Success establishes agreement
    /// with the supplied declarations, not the behavior of an external implementation.
    ///
    /// ```
    /// use execution_tape::{host_catalog::{HostCatalog, HostSpec}, module::ValueType::I64};
    /// # use execution_tape::verifier::VerifiedModule;
    /// # fn validate(program: &VerifiedModule, name: String) -> Result<(), Box<dyn std::error::Error>> {
    /// let mut catalog = HostCatalog::new();
    /// catalog.push(HostSpec::new(name, &[I64], &[I64]));
    /// program.check_host_catalog(&catalog, |_| Ok::<(), &str>(()))?;
    /// # Ok(()) }
    /// ```
    pub fn check_host_catalog<E: fmt::Display>(
        &self,
        catalog: &HostCatalog,
        check: impl FnMut(&HostCallSite<'_>) -> Result<(), E>,
    ) -> Result<(), BindingError> {
        self.check_surface(
            || catalog.iter().map(|i| (&*i.symbol, &*i.args, &*i.rets)),
            check,
        )
    }

    fn check_surface<
        'a,
        E: fmt::Display,
        I: Iterator<Item = (&'a str, &'a [ValueType], &'a [ValueType])>,
    >(
        &self,
        declarations: impl Fn() -> I,
        check: impl FnMut(&HostCallSite<'_>) -> Result<(), E>,
    ) -> Result<(), BindingError> {
        let mut error = match resolve_imports(self.module(), |symbol, _, args, rets| {
            if declarations().any(|entry| entry == (symbol, args, rets)) {
                return Ok(());
            }
            let available: Vec<_> = declarations()
                .filter(|(name, _, _)| *name == symbol)
                .map(|(_, inputs, outputs)| HostSig {
                    args: inputs.to_vec(),
                    rets: outputs.to_vec(),
                })
                .collect();
            Err((!available.is_empty()).then_some(available))
        }) {
            Ok(_) => BindingError::default(),
            Err(error) => error,
        };
        error.calls = check_calls(self, &mut error.imports, check);
        if error.imports.is_empty() && error.calls.is_empty() {
            Ok(())
        } else {
            Err(error)
        }
    }
}

/// Resolves each of `program`'s declared imports, in import-ID order, with `find`.
///
/// `find` receives the symbol, signature hash, arguments and returns, and on failure the
/// signatures available for the symbol, or `None` when the symbol is unknown.
fn resolve_imports<T>(
    program: &Module,
    mut find: impl FnMut(&str, SigHash, &[ValueType], &[ValueType]) -> Result<T, Option<Vec<HostSig>>>,
) -> Result<Vec<T>, BindingError> {
    let mut found = Vec::with_capacity(program.host_sigs.len());
    let mut errors = Vec::new();
    for (index, import) in program.host_sigs.iter().enumerate() {
        let symbol = program
            .symbol_str(import.symbol)
            .expect("verified host symbol");
        let args = program
            .host_sig_args(import)
            .expect("verified host arguments");
        let rets = program
            .host_sig_rets(import)
            .expect("verified host returns");
        match find(symbol, import.sig_hash, args, rets) {
            Ok(value) => found.push(value),
            Err(available) => errors.push(ImportError {
                import: HostSigId(u32::try_from(index).expect("verified import index")),
                symbol: Box::from(symbol),
                kind: if available.is_some() {
                    ImportErrorKind::SignatureMismatch
                } else {
                    ImportErrorKind::UnknownSymbol
                },
                expected: HostSig {
                    args: args.to_vec(),
                    rets: rets.to_vec(),
                },
                available: available.unwrap_or_default(),
                sites: Vec::new(),
            }),
        }
    }
    if errors.is_empty() {
        Ok(found)
    } else {
        Err(BindingError {
            imports: errors,
            calls: Vec::new(),
        })
    }
}

/// Passes every reachable host call of `program` to `check`, except calls to a rejected import.
fn check_calls<E: fmt::Display>(
    program: &VerifiedModule,
    rejected: &mut [ImportError],
    mut check: impl FnMut(&HostCallSite<'_>) -> Result<(), E>,
) -> Vec<CallError> {
    let mut calls = Vec::new();
    for site in program.host_call_sites().iter() {
        if let Ok(index) = rejected.binary_search_by_key(&site.import().0, |e| e.import.0) {
            rejected[index].sites.push(CodeLocation {
                func: site.function(),
                pc: site.pc(),
            });
            continue;
        }
        if let Err(message) = check(&site) {
            calls.push(CallError {
                import: site.import(),
                symbol: Box::from(site.symbol()),
                function: site.function(),
                pc: site.pc(),
                span: site.span(),
                message: alloc::string::ToString::to_string(&message).into_boxed_str(),
            });
        }
    }
    calls
}

/// The validated callbacks of one program, indexed by its import IDs.
struct Table<S> {
    program: Arc<VerifiedModule>,
    callbacks: Box<[(HostCallback<S>, bool)]>,
}

impl<S> Clone for Table<S> {
    fn clone(&self) -> Self {
        Self {
            program: Arc::clone(&self.program),
            callbacks: self.callbacks.clone(),
        }
    }
}

/// Immutable callback choices validated for one or more verified modules.
///
/// The bindings share each bound program, so they need no lifetime and can be stored beside it.
/// Each instance shares the same tables without copying callbacks or signatures. Bindings refer
/// to the bound program allocations: an equal program in another allocation is a different
/// binding domain. Every unit installed from a bound program dispatches through that program's
/// table.
pub struct HostBindings<S> {
    tables: Arc<[Table<S>]>,
}

impl<S> Clone for HostBindings<S> {
    fn clone(&self) -> Self {
        Self {
            tables: Arc::clone(&self.tables),
        }
    }
}

impl<S> fmt::Debug for HostBindings<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostBindings")
            .field("program_count", &self.tables.len())
            .field("import_count", &self.import_count())
            .finish_non_exhaustive()
    }
}

impl<S> HostBindings<S> {
    /// Validates `program`'s imports against `functions` and adds them to these bindings.
    ///
    /// Units of every bound program can then share one [`BoundHost`], as calls across installed
    /// units require. Binding a program again replaces its table. Hosts created earlier with
    /// [`Self::with_state`] keep the tables they were created with. On failure the bindings are
    /// unchanged; the error lists `program`'s rejected imports as [`HostFunctions::bind`] does.
    pub fn bind(
        &mut self,
        functions: &HostFunctions<S>,
        program: &Arc<VerifiedModule>,
    ) -> Result<(), BindingError> {
        self.replace_table(functions.table(program)?);
        Ok(())
    }

    /// Like [`Self::bind`], also validate statically reachable calls before
    /// replacing any existing table. Applies to native and delegated imports.
    pub fn bind_checked<E: fmt::Display>(
        &mut self,
        functions: &HostFunctions<S>,
        module: &Arc<VerifiedModule>,
        check: impl FnMut(&HostCallSite<'_>) -> Result<(), E>,
    ) -> Result<(), BindingError> {
        self.replace_table(functions.checked_table(module, check)?);
        Ok(())
    }

    fn replace_table(&mut self, table: Table<S>) {
        let mut tables = self.tables.to_vec();
        match tables
            .iter_mut()
            .find(|bound| Arc::ptr_eq(&bound.program, &table.program))
        {
            Some(bound) => *bound = table,
            None => tables.push(table),
        }
        self.tables = tables.into();
    }

    /// Creates a host instance with independent mutable state, sharing these binding tables.
    #[must_use]
    pub fn with_state(&self, state: S) -> BoundHost<S> {
        BoundHost {
            tables: Arc::clone(&self.tables),
            state,
            object_key: None,
            convert_object: None,
            object_bytes: None,
            object_fields: None,
        }
    }

    /// Returns the number of bound programs.
    #[must_use]
    pub fn program_count(&self) -> usize {
        self.tables.len()
    }

    /// Returns the number of validated import slots across all bound programs.
    #[must_use]
    pub fn import_count(&self) -> usize {
        self.tables.iter().map(|table| table.callbacks.len()).sum()
    }
}

/// Per-VM host state using validated callback tables.
///
/// Dispatch finds the calling program's table by identity before indexing the active import.
/// A call from a program that was never bound traps with [`HostError::ProgramMismatch`] before
/// invoking a callback. Argument/return buffers still follow [`Host::call`], including borrowed
/// aggregate arguments.
pub struct BoundHost<S> {
    tables: Arc<[Table<S>]>,
    state: S,
    object_key: Option<ObjectKeyCallback<S>>,
    convert_object: Option<ObjectConversionCallback<S>>,
    object_bytes: Option<ObjectBytesCallback<S>>,
    object_fields: Option<(ObjectFieldCallback<S>, SetObjectFieldCallback<S>)>,
}

impl<S> fmt::Debug for BoundHost<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BoundHost")
            .field("program_count", &self.tables.len())
            .finish_non_exhaustive()
    }
}

impl<S> BoundHost<S> {
    /// Returns this instance's state; accessible through [`crate::vm::Vm::host`] between runs.
    #[must_use]
    pub fn state(&self) -> &S {
        &self.state
    }

    /// Returns mutable instance state; accessible through [`crate::vm::Vm::host_mut`] between runs.
    pub fn state_mut(&mut self) -> &mut S {
        &mut self.state
    }

    /// Answers `obj.key` with `callback` ([`Host::object_key`]), for every unit this host
    /// serves. Without one, no object has a key.
    ///
    /// Keys belong to the host's objects, not to a bound program, so the answer is the
    /// instance's: every program calling the host reads the same keys.
    #[must_use]
    pub fn with_object_key(mut self, callback: ObjectKeyCallback<S>) -> Self {
        self.object_key = Some(callback);
        self
    }

    /// Answers `obj.convert` with `callback` ([`Host::convert_object`]), for every unit this
    /// host serves. Without one, nothing converts.
    #[must_use]
    pub fn with_object_conversion(mut self, callback: ObjectConversionCallback<S>) -> Self {
        self.convert_object = Some(callback);
        self
    }

    /// Answers `obj.bytes_len` and `obj.bytes_get` with `callback` ([`Host::object_bytes`]),
    /// for every unit this host serves. Without one, no object has bytes.
    #[must_use]
    pub fn with_object_bytes(mut self, callback: ObjectBytesCallback<S>) -> Self {
        self.object_bytes = Some(callback);
        self
    }

    /// Answers `obj.field` with `read` ([`Host::object_field`]) and stores for `obj.set_field`
    /// with `write` ([`Host::set_object_field`]), for every unit this host serves. Without
    /// them, no object has fields.
    #[must_use]
    pub fn with_object_fields(
        mut self,
        read: ObjectFieldCallback<S>,
        write: SetObjectFieldCallback<S>,
    ) -> Self {
        self.object_fields = Some((read, write));
        self
    }
}

impl<S> Host for BoundHost<S> {
    fn call(
        &mut self,
        _symbol: &str,
        _sig_hash: SigHash,
        args: &[ValueRef<'_>],
        rets: &mut [Value],
        ctx: HostContext<'_, '_>,
    ) -> Result<u64, HostError> {
        let program = ctx.module();
        let table = self
            .tables
            .iter()
            .find(|table| core::ptr::eq(table.program.module(), program))
            .ok_or(HostError::ProgramMismatch)?;
        let (callback, _) = table
            .callbacks
            .get(ctx.host_sig_id().0 as usize)
            .ok_or(HostError::UnknownSymbol)?;
        callback(&mut self.state, args, rets, ctx)
    }

    fn is_synchronous(&self, import: crate::host::HostCallInfo<'_>) -> bool {
        self.tables
            .iter()
            .find(|table| core::ptr::eq(table.program.module(), import.module))
            .and_then(|table| table.callbacks.get(import.id.0 as usize))
            .is_some_and(|&(_, synchronous)| synchronous)
    }

    /// The answer of the callback given to [`Self::with_object_key`], or `None` without one.
    fn object_key(&self, object: Obj) -> Option<u64> {
        self.object_key?(&self.state, object)
    }

    /// The answer of the callback given to [`Self::with_object_conversion`], or `None`
    /// without one.
    fn convert_object(&self, object: Obj, to: HostTypeId) -> Option<Obj> {
        self.convert_object?(&self.state, object, to)
    }

    /// Reads the answer of the callback given to [`Self::with_object_bytes`], or `None`
    /// without one.
    fn object_bytes<R>(&self, object: Obj, read: impl FnOnce(Option<&[u8]>) -> R) -> R {
        read(
            self.object_bytes
                .and_then(|callback| callback(&self.state, object)),
        )
    }

    /// The answer of the reader given to [`Self::with_object_fields`], or `None` without one.
    fn object_field(&self, object: Obj, field: u32) -> Option<Value> {
        self.object_fields?.0(&self.state, object, field)
    }

    /// The answer of the writer given to [`Self::with_object_fields`], or `false` without one.
    fn set_object_field(&mut self, object: Obj, field: u32, value: Value) -> bool {
        self.object_fields
            .is_some_and(|(_, write)| write(&mut self.state, object, field, value))
    }
}

/// Registration rejected without replacing the previous implementation.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RegistrationError {
    /// The symbol already has this complete signature.
    DuplicateSignature {
        /// Symbol being registered.
        symbol: Box<str>,
        /// Signature hash shared by the registrations.
        sig_hash: SigHash,
    },
    /// Distinct signatures for the same symbol have the same hash.
    HashCollision {
        /// Symbol being registered.
        symbol: Box<str>,
        /// Conflicting signature hash.
        sig_hash: SigHash,
    },
}

impl fmt::Display for RegistrationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateSignature { symbol, .. } => {
                write!(f, "duplicate host signature for {symbol}")
            }
            Self::HashCollision { symbol, .. } => {
                write!(f, "host signature hash collision for {symbol}")
            }
        }
    }
}

impl core::error::Error for RegistrationError {}

/// Why a declared import could not be bound.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ImportErrorKind {
    /// No implementation has this symbol.
    UnknownSymbol,
    /// The symbol exists but none of its complete signatures match.
    SignatureMismatch,
}

/// One import that could not be bound, including expected and available signatures.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ImportError {
    /// Module-local import index.
    pub import: HostSigId,
    /// Requested host symbol.
    pub symbol: Box<str>,
    /// Machine-readable failure category.
    pub kind: ImportErrorKind,
    /// Complete signature required by the program.
    pub expected: HostSig,
    /// Signatures available for the symbol; empty when the symbol is unknown.
    pub available: Vec<HostSig>,
    /// Reachable uses in function and bytecode order. Empty for unused imports.
    pub sites: Vec<CodeLocation>,
}

/// One host call rejected by the check passed to [`HostFunctions::bind_checked`].
///
/// [`fmt::Display`] reads like a [`VerifyError`](crate::verifier::VerifyError): the location,
/// then the symbol, then the check's message, as
/// `function #F, pc P (span S), host call SYMBOL: message`. The span is left out when the program
/// records none. [`Self::display_in`] adds the names the program's debug metadata records.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct CallError {
    /// Module-local import index of the called operation.
    pub import: HostSigId,
    /// The called symbol.
    pub symbol: Box<str>,
    /// Function containing the call.
    pub function: FuncId,
    /// Call instruction within its function.
    pub pc: Pc,
    /// Source span of the call, if the program records one.
    pub span: Option<SpanId>,
    /// Why the check rejected the call.
    pub message: Box<str>,
}

impl fmt::Display for CallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "function #{}, pc {}", self.function.0, self.pc)?;
        if let Some(span) = self.span {
            write!(f, " (span {span})")?;
        }
        self.fmt_call(f)
    }
}

impl CallError {
    /// Renders this rejection with what `program`'s debug metadata knows about its location, as
    /// [`VerifyError::display_in`](crate::verifier::VerifyError::display_in) does: the function
    /// name, the nearest label, the span and the instruction.
    ///
    /// ```text
    /// function #0 "paint", pc 3 (label "weathered" + 3, span 7, host_call eff_out=r0, host_sig#0("settings.set"), eff_in=r0, args=[r1], rets=[]), host call settings.set: nothing named "rustiness"
    /// ```
    ///
    /// `program` must be the program that was checked; metadata it lacks is left out.
    #[must_use]
    pub fn display_in<'a>(&'a self, program: &'a Module) -> impl fmt::Display + 'a {
        CallInProgram {
            error: self,
            program,
        }
    }

    /// Writes `, host call SYMBOL: message`, which follows the location.
    fn fmt_call(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, ", host call {}: {}", self.symbol, self.message)
    }
}

/// A [`CallError`] rendered with names from the checked program.
struct CallInProgram<'a> {
    error: &'a CallError,
    program: &'a Module,
}

impl fmt::Display for CallInProgram<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { error, program } = *self;
        write_location(f, program, error.function, Some(error.pc))?;
        error.fmt_call(f)
    }
}

/// Everything rejected by one binding attempt, in program order.
///
/// A failed binding always has at least one entry in `imports` or `calls`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BindingError {
    /// Missing or mismatched imports, in import-ID order.
    pub imports: Vec<ImportError>,
    /// Calls rejected by [`HostFunctions::bind_checked`], in function then bytecode order.
    pub calls: Vec<CallError>,
}

impl fmt::Display for BindingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut sep = "";
        if !self.imports.is_empty() {
            write!(f, "{} host imports could not be bound", self.imports.len())?;
            sep = "; ";
        }
        for import in &self.imports {
            write!(
                f,
                "; import {} ({}) {:?}",
                import.import.0, import.symbol, import.kind
            )?;
        }
        if !self.calls.is_empty() {
            let plural = if self.calls.len() == 1 { "" } else { "s" };
            write!(f, "{sep}{} host call{plural} rejected", self.calls.len())?;
        }
        for call in &self.calls {
            write!(f, "; {call}")?;
        }
        Ok(())
    }
}

impl core::error::Error for BindingError {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::asm::{Asm, FunctionSig, ModuleBuilder, Reg};
    use crate::host::{AccessSink, ResourceKeyRef};
    use crate::module::ValueType;
    use crate::trace::TraceMask;
    use crate::value::FuncId;
    use crate::value::FuncRef;
    use crate::vm::{Limits, Trap, Vm};
    use alloc::vec;

    fn signature() -> HostSig {
        HostSig {
            args: vec![ValueType::I64],
            rets: vec![ValueType::I64],
        }
    }

    fn increment(
        state: &mut i64,
        args: &[ValueRef<'_>],
        rets: &mut [Value],
        mut ctx: HostContext<'_, '_>,
    ) -> Result<u64, HostError> {
        let [ValueRef::I64(value)] = args else {
            return Err(HostError::Failed);
        };
        *state += 1;
        ctx.record_read(ResourceKeyRef::Input("counter"));
        rets[0] = Value::I64(value + *state);
        Ok(0)
    }

    fn program(symbol: &str) -> Arc<VerifiedModule> {
        let mut pb = ModuleBuilder::new();
        let sig = pb.host_sig_for(symbol, signature());
        let mut body = Asm::new();
        body.set_register_types(vec![ValueType::Unit, ValueType::I64, ValueType::I64]);
        body.host_call_sig_id(Reg::EFFECT, sig, Reg::EFFECT, &[Reg(1)], &[Reg(2)]);
        body.ret(Reg::EFFECT, &[Reg(2)]);
        pb.push_function_checked(
            body,
            FunctionSig {
                arg_types: vec![ValueType::I64],
                ret_types: vec![ValueType::I64],
            },
        )
        .unwrap();
        Arc::new(pb.build_verified().unwrap())
    }

    #[test]
    fn clearing_the_fallback_preserves_existing_bindings() {
        let module = program("op");
        let mut functions = HostFunctions::new();
        let mut catalog = HostCatalog::new();
        catalog.push(HostImport::new("op", &[ValueType::I64], &[ValueType::I64]).into());
        functions.set_fallback(catalog, increment);
        assert!(!functions.mark_synchronous_by_signature("op", &signature()));
        let delegated = functions.bind(&module).unwrap();
        functions.clear_fallback();
        assert!(functions.catalog().is_empty());
        assert!(!functions.resolve(&module).can_bind());
        assert!(functions.bind(&module).is_err());

        let mut vm = Vm::new(delegated.with_state(0), Limits::default());
        let unit = vm.install(module).unwrap();
        assert_eq!(
            vm.run(
                FuncRef::new(unit, FuncId(0)),
                &[Value::I64(41)],
                TraceMask::NONE,
                None
            )
            .unwrap(),
            [Value::I64(42)]
        );
    }

    #[test]
    fn runtime_marks_select_only_the_exact_registered_signature() {
        let module = program("op");
        let mut functions = HostFunctions::new();
        let name = alloc::string::String::from("op");
        functions
            .register(name.as_str(), signature(), increment)
            .unwrap();
        let other = HostSig {
            args: vec![],
            rets: vec![],
        };
        assert!(!functions.mark_synchronous_by_signature(&name, &other));
        functions
            .register(name.as_str(), other.clone(), increment)
            .unwrap();
        assert!(functions.mark_synchronous_by_signature(&name, &other));
        assert_eq!(
            functions.resolve(&module).imports[0].route,
            HostRoute::Native { synchronous: false }
        );
        assert!(functions.mark_synchronous_by_signature(&name, &signature()));
        assert_eq!(
            functions.resolve(&module).imports[0].route,
            HostRoute::Native { synchronous: true }
        );
    }

    #[test]
    fn a_native_binding_cannot_force_another_modules_fallback_inline() {
        use crate::vm::{RunStatus, TurnOptions};
        let op = HostImport::new("op", &[ValueType::I64], &[ValueType::I64]);
        let delegated = program("op");
        let mut external = HostCatalog::new();
        external.push(op.into());
        let mut js = HostFunctions::new();
        js.set_fallback(external, increment);
        let mut bindings = js.bind(&delegated).unwrap();
        let mut native = HostFunctions::new();
        native.implement(op, increment).unwrap();
        assert!(native.mark_synchronous(op));
        let other = program("op");
        bindings.bind(&native, &other).unwrap();
        let mut vm = Vm::new(bindings.with_state(0), Limits::default());
        for (module, status) in [
            (delegated, RunStatus::AwaitingHost),
            (other, RunStatus::Complete),
        ] {
            let unit = vm.install(module).unwrap();
            let mut turn = vm
                .start(
                    FuncRef::new(unit, FuncId(0)),
                    &[Value::I64(0)],
                    TurnOptions::default().yield_host_calls(),
                )
                .unwrap();
            assert_eq!(turn.drive(10).unwrap(), status);
        }
    }

    #[test]
    fn mixed_dispatch_and_resolution_agree_without_masking_native_errors() {
        use crate::host_catalog::HostSpec;
        use ValueType::I64;
        let mut b = ModuleBuilder::new();
        let local = HostImport::new("local", &[I64], &[I64]);
        let native = b.host_import(local);
        let external = b.host_sig_for("bundle", signature());
        let f = b
            .declare_function(FunctionSig {
                arg_types: vec![I64],
                ret_types: vec![I64],
            })
            .unwrap();
        let mut a = b.function_asm(f).unwrap();
        let [x] = b.emit_call(&mut a, native, &[Reg(1)]).unwrap();
        let [y] = b.emit_call(&mut a, external, &[x]).unwrap();
        a.ret(Reg::EFFECT, &[y]);
        b.define_function(f, a).unwrap();
        let m = Arc::new(b.build_verified().unwrap());
        let mut functions = HostFunctions::new();
        functions.implement(local, increment).unwrap();
        assert!(functions.mark_synchronous(local));
        let mut js = HostCatalog::new();
        let report = functions.resolve(&m);
        assert!(!report.can_bind());
        assert_eq!(
            report.imports[0].route,
            HostRoute::Native { synchronous: true }
        );
        assert_eq!(report.imports[1].route, HostRoute::Missing);
        assert_eq!(report.imports[1].sites.len(), 1);
        js.push(HostSpec::new("bundle", &[I64], &[I64]));
        functions.set_fallback(js, |state, args, out, ctx| {
            assert_eq!(ctx.host_sig_id(), HostSigId(1));
            *state += 10;
            let [ValueRef::I64(x)] = args else {
                return Err(HostError::Failed);
            };
            out[0] = Value::I64(*x * 2);
            Ok(0)
        });
        let report = functions.resolve(&m);
        assert!(report.can_bind());
        assert_eq!(report.imports[1].route, HostRoute::Deferred);
        let mut bindings = functions.bind(&m).unwrap();
        functions
            .register(
                "bundle",
                HostSig {
                    args: vec![],
                    rets: vec![],
                },
                increment,
            )
            .unwrap();
        assert!(matches!(
            functions.resolve(&m).imports[1].route,
            HostRoute::Incompatible(_)
        ));
        assert!(
            m.check_host_catalog(&functions.catalog(), |_| Ok::<(), &str>(()))
                .is_err()
        );
        assert_eq!(
            functions.bind(&m).unwrap_err().imports[0].sites,
            report.imports[1].sites
        );
        let error = bindings.bind(&functions, &m).unwrap_err();
        assert_eq!(error.imports[0].sites, report.imports[1].sites);
        let mut vm = Vm::new(bindings.with_state(0), Limits::default());
        let unit = vm.install(m).unwrap();
        assert_eq!(
            vm.run(
                FuncRef::new(unit, f),
                &[Value::I64(20)],
                TraceMask::NONE,
                None
            )
            .unwrap(),
            [Value::I64(42)]
        );
        assert_eq!(*vm.host().state(), 11);
    }

    #[test]
    fn binding_reports_all_imports_with_full_expected_and_available_signatures() {
        let mut pb = ModuleBuilder::new();
        let missing = pb.host_sig_for("missing", signature());
        let mismatch = pb.host_sig_for("overloaded", signature());
        pb.host_sig_for("present", signature());
        // All imports are unused; binding validates the complete declared contract.
        let p = Arc::new(pb.build_verified().unwrap());
        let mut functions = HostFunctions::new();
        functions
            .register("present", signature(), increment)
            .unwrap();
        let available = HostSig {
            args: vec![ValueType::Bool],
            rets: vec![ValueType::I64],
        };
        functions
            .register("overloaded", available.clone(), increment)
            .unwrap();
        let error = functions.bind(&p).unwrap_err();
        assert_eq!(error.imports.len(), 2);
        assert_eq!(error.imports[0].import, missing);
        assert_eq!(error.imports[0].kind, ImportErrorKind::UnknownSymbol);
        assert_eq!(error.imports[0].expected, signature());
        assert!(error.imports[0].available.is_empty());
        assert_eq!(error.imports[1].import, mismatch);
        assert_eq!(error.imports[1].kind, ImportErrorKind::SignatureMismatch);
        assert_eq!(error.imports[1].available, [available]);
        assert_eq!(error.imports[1].expected, signature());
        let rejected = p
            .check_host_catalog(&HostCatalog::new(), |_| Ok::<(), &str>(()))
            .unwrap_err();
        assert_eq!(rejected.imports.len(), 3);
        assert!(rejected.imports.iter().all(|e| e.sites.is_empty()));
        assert!(alloc::format!("{error}").contains("missing"));
    }

    #[test]
    fn checked_binding_reports_rejected_calls_with_locations_and_skips_unbound_imports() {
        let str_sig = HostSig {
            args: vec![ValueType::Str],
            rets: vec![],
        };
        let mut pb = ModuleBuilder::new();
        let named = pb.host_sig_for("named", str_sig.clone());
        let missing = pb.host_sig_for("missing", str_sig.clone());
        let f = pb
            .declare_function(FunctionSig {
                arg_types: vec![],
                ret_types: vec![],
            })
            .unwrap();
        let mut a = pb.function_asm(f).unwrap();
        let mut calls = Vec::new();
        for (import, text) in [(named, "good"), (named, "bad"), (missing, "bad")] {
            let r = a.alloc_register(ValueType::Str);
            a.const_pool(r, pb.const_str(text));
            calls.push(a.pc());
            let [] = pb.emit_call(&mut a, import, &[r]).unwrap();
        }
        a.ret(Reg::EFFECT, &[]);
        pb.define_function(f, a).unwrap();
        let p = Arc::new(pb.build_verified().unwrap());

        let mut functions = HostFunctions::<()>::new();
        functions
            .register("named", str_sig, |_, _, _, _| Ok(0))
            .unwrap();
        let mut seen = Vec::new();
        let error = functions
            .bind_checked(&p, |site| {
                seen.push(site.pc());
                match site.arg(0) {
                    Some(ValueRef::Str("bad")) => Err("nothing named \"bad\""),
                    _ => Ok(()),
                }
            })
            .unwrap_err();
        // The call to the unbound import is not checked.
        assert_eq!(seen, calls[..2]);
        assert_eq!(error.imports.len(), 1);
        assert_eq!(error.imports[0].import, missing);
        assert_eq!(
            error.imports[0].sites,
            [CodeLocation {
                func: f,
                pc: calls[2]
            }]
        );
        assert_eq!(error.calls.len(), 1);
        let call = &error.calls[0];
        assert_eq!(
            (call.import, &*call.symbol, call.function, call.pc),
            (named, "named", FuncId(0), calls[1])
        );
        assert_eq!(
            alloc::format!("{call}"),
            alloc::format!(
                "function #0, pc {}, host call named: nothing named \"bad\"",
                calls[1]
            )
        );
        assert!(alloc::format!("{error}").contains("1 host call rejected"));

        functions
            .register(
                "missing",
                HostSig {
                    args: vec![ValueType::Str],
                    rets: vec![],
                },
                |_, _, _, _| Ok(0),
            )
            .unwrap();
        let bindings = functions.bind_checked(&p, |_| Ok::<(), &str>(())).unwrap();
        assert_eq!(bindings.import_count(), 2);
    }

    #[test]
    fn rejected_calls_read_like_verifier_diagnostics() {
        const SET: HostImport = HostImport::new("settings.set", &[ValueType::Str], &[]);
        let mut pb = ModuleBuilder::new();
        let set = pb.host_import(SET);
        let f = pb
            .declare_function(FunctionSig {
                arg_types: vec![],
                ret_types: vec![],
            })
            .unwrap();
        pb.set_function_name(f, "paint").unwrap();
        let mut a = pb.function_asm(f).unwrap();
        let weathered = a.label_named("weathered");
        a.place(weathered).unwrap();
        let r = a.alloc_register(ValueType::Str);
        a.const_pool(r, pb.const_str("rustiness"));
        let pc = a.pc();
        a.span(SpanId::new(7_u64));
        let [] = pb.emit_call(&mut a, set, &[r]).unwrap();
        a.ret(Reg::EFFECT, &[]);
        pb.define_function(f, a).unwrap();
        let p = Arc::new(pb.build_verified().unwrap());

        let mut functions = HostFunctions::<()>::new();
        functions.implement(SET, |_, _, _, _| Ok(0)).unwrap();
        let error = functions
            .bind_checked(&p, |_| Err("nothing named \"rustiness\""))
            .unwrap_err();
        let [call] = &error.calls[..] else {
            panic!("{error}");
        };
        assert_eq!(call.span, Some(SpanId::new(7_u64)));
        assert_eq!(
            alloc::format!("{call}"),
            alloc::format!(
                "function #0, pc {pc} (span 7), host call settings.set: nothing named \"rustiness\""
            )
        );
        assert_eq!(
            alloc::format!("{}", call.display_in(p.module())),
            alloc::format!(
                "function #0 \"paint\", pc {pc} (label \"weathered\" + {pc}, span 7, host_call eff_out=r0, \
                 host_sig#0(\"settings.set\"), eff_in=r0, args=[r1], rets=[]), \
                 host call settings.set: nothing named \"rustiness\""
            )
        );
    }

    #[test]
    fn declared_imports_check_like_binding_without_callbacks() {
        const NAMED: HostImport = HostImport::new("named", &[ValueType::Str], &[]);
        const MISSING: HostImport = HostImport::new("missing", &[ValueType::Str], &[]);
        const NAMED_I64: HostImport = HostImport::new("named", &[ValueType::I64], &[]);
        let mut pb = ModuleBuilder::new();
        let [named, missing] = [NAMED, MISSING].map(|i| pb.host_import(i));
        let f = pb
            .declare_function(FunctionSig {
                arg_types: vec![],
                ret_types: vec![],
            })
            .unwrap();
        let mut a = pb.function_asm(f).unwrap();
        for (import, text) in [(named, "good"), (named, "bad"), (missing, "bad")] {
            let [] = pb.emit_call_with(&mut a, import, (text,)).unwrap();
        }
        a.ret(Reg::EFFECT, &[]);
        pb.define_function(f, a).unwrap();
        let p = Arc::new(pb.build_verified().unwrap());
        let check = |site: &HostCallSite<'_>| match (site.import_in(&[NAMED]), site.arg(0)) {
            (Some(NAMED), Some(ValueRef::Str("bad"))) => Err("nothing named \"bad\""),
            _ => Ok(()),
        };

        // The same rejections as binding with callbacks for `named` only.
        let mut functions = HostFunctions::<()>::new();
        functions.implement(NAMED, |_, _, _, _| Ok(0)).unwrap();
        let bound = functions.bind_checked(&p, check).unwrap_err();
        let checked = p.check_host_calls(&[NAMED], check).unwrap_err();
        assert_eq!(checked, bound);
        let mut mixed = functions.catalog();
        mixed.push(MISSING.into());
        assert_eq!(
            p.check_host_catalog(&mixed, check),
            p.check_host_calls(&[NAMED, MISSING], check)
        );
        assert_eq!(functions.catalog().iter().count(), 1);
        let mut catalog = HostCatalog::new();
        let name = alloc::string::String::from(NAMED.symbol());
        catalog.push(crate::host_catalog::HostSpec::new(
            name,
            NAMED.args(),
            NAMED.rets(),
        ));
        assert_eq!(p.check_host_catalog(&catalog, check).unwrap_err(), checked);
        assert_eq!(checked.imports[0].sites.len(), 1);
        assert_eq!(checked.imports[0].kind, ImportErrorKind::UnknownSymbol);
        assert_eq!(checked.calls.len(), 1);

        let error = p
            .check_host_calls(&[NAMED_I64, MISSING], check)
            .unwrap_err();
        assert_eq!(error.imports.len(), 1);
        assert_eq!(error.imports[0].import, named);
        assert_eq!(error.imports[0].kind, ImportErrorKind::SignatureMismatch);
        assert_eq!(error.imports[0].available, [NAMED_I64.signature()]);
        assert_eq!(error.imports[0].sites.len(), 2);
        let mut catalog = HostCatalog::new();
        catalog.extend([NAMED_I64.into(), MISSING.into()]);
        assert_eq!(p.check_host_catalog(&catalog, check).unwrap_err(), error);
        catalog.push(NAMED.into());
        p.check_host_catalog(&catalog, |_| Ok::<(), &str>(()))
            .unwrap();
        assert!(
            error.calls.is_empty(),
            "calls to a rejected import are not checked"
        );

        assert_eq!(
            p.check_host_calls(&[NAMED, MISSING], check)
                .unwrap_err()
                .calls
                .len(),
            1
        );
        assert!(
            p.check_host_calls(&[NAMED, MISSING], |_| Ok::<(), &str>(()))
                .is_ok()
        );
    }

    #[test]
    fn bindings_and_hosts_own_what_they_dispatch_through() {
        // Bindings stored beside the program they bind, with no borrow between them.
        struct Loaded {
            program: Arc<VerifiedModule>,
            bindings: HostBindings<i64>,
        }
        let mut functions = HostFunctions::new();
        functions
            .register("increment", signature(), increment)
            .unwrap();
        let program = program("increment");
        let loaded = Loaded {
            bindings: functions.bind(&program).unwrap(),
            program,
        };
        let mut vm = Vm::new(loaded.bindings.with_state(0), Limits::default());
        let unit = vm.install(Arc::clone(&loaded.program)).unwrap();
        // The host outlives the bindings it was created from.
        drop(loaded);
        let entry = FuncRef::new(unit, FuncId(0));
        let run =
            |vm: &mut Vm<BoundHost<i64>>| vm.run(entry, &[Value::I64(1)], TraceMask::NONE, None);
        assert_eq!(run(&mut vm).unwrap(), [Value::I64(2)]);
        assert_eq!(*vm.host().state(), 1);
    }

    #[test]
    fn one_import_declaration_feeds_the_program_the_host_and_link_checks() {
        const INCREMENT: HostImport =
            HostImport::new("increment", &[ValueType::I64], &[ValueType::I64]);
        const OVERLOAD: HostImport =
            HostImport::new("increment", &[ValueType::Bool], &[ValueType::I64]);
        assert_eq!(INCREMENT.signature(), signature());

        let mut pb = ModuleBuilder::new();
        let import = pb.host_import(INCREMENT);
        assert_eq!(pb.host_import(INCREMENT), import);
        assert_eq!(pb.host_sig_for("increment", signature()), import);
        let f = pb
            .declare_function(FunctionSig {
                arg_types: vec![],
                ret_types: vec![ValueType::I64],
            })
            .unwrap();
        let mut a = pb.function_asm(f).unwrap();
        let [value] = pb
            .emit_call_with(&mut a, import, (crate::asm::CallArg::I64(41),))
            .unwrap();
        a.ret(Reg::EFFECT, &[value]);
        pb.define_function(f, a).unwrap();
        let p = Arc::new(pb.build_verified().unwrap());

        let mut functions = HostFunctions::new();
        functions.implement(INCREMENT, increment).unwrap();
        assert!(matches!(
            functions.implement(INCREMENT, increment),
            Err(RegistrationError::DuplicateSignature { .. })
        ));
        let bindings = functions
            .bind_checked(&p, |site| {
                if site.calls(INCREMENT) && !site.calls(OVERLOAD) {
                    Ok(())
                } else {
                    Err("unexpected call")
                }
            })
            .unwrap();
        let mut vm = Vm::new(bindings.with_state(0), Limits::default());
        let unit = vm.install(Arc::clone(&p)).unwrap();
        assert_eq!(
            vm.run(FuncRef::new(unit, FuncId(0)), &[], TraceMask::NONE, None)
                .unwrap(),
            [Value::I64(42)]
        );
    }

    #[test]
    fn bound_instances_share_callbacks_but_keep_independent_state_and_access_events() {
        #[derive(Default)]
        struct Reads(usize);
        impl AccessSink for Reads {
            fn read(&mut self, key: ResourceKeyRef<'_>) {
                assert_eq!(key, ResourceKeyRef::Input("counter"));
                self.0 += 1;
            }
            fn write(&mut self, _: ResourceKeyRef<'_>) {
                panic!("unexpected write");
            }
        }
        let p = program("increment");
        let bindings = {
            let mut functions = HostFunctions::new();
            functions
                .register("increment", signature(), increment)
                .unwrap();
            functions.bind(&p).unwrap()
        }; // Binding no longer borrows the definition registry.
        assert_eq!(bindings.import_count(), 1);
        let mut a = Vm::new(bindings.with_state(0), Limits::default());
        let mut b = Vm::new(bindings.with_state(100), Limits::default());
        let unit = a.install(Arc::clone(&p)).unwrap();
        assert_eq!(
            a.run(
                FuncRef::new(unit, FuncId(0)),
                &[Value::I64(40)],
                TraceMask::NONE,
                None
            )
            .unwrap(),
            [Value::I64(41)]
        );
        let unit = b.install(Arc::clone(&p)).unwrap();
        assert_eq!(
            b.run(
                FuncRef::new(unit, FuncId(0)),
                &[Value::I64(40)],
                TraceMask::NONE,
                None
            )
            .unwrap(),
            [Value::I64(141)]
        );
        assert_eq!(*a.host().state(), 1);
        *a.host_mut().state_mut() = 10;
        let mut outputs = Vec::new();
        let mut reads = Reads::default();
        let unit = a.install(Arc::clone(&p)).unwrap();
        a.run_into(
            FuncRef::new(unit, FuncId(0)),
            &[Value::I64(40)],
            &mut outputs,
            TraceMask::NONE,
            None,
            Some(&mut reads),
        )
        .unwrap();
        assert_eq!(outputs, [Value::I64(51)]);
        assert_eq!(reads.0, 1);
        assert_eq!(*b.host().state(), 101);
    }

    const A: HostImport = HostImport::new("a", &[ValueType::I64], &[ValueType::I64]);
    const B: HostImport = HostImport::new("b", &[ValueType::I64], &[ValueType::I64]);
    /// `a` with another signature.
    const A_BOOL: HostImport = HostImport::new("a", &[ValueType::Bool], &[ValueType::I64]);
    const OTHER: HostImport = HostImport::new("other", &[ValueType::I64], &[ValueType::I64]);

    /// Resolves every call in `surface`, recording the result, and returns its argument.
    struct Resolver {
        surface: &'static [HostImport],
        seen: Vec<Option<HostImport>>,
    }

    impl Resolver {
        fn new(surface: &'static [HostImport]) -> Self {
            Self {
                surface,
                seen: Vec::new(),
            }
        }
    }

    impl Host for Resolver {
        fn call(
            &mut self,
            _: &str,
            _: SigHash,
            args: &[ValueRef<'_>],
            rets: &mut [Value],
            ctx: HostContext<'_, '_>,
        ) -> Result<u64, HostError> {
            self.seen.push(ctx.import_in(self.surface));
            let [ValueRef::I64(value)] = args else {
                return Err(HostError::Failed);
            };
            rets[0] = Value::I64(*value);
            Ok(0)
        }
    }

    /// Declares `imports` in order and calls each once, in order, from `(i64) -> i64`.
    fn calling(imports: &[HostImport]) -> Arc<VerifiedModule> {
        let mut pb = ModuleBuilder::new();
        let ids: Vec<HostSigId> = imports.iter().map(|&i| pb.host_import(i)).collect();
        let f = pb
            .declare_function(FunctionSig {
                arg_types: vec![ValueType::I64],
                ret_types: vec![ValueType::I64],
            })
            .unwrap();
        let mut a = pb.function_asm(f).unwrap();
        let mut value = pb.argument(f, 0).unwrap();
        for id in ids {
            [value] = pb.emit_call(&mut a, id, &[value]).unwrap();
        }
        a.ret(Reg::EFFECT, &[value]);
        pb.define_function(f, a).unwrap();
        Arc::new(pb.build_verified().unwrap())
    }

    /// Runs `unit`'s function with `surface` and returns what each call resolved to.
    fn resolve(
        vm: &mut Vm<Resolver>,
        unit: crate::value::UnitId,
        surface: &'static [HostImport],
    ) -> Vec<Option<HostImport>> {
        vm.host_mut().surface = surface;
        vm.run(
            FuncRef::new(unit, FuncId(0)),
            &[Value::I64(1)],
            TraceMask::NONE,
            None,
        )
        .unwrap();
        core::mem::take(&mut vm.host_mut().seen)
    }

    /// An import equal to `import`, with its symbol and signature stored elsewhere.
    fn copy(import: HostImport) -> HostImport {
        HostImport::new(
            alloc::string::String::from(import.symbol()).leak(),
            import.args().to_vec().leak(),
            import.rets().to_vec().leak(),
        )
    }

    #[test]
    fn import_in_finds_the_matching_entry_of_whatever_surface_it_is_given() {
        let program = calling(&[A, B]);
        let mut vm = Vm::new(Resolver::new(&[]), Limits::default());
        let unit = vm.install(Arc::clone(&program)).unwrap();
        let both = [Some(A), Some(B)];

        // The first call scans; the second confirms the remembered entry.
        assert_eq!(resolve(&mut vm, unit, &[OTHER, A, B]), both);
        assert_eq!(resolve(&mut vm, unit, &[OTHER, A, B]), both);
        // Another order, and a surface without `b`.
        assert_eq!(resolve(&mut vm, unit, &[B, A]), both);
        assert_eq!(resolve(&mut vm, unit, &[A]), [Some(A), None]);
        assert_eq!(resolve(&mut vm, unit, &[]), [None, None]);
        // Where `a` was found, `a` with another signature.
        assert_eq!(resolve(&mut vm, unit, &[A, B]), both);
        assert_eq!(resolve(&mut vm, unit, &[A_BOOL, A, B]), both);
        assert_eq!(resolve(&mut vm, unit, &[A_BOOL, OTHER]), [None, None]);

        // Equal imports stored elsewhere match, and the entry returned is the surface's own.
        let copies: &'static [HostImport] = vec![copy(A), copy(B)].leak();
        assert!(!core::ptr::eq(copies[0].symbol(), A.symbol()));
        for _ in 0..2 {
            let found = resolve(&mut vm, unit, copies);
            assert_eq!(found, both);
            for (found, copy) in found.iter().zip(copies) {
                assert!(core::ptr::eq(found.unwrap().symbol(), copy.symbol()));
            }
        }
        assert_eq!(resolve(&mut vm, unit, &[B, A]), both);
    }

    #[test]
    fn import_in_resolves_each_unit_and_vm_on_its_own() {
        // The same import IDs name different imports in the two programs.
        let a_first = calling(&[A, B]);
        let b_first = calling(&[B, A]);
        let mut vm = Vm::new(Resolver::new(&[]), Limits::default());
        let [a_first_unit, b_first_unit, a_first_again] =
            [&a_first, &b_first, &a_first].map(|program| vm.install(Arc::clone(program)).unwrap());
        let mut other = Vm::new(Resolver::new(&[]), Limits::default());
        let a_first_other = other.install(Arc::clone(&a_first)).unwrap();
        for _ in 0..2 {
            assert_eq!(resolve(&mut vm, a_first_unit, &[A, B]), [Some(A), Some(B)]);
            assert_eq!(resolve(&mut vm, b_first_unit, &[A, B]), [Some(B), Some(A)]);
            assert_eq!(resolve(&mut vm, a_first_again, &[B, A]), [Some(A), Some(B)]);
            assert_eq!(resolve(&mut other, a_first_other, &[B]), [None, Some(B)]);
        }
    }

    #[test]
    fn import_in_resolves_yielded_host_calls_in_their_unit() {
        let program = calling(&[A, B]);
        let surface: &'static [HostImport] = &[B, OTHER, A];
        let mut vm = Vm::new(Resolver::new(surface), Limits::default());
        let unit = vm.install(Arc::clone(&program)).unwrap();
        // Remember both imports from ordinary calls first.
        assert_eq!(resolve(&mut vm, unit, surface), [Some(A), Some(B)]);

        let mut turn = vm
            .start(
                FuncRef::new(unit, FuncId(0)),
                &[Value::I64(1)],
                crate::vm::TurnOptions::default().yield_host_calls(),
            )
            .unwrap();
        for expected in [A, B] {
            assert_eq!(turn.drive(100).unwrap(), crate::vm::RunStatus::AwaitingHost);
            let mut request = turn.pending_host_call().unwrap();
            assert_eq!(request.context().import_in(surface), Some(expected));
            assert_eq!(request.context().import_in(&[A_BOOL]), None);
            request.complete(&mut [Value::I64(1)], Ok(0)).unwrap();
        }
    }

    #[test]
    fn program_identity_is_checked_before_a_callback_can_run() {
        let p = program("increment");
        // An equal copy is still different code identity.
        let clone = Arc::new(VerifiedModule::clone(&p));
        let other = program("different");
        let mut functions = HostFunctions::new();
        functions
            .register("increment", signature(), increment)
            .unwrap();
        let bindings = functions.bind(&p).unwrap();
        let mut vm = Vm::new(bindings.with_state(0), Limits::default());
        for wrong in [&clone, &other] {
            let unit = vm.install(Arc::clone(wrong)).unwrap();
            let error = vm
                .run(
                    FuncRef::new(unit, FuncId(0)),
                    &[Value::I64(1)],
                    TraceMask::NONE,
                    None,
                )
                .unwrap_err();
            assert!(matches!(
                error.trap,
                Trap::HostCallFailed {
                    error: HostError::ProgramMismatch,
                    ..
                }
            ));
            assert_eq!(*vm.host().state(), 0);
        }
        let unit = vm.install(Arc::clone(&p)).unwrap();
        assert_eq!(
            vm.run(
                FuncRef::new(unit, FuncId(0)),
                &[Value::I64(1)],
                TraceMask::NONE,
                None
            )
            .unwrap(),
            [Value::I64(2)]
        );
    }

    #[test]
    fn duplicates_and_hash_collisions_do_not_replace_callbacks_and_overloads_bind() {
        fn fail(
            _: &mut i64,
            _: &[ValueRef<'_>],
            _: &mut [Value],
            _: HostContext<'_, '_>,
        ) -> Result<u64, HostError> {
            Err(HostError::Failed)
        }
        let mut functions = HostFunctions::new();
        functions
            .register("increment", signature(), increment)
            .unwrap();
        assert!(matches!(
            functions.register("increment", signature(), fail),
            Err(RegistrationError::DuplicateSignature { .. })
        ));
        let overload = HostSig {
            args: vec![ValueType::Bool],
            rets: vec![ValueType::I64],
        };
        assert!(matches!(
            functions.insert(
                "increment".into(),
                sig_hash(&signature()),
                overload.clone(),
                fail
            ),
            Err(RegistrationError::HashCollision { .. })
        ));
        functions.register("increment", overload, fail).unwrap();
        let p = program("increment");
        let mut colliding = HostFunctions::new();
        colliding
            .insert(
                "increment".into(),
                sig_hash(&signature()),
                HostSig {
                    args: vec![ValueType::Bool],
                    rets: vec![ValueType::I64],
                },
                fail,
            )
            .unwrap();
        assert_eq!(
            colliding.bind(&p).unwrap_err().imports[0].kind,
            ImportErrorKind::SignatureMismatch
        );
        let bindings = functions.bind(&p).unwrap();
        let mut vm = Vm::new(bindings.with_state(0), Limits::default());
        let unit = vm.install(Arc::clone(&p)).unwrap();
        assert_eq!(
            vm.run(
                FuncRef::new(unit, FuncId(0)),
                &[Value::I64(1)],
                TraceMask::NONE,
                None
            )
            .unwrap(),
            [Value::I64(2)]
        );
    }

    #[test]
    fn callbacks_keep_runtime_return_validation_and_fuel_charging() {
        fn wrong_type(
            _: &mut (),
            _: &[ValueRef<'_>],
            rets: &mut [Value],
            _: HostContext<'_, '_>,
        ) -> Result<u64, HostError> {
            rets[0] = Value::Bool(true);
            Ok(0)
        }
        fn costly(
            _: &mut (),
            args: &[ValueRef<'_>],
            rets: &mut [Value],
            _: HostContext<'_, '_>,
        ) -> Result<u64, HostError> {
            rets[0] = args[0].to_value();
            Ok(1_000_000)
        }
        let p = program("increment");
        for (callback, fuel_trap) in [(wrong_type as HostCallback<()>, false), (costly, true)] {
            let mut functions = HostFunctions::new();
            functions
                .register("increment", signature(), callback)
                .unwrap();
            let bindings = functions.bind(&p).unwrap();
            let error = {
                let mut vm = Vm::new(bindings.with_state(()), Limits::default());
                let unit = vm.install(Arc::clone(&p)).unwrap();
                vm.run(
                    FuncRef::new(unit, FuncId(0)),
                    &[Value::I64(1)],
                    TraceMask::NONE,
                    None,
                )
            }
            .unwrap_err();
            if fuel_trap {
                assert!(matches!(error.trap, Trap::FuelExceeded));
            } else {
                assert!(matches!(
                    error.trap,
                    Trap::TypeMismatch {
                        expected: ValueType::I64,
                        actual: ValueType::Bool
                    }
                ));
            }
        }
    }
}
