// Copyright 2026 the Execution Tape Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Verified programs installed in one VM store.
//!
//! A [`VerifiedModule`] is immutable shared code. Installing it gives that code a [`UnitId`] in
//! one VM. Execution always enters an installed unit, and every frame runs the unit it entered:
//! installing new code never changes code that is already executing or referenced.
//!
//! Installation interns the program's struct and array types as shapes of the VM heap, so
//! values built by one unit keep their structural meaning in another.
//!
//! Units are never removed. The VM keeps each installed module alive until the VM is dropped;
//! [`Units`] reports how many there are and what they retain.
//!
//! Each unit also owns the current targets of its program's links. [`Vm::relink`] repoints one
//! at a function of any unit with exactly the link's signature, and the unit's `call.link`
//! instructions call the new target from then on.

use super::*;
use crate::aggregates::AggShape;
use crate::contract::{ContractId, ContractTableBuilder};
use crate::host_binding::ImportHint;
use crate::module::{
    CallSigId, ElemTypeId, HostSigId, LinkId, MAX_GUARD_KEYS, StructTypeDef, TagId, TypeId,
};
use crate::value::{ShapeId, TagRef};
use alloc::collections::BTreeMap;
use core::sync::atomic::{AtomicUsize, Ordering};

/// A signature of canonical contracts interned once per VM, so indirect calls compare one integer.
///
/// Indirect calls require the target's exact contract signature, as within one program.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct SigId(u32);

/// Canonical argument and result contracts of one signature.
type SignatureKey = (Box<[ContractId]>, Box<[ContractId]>);

/// A list of canonical contracts interned once per VM.
///
/// Continuations are typed by the values that resume them and the values they finally return.
/// Both change as control suspends to different tags, so they are compared as two lists rather
/// than one interned signature.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct ListId(u32);

impl ListId {
    /// No list; types a continuation table slot that holds no continuation.
    pub(crate) const NONE: Self = Self(u32::MAX);
}

/// Store-wide canonical forms shared by every unit of one VM.
#[derive(Clone, Default)]
pub(crate) struct Canon {
    signatures: BTreeMap<SignatureKey, SigId>,
    lists: BTreeMap<Box<[ContractId]>, ListId>,
    /// Contracts with every nominal type replaced by its heap shape and children canonicalized.
    contracts: ContractTableBuilder,
}

impl Canon {
    fn signature(
        &mut self,
        args: &[ContractId],
        rets: &[ContractId],
    ) -> Result<SigId, InstallError> {
        let key: SignatureKey = (args.into(), rets.into());
        if let Some(&id) = self.signatures.get(&key) {
            return Ok(id);
        }
        let id = u32::try_from(self.signatures.len())
            .map(SigId)
            .map_err(|_| InstallError::CapacityExceeded)?;
        self.signatures.insert(key, id);
        Ok(id)
    }

    fn list(&mut self, contracts: &[ContractId]) -> Result<ListId, InstallError> {
        if let Some(&id) = self.lists.get(contracts) {
            return Ok(id);
        }
        let id = u32::try_from(self.lists.len())
            .map(ListId)
            .map_err(|_| InstallError::CapacityExceeded)?;
        self.lists.insert(contracts.into(), id);
        Ok(id)
    }
}

/// Code and store-local metadata for one installed module.
pub(crate) struct Unit {
    pub(crate) program: Arc<VerifiedModule>,
    /// Heap shape of each program [`TypeId`].
    structs: Box<[ShapeId]>,
    /// Heap shape of each program [`ElemTypeId`].
    arrays: Box<[ShapeId]>,
    /// Store-canonical identity of each program contract.
    contracts: Box<[ContractId]>,
    /// Kind signature of each function called directly.
    direct: Box<[SigId]>,
    /// Kind signature of each function called as a closure body, without its environment.
    closure: Box<[Option<SigId>]>,
    /// Kind signature of each indirect call site signature.
    call_sigs: Box<[SigId]>,
    /// Argument and result lists of each call signature, which also type continuations.
    call_sig_lists: Box<[(ListId, ListId)]>,
    /// VM tag of each program [`crate::module::TagId`].
    tags: Box<[TagRef]>,
    /// Kind signature every target of each program [`LinkId`] must have.
    link_sigs: Box<[SigId]>,
    /// Initial guest selections in link order, retained for replay across relinks.
    guest_imports: Box<[(LinkId, FuncRef)]>,
    /// Current target of each program [`LinkId`], which [`Vm::relink`] repoints.
    links: Box<[FuncRef]>,
    /// Current guard of each guarded program [`LinkId`], which [`Vm::relink_guarded`] sets;
    /// `None` for an unguarded link.
    guards: Box<[Option<LinkGuard>]>,
    /// Calls through each guarded link that took its fallback. Counted while a computation runs,
    /// which reads the unit through a shared reference.
    misses: Box<[AtomicUsize]>,
    /// Where each program [`HostSigId`] was last found by [`crate::host::HostContext::import_in`].
    imports: Box<[ImportHint]>,
}

impl Unit {
    /// The heap shape of a struct type of this unit's program.
    #[inline]
    pub(crate) fn struct_shape(&self, ty: TypeId) -> Option<ShapeId> {
        self.structs.get(ty.0 as usize).copied()
    }

    /// The heap shape of an array element type of this unit's program.
    #[inline]
    pub(crate) fn array_shape(&self, ty: ElemTypeId) -> Option<ShapeId> {
        self.arrays.get(ty.0 as usize).copied()
    }

    /// The VM tag a tag of this unit's program is bound to.
    #[inline]
    pub(crate) fn tag(&self, tag: TagId) -> Option<TagRef> {
        self.tags.get(tag.0 as usize).copied()
    }

    /// This unit's own name for a VM tag, if its program declares or imports it.
    pub(crate) fn local_tag(&self, tag: TagRef) -> Option<TagId> {
        self.tags
            .iter()
            .position(|&bound| bound == tag)
            .map(|index| TagId(u32::try_from(index).expect("verified tag count")))
    }

    /// The function `link` of this unit's program currently names.
    ///
    /// A verified `call.link` names a link of its program, and relinking only accepts
    /// installed functions, so the target always exists.
    #[inline]
    pub(crate) fn link(&self, link: LinkId) -> FuncRef {
        self.links[link.0 as usize]
    }

