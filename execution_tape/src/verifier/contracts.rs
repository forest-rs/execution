// Copyright 2026 the Execution Tape Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Flow-sensitive value refinements. Source contracts stay borrowed; derived facts are interned.

pub(super) mod inspection;

use super::*;
use crate::contract::{
    Contract, ContractHasher, ContractId, ContractMismatch, ContractPath, ContractViolation,
};
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::hash::{Hash, Hasher};

use crate::contract::AggDescriptor as AggType;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Fact {
    Kind(ValueType),
    Refined(u32),
}

impl Fact {
    fn register(state: &RefinementState, types: RegisterTypes<'_>, reg: u32) -> Self {
        let kind = types.get(Reg(reg)).expect("checked register");
        if matches!(kind, ValueType::Agg | ValueType::Func | ValueType::Closure) {
            state
                .refinement(reg as usize)
                .copied()
                .map(Self::Refined)
                .unwrap_or(Self::Kind(kind))
        } else {
            Self::Kind(kind)
        }
    }
}

#[derive(Debug)]
enum Node {
    Source(ContractId),
    Tuple(Vec<Option<Fact>>),
    Struct(TypeId, Vec<Option<Fact>>),
    Array(ElemTypeId, Fact),
    Function(FuncId),
    Indirect {
        signature: CallSigId,
        kind: CallableKind,
    },
    Closure(Fact),
}

