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
    /// Register a dispatcher for an exact set of external declarations.
    /// Native names always take precedence, even when registered later. Replacing
    /// this catalog affects future bindings only. Delegated imports yield in a
    /// yielding turn. Dispatchers can inspect [`HostContext::host_sig_id`].
    pub fn set_fallback(&mut self, catalog: HostCatalog, callback: HostCallback<S>) {
        self.fallback = Some((catalog, callback));
    }

    /// Removes the external catalog and dispatcher for future bindings.
    /// Previously bound modules keep their dispatchers.
    pub fn clear_fallback(&mut self) {
        self.fallback = None;
    }

    /// Preview [`Self::bind`] without installing a module or invoking a host.
    /// A registered symbol owns every overload of that name. Only names absent from
    /// the registry can be delegated, and each needs an exact external declaration.
    #[must_use]
    pub fn resolve<'a>(&self, module: &'a VerifiedModule) -> HostResolution<'a> {
        let mut imports: Vec<_> = module
            .interface()
            .host_imports()
            .map(|requirement| {
                let hash = module
                    .module()
                    .host_sig(requirement.id)
                    .expect("verified import")
                    .sig_hash;
                let route =
                    match self.select(requirement.symbol, hash, requirement.args, requirement.rets)
                    {
                        Ok((_, route)) => route,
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

    pub(super) fn select(
        &self,
        name: &str,
        hash: SigHash,
        args: &[ValueType],
        rets: &[ValueType],
    ) -> Result<(HostCallback<S>, HostRoute), Option<Vec<HostSig>>> {
        if let Some(overloads) = self.operations.get(name) {
            if let Some(op) = overloads.get(&hash)
                && op.signature.args == args
                && op.signature.rets == rets
            {
                return Ok((
                    op.callback,
                    HostRoute::Native {
                        synchronous: op.synchronous,
                    },
                ));
            }
            return Err(Some(
                overloads.values().map(|op| op.signature.clone()).collect(),
            ));
        }
        let Some((catalog, fallback)) = &self.fallback else {
            return Err(None);
        };
        let candidates = catalog.iter().filter(|spec| spec.symbol.as_ref() == name);
        if candidates
            .clone()
            .any(|spec| spec.args.as_ref() == args && spec.rets.as_ref() == rets)
        {
            return Ok((*fallback, HostRoute::Deferred));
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