    /// The guard of a guarded link of this unit's program; `None` for an unguarded link.
    #[inline]
    pub(crate) fn guard(&self, link: LinkId) -> Option<LinkGuard> {
        self.guards[link.0 as usize]
    }

    /// Counts a call through guarded `link` that took its fallback.
    #[inline]
    pub(crate) fn count_miss(&self, link: LinkId) {
        // Execution has the VM to itself, so no other count can intervene.
        let misses = &self.misses[link.0 as usize];
        misses.store(
            misses.load(Ordering::Relaxed).saturating_add(1),
            Ordering::Relaxed,
        );
    }

    /// Where the host last found an import of this unit's program in its surface.
    #[inline]
    pub(crate) fn import_hint(&self, import: HostSigId) -> Option<&ImportHint> {
        self.imports.get(import.0 as usize)
    }

    /// The store-canonical identity of a verified contract of this unit's program.
    #[inline]
    pub(crate) fn canonical(&self, contract: ContractId) -> ContractId {
        self.contracts[contract.0 as usize]
    }

    /// The canonical argument and result lists of a call signature of this unit's program.
    #[inline]
    pub(crate) fn call_sig_lists(&self, call_sig: CallSigId) -> (ListId, ListId) {
        self.call_sig_lists[call_sig.0 as usize]
    }

    /// Whether `callee` of this unit can be the target of `call_sig` in `caller`.
    #[inline]
    pub(crate) fn accepts_call(
        &self,
        callee: FuncId,
        closure: bool,
        caller: &Self,
        call_sig: CallSigId,
    ) -> bool {
        let actual = if closure {
            self.closure.get(callee.0 as usize).copied().flatten()
        } else {
            self.direct.get(callee.0 as usize).copied()
        };
        actual.is_some() && actual == caller.call_sigs.get(call_sig.0 as usize).copied()
    }

    fn metadata_bytes(&self) -> usize {
        size_of::<Self>()
            + size_of_val(&*self.structs)
            + size_of_val(&*self.arrays)
            + size_of_val(&*self.contracts)
            + size_of_val(&*self.direct)
            + size_of_val(&*self.closure)
            + size_of_val(&*self.call_sigs)
            + size_of_val(&*self.call_sig_lists)
            + size_of_val(&*self.tags)
            + size_of_val(&*self.link_sigs)
            + size_of_val(&*self.guest_imports)
            + size_of_val(&*self.links)
            + size_of_val(&*self.guards)
            + size_of_val(&*self.misses)
            + size_of_val(&*self.imports)
    }

    /// Interns `program`'s struct and array types in `heap`, and its contracts and signatures
    /// in `canon`.
    fn new(
        program: Arc<VerifiedModule>,
        heap: &mut AggHeap,
        canon: &mut Canon,
    ) -> Result<Self, InstallError> {
        let source = program.module();
        let types = &source.types;
        let mut intern = |shape| {
            heap.intern_shape(shape)
                .map_err(|_| InstallError::CapacityExceeded)
        };
        let structs: Box<[ShapeId]> = types
            .structs
            .iter()
            .map(|st| {
                let names = types
                    .struct_field_name_ids(st)
                    .expect("verified struct field names");
                let field_names = names
                    .iter()
                    .map(|&name| {
                        String::from(types.field_name_str(name).expect("verified field name"))
                    })
                    .collect();
                let field_types = types
                    .struct_field_types(st)
                    .expect("verified struct field types")
                    .to_vec();
                intern(AggShape::Struct(StructTypeDef {
                    field_names,
                    field_types,
                }))
            })
            .collect::<Result<_, _>>()?;
        let arrays: Box<[ShapeId]> = types
            .array_elems
            .iter()
            .map(|&element| intern(AggShape::Array(element)))
            .collect::<Result<_, _>>()?;
        let contracts = canonical_contracts(source, &structs, &arrays, &mut canon.contracts)?;
        let canonical = |ids: &[ContractId]| -> Vec<ContractId> {
            ids.iter().map(|id| contracts[id.0 as usize]).collect()
        };
        let mut direct = Vec::with_capacity(source.functions.len());
        let mut closure = Vec::with_capacity(source.functions.len());
        for function in &source.functions {
            let local = source.verified_contracts(function.arg_types);
            let args = canonical(local);
            let rets = canonical(source.verified_contracts(function.ret_types));
            direct.push(canon.signature(&args, &rets)?);
            let environment = local
                .first()
                .is_some_and(|&first| source.contracts.kind(first) == Some(ValueType::Agg));
            closure.push(if environment {
                Some(canon.signature(&args[1..], &rets)?)
            } else {
                None
            });
        }
        let mut call_sigs = Vec::with_capacity(source.call_sigs.len());
        let mut call_sig_lists = Vec::with_capacity(source.call_sigs.len());
        for entry in &source.call_sigs {
            let args = canonical(
                source
                    .call_sig_arg_contracts(entry)
                    .expect("verified call signature"),
            );
            let rets = canonical(
                source
                    .call_sig_ret_contracts(entry)
                    .expect("verified call signature"),
            );
            call_sigs.push(canon.signature(&args, &rets)?);
            call_sig_lists.push((canon.list(&args)?, canon.list(&rets)?));
        }
        let link_sigs = source
            .links
            .iter()
            .map(|link| call_sigs[link.call_sig.0 as usize])
            .collect();
        let imports = source
            .host_sigs
            .iter()
            .map(|_| ImportHint::default())
            .collect();
        Ok(Self {
            program,
            structs,
            arrays,
            contracts,
            direct: direct.into(),
            closure: closure.into(),
            call_sigs: call_sigs.into(),
            call_sig_lists: call_sig_lists.into(),
            tags: Box::default(),
            link_sigs,
            guest_imports: Box::default(),
            links: Box::default(),
            guards: Box::default(),
            misses: Box::default(),
            imports,
        })
    }
}