#[derive(Clone, Copy)]
enum Members<'a> {
    Facts(&'a [Option<Fact>]),
    Tuple(&'a [Option<ContractId>], &'a BTreeMap<ContractId, Fact>),
    Struct(&'a [ContractId], &'a BTreeMap<ContractId, Fact>),
    One(Fact),
    Signature(
        &'a [ContractId],
        &'a [ContractId],
        &'a BTreeMap<ContractId, Fact>,
    ),
    Registers(&'a [u32], RegisterTypes<'a>, &'a RefinementState),
}
impl Members<'_> {
    fn len(self) -> usize {
        match self {
            Self::Facts(v) => v.len(),
            Self::Signature(args, rets, _) => args.len() + rets.len(),
            Self::Tuple(v, _) => v.len(),
            Self::Struct(v, _) => v.len(),
            Self::One(_) => 1,
            Self::Registers(regs, _, _) => regs.len(),
        }
    }
    fn get(self, index: usize) -> Option<Fact> {
        match self {
            Self::Facts(v) => v.get(index).copied().flatten(),
            Self::Signature(args, rets, map) => if index < args.len() {
                args.get(index)
            } else {
                rets.get(index - args.len())
            }
            .map(|id| map[id]),
            Self::Tuple(v, map) => v.get(index).copied().flatten().map(|id| map[&id]),
            Self::Struct(v, map) => v.get(index).map(|id| map[id]),
            Self::One(fact) => (index == 0).then_some(fact),
            Self::Registers(regs, types, state) => regs
                .get(index)
                .map(|&reg| Fact::register(state, types, reg)),
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum CallableKind {
    Function,
    Closure,
}
impl CallableKind {
    fn from_kind(kind: ValueType) -> Self {
        match kind {
            ValueType::Func => Self::Function,
            ValueType::Closure => Self::Closure,
            _ => unreachable!("callable kind"),
        }
    }
    fn value_type(self) -> ValueType {
        match self {
            Self::Function => ValueType::Func,
            Self::Closure => ValueType::Closure,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Descriptor {
    Aggregate(AggType),
    Callable { kind: CallableKind, args: u32 },
}
impl Descriptor {
    fn kind(self) -> ValueType {
        match self {
            Self::Aggregate(_) => ValueType::Agg,
            Self::Callable { kind, .. } => kind.value_type(),
        }
    }
}
#[derive(Clone, Copy)]
struct View<'a> {
    descriptor: Descriptor,
    members: Members<'a>,
}
impl View<'_> {
    fn closure(self) -> Option<Self> {
        let Descriptor::Callable {
            kind: CallableKind::Function,
            args,
        } = self.descriptor
        else {
            return None;
        };
        let args = args.checked_sub(1)?;
        let members = match self.members {
            Members::Signature(args, rets, map) => Members::Signature(args.get(1..)?, rets, map),
            Members::Facts(values) => Members::Facts(values.get(1..)?),
            _ => unreachable!("signature members"),
        };
        Some(Self {
            descriptor: Descriptor::Callable {
                kind: CallableKind::Closure,
                args,
            },
            members,
        })
    }
    fn hash(self) -> u64 {
        let mut hash = ContractHasher(0xcbf2_9ce4_8422_2325);
        self.descriptor.hash(&mut hash);
        self.members.len().hash(&mut hash);
        for index in 0..self.members.len() {
            self.members.get(index).hash(&mut hash);
        }
        hash.finish()
    }
    fn same(self, other: Self) -> bool {
        self.descriptor == other.descriptor
            && self.members.len() == other.members.len()
            && (0..self.members.len()).all(|i| self.members.get(i) == other.members.get(i))
    }
    fn child(self, index: usize) -> Option<Fact> {
        self.members.get(
            if matches!(
                self.descriptor,
                Descriptor::Aggregate(AggType::Array { .. })
            ) {
                0
            } else {
                index
            },
        )
    }
}

struct Check {
    expected: ContractId,
    actual: Fact,
    next: usize,
    entered: bool,
    /// Whether some part of this check is left to the VM: a value whose shape no fact knows.
    dynamic: bool,
}

struct Arena<'a> {
    program: &'a Program,
    nodes: Vec<Node>,
    previous: Vec<u32>,
    heads: BTreeMap<u64, u32>,
    imported: BTreeMap<ContractId, Fact>,
    function_facts: BTreeMap<u32, Fact>,
    indirect_facts: BTreeMap<(u32, CallableKind), Fact>,
    common_cache: BTreeMap<(Fact, Fact), Option<Fact>>,
    replacements: Vec<(u32, Fact)>,
    check_frames: Vec<Check>,
    check_path: Vec<ContractPath>,
    /// Checked pairs without contradiction, and whether each left a dynamic obligation.
    check_proven: BTreeMap<(ContractId, Fact), bool>,
    import_pending: Vec<(ContractId, bool)>,
    common_pending: Vec<((Fact, Fact), bool)>,
}
impl<'a> Arena<'a> {
    fn new(program: &'a Program) -> Self {
        Self {
            program,
            nodes: Vec::new(),
            previous: Vec::new(),
            heads: BTreeMap::new(),
            imported: BTreeMap::new(),
            function_facts: BTreeMap::new(),
            indirect_facts: BTreeMap::new(),
            common_cache: BTreeMap::new(),
            replacements: Vec::new(),
            check_frames: Vec::new(),
            check_path: Vec::new(),
            check_proven: BTreeMap::new(),
            import_pending: Vec::new(),
            common_pending: Vec::new(),
        }
    }
    fn view_node<'b>(&'b self, node: &'b Node) -> View<'b> {
        let aggregate = |descriptor, members| View {
            descriptor: Descriptor::Aggregate(descriptor),
            members,
        };
        match node {
            Node::Source(id) => match self.program.contracts.get(*id).expect("verified contract") {
                Contract::Tuple(v) => aggregate(
                    AggType::Tuple {
                        arity: u32::try_from(v.len()).expect("verified address space"),
                    },
                    Members::Tuple(v, &self.imported),
                ),
                Contract::Struct { type_id, fields } => aggregate(
                    AggType::Struct { type_id },
                    Members::Struct(fields, &self.imported),
                ),
                Contract::Array {
                    elem_type_id,
                    element,
                } => aggregate(
                    AggType::Array { elem_type_id },
                    Members::One(self.imported[&element]),
                ),
                Contract::Function { args, rets } | Contract::Closure { args, rets } => View {
                    descriptor: Descriptor::Callable {
                        kind: CallableKind::from_kind(self.program.contracts.kind(*id).unwrap()),
                        args: u32::try_from(args.len()).expect("signature arity"),
                    },
                    members: Members::Signature(args, rets, &self.imported),
                },
                Contract::Kind(_) => unreachable!(),
            },
            Node::Tuple(v) => aggregate(
                AggType::Tuple {
                    arity: u32::try_from(v.len()).expect("verified address space"),
                },
                Members::Facts(v),
            ),
            Node::Struct(type_id, v) => {
                aggregate(AggType::Struct { type_id: *type_id }, Members::Facts(v))
            }
            Node::Array(elem_type_id, fact) => aggregate(
                AggType::Array {
                    elem_type_id: *elem_type_id,
                },
                Members::One(*fact),
            ),
            Node::Function(function) => {
                let function = &self.program.functions[function.0 as usize];
                let args = self.program.verified_contracts(function.arg_types);
                let rets = self.program.verified_contracts(function.ret_types);
                View {
                    descriptor: Descriptor::Callable {
                        kind: CallableKind::Function,
                        args: u32::try_from(args.len()).expect("signature arity"),
                    },
                    members: Members::Signature(args, rets, &self.imported),
                }
            }
            Node::Indirect { signature, kind } => {
                let entry = &self.program.call_sigs[signature.0 as usize];
                let args = self.program.verified_contracts(entry.args);
                let rets = self.program.verified_contracts(entry.rets);
                View {
                    descriptor: Descriptor::Callable {
                        kind: *kind,
                        args: u32::try_from(args.len()).expect("signature arity"),
                    },
                    members: Members::Signature(args, rets, &self.imported),
                }
            }
            Node::Closure(function) => self
                .view(*function)
                .expect("known function")
                .closure()
                .expect("environment argument"),
        }
    }
    fn view(&self, fact: Fact) -> Option<View<'_>> {
        match fact {
            Fact::Refined(id) => Some(self.view_node(&self.nodes[id as usize])),
            Fact::Kind(_) => None,
        }
    }
    fn kind(&self, fact: Fact) -> ValueType {
        match fact {
            Fact::Kind(kind) => kind,
            Fact::Refined(_) => self.view(fact).unwrap().descriptor.kind(),
        }
    }
    fn find(&self, view: View<'_>) -> Option<Fact> {
        let hash = view.hash();
        let mut candidate = self.heads.get(&hash).copied().unwrap_or(u32::MAX);
        while candidate != u32::MAX {
            if view.same(self.view_node(&self.nodes[candidate as usize])) {
                return Some(Fact::Refined(candidate));
            }
            candidate = self.previous[candidate as usize];
        }
        None
    }
    fn intern(&mut self, node: Node) -> Fact {
        let view = self.view_node(&node);
        if let Some(fact) = self.find(view) {
            return fact;
        }
        let hash = view.hash();
        let previous = self.heads.get(&hash).copied().unwrap_or(u32::MAX);
        let id = u32::try_from(self.nodes.len()).expect("shape fact address space");
        self.nodes.push(node);
        self.previous.push(previous);
        self.heads.insert(hash, id);
        Fact::Refined(id)
    }
    fn construction(
        &mut self,
        descriptor: AggType,
        regs: &[u32],
        types: RegisterTypes<'_>,
        state: &RefinementState,
    ) -> Fact {
        let view = View {
            descriptor: Descriptor::Aggregate(descriptor),
            members: Members::Registers(regs, types, state),
        };
        if let Some(fact) = self.find(view) {
            return fact;
        }
        let fields = (0..regs.len())
            .map(|index| view.members.get(index))
            .collect();
        self.intern(match descriptor {
            AggType::Tuple { .. } => Node::Tuple(fields),
            AggType::Struct { type_id } => Node::Struct(type_id, fields),
            _ => unreachable!(),
        })
    }
    fn import(&mut self, root: ContractId) -> Fact {
        if let Some(&fact) = self.imported.get(&root) {
            return fact;
        }
        let mut pending = core::mem::take(&mut self.import_pending);
        pending.push((root, false));
        while let Some((id, ready)) = pending.pop() {
            if self.imported.contains_key(&id) {
                continue;
            }
            let contract = self.program.contracts.get(id).expect("verified contract");
            if let Contract::Kind(kind) = contract {
                self.imported.insert(id, Fact::Kind(kind));
                continue;
            }
            if ready {
                let fact = self.intern(Node::Source(id));
                self.imported.insert(id, fact);
                continue;
            }
            pending.push((id, true));
            match contract {
                Contract::Tuple(members) => {
                    pending.extend(members.iter().flatten().map(|&id| (id, false)));
                }
                Contract::Struct { fields, .. } => {
                    pending.extend(fields.iter().map(|&id| (id, false)));
                }
                Contract::Array { element, .. } => pending.push((element, false)),
                Contract::Function { args, rets } | Contract::Closure { args, rets } => {
                    pending.extend(args.iter().chain(rets).map(|&id| (id, false)));
                }
                Contract::Kind(_) => unreachable!(),
            }
        }
        self.import_pending = pending;
        self.imported[&root]
    }
    fn common(&mut self, a: Fact, b: Fact) -> Option<Fact> {
        if a == b {
            return Some(a);
        }
        if self.kind(a) != self.kind(b) {
            return None;
        }
        fn key(a: Fact, b: Fact) -> (Fact, Fact) {
            if a <= b { (a, b) } else { (b, a) }
        }
        let root = key(a, b);
        if let Some(&common) = self.common_cache.get(&root) {
            return common;
        }
        let mut pending = core::mem::take(&mut self.common_pending);
        pending.push((root, false));
        while let Some(((a, b), ready)) = pending.pop() {
            let pair = (a, b);
            if self.common_cache.contains_key(&pair) {
                continue;
            }
            if a == b {
                self.common_cache.insert(pair, Some(a));
                continue;
            }
            if self.kind(a) != self.kind(b) {
                self.common_cache.insert(pair, None);
                continue;
            }
            let views = self
                .view(a)
                .zip(self.view(b))
                .filter(|(a, b)| a.descriptor == b.descriptor);
            let Some((left, right)) = views else {
                self.common_cache
                    .insert(pair, Some(Fact::Kind(self.kind(a))));
                continue;
            };
            if matches!(left.descriptor, Descriptor::Callable { .. }) {
                self.common_cache
                    .insert(pair, Some(Fact::Kind(left.descriptor.kind())));
                continue;
            }
            if !ready {
                pending.push((pair, true));
                for index in 0..left.members.len() {
                    if let (Some(a), Some(b)) = (left.members.get(index), right.members.get(index))
                    {
                        pending.push((key(a, b), false));
                    }
                }
                continue;
            }
            let fields: Vec<_> = (0..left.members.len())
                .map(|index| {
                    left.members
                        .get(index)
                        .zip(right.members.get(index))
                        .and_then(|(a, b)| self.common_cache[&key(a, b)])
                })
                .collect();
            let Descriptor::Aggregate(descriptor) = left.descriptor else {
                unreachable!()
            };
            let node = match descriptor {
                AggType::Tuple { .. } => Node::Tuple(fields),
                AggType::Struct { type_id } => Node::Struct(type_id, fields),
                AggType::Array { elem_type_id } => Node::Array(
                    elem_type_id,
                    fields[0].expect("nominal array element kinds agree"),
                ),
            };
            let fact = self.intern(node);
            self.common_cache.insert(pair, Some(fact));
        }
        self.common_pending = pending;
        self.common_cache[&root]
    }
    fn indirect_signature(&mut self, signature: CallSigId, kind: ValueType) -> Fact {
        let kind = CallableKind::from_kind(kind);
        if let Some(&fact) = self.indirect_facts.get(&(signature.0, kind)) {
            return fact;
        }
        let entry = &self.program.call_sigs[signature.0 as usize];
        for &id in self
            .program
            .verified_contracts(entry.args)
            .iter()
            .chain(self.program.verified_contracts(entry.rets))
        {
            self.import(id);
        }
        let fact = self.intern(Node::Indirect { signature, kind });
        self.indirect_facts.insert((signature.0, kind), fact);
        fact
    }
    fn callable(&mut self, func: FuncId) -> Fact {
        if let Some(&fact) = self.function_facts.get(&func.0) {
            return fact;
        }
        let function = &self.program.functions[func.0 as usize];
        for &id in self
            .program
            .verified_contracts(function.arg_types)
            .iter()
            .chain(self.program.verified_contracts(function.ret_types))
        {
            self.import(id);
        }
        let fact = self.intern(Node::Function(func));
        self.function_facts.insert(func.0, fact);
        fact
    }
    fn closure(&mut self, function: Fact) -> Option<Fact> {
        let view = self.view(function)?;
        if !view
            .members
            .get(0)
            .is_some_and(|fact| self.kind(fact) == ValueType::Agg)
        {
            return None;
        }
        view.closure()?;
        Some(self.intern(Node::Closure(function)))
    }
    fn fact(&self, state: &RefinementState, types: RegisterTypes<'_>, reg: u32) -> Fact {
        Fact::register(state, types, reg)
    }
    /// Checks that `actual` can satisfy `expected`, and whether it is proved to: `Ok(false)`
    /// leaves an obligation the VM checks when the value crosses the boundary.
    fn check(&mut self, expected: ContractId, actual: Fact) -> Result<bool, ContractViolation> {
        if let Some(Contract::Kind(kind)) = self.program.contracts.get(expected) {
            return if kind == self.kind(actual) {
                Ok(true)
            } else {
                Err(ContractViolation {
                    contract: expected,
                    path: Vec::new(),
                    mismatch: ContractMismatch::Kind {
                        expected: kind,
                        actual: self.kind(actual),
                    },
                })
            };
        }
        let mut pending = core::mem::take(&mut self.check_frames);
        let mut path = core::mem::take(&mut self.check_path);
        let result = (|| {
            pending.push(Check {
                expected,
                actual,
                next: 0,
                entered: false,
                dynamic: false,
            });
            let mut proved = true;
            while let Some(frame) = pending.last_mut() {
                let contract = self
                    .program
                    .contracts
                    .get(frame.expected)
                    .expect("verified contract");
                let failure = if contract.kind() != self.kind(frame.actual) {
                    Some(ContractMismatch::Kind {
                        expected: contract.kind(),
                        actual: self.kind(frame.actual),
                    })
                } else {
                    None
                };
                if let Some(mismatch) = failure {
                    return Err(ContractViolation {
                        contract: frame.expected,
                        path: path.clone(),
                        mismatch,
                    });
                }
                // Missing shape facts are dynamic obligations, not static contradictions.
                let actual = self.view(frame.actual);
                if matches!(
                    contract,
                    Contract::Function { .. } | Contract::Closure { .. }
                ) {
                    if actual.is_some() {
                        let expected_fact = self.import(frame.expected);
                        if expected_fact != frame.actual {
                            return Err(ContractViolation {
                                contract: frame.expected,
                                path: path.clone(),
                                mismatch: ContractMismatch::Callable { function: None },
                            });
                        }
                    } else {
                        frame.dynamic = true;
                    }
                    finish_check(&mut pending, &mut path, &mut proved);
                    continue;
                }
                let expected_view = match contract {
                    Contract::Kind(_) | Contract::Function { .. } | Contract::Closure { .. } => {
                        None
                    }
                    Contract::Tuple(members) => Some((
                        AggType::Tuple {
                            arity: u32::try_from(members.len())
                                .expect("contract tuple address limit"),
                        },
                        members.len(),
                    )),
                    Contract::Struct { type_id, fields } => {
                        Some((AggType::Struct { type_id }, fields.len()))
                    }
                    Contract::Array { elem_type_id, .. } => {
                        Some((AggType::Array { elem_type_id }, 1))
                    }
                };
                if actual.is_none() && expected_view.is_some() {
                    frame.dynamic = true;
                }
                if let (Some(actual), Some((expected_descriptor, count))) = (actual, expected_view)
                {
                    if actual.descriptor != Descriptor::Aggregate(expected_descriptor) {
                        return Err(ContractViolation {
                            contract: frame.expected,
                            path: path.clone(),
                            mismatch: ContractMismatch::Schema {
                                expected: expected_descriptor,
                                actual: match actual.descriptor {
                                    Descriptor::Aggregate(value) => value,
                                    _ => unreachable!(),
                                },
                            },
                        });
                    }
                    if !frame.entered
                        && let Some(&dynamic) =
                            self.check_proven.get(&(frame.expected, frame.actual))
                    {
                        frame.next = count;
                        frame.dynamic = dynamic;
                    }
                    frame.entered = true;
                    if frame.next < count {
                        let index = frame.next;
                        frame.next += 1;
                        let child = match contract {
                            Contract::Tuple(members) => members[index],
                            Contract::Struct { fields, .. } => Some(fields[index]),
                            Contract::Array { element, .. } => Some(element),
                            _ => None,
                        };
                        match (child, actual.child(index)) {
                            (Some(expected), Some(actual)) => {
                                path.push(ContractPath::Member(index));
                                pending.push(Check {
                                    expected,
                                    actual,
                                    next: 0,
                                    entered: false,
                                    dynamic: false,
                                });
                            }
                            // The contract constrains a member no fact knows.
                            (Some(_), None) => frame.dynamic = true,
                            (None, _) => {}
                        }
                        continue;
                    }
                }
                self.check_proven
                    .insert((frame.expected, frame.actual), frame.dynamic);
                finish_check(&mut pending, &mut path, &mut proved);
            }
            Ok(proved)
        })();
        pending.clear();
        path.clear();
        self.check_frames = pending;
        self.check_path = path;
        result
    }
}

/// Pops a finished check, handing an obligation it left to its parent, or to the whole check
/// once it is the root.
fn finish_check(pending: &mut Vec<Check>, path: &mut Vec<ContractPath>, proved: &mut bool) {
    let finished = pending.pop().expect("a check is running");
    match pending.last_mut() {
        Some(parent) => {
            parent.dynamic |= finished.dynamic;
            path.pop();
        }
        None => *proved = !finished.dynamic,
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct RefinementState {
    pub(super) top: bool,
    pub(super) facts: Vec<(usize, u32)>,
}
impl Clone for RefinementState {
    fn clone(&self) -> Self {
        Self {
            top: self.top,
            facts: self.facts.clone(),
        }
    }
    fn clone_from(&mut self, source: &Self) {
        self.top = source.top;
        self.facts.clone_from(&source.facts);
    }
}
impl RefinementState {
    pub(super) fn unknown() -> Self {
        Self {
            top: false,
            facts: Vec::new(),
        }
    }
    pub(super) fn refinement(&self, reg: usize) -> Option<&u32> {
        match self.facts.last() {
            Some((last, fact)) if *last == reg => Some(fact),
            Some((last, _)) if *last > reg => self
                .facts
                .binary_search_by_key(&reg, |(reg, _)| *reg)
                .ok()
                .map(|index| &self.facts[index].1),
            _ => None,
        }
    }
    pub(super) fn set_refinement(&mut self, reg: usize, shape: Option<u32>) {
        if self.facts.last().is_none_or(|(last, _)| *last < reg) {
            if let Some(shape) = shape {
                self.facts.push((reg, shape));
            }
            return;
        }
        match (
            self.facts.binary_search_by_key(&reg, |(reg, _)| *reg),
            shape,
        ) {
            (Ok(i), Some(shape)) => self.facts[i].1 = shape,
            (Ok(i), None) => {
                self.facts.remove(i);
            }
            (Err(i), Some(shape)) => self.facts.insert(i, (reg, shape)),
            (Err(_), None) => {}
        }
    }
}

fn transfer(
    arena: &mut Arena<'_>,
    instr: &Instr,
    types: RegisterTypes<'_>,
    state: &mut RefinementState,
) {
    // Block declarations receive facts atomically along incoming edges; they do not write again.
    if matches!(instr, Instr::Block { .. }) {
        return;
    }

    if state.top
        || !instr.writes().any(|reg| {
            matches!(
                types.get(Reg(reg)),
                Some(ValueType::Agg | ValueType::Func | ValueType::Closure)
            )
        })
    {
        return;
    }
    // Read every source before invalidating aliased destinations, including projection sources.
    let mut replacements = core::mem::take(&mut arena.replacements);
    match instr {
        Instr::ConstFunc { dst, func_id } => replacements.push((*dst, arena.callable(*func_id))),
        Instr::ClosureNew { dst, func, .. } => {
            if let Some(fact) = arena.closure(arena.fact(state, types, *func)) {
                replacements.push((*dst, fact));
            }
        }
        Instr::CallIndirect { call_sig, rets, .. }
        | Instr::Resume { call_sig, rets, .. }
        | Instr::ResumeThrow { call_sig, rets, .. } => {
            for (&reg, &id) in rets.iter().zip(
                arena
                    .program
                    .call_sig_ret_contracts(&arena.program.call_sigs[*call_sig as usize])
                    .unwrap(),
            ) {
                replacements.push((reg, arena.import(id)));
            }
        }
        Instr::CallLink { link, rets, .. } | Instr::CallLinkGuard { link, rets, .. } => {
            let link = arena.program.link(LinkId(*link)).expect("verified link");
            for (&reg, &id) in rets.iter().zip(
                arena
                    .program
                    .call_sig_ret_contracts(&arena.program.call_sigs[link.call_sig.0 as usize])
                    .unwrap(),
            ) {
                replacements.push((reg, arena.import(id)));
            }
        }
        Instr::Suspend { tag, rets, .. } => {
            let entry = arena.program.tag(TagId(*tag)).expect("verified tag");
            for (&reg, &id) in rets
                .iter()
                .zip(arena.program.tag_result_contracts(entry).unwrap())
            {
                replacements.push((reg, arena.import(id)));
            }
        }
        Instr::Mov { dst, src } => replacements.push((*dst, arena.fact(state, types, *src))),
        Instr::Select { dst, a, b, .. } => {
            let a = arena.fact(state, types, *a);
            let b = arena.fact(state, types, *b);
            if let Some(common) = arena.common(a, b) {
                replacements.push((*dst, common));
            }
        }
        Instr::TupleNew { dst, values } => {
            let fact = arena.construction(
                AggType::Tuple {
                    arity: u32::try_from(values.len()).expect("verified operand count"),
                },
                values,
                types,
                state,
            );
            replacements.push((*dst, fact));
        }
        Instr::StructNew {
            dst,
            type_id,
            values,
        } => {
            let fact =
                arena.construction(AggType::Struct { type_id: *type_id }, values, types, state);
            replacements.push((*dst, fact));
        }
        Instr::ArrayNew {
            dst,
            elem_type_id,
            values,
            ..
        } => {
            let kind = arena.program.types.array_elems[elem_type_id.0 as usize];
            let mut element = values
                .first()
                .map_or(Fact::Kind(kind), |&reg| arena.fact(state, types, reg));
            for &reg in values.iter().skip(1) {
                element = arena
                    .common(element, arena.fact(state, types, reg))
                    .unwrap_or(Fact::Kind(kind));
            }
            replacements.push((*dst, arena.intern(Node::Array(*elem_type_id, element))));
        }
        Instr::TupleGet { dst, tuple, index } => {
            if let Some(child) = arena
                .view(arena.fact(state, types, *tuple))
                .and_then(|view| view.child(*index as usize))
            {
                replacements.push((*dst, child));
            }
        }
        Instr::StructGet {
            dst,
            st,
            field_index,
        } => {
            if let Some(child) = arena
                .view(arena.fact(state, types, *st))
                .and_then(|view| view.child(*field_index as usize))
            {
                replacements.push((*dst, child));
            }
        }
        Instr::ArrayGet { dst, arr, .. } | Instr::ArrayGetImm { dst, arr, .. } => {
            if let Some(child) = arena
                .view(arena.fact(state, types, *arr))
                .and_then(|view| view.child(0))
            {
                replacements.push((*dst, child));
            }
        }
        Instr::Call { func_id, rets, .. } => {
            for (&reg, &id) in rets.iter().zip(
                arena.program.functions[func_id.0 as usize]
                    .ret_contracts(arena.program)
                    .expect("checked signature"),
            ) {
                replacements.push((reg, arena.import(id)));
            }
        }
        _ => {}
    }
    for reg in instr.writes() {
        if matches!(
            types.get(Reg(reg)),
            Some(ValueType::Agg | ValueType::Func | ValueType::Closure)
        ) {
            state.set_refinement(reg as usize, None);
        }
    }
    for &(reg, fact) in &replacements {
        if matches!(
            types.get(Reg(reg)),
            Some(ValueType::Agg | ValueType::Func | ValueType::Closure)
        ) {
            state.set_refinement(
                reg as usize,
                match fact {
                    Fact::Refined(id) => Some(id),
                    Fact::Kind(_) => None,
                },
            );
        }
    }
    replacements.clear();
    arena.replacements = replacements;
}

fn validate(
    arena: &mut Arena<'_>,
    func_id: FuncId,
    pc: u32,
    instr: &Instr,
    types: RegisterTypes<'_>,
    state: &RefinementState,
) -> Result<bool, VerifyError> {
    let mut proved = true;
    let projection = match instr {
        Instr::TupleGet { dst, tuple, index } => Some((*dst, *tuple, *index, AggKind::Tuple)),
        Instr::StructGet {
            dst,
            st,
            field_index,
        } => Some((*dst, *st, *field_index, AggKind::Struct)),
        Instr::ArrayGet { dst, arr, .. } | Instr::ArrayGetImm { dst, arr, .. } => {
            Some((*dst, *arr, 0, AggKind::Array))
        }
        _ => None,
    };
    let access = projection
        .map(|(_, reg, index, kind)| (reg, Some(index), kind))
        .or(match instr {
            Instr::TupleLen { tuple, .. } => Some((*tuple, None, AggKind::Tuple)),
            Instr::StructFieldCount { st, .. } => Some((*st, None, AggKind::Struct)),
            Instr::ArrayLen { arr, .. } => Some((*arr, None, AggKind::Array)),
            _ => None,
        });
    if let Some((reg, index, expected)) = access
        && let Some(view) = arena.view(arena.fact(state, types, reg))
    {
        let Descriptor::Aggregate(descriptor) = view.descriptor else {
            unreachable!("aggregate register")
        };
        let actual = match descriptor {
            AggType::Tuple { .. } => AggKind::Tuple,
            AggType::Struct { .. } => AggKind::Struct,
            AggType::Array { .. } => AggKind::Array,
        };
        if actual != expected {
            return Err(VerifyError::AggKindMismatch {
                func: func_id,
                pc: Pc(pc),
                expected,
                actual,
            });
        }
        if let Some(index) = index {
            match descriptor {
                AggType::Tuple { arity } if index >= arity => {
                    return Err(VerifyError::TupleIndexOutOfBounds {
                        func: func_id,
                        pc: Pc(pc),
                        arity,
                        index,
                    });
                }
                AggType::Struct { type_id } if index as usize >= view.members.len() => {
                    return Err(VerifyError::StructFieldIndexOutOfBounds {
                        func: func_id,
                        pc: Pc(pc),
                        type_id,
                        field_index: index,
                    });
                }
                _ => {}
            }
        }
    }
    if let Some((dst, reg, index, _)) = projection {
        let fact = arena
            .view(arena.fact(state, types, reg))
            .and_then(|view| view.child(index as usize))
            .ok_or(VerifyError::UnknownAggregateShape {
                func: func_id,
                pc: Pc(pc),
                reg: Reg(reg),
            })?;
        check_expected(func_id, pc, dst, types.get(Reg(dst)), arena.kind(fact))?;
    }
    match instr {
        Instr::Call {
            func_id: callee,
            args,
            ..
        }
        | Instr::TailCall {
            func_id: callee,
            args,
            ..
        } => {
            for (index, (&reg, &contract)) in args
                .iter()
                .zip(
                    arena.program.functions[callee.0 as usize]
                        .arg_contracts(arena.program)
                        .expect("checked signature"),
                )
                .enumerate()
            {
                proved &= arena
                    .check(contract, arena.fact(state, types, reg))
                    .map_err(|error| VerifyError::ContractMismatch {
                        func: func_id,
                        pc: Pc(pc),
                        position: ContractPosition::Argument {
                            callee: *callee,
                            index: u32::try_from(index)
                                .expect("verified signature or schema arity"),
                        },
                        error,
                    })?;
            }
        }
        Instr::CallIndirect {
            call_sig,
            callee,
            args,
            ..
        }
        | Instr::TailCallIndirect {
            call_sig,
            callee,
            args,
            ..
        } => {
            let signature = &arena.program.call_sigs[*call_sig as usize];
            let arg_contracts = arena.program.call_sig_arg_contracts(signature).unwrap();
            let expected =
                arena.indirect_signature(CallSigId(*call_sig), types.get(Reg(*callee)).unwrap());
            let actual = arena.fact(state, types, *callee);
            if matches!(actual, Fact::Refined(_)) && actual != expected {
                return Err(VerifyError::CallIndirectContractMismatch {
                    func: func_id,
                    pc: Pc(pc),
                    call_sig: CallSigId(*call_sig),
                });
            }
            for (index, (&reg, &contract)) in args.iter().zip(arg_contracts).enumerate() {
                proved &= arena
                    .check(contract, arena.fact(state, types, reg))
                    .map_err(|error| VerifyError::ContractMismatch {
                        func: func_id,
                        pc: Pc(pc),
                        position: ContractPosition::IndirectArgument {
                            signature: CallSigId(*call_sig),
                            index: u32::try_from(index).expect("signature arity"),
                        },
                        error,
                    })?;
            }
        }
        Instr::CallLink { link, args, .. }
        | Instr::CallLinkGuard { link, args, .. }
        | Instr::TailCallLink { link, args, .. }
        | Instr::TailCallLinkGuard { link, args, .. } => {
            // Any target the link can name takes exactly these argument contracts, and so does
            // a guarded link's fallback, after its link index and keys.
            let call_sig = arena
                .program
                .link(LinkId(*link))
                .expect("verified link")
                .call_sig;
            let signature = &arena.program.call_sigs[call_sig.0 as usize];
            let arg_contracts = arena.program.call_sig_arg_contracts(signature).unwrap();
            for (index, (&reg, &contract)) in args.iter().zip(arg_contracts).enumerate() {
                proved &= arena
                    .check(contract, arena.fact(state, types, reg))
                    .map_err(|error| VerifyError::ContractMismatch {
                        func: func_id,
                        pc: Pc(pc),
                        position: ContractPosition::LinkArgument {
                            link: LinkId(*link),
                            index: u32::try_from(index).expect("signature arity"),
                        },
                        error,
                    })?;
            }
        }
        Instr::ContNew {
            call_sig,
            func: callee,
            ..
        } => {
            let expected =
                arena.indirect_signature(CallSigId(*call_sig), types.get(Reg(*callee)).unwrap());
            let actual = arena.fact(state, types, *callee);
            if matches!(actual, Fact::Refined(_)) && actual != expected {
                return Err(VerifyError::CallIndirectContractMismatch {
                    func: func_id,
                    pc: Pc(pc),
                    call_sig: CallSigId(*call_sig),
                });
            }
        }
        Instr::Resume { call_sig, args, .. }
        | Instr::ContBind {
            from_sig: call_sig,
            args,
            ..
        } => {
            let signature = &arena.program.call_sigs[*call_sig as usize];
            let arg_contracts = arena.program.call_sig_arg_contracts(signature).unwrap();
            for (index, (&reg, &contract)) in args.iter().zip(arg_contracts).enumerate() {
                arena
                    .check(contract, arena.fact(state, types, reg))
                    .map_err(|error| VerifyError::ContractMismatch {
                        func: func_id,
                        pc: Pc(pc),
                        position: ContractPosition::IndirectArgument {
                            signature: CallSigId(*call_sig),
                            index: u32::try_from(index).expect("signature arity"),
                        },
                        error,
                    })?;
            }
        }
        Instr::Throw { tag, args, .. }
        | Instr::Suspend { tag, args, .. }
        | Instr::ResumeThrow { tag, args, .. } => {
            let tag = TagId(*tag);
            let entry = arena.program.tag(tag).expect("verified tag");
            let contracts = arena
                .program
                .tag_payload_contracts(entry)
                .expect("verified tag payload");
            for (index, (&reg, &contract)) in args.iter().zip(contracts).enumerate() {
                arena
                    .check(contract, arena.fact(state, types, reg))
                    .map_err(|error| VerifyError::ContractMismatch {
                        func: func_id,
                        pc: Pc(pc),
                        position: ContractPosition::Payload {
                            tag,
                            index: u32::try_from(index).expect("verified payload arity"),
                        },
                        error,
                    })?;
            }
        }
        Instr::Ret { rets, .. } => {
            for (index, (&reg, &contract)) in rets
                .iter()
                .zip(
                    arena.program.functions[func_id.0 as usize]
                        .ret_contracts(arena.program)
                        .expect("checked signature"),
                )
                .enumerate()
            {
                proved &= arena
                    .check(contract, arena.fact(state, types, reg))
                    .map_err(|error| VerifyError::ContractMismatch {
                        func: func_id,
                        pc: Pc(pc),
                        position: ContractPosition::Result {
                            index: u32::try_from(index)
                                .expect("verified signature or schema arity"),
                        },
                        error,
                    })?;
            }
        }
        _ => {}
    }
    Ok(proved)
}

/// Checks every reachable instruction's contracts against the facts flowing into it.
///
/// Returns, for each decoded instruction, whether the contracts at its boundary are proved:
/// whether every value a call passes, or a return returns, is known to satisfy its contract,
/// so that the VM need not check it again. An unreachable instruction is not proved.
pub(super) fn verify_flow(
    program: &Program,
    func_id: FuncId,
    blocks: &[BasicBlock],
    reachable: &[bool],
    types: RegisterTypes<'_>,
    decoded: &[DecodedInstr],
) -> Result<Vec<bool>, VerifyError> {
    if !types
        .iter()
        .any(|kind| matches!(kind, ValueType::Agg | ValueType::Func | ValueType::Closure))
    {
        // Every contract on these kinds is a kind contract, which register types prove.
        return Ok(alloc::vec![true; decoded.len()]);
    }
    let mut proofs = alloc::vec![false; decoded.len()];
    let (mut arena, inputs, outputs) =
        solve_flow(program, func_id, blocks, reachable, types, decoded);
    for (index, (block, mut state)) in blocks.iter().zip(inputs).enumerate() {
        if !reachable[index] {
            continue;
        }
        for (offset, di) in decoded[block.instr_start..block.instr_end]
            .iter()
            .enumerate()
        {
            proofs[block.instr_start + offset] =
                validate(&mut arena, func_id, di.offset, &di.instr, types, &state)?;
            transfer(&mut arena, &di.instr, types, &mut state);
        }
        debug_assert_eq!(state, outputs[index], "shape OUT mismatch");
    }
    Ok(proofs)
}

fn solve_flow<'a>(
    program: &'a Program,
    func_id: FuncId,
    blocks: &[BasicBlock],
    reachable: &[bool],
    types: RegisterTypes<'_>,
    decoded: &[DecodedInstr],
) -> (Arena<'a>, Vec<RefinementState>, Vec<RefinementState>) {
    let mut arena = Arena::new(program);
    let mut entry = RefinementState::unknown();
    for (index, &id) in program.functions[func_id.0 as usize]
        .arg_contracts(program)
        .expect("checked signature")
        .iter()
        .enumerate()
    {
        if let Fact::Refined(shape) = arena.import(id) {
            entry.set_refinement(index + 1, Some(shape));
        }
    }
    let arena = core::cell::RefCell::new(arena);
    let mut edge_scratch: Option<RefinementState> = None;
    let (inputs, outputs) = dataflow::solve_forward(
        blocks,
        reachable,
        entry,
        RefinementState {
            top: true,
            facts: Vec::new(),
        },
        |pred, arm, _, acc, incoming| {
            let block = &blocks[pred];
            let normal = block.normal_arms();
            let branch = &decoded[block.instr_end - 1].instr;
            let incoming = if arm >= normal {
                // The raising instruction may follow rewrites in this block: keep only facts
                // that no instruction of the block replaces, then bind the caught payload.
                let raise = &block.raises[arm - normal];
                let scratch = edge_scratch.get_or_insert_with(|| incoming.clone());
                scratch.clone_from(incoming);
                for di in &decoded[block.instr_start..block.instr_end] {
                    for reg in di.instr.writes() {
                        scratch.set_refinement(reg as usize, None);
                    }
                }
                if let Some(tag) = raise.handler.catch.tag() {
                    let target = raise.handler.catch.target();
                    let params = blocks::declaration(decoded, target.0).unwrap_or(&[]);
                    let entry = program.tag(tag).expect("verified tag");
                    let contracts = program
                        .tag_payload_contracts(entry)
                        .expect("verified tag payload");
                    let mut arena = arena.borrow_mut();
                    for (&param, &contract) in params.iter().zip(contracts) {
                        let fact = match arena.import(contract) {
                            Fact::Refined(shape) => Some(shape),
                            _ => None,
                        };
                        scratch.set_refinement(param as usize, fact);
                    }
                }
                &*scratch
            } else if let Some((target, args)) =
                branch.edge(arm).filter(|(_, args)| !args.is_empty())
            {
                let params = blocks::declaration(decoded, target).expect("validated target");
                let scratch = edge_scratch.get_or_insert_with(|| incoming.clone());
                blocks::transfer_edge(incoming, scratch, params, args);
                &*scratch
            } else {
                incoming
            };
            if incoming.top {
                return false;
            }
            if acc.top {
                acc.clone_from(incoming);
                return true;
            }
            let mut arena = arena.borrow_mut();
            let mut changed = false;
            acc.facts.retain_mut(|(reg, fact)| {
                let common = incoming
                    .refinement(*reg)
                    .and_then(|&other| arena.common(Fact::Refined(*fact), Fact::Refined(other)));
                match common {
                    Some(Fact::Refined(common)) => {
                        changed |= *fact != common;
                        *fact = common;
                        true
                    }
                    _ => {
                        changed = true;
                        false
                    }
                }
            });
            changed
        },
        |_, block, state| {
            let mut arena = arena.borrow_mut();
            for di in &decoded[block.instr_start..block.instr_end] {
                transfer(&mut arena, &di.instr, types, state);
            }
        },
    );
    (arena.into_inner(), inputs, outputs)
}

pub(super) fn verify_definitions(program: &Program) -> Result<(), VerifyError> {
    use crate::contract::ContractDefinitionError as E;
    for (id, contract) in program.contracts.iter() {
        let fail = |error| VerifyError::InvalidContract {
            contract: id,
            error,
        };
        match contract {
            Contract::Struct { type_id, fields } => {
                let schema = program
                    .types
                    .structs
                    .get(type_id.0 as usize)
                    .ok_or_else(|| fail(E::UnknownStruct(type_id)))?;
                let kinds = program
                    .types
                    .struct_field_types(schema)
                    .expect("validated nominal schema");
                if kinds.len() != fields.len() {
                    return Err(fail(E::FieldCount {
                        expected: kinds.len(),
                        actual: fields.len(),
                    }));
                }
                for (index, (&expected, &child)) in kinds.iter().zip(fields).enumerate() {
                    let actual = program.contracts.kind(child).expect("backward child");
                    if expected != actual {
                        return Err(fail(E::MemberKind {
                            index: u32::try_from(index)
                                .expect("verified signature or schema arity"),
                            expected,
                            actual,
                        }));
                    }
                }
            }
            Contract::Array {
                elem_type_id,
                element,
            } => {
                let expected = *program
                    .types
                    .array_elems
                    .get(elem_type_id.0 as usize)
                    .ok_or_else(|| fail(E::UnknownArray(elem_type_id)))?;
                let actual = program.contracts.kind(element).expect("backward child");
                if expected != actual {
                    return Err(fail(E::MemberKind {
                        index: 0,
                        expected,
                        actual,
                    }));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sparse_fact_clone_reuses_capacity_and_keeps_unreachable_distinct() {
        let mut state = RefinementState::unknown();
        state.set_refinement(4, Some(0));
        let allocation = state.facts.as_ptr();
        let mut incoming = RefinementState::unknown();
        incoming.set_refinement(3, Some(1));
        state.clone_from(&incoming);
        assert_eq!(state, incoming);
        assert_eq!(state.facts.as_ptr(), allocation);
        incoming.facts.clear();
        incoming.top = true;
        state.clone_from(&incoming);
        assert!(state.top);
        assert!(state.facts.is_empty());
        assert_ne!(state, RefinementState::unknown());
    }
}
