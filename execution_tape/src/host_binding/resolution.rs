// Copyright 2026 the Execution Tape Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Bind a mixed native and delegated surface with identical preview and dispatch rules.

use super::*;
use crate::verifier::HostRequirement;

/// The dispatch decision for one declared import.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum HostRoute {
    /// A registered operation with the exact signature.
    Native {
        /// Runs inline even when a turn yields host calls.
        synchronous: bool,
    },
    /// Exact external declaration. The dispatcher is responsible for implementation.
    Deferred,
    /// No declaration for this symbol.
    Missing,
    /// Signatures offered by the owner of this name.
    Incompatible(Vec<HostSig>),
}

/// One import and its statically reachable uses across all functions.
#[derive(Clone, Debug)]
pub struct ResolvedImport<'a> {
    /// Exact declaration, including the import ID.
    pub requirement: HostRequirement<'a>,
    /// Selected owner or reason for rejection.
    pub route: HostRoute,
    /// Sites reachable from their own function entries. Empty for unused declarations.
    pub sites: Vec<CodeLocation>,
}

/// Whole-module host resolution in import ID order. This does not run any callbacks.
#[derive(Clone, Debug)]
pub struct HostResolution<'a> {
    /// All declarations, including unused ones.
    pub imports: Vec<ResolvedImport<'a>>,
}

impl HostResolution<'_> {
    /// All declarations can bind given a dispatcher for deferred operations.
    /// This establishes no guarantee about runtime callback behavior.
    #[must_use]
    pub fn can_bind(&self) -> bool {
        self.imports
            .iter()
            .all(|i| matches!(i.route, HostRoute::Native { .. } | HostRoute::Deferred))
    }
}

impl<S> HostFunctions<S> {
    /// Preview [`Self::bind_with_fallback`] without installing a module or invoking a host.
    /// A registered symbol owns every overload of that name. Only names absent from
    /// the registry can be delegated, and each needs an exact external declaration.
    #[must_use]
    pub fn resolve<'a>(
        &self,
        module: &'a VerifiedModule,
        external: &HostCatalog,
    ) -> HostResolution<'a> {
        let mut imports: Vec<_> = module
            .interface()
            .host_imports()
            .map(|requirement| {
                let hash = module
                    .module()
                    .host_sig(requirement.id)
                    .expect("verified import")
                    .sig_hash;
                let route = match self.select(
                    requirement.symbol,
                    hash,
                    requirement.args,
                    requirement.rets,
                    Some(external),
                ) {
                    Ok(Some(op)) => HostRoute::Native {
                        synchronous: op.synchronous,
                    },
                    Ok(None) => HostRoute::Deferred,
                    Err(None) => HostRoute::Missing,
                    Err(Some(available)) => HostRoute::Incompatible(available),
                };
                ResolvedImport {
                    requirement,
                    route,
                    sites: Vec::new(),
                }
            })
            .collect();
        for site in module.host_call_sites().iter() {
            imports[site.import().0 as usize].sites.push(CodeLocation {
                func: site.function(),
                pc: site.pc(),
            });
        }
        HostResolution { imports }
    }

    /// Bind native operations and explicitly declared external signatures.
    /// The fallback receives [`HostContext::host_sig_id`] and [`HostContext::module`].
    /// Delegated operations can yield and each still uses the normal host ABI.
    /// A missing or mismatched declaration rejects the entire binding.
    pub fn bind_with_fallback(
        &self,
        module: &Arc<VerifiedModule>,
        external: &HostCatalog,
        fallback: HostCallback<S>,
    ) -> Result<HostBindings<S>, BindingError> {
        Ok(HostBindings {
            tables: Arc::from([self.mixed_table(module, external, fallback)?]),
        })
    }

    fn mixed_table(
        &self,
        module: &Arc<VerifiedModule>,
        external: &HostCatalog,
        fallback: HostCallback<S>,
    ) -> Result<Table<S>, BindingError> {
        let callbacks = resolve_imports(module.module(), |name, hash, args, rets| {
            self.select(name, hash, args, rets, Some(external))
                .map(|operation| operation.map_or(fallback, |op| op.callback))
        })
        .map_err(|mut error| {
            check_calls(module, &mut error.imports, |_| Ok::<(), &str>(()));
            error
        })?;
        Ok(self.make_table(module, callbacks))
    }

    pub(super) fn select(
        &self,
        name: &str,
        hash: SigHash,
        args: &[ValueType],
        rets: &[ValueType],
        delegated: Option<&HostCatalog>,
    ) -> Result<Option<&Operation<S>>, Option<Vec<HostSig>>> {
        if let Some(overloads) = self.operations.get(name) {
            if let Some(op) = overloads.get(&hash)
                && op.signature.args == args
                && op.signature.rets == rets
            {
                return Ok(Some(op));
            }
            return Err(Some(
                overloads.values().map(|op| op.signature.clone()).collect(),
            ));
        }
        let Some(catalog) = delegated else {
            return Err(None);
        };
        let candidates = catalog.iter().filter(|spec| spec.symbol.as_ref() == name);
        if candidates
            .clone()
            .any(|spec| spec.args.as_ref() == args && spec.rets.as_ref() == rets)
        {
            return Ok(None);
        }
        let available: Vec<_> = candidates
            .map(|spec| HostSig {
                args: spec.args.to_vec(),
                rets: spec.rets.to_vec(),
            })
            .collect();
        Err((!available.is_empty()).then_some(available))
    }
}

impl<S> HostBindings<S> {
    /// Add or replace one module's mixed binding. Failure leaves all tables unchanged.
    pub fn bind_with_fallback(
        &mut self,
        functions: &HostFunctions<S>,
        module: &Arc<VerifiedModule>,
        external: &HostCatalog,
        fallback: HostCallback<S>,
    ) -> Result<(), BindingError> {
        self.replace_table(functions.mixed_table(module, external, fallback)?);
        Ok(())
    }
}