/// Maps each program contract to its canonical form, child before parent.
fn canonical_contracts(
    program: &Module,
    structs: &[ShapeId],
    arrays: &[ShapeId],
    canon: &mut ContractTableBuilder,
) -> Result<Box<[ContractId]>, InstallError> {
    let mut ids: Vec<ContractId> = Vec::with_capacity(program.contracts.len());
    let mut members = Vec::new();
    let mut fields = Vec::new();
    for (_, contract) in program.contracts.iter() {
        let map = |id: ContractId| ids[id.0 as usize];
        let canonical = match contract {
            Contract::Kind(kind) => Contract::Kind(kind),
            Contract::Tuple(slots) => {
                members.clear();
                members.extend(slots.iter().map(|slot| slot.map(map)));
                Contract::Tuple(&members)
            }
            Contract::Struct { type_id, fields: f } => {
                fields.clear();
                fields.extend(f.iter().copied().map(map));
                Contract::Struct {
                    type_id: TypeId(structs[type_id.0 as usize].0),
                    fields: &fields,
                }
            }
            Contract::Array {
                elem_type_id,
                element,
            } => Contract::Array {
                elem_type_id: ElemTypeId(arrays[elem_type_id.0 as usize].0),
                element: map(element),
            },
            Contract::Function { args, rets } | Contract::Closure { args, rets } => {
                fields.clear();
                fields.extend(args.iter().chain(rets).copied().map(map));
                let (args, rets) = fields.split_at(args.len());
                if matches!(contract, Contract::Function { .. }) {
                    Contract::Function { args, rets }
                } else {
                    Contract::Closure { args, rets }
                }
            }
        };
        ids.push(
            canon
                .intern(canonical)
                .map_err(|_| InstallError::CapacityExceeded)?,
        );
    }
    Ok(ids.into())
}

/// One tag of a VM, raised by `throw` and `suspend`.
pub(crate) struct Tag {
    name: Box<str>,
    /// Payload storage kinds.
    kinds: Box<[ValueType]>,
    /// Canonical payload contracts, compared when a unit imports the tag.
    payload: Box<[ContractId]>,
    /// Canonical contracts of the values resuming a suspension, compared on import.
    results: Box<[ContractId]>,
    /// Storage kinds of [`Self::results`].
    result_kinds: Box<[ValueType]>,
    /// Interned [`Self::results`], the input type of a continuation suspended to this tag.
    pub(crate) results_list: ListId,
    /// The unit and local tag that define it, whose contracts check host payloads.
    pub(crate) definer: Option<(UnitId, TagId)>,
}

impl Tag {
    pub(crate) fn name(&self) -> &str {
        &self.name
    }
    pub(crate) fn kinds(&self) -> &[ValueType] {
        &self.kinds
    }
    pub(crate) fn result_kinds(&self) -> &[ValueType] {
        &self.result_kinds
    }
}

/// One change to a VM's units and tags, in the order it happened.
///
/// [`Units::log`] lists them. Repeating the same installs and tag definitions in the same order
/// in a fresh VM reproduces every [`UnitId`] and [`TagRef`], which is how replay rebuilds a
/// recorded VM. Relinks are not logged: they change no identity, and [`Units::links`] reports
/// the current targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum StoreEvent {
    /// [`Vm::install`] created this unit.
    Installed(UnitId),
    /// [`Vm::define_tag`] created this tag.
    DefinedTag(TagRef),
}

/// The VM's append-only table of installed units.
#[derive(Default)]
pub(crate) struct UnitTable {
    units: Vec<Unit>,
    canon: Canon,
    tags: Vec<Tag>,
    /// Tags that programs can import, by name.
    defined: BTreeMap<Box<str>, TagRef>,
    /// Installs and tag definitions in order.
    log: Vec<StoreEvent>,
}

impl fmt::Debug for UnitTable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UnitTable")
            .field("units", &self.units.len())
            .finish_non_exhaustive()
    }
}

impl UnitTable {
    #[inline]
    pub(crate) fn get(&self, unit: UnitId) -> Option<&Unit> {
        self.units.get(unit.0 as usize)
    }

    /// A unit this VM issued. Units are never removed, so a frame always names an existing
    /// unit. Values come from outside the VM too: resolve their units with [`Self::get`].
    #[inline]
    pub(crate) fn unit(&self, unit: UnitId) -> &Unit {
        &self.units[unit.0 as usize]
    }

    /// A tag this VM issued, or `None`.
    #[inline]
    pub(crate) fn tag(&self, tag: TagRef) -> Option<&Tag> {
        self.tags.get(tag.0 as usize)
    }

    /// Check the complete binding domain before interning any module types.
    fn guest_bindings(
        &self,
        program: &VerifiedModule,
        bindings: &[(LinkId, FuncRef)],
    ) -> Result<Vec<(LinkId, FuncRef)>, InstallError> {
        let links = &program.module().links;
        let mut imports = bindings.to_vec();
        imports.sort_unstable_by_key(|&(link, _)| link);
        for (i, &(link, target)) in imports.iter().enumerate() {
            if !links
                .get(link.0 as usize)
                .is_some_and(|slot| slot.target.is_none())
            {
                return Err(InstallError::UnexpectedBinding(link));
            }
            if i > 0 && imports[i - 1].0 == link {
                return Err(InstallError::DuplicateBinding(link));
            }
            self.get(target.unit)
                .filter(|u| (target.func.0 as usize) < u.direct.len())
                .ok_or(InstallError::UnknownTarget { link, target })?;
        }
        let mut sorted = imports.iter();
        for (index, slot) in links.iter().enumerate() {
            if slot.target.is_none()
                && sorted.next().map(|(link, _)| link.0 as usize) != Some(index)
            {
                return Err(InstallError::MissingImport(LinkId(
                    u32::try_from(index).expect("verified link index"),
                )));
            }
        }
        Ok(imports)
    }

    fn check_targets(
        &self,
        unit: &Unit,
        imports: &[(LinkId, FuncRef)],
    ) -> Result<(), InstallError> {
        for &(link, target) in imports {
            let callee = self.unit(target.unit);
            if callee.direct[target.func.0 as usize] != unit.link_sigs[link.0 as usize] {
                return Err(InstallError::SignatureMismatch {
                    link,
                    target,
                    difference: link_difference(unit, link, callee, target.func),
                });
            }
        }
        Ok(())
    }

    /// Installs `program`, requiring every imported tag to be defined.
    pub(crate) fn install(
        &mut self,
        program: Arc<VerifiedModule>,
        heap: &mut AggHeap,
        bindings: &[(LinkId, FuncRef)],
    ) -> Result<UnitId, InstallError> {
        let id = u32::try_from(self.units.len())
            .ok()
            .filter(|&id| id < u32::MAX)
            .map(UnitId)
            .ok_or(InstallError::CapacityExceeded)?;
        let imports = self.guest_bindings(&program, bindings)?;
        let mut unit = Unit::new(program, heap, &mut self.canon)?;
        self.check_targets(&unit, &imports)?;
        let links = &unit.program.module().links;
        let mut selected = imports.iter();
        unit.links = links
            .iter()
            .map(|slot| match slot.target {
                Some(func) => FuncRef::new(id, func),
                None => selected.next().expect("validated import in link order").1,
            })
            .collect();
        unit.guest_imports = imports.into();
        unit.tags = self.bind_tags(id, &unit)?;
        unit.guards = links
            .iter()
            .map(|link| link.guard.map(|_| LinkGuard::Unfilled))
            .collect();
        unit.misses = links.iter().map(|_| AtomicUsize::new(0)).collect();
        self.units.push(unit);
        self.log.push(StoreEvent::Installed(id));
        Ok(id)
    }

    /// Binds every tag of `unit`'s program: imports to defined tags, others to new tags.
    ///
    /// Imports are resolved before any tag is created, so a rejected install creates no tag.
    fn bind_tags(&mut self, id: UnitId, unit: &Unit) -> Result<Box<[TagRef]>, InstallError> {
        let program = unit.program.module();
        let declared = |tag: TagId| {
            let entry = program.tag(tag).expect("verified tag");
            let name = program.tag_name(tag).expect("verified tag name");
            let canonical = |contracts: &[ContractId]| -> Box<[ContractId]> {
                contracts
                    .iter()
                    .map(|&contract| unit.canonical(contract))
                    .collect()
            };
            let payload = canonical(program.tag_payload_contracts(entry).expect("verified tag"));
            let results = canonical(program.tag_result_contracts(entry).expect("verified tag"));
            let kinds = |kinds: crate::contract::ContractKinds<'_>| -> Box<[ValueType]> {
                kinds.iter().copied().collect()
            };
            let payload_kinds = kinds(program.tag_payload(entry).expect("verified tag payload"));
            let result_kinds = kinds(program.tag_results(entry).expect("verified tag results"));
            (name, payload, results, payload_kinds, result_kinds)
        };
        let mut bound: Vec<Option<TagRef>> = vec![None; program.tags.len()];
        for &import in &program.tag_imports {
            let (name, payload, results, _, _) = declared(import);
            match self.defined.get(name) {
                Some(&tag)
                    if self.tags[tag.0 as usize].payload == payload
                        && self.tags[tag.0 as usize].results == results =>
                {
                    bound[import.0 as usize] = Some(tag);
                }
                Some(_) => return Err(InstallError::TagPayloadMismatch { name: name.into() }),
                None => return Err(InstallError::UnresolvedTag { name: name.into() }),
            }
        }
        self.tags
            .len()
            .checked_add(program.tags.len())
            .filter(|&end| u32::try_from(end).is_ok())
            .ok_or(InstallError::CapacityExceeded)?;
        for (index, slot) in bound.iter_mut().enumerate() {
            if slot.is_some() {
                continue;
            }
            let local = TagId(u32::try_from(index).expect("verified tag count"));
            let (name, payload, results, kinds, result_kinds) = declared(local);
            let tag = TagRef(u32::try_from(self.tags.len()).expect("checked tag capacity"));
            let results_list = self.canon.list(&results)?;
            self.tags.push(Tag {
                name: name.into(),
                kinds,
                payload,
                results,
                result_kinds,
                results_list,
                definer: Some((id, local)),
            });
            *slot = Some(tag);
        }
        Ok(bound
            .into_iter()
            .map(|tag| tag.expect("bound tag"))
            .collect())
    }

    /// Points `link` of `unit` at `target`, returning the target it replaces.
    ///
    /// The target must be an installed function whose canonical signature is the link's.
    pub(crate) fn relink(
        &mut self,
        unit: UnitId,
        link: LinkId,
        target: FuncRef,
    ) -> Result<FuncRef, RelinkError> {
        if self.guard_of(unit, link)?.is_some() {
            return Err(RelinkError::Guarded { unit, link });
        }
        self.repoint(unit, link, target)
    }

    /// Sets the guard of guarded `link` of `unit` and points the link at `target`, returning
    /// the guard and target they replace.
    ///
    /// The guard's keys must be as many as the link compares, and the target an installed
    /// function whose canonical signature is the link's.
    pub(crate) fn relink_guarded(
        &mut self,
        unit: UnitId,
        link: LinkId,
        guard: LinkGuard,
        target: FuncRef,
    ) -> Result<(LinkGuard, FuncRef), RelinkError> {
        let Some(previous) = self.guard_of(unit, link)? else {
            return Err(RelinkError::Unguarded { unit, link });
        };
        let expected = self.units[unit.0 as usize].program.module().links[link.0 as usize]
            .guard
            .map_or(0, |guard| guard.key_count as usize);
        if let LinkGuard::Keys(keys) = guard
            && keys.len() != expected
        {
            return Err(RelinkError::GuardKeys {
                unit,
                link,
                expected,
                actual: keys.len(),
            });
        }
        let replaced = self.repoint(unit, link, target)?;
        self.units[unit.0 as usize].guards[link.0 as usize] = Some(guard);
        Ok((previous, replaced))
    }

    /// The guard of `link` of `unit`, which must exist; `None` when the link is unguarded.
    fn guard_of(&self, unit: UnitId, link: LinkId) -> Result<Option<LinkGuard>, RelinkError> {
        self.get(unit)
            .ok_or(RelinkError::UnknownUnit(unit))?
            .guards
            .get(link.0 as usize)
            .copied()
            .ok_or(RelinkError::UnknownLink { unit, link })
    }

    /// Points `link` of `unit` at `target` after checking the target's signature.
    fn repoint(
        &mut self,
        unit: UnitId,
        link: LinkId,
        target: FuncRef,
    ) -> Result<FuncRef, RelinkError> {
        let owner = self.get(unit).ok_or(RelinkError::UnknownUnit(unit))?;
        let expected = *owner
            .link_sigs
            .get(link.0 as usize)
            .ok_or(RelinkError::UnknownLink { unit, link })?;
        let callee = self
            .get(target.unit)
            .filter(|callee| (target.func.0 as usize) < callee.direct.len())
            .ok_or(RelinkError::UnknownTarget(target))?;
        if callee.direct[target.func.0 as usize] != expected {
            return Err(RelinkError::SignatureMismatch {
                unit,
                link,
                target,
                difference: link_difference(owner, link, callee, target.func),
            });
        }
        let slot = &mut self.units[unit.0 as usize].links[link.0 as usize];
        Ok(core::mem::replace(slot, target))
    }

    /// Defines a tag that programs import by `name`.
    pub(crate) fn define_tag(
        &mut self,
        name: &str,
        kinds: &[ValueType],
        result_kinds: &[ValueType],
    ) -> Result<TagRef, TagError> {
        if self.defined.contains_key(name) {
            return Err(TagError::DuplicateName { name: name.into() });
        }
        for &kind in kinds.iter().chain(result_kinds) {
            match kind {
                ValueType::Exn => return Err(TagError::ExceptionPayload),
                ValueType::Cont => return Err(TagError::ContinuationPayload),
                _ => {}
            }
        }
        let tag = u32::try_from(self.tags.len())
            .map(TagRef)
            .map_err(|_| TagError::CapacityExceeded)?;
        let mut intern = |kinds: &[ValueType]| -> Result<Box<[ContractId]>, TagError> {
            kinds
                .iter()
                .map(|&kind| {
                    self.canon
                        .contracts
                        .intern(Contract::Kind(kind))
                        .map_err(|_| TagError::CapacityExceeded)
                })
                .collect()
        };
        let payload = intern(kinds)?;
        let results = intern(result_kinds)?;
        let results_list = self
            .canon
            .list(&results)
            .map_err(|_| TagError::CapacityExceeded)?;
        self.tags.push(Tag {
            name: name.into(),
            kinds: kinds.into(),
            payload,
            results,
            result_kinds: result_kinds.into(),
            results_list,
            definer: None,
        });
        self.defined.insert(name.into(), tag);
        self.log.push(StoreEvent::DefinedTag(tag));
        Ok(tag)
    }
}

/// Why a tag could not be defined.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TagError {
    /// A tag with this name is already defined in the VM.
    DuplicateName {
        /// The requested name.
        name: Box<str>,
    },
    /// An exception reference cannot be part of a payload or its results.
    ExceptionPayload,
    /// A continuation reference cannot be part of a payload or its results.
    ContinuationPayload,
    /// The VM cannot represent another tag.
    CapacityExceeded,
}

impl fmt::Display for TagError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateName { name } => write!(f, "tag \"{name}\" is already defined"),
            Self::ExceptionPayload => {
                f.write_str("a tag payload or result cannot hold an exception reference")
            }
            Self::ContinuationPayload => {
                f.write_str("a tag payload or result cannot hold a continuation reference")
            }
            Self::CapacityExceeded => f.write_str("VM tag capacity exhausted"),
        }
    }
}

impl core::error::Error for TagError {}

/// The first place a rejected target's canonical signature differs from its link's.
fn link_difference(owner: &Unit, link: LinkId, callee: &Unit, func: FuncId) -> LinkMismatch {
    let program = owner.program.module();
    let entry = program.link(link).expect("verified link");
    let signature = program.call_sig(entry.call_sig).expect("verified link");
    let canonical = |unit: &Unit, ids: &[ContractId]| -> Vec<ContractId> {
        ids.iter().map(|&id| unit.canonical(id)).collect()
    };
    let expected_args = canonical(owner, program.call_sig_arg_contracts(signature).unwrap());
    let expected_rets = canonical(owner, program.call_sig_ret_contracts(signature).unwrap());
    let target = callee.program.module();
    let function = &target.functions[func.0 as usize];
    let actual_args = canonical(callee, target.verified_contracts(function.arg_types));
    let actual_rets = canonical(callee, target.verified_contracts(function.ret_types));
    if expected_args.len() != actual_args.len() {
        return LinkMismatch::ArgumentCount {
            expected: expected_args.len(),
            actual: actual_args.len(),
        };
    }
    if expected_rets.len() != actual_rets.len() {
        return LinkMismatch::ResultCount {
            expected: expected_rets.len(),
            actual: actual_rets.len(),
        };
    }
    let first = |expected: &[ContractId], actual: &[ContractId]| {
        expected.iter().zip(actual).position(|(a, b)| a != b)
    };
    match first(&expected_args, &actual_args) {
        Some(index) => LinkMismatch::Argument(index),
        None => LinkMismatch::Result(first(&expected_rets, &actual_rets).unwrap_or(0)),
    }
}

/// Where a relink target's signature first differs from its link's.
///
/// Signatures are compared as the VM interns them: struct and array types by heap shape, so
/// equal layouts from different programs agree. There is no variance.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum LinkMismatch {
    /// The target takes a different number of arguments.
    ArgumentCount {
        /// The link's argument count.
        expected: usize,
        /// The target's argument count.
        actual: usize,
    },
    /// The target returns a different number of results.
    ResultCount {
        /// The link's result count.
        expected: usize,
        /// The target's result count.
        actual: usize,
    },
    /// This argument's contract differs.
    Argument(usize),
    /// This result's contract differs.
    Result(usize),
}

impl fmt::Display for LinkMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ArgumentCount { expected, actual } => {
                write!(
                    f,
                    "it takes {actual} arguments where the link takes {expected}"
                )
            }
            Self::ResultCount { expected, actual } => {
                write!(
                    f,
                    "it returns {actual} results where the link returns {expected}"
                )
            }
            Self::Argument(index) => write!(f, "argument {index} has a different contract"),
            Self::Result(index) => write!(f, "result {index} has a different contract"),
        }
    }
}

/// The keys a guarded link's guard holds: one per key its callers pass.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct GuardKeys {
    len: u8,
    keys: [u64; MAX_GUARD_KEYS],
}

impl GuardKeys {
    /// These keys, or `None` for no keys or more than [`MAX_GUARD_KEYS`].
    #[must_use]
    pub fn new(keys: &[u64]) -> Option<Self> {
        if !(1..=MAX_GUARD_KEYS).contains(&keys.len()) {
            return None;
        }
        let mut stored = [0; MAX_GUARD_KEYS];
        stored[..keys.len()].copy_from_slice(keys);
        Some(Self {
            len: u8::try_from(keys.len()).expect("at most MAX_GUARD_KEYS keys"),
            keys: stored,
        })
    }

    /// The keys, in the order callers pass them.
    #[must_use]
    pub fn as_slice(&self) -> &[u64] {
        &self.keys[..usize::from(self.len)]
    }

    /// How many keys there are.
    #[must_use]
    #[expect(clippy::len_without_is_empty, reason = "guard keys are never empty")]
    pub fn len(&self) -> usize {
        usize::from(self.len)
    }
}

impl fmt::Debug for GuardKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.as_slice()).finish()
    }
}

/// Which calls through a guarded link reach its target; the others take its fallback.
///
/// Non-exhaustive: guards that hold several key tuples may follow.
///
/// A guarded link is an inline cache: its guard starts [`Self::Unfilled`], the embedding fills
/// it with the keys a missed call reported and the method they select, and may give up on keys
/// for a site that sees too many, pointing it at a general dispatcher.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum LinkGuard {
    /// Every call takes the fallback.
    Unfilled,
    /// Calls with exactly these keys reach the target.
    Keys(GuardKeys),
    /// Every call reaches the target, without comparing keys: the embedding judged the site
    /// megamorphic.
    Megamorphic,
}

/// One guarded link of an installed unit, as [`Units::guarded_link`] reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct GuardedLink {
    /// The link of the unit's program.
    pub link: LinkId,
    /// How many keys its callers pass.
    pub key_count: usize,
    /// Which calls reach the target.
    pub guard: LinkGuard,
    /// The function calls the guard admits reach.
    pub target: FuncRef,
    /// The function the other calls reach: the declared fallback, in the same unit.
    pub fallback: FuncRef,
    /// Calls that took the fallback since the unit was installed, saturating.
    pub misses: u64,
}

/// Why a link could not be repointed. A rejected relink changes nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RelinkError {
    /// The VM did not install this unit.
    UnknownUnit(UnitId),
    /// The unit's program declares no such link.
    UnknownLink {
        /// The unit.
        unit: UnitId,
        /// The requested link.
        link: LinkId,
    },
    /// The target names a unit the VM did not install, or a function its program lacks.
    UnknownTarget(FuncRef),
    /// The link is guarded: set its guard and target together with [`Vm::relink_guarded`].
    Guarded {
        /// The unit.
        unit: UnitId,
        /// The link.
        link: LinkId,
    },
    /// The link is not guarded: repoint it with [`Vm::relink`].
    Unguarded {
        /// The unit.
        unit: UnitId,
        /// The link.
        link: LinkId,
    },
    /// The guard holds another number of keys than the link compares.
    GuardKeys {
        /// The unit.
        unit: UnitId,
        /// The link.
        link: LinkId,
        /// Keys the link compares.
        expected: usize,
        /// Keys the guard holds.
        actual: usize,
    },
    /// The target's signature is not exactly the link's.
    ///
    /// Callers were verified against the link's signature, so only an identical canonical
    /// signature keeps them sound; there is no variance.
    SignatureMismatch {
        /// The unit.
        unit: UnitId,
        /// The link.
        link: LinkId,
        /// The rejected target.
        target: FuncRef,
        /// Where the target's signature first differs.
        difference: LinkMismatch,
    },
}

impl fmt::Display for RelinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownUnit(unit) => write!(f, "unit {} is not installed", unit.0),
            Self::UnknownLink { unit, link } => {
                write!(f, "unit {} has no link#{link}", unit.0)
            }
            Self::UnknownTarget(target) => write!(
                f,
                "relink target f{} of unit {} is not installed",
                target.func.0, target.unit.0
            ),
            Self::Guarded { unit, link } => write!(
                f,
                "link#{link} of unit {} is guarded; relink it with its guard",
                unit.0
            ),
            Self::Unguarded { unit, link } => {
                write!(f, "link#{link} of unit {} is not guarded", unit.0)
            }
            Self::GuardKeys {
                unit,
                link,
                expected,
                actual,
            } => write!(
                f,
                "link#{link} of unit {} compares {expected} keys, the guard holds {actual}",
                unit.0
            ),
            Self::SignatureMismatch {
                unit,
                link,
                target,
                difference,
            } => write!(
                f,
                "link#{link} of unit {} cannot name f{} of unit {}: {difference}",
                unit.0, target.func.0, target.unit.0
            ),
        }
    }
}

impl core::error::Error for RelinkError {}

/// Why a program could not be installed.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum InstallError {
    /// No binding was supplied for a required guest import.
    MissingImport(LinkId),
    /// More than one target was supplied for this guest import.
    DuplicateBinding(LinkId),
    /// A binding names an unknown link or one with a local target.
    UnexpectedBinding(LinkId),
    /// The selected guest function does not exist in this VM.
    UnknownTarget {
        /// Import slot in the module.
        link: LinkId,
        /// Supplied function.
        target: FuncRef,
    },
    /// The selected function has different contracts.
    SignatureMismatch {
        /// Import slot in the module.
        link: LinkId,
        /// Supplied function.
        target: FuncRef,
        /// First difference from the required signature.
        difference: LinkMismatch,
    },
    /// The VM cannot represent another unit.
    CapacityExceeded,
    /// The program imports a tag that is not defined in the VM.
    UnresolvedTag {
        /// The imported tag name.
        name: Box<str>,
    },
    /// The program imports a defined tag but declares a different payload or results for it.
    TagPayloadMismatch {
        /// The imported tag name.
        name: Box<str>,
    },
}

impl fmt::Display for InstallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingImport(link) => write!(f, "missing guest import link#{}", link.0),
            Self::DuplicateBinding(link) => write!(f, "duplicate binding for link#{}", link.0),
            Self::UnexpectedBinding(link) => write!(f, "link#{} is not a guest import", link.0),
            Self::UnknownTarget { link, target } => {
                write!(f, "unknown target {target:?} for link#{}", link.0)
            }
            Self::SignatureMismatch {
                link,
                target,
                difference,
            } => write!(
                f,
                "guest import link#{} cannot bind {target:?}: {difference}",
                link.0
            ),
            Self::CapacityExceeded => f.write_str("VM unit capacity exhausted"),
            Self::UnresolvedTag { name } => write!(f, "imported tag \"{name}\" is not defined"),
            Self::TagPayloadMismatch { name } => {
                write!(f, "imported tag \"{name}\" declares a different payload")
            }
        }
    }
}

impl core::error::Error for InstallError {}

/// Read-only view of the units installed in one VM.
#[derive(Clone, Copy)]
pub struct Units<'a> {
    table: &'a UnitTable,
}

impl fmt::Debug for Units<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Units")
            .field("len", &self.len())
            .finish_non_exhaustive()
    }
}

impl<'a> Units<'a> {
    /// Number of installed units, including units no frame or value still references.
    #[must_use]
    pub fn len(&self) -> usize {
        self.table.units.len()
    }

    /// Whether nothing has been installed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.table.units.is_empty()
    }

    /// The program installed as `unit`, or `None` for an ID this VM did not issue.
    #[must_use]
    pub fn module(&self, unit: UnitId) -> Option<&'a Arc<VerifiedModule>> {
        self.table.get(unit).map(|unit| &unit.program)
    }

    /// Bytes of VM-owned metadata for all units, excluding the shared programs themselves.
    ///
    /// Shapes live in the VM heap; see [`crate::aggregates::AggHeap::shape_count`].
    #[must_use]
    pub fn metadata_bytes(&self) -> usize {
        self.table.units.iter().map(Unit::metadata_bytes).sum()
    }

    /// The VM tag bound to `tag` of `unit`'s program.
    #[must_use]
    pub fn tag(&self, unit: UnitId, tag: TagId) -> Option<TagRef> {
        self.table.get(unit)?.tag(tag)
    }

    /// The name of a VM tag.
    #[must_use]
    pub fn tag_name(&self, tag: TagRef) -> Option<&'a str> {
        self.table.tag(tag).map(Tag::name)
    }

    /// The payload storage kinds of a VM tag.
    #[must_use]
    pub fn tag_payload(&self, tag: TagRef) -> Option<&'a [ValueType]> {
        self.table.tag(tag).map(Tag::kinds)
    }

    /// The storage kinds of the values that resume a suspension to a VM tag.
    ///
    /// Empty for a tag defined without results, as every exception tag is.
    #[must_use]
    pub fn tag_results(&self, tag: TagRef) -> Option<&'a [ValueType]> {
        self.table.tag(tag).map(Tag::result_kinds)
    }

    /// Every tag of `unit`'s program, in [`TagId`] order, bound to its VM tag.
    #[must_use]
    pub fn tags(&self, unit: UnitId) -> Option<&'a [TagRef]> {
        self.table.get(unit).map(|unit| &*unit.tags)
    }

    /// Initial guest bindings in link order. See [`Self::links`] for current targets.
    #[must_use]
    pub fn guest_imports(&self, unit: UnitId) -> Option<&'a [(LinkId, FuncRef)]> {
        self.table.get(unit).map(|unit| &*unit.guest_imports)
    }

    /// The function each link of `unit`'s program currently names, in [`LinkId`] order.
    ///
    /// Names and signatures are in the unit's program: see [`crate::module::Module::link`]
    /// and [`crate::module::Module::link_name`].
    #[must_use]
    pub fn links(&self, unit: UnitId) -> Option<&'a [FuncRef]> {
        self.table.get(unit).map(|unit| &*unit.links)
    }

    /// The current guard of each link of `unit`'s program, in [`LinkId`] order: `None` for an
    /// unguarded link.
    #[must_use]
    pub fn link_guards(&self, unit: UnitId) -> Option<&'a [Option<LinkGuard>]> {
        self.table.get(unit).map(|unit| &*unit.guards)
    }

    /// Guarded `link` of `unit`: its guard, target, fallback and misses, or `None` when the
    /// unit or a guarded link does not exist.
    #[must_use]
    pub fn guarded_link(&self, unit: UnitId, link: LinkId) -> Option<GuardedLink> {
        let owner = self.table.get(unit)?;
        let guard = (*owner.guards.get(link.0 as usize)?)?;
        let declared = owner.program.module().link(link)?.guard?;
        Some(GuardedLink {
            link,
            key_count: declared.key_count as usize,
            guard,
            target: owner.links[link.0 as usize],
            fallback: FuncRef::new(unit, declared.fallback),
            misses: u64::try_from(owner.misses[link.0 as usize].load(Ordering::Relaxed))
                .unwrap_or(u64::MAX),
        })
    }

    /// Every guarded link of `unit`, as [`Self::guarded_link`] reports it, in [`LinkId`] order.
    pub fn guarded_links(&self, unit: UnitId) -> impl Iterator<Item = GuardedLink> + 'a {
        let units = *self;
        let count = self.table.get(unit).map_or(0, |unit| unit.guards.len());
        (0..count).filter_map(move |index| {
            units.guarded_link(
                unit,
                LinkId(u32::try_from(index).expect("verified link count")),
            )
        })
    }

    /// Qualifies a verified export with the selected installation.
    #[must_use]
    pub fn export(&self, unit: UnitId, name: &str) -> Option<FuncRef> {
        Some(FuncRef::new(unit, self.module(unit)?.export(name)?))
    }

    /// Returns the installed default entry, if declared.
    #[must_use]
    pub fn entry(&self, unit: UnitId) -> Option<FuncRef> {
        Some(FuncRef::new(unit, self.module(unit)?.entry()?))
    }

    /// Installs and tag definitions in the order they happened.
    #[must_use]
    pub fn log(&self) -> &'a [StoreEvent] {
        &self.table.log
    }

    /// The defined tag that programs import by `name`.
    #[must_use]
    pub fn defined_tag(&self, name: &str) -> Option<TagRef> {
        self.table.defined.get(name).copied()
    }

    /// Installed units in installation order.
    pub fn iter(&self) -> impl ExactSizeIterator<Item = (UnitId, &'a Arc<VerifiedModule>)> + 'a {
        self.table.units.iter().enumerate().map(|(index, unit)| {
            let index = u32::try_from(index).expect("install bounds unit IDs to u32");
            (UnitId(index), &unit.program)
        })
    }
}

impl<H: Host> Vm<H> {
    /// Installs `program` as a new unit of this VM and returns its identity.
    ///
    /// Use [`Self::install_with_imports`] for a module with required guest functions.
    ///
    /// Installation executes no code and spends no execution budget. It interns the program's
    /// struct and array types as shapes of this VM's heap. Every call creates a distinct unit,
    /// including for a program that is already installed. The VM retains the
    /// program until the VM is dropped; no unit is ever removed. Already running or suspended
    /// frames keep the units they entered, so installing replacement code never changes them.
    ///
    /// Each tag the program declares becomes a new VM tag, so two installs of one program throw
    /// distinct exceptions. Each tag it imports binds to the tag defined under that name with
    /// [`Self::define_tag`]; an undefined name or a different payload rejects the install, which
    /// then creates no unit and no tag. Shapes it interned stay in the heap, as shapes always do.
    pub fn install(
        &mut self,
        program: impl Into<Arc<VerifiedModule>>,
    ) -> Result<UnitId, InstallError> {
        self.install_with_imports(program, &[])
    }

    /// Checks every required guest binding without installing the module or
    /// retaining new shapes, contracts or tags. This uses temporary copies of
    /// canonical type indexes to apply exactly the installation rules. It does
    /// not check tag imports or guarantee capacity for a later install.
    ///
    /// Prefer [`Self::install_with_imports`] directly when installation is wanted.
    pub fn check_guest_imports(
        &self,
        module: &Arc<VerifiedModule>,
        bindings: &[(LinkId, FuncRef)],
    ) -> Result<(), InstallError> {
        let imports = self.units.guest_bindings(module, bindings)?;
        if imports.is_empty() {
            return Ok(());
        }
        let mut shapes = self.memory.aggs().empty_with_shapes();
        let mut canon = self.units.canon.clone();
        let unit = Unit::new(module.clone(), &mut shapes, &mut canon)?;
        self.units.check_targets(&unit, &imports)
    }

    /// Installs a module with one explicit target per required guest import.
    ///
    /// Resolve [`crate::verifier::ModuleInterface::guest_imports`] against already
    /// installed functions, for example via [`Units::export`]. Order is immaterial.
    /// The VM checks exact canonical signatures, including contracts, before publishing
    /// the unit or its tags. Missing, duplicate and unknown bindings fail before
    /// interning. A signature or tag mismatch can retain interned types. Use
    /// [`Self::check_guest_imports`] to preview guest bindings without retaining types.
    /// [`Self::relink`] can later change individual targets.
    pub fn install_with_imports(
        &mut self,
        program: impl Into<Arc<VerifiedModule>>,
        bindings: &[(LinkId, FuncRef)],
    ) -> Result<UnitId, InstallError> {
        self.units
            .install(program.into(), self.memory.aggs_mut(), bindings)
    }

    /// Defines a tag that installed modules can import by `name`.
    ///
    /// The payload has these storage kinds and no further contracts; a program importing the
    /// tag must declare exactly that payload. Names are unique among defined tags, and tags are
    /// never removed. Hosts throw the returned tag with [`crate::host::HostError::throw`].
    pub fn define_tag(&mut self, name: &str, payload: &[ValueType]) -> Result<TagRef, TagError> {
        self.units.define_tag(name, payload, &[])
    }

    /// Defines a tag that suspensions resume with `results`, for programs to import by `name`.
    ///
    /// Units that import the tag suspend to each other's handlers with `suspend` and resume
    /// with `results`, which, like the payload, are storage kinds without further contracts. An
    /// importing program must declare exactly this payload and these results. Otherwise this
    /// behaves as [`Self::define_tag`]; such a tag can also be thrown.
    pub fn define_tag_with_results(
        &mut self,
        name: &str,
        payload: &[ValueType],
        results: &[ValueType],
    ) -> Result<TagRef, TagError> {
        self.units.define_tag(name, payload, results)
    }

    /// Points `link` of `unit` at `target` and returns the function it named before.
    ///
    /// `call.link` instructions of `unit` call `target` from their next execution; the
    /// instructions and their callers are not verified again. That is sound because the target
    /// must have exactly the link's signature: the canonical contracts every unit of this VM
    /// interns the same way, compared as `call.indirect` compares them. `target` may belong to
    /// any installed unit, and runs that unit's program. Activations that already entered the
    /// previous target keep running it.
    ///
    /// Relinking executes no code, spends no execution budget and allocates nothing: it
    /// overwrites one entry of the unit's link table, which [`Units::metadata_bytes`] counts.
    /// No history is kept, so repeated relinking does not grow the VM; a recording snapshots
    /// the targets when its turn starts. A rejected relink changes nothing.
    pub fn relink(
        &mut self,
        unit: UnitId,
        link: LinkId,
        target: FuncRef,
    ) -> Result<FuncRef, RelinkError> {
        self.units.relink(unit, link, target)
    }

    /// Inspects the units installed in this VM.
    #[must_use]
    pub fn units(&self) -> Units<'_> {
        Units { table: &self.units }
    }

    /// Sets the guard of guarded `link` of `unit` and points the link at `target`, returning
    /// the guard and target they replace.
    ///
    /// This is [`Self::relink`] for a link declared with
    /// [`crate::asm::ModuleBuilder::declare_guarded_link`]: `call.link.guard` instructions of
    /// `unit` call `target` from their next execution when their keys match `guard`, and the
    /// link's fallback otherwise. Filling a guard with the keys a missed call passed and the
    /// method they select makes the site an inline cache; [`LinkGuard::Unfilled`] empties it
    /// again, for example when new code replaces the methods it cached, and
    /// [`LinkGuard::Megamorphic`] sends every call to `target`, for a site that sees too many
    /// keys. The target is checked exactly as for [`Self::relink`], so callers stay sound
    /// whatever the guard holds; the guard decides only which of two verified functions runs.
    ///
    /// [`Keys`](LinkGuard::Keys) must hold as many keys as the link compares. Relinking an
    /// unguarded link this way is refused, as is [`Self::relink`] of a guarded one. Like
    /// [`Self::relink`] this runs no code and keeps no history; [`Units::guarded_link`] reports
    /// the guard with the calls that missed it, and recordings snapshot guards with targets. A
    /// rejected relink changes nothing.
    pub fn relink_guarded(
        &mut self,
        unit: UnitId,
        link: LinkId,
        guard: LinkGuard,
        target: FuncRef,
    ) -> Result<(LinkGuard, FuncRef), RelinkError> {
        self.units.relink_guarded(unit, link, guard, target)
    }
}
