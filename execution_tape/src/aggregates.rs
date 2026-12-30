// Copyright 2026 the Execution Tape Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Aggregate heap for `execution_tape`.
//!
//! v1 aggregates are immutable, acyclic, and structural.
//! They are stored out-of-line in an arena owned by the VM/runtime.

mod contract_check;
pub(crate) use contract_check::{CheckError, ContractScratch};

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use crate::module::{StructTypeDef, ValueType};
use crate::value::{AggHandle, AggType, ShapeId, Value};

/// An aggregate heap error.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum AggError {
    /// Handle was out of bounds.
    BadHandle,
    /// Type mismatch (e.g. non-array passed to `array_get`).
    WrongKind,
    /// Index out of bounds.
    OutOfBounds,
    /// Struct field count mismatch.
    BadArity,
    /// Aggregate handle arithmetic overflow.
    HandleOverflow,
    /// Staged-encoded handle does not resolve to any reachable merged mapping.
    UnresolvedStagedHandle,
    /// A shape is not interned in this heap, or names the other aggregate kind.
    UnknownShape,
}

impl fmt::Display for AggError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadHandle => write!(f, "aggregate handle out of bounds"),
            Self::WrongKind => write!(f, "aggregate kind mismatch"),
            Self::OutOfBounds => write!(f, "index out of bounds"),
            Self::BadArity => write!(f, "arity mismatch"),
            Self::HandleOverflow => write!(f, "aggregate handle overflow"),
            Self::UnresolvedStagedHandle => write!(f, "unresolved staged aggregate handle"),
            Self::UnknownShape => write!(f, "aggregate shape is not interned in this heap"),
        }
    }
}

impl core::error::Error for AggError {}

pub(crate) fn aggregate_handle(value: &Value) -> Option<AggHandle> {
    match value {
        Value::Agg(handle) => Some(*handle),
        Value::Closure(closure) => Some(closure.env),
        _ => None,
    }
}

/// Why a compaction could not be planned. Planning mutates nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PlanError {
    /// A root or a reachable field names a node the heap does not hold.
    Dangling(AggHandle),
    /// The surviving nodes cannot be addressed.
    Aggregate(AggError),
}

/// Logical bytes of one node: header, field slots and byte/string contents.
fn node_bytes(node: &AggNode) -> u64 {
    let values = node.values();
    let payload: usize = values
        .iter()
        .map(|value| match value {
            Value::Bytes(bytes) => bytes.len(),
            Value::Str(text) => text.len(),
            _ => 0,
        })
        .sum();
    let bytes = size_of::<AggNode>() + size_of_val(values) + payload;
    u64::try_from(bytes).unwrap_or(u64::MAX)
}

/// The structural identity of a struct or array: what a [`ShapeId`] stands for.
///
/// Struct and array types are structural. Programs refer to them with module-local
/// [`crate::module::TypeId`]s and [`crate::module::ElemTypeId`]s; a heap interns each
/// distinct shape once, so equal shapes from independently compiled programs are the same
/// [`ShapeId`] in that heap.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AggShape {
    /// A struct with these field names and storage kinds.
    Struct(StructTypeDef),
    /// An array whose elements have this storage kind.
    Array(ValueType),
}

/// Append-only shape interner, shared by heaps copied from one another until one interns more.
#[derive(Clone, Debug, Default)]
pub(crate) struct ShapeTable {
    shapes: Vec<AggShape>,
    ids: BTreeMap<AggShape, ShapeId>,
}

impl ShapeTable {
    /// Interns `shape`, or returns `None` when no further ID is representable.
    pub(crate) fn intern(&mut self, shape: &AggShape) -> Option<ShapeId> {
        if let Some(&id) = self.ids.get(shape) {
            return Some(id);
        }
        let id = ShapeId(
            u32::try_from(self.shapes.len())
                .ok()
                .filter(|&id| id < u32::MAX)?,
        );
        self.shapes.push(shape.clone());
        self.ids.insert(shape.clone(), id);
        Some(id)
    }

    pub(crate) fn get(&self, id: ShapeId) -> Option<&AggShape> {
        self.shapes.get(id.0 as usize)
    }
}

/// A heap node storing an aggregate value.
#[derive(Clone, Debug, PartialEq)]
enum AggNode {
    Tuple { values: Vec<Value> },
    Struct { shape: ShapeId, values: Vec<Value> },
    Array { shape: ShapeId, values: Vec<Value> },
}

impl AggNode {
    #[inline]
    fn values(&self) -> &[Value] {
        match self {
            Self::Tuple { values } | Self::Struct { values, .. } | Self::Array { values, .. } => {
                values
            }
        }
    }

    #[inline]
    fn values_mut(&mut self) -> &mut [Value] {
        match self {
            Self::Tuple { values } | Self::Struct { values, .. } | Self::Array { values, .. } => {
                values
            }
        }
    }

    #[inline]
    fn shape_mut(&mut self) -> Option<&mut ShapeId> {
        match self {
            Self::Tuple { .. } => None,
            Self::Struct { shape, .. } | Self::Array { shape, .. } => Some(shape),
        }
    }
}

/// An immutable aggregate heap.
///
/// v1 uses a simple `Vec`-backed store and returns stable handles. Struct and array nodes name
/// their [`AggShape`] by a [`ShapeId`] interned in this heap; shapes are never removed, including
/// by [`Self::clear`].
///
/// Handles are addresses in a window that starts at a base. A heap starts its window at zero.
/// A VM collection that reclaims anything moves the survivors into a fresh window above every
/// handle the old one issued, so a handle copied out before the collection names no node
/// afterwards and fails with [`AggError::BadHandle`] instead of reaching a survivor. A
/// collection that reclaims nothing moves nothing.
///
/// Windows wrap back to zero once they would pass `2^31`, so a heap holds at most about `2^31`
/// nodes rather than `2^32`. Detection lasts one cycle: a handle older than the most recent
/// wrap can name a node again. A cycle spans roughly `2^31` divided by the nodes each
/// collection's window advances (the heap's length at that collection), so a 100k-node heap
/// collected every second wraps after about six hours.
#[derive(Clone, Debug, Default)]
pub struct AggHeap {
    nodes: Vec<AggNode>,
    /// Handle of `nodes[0]`.
    base: u32,
    shapes: Arc<ShapeTable>,
    /// Whether computations its VM saved hold handles into this heap, which clearing it or
    /// taking its nodes would make name other aggregates.
    pinned: bool,
}

/// Collections move survivors to a window ending no higher than this, keeping room to grow.
pub(crate) const WINDOW_LIMIT: u32 = 1 << 31;

/// Owned values and their reachable aggregate graph, independent of the source heap.
///
/// Snapshots retain exact byte/string contents and sharing between aggregate references, and
/// carry the shapes their struct/array nodes use, so importing translates shapes into the
/// destination heap. Host objects remain host-owned handles; function references keep the units of
/// the VM they came from.
/// Import into a destination heap before passing snapshot aggregate handles to that VM.
#[derive(Clone, Debug)]
pub struct ValueSnapshot {
    values: Vec<Value>,
    aggregates: AggHeap,
}

impl ValueSnapshot {
    /// Returns the snapshot roots, whose aggregate handles refer to [`Self::aggregates`].
    #[must_use]
    pub fn values(&self) -> &[Value] {
        &self.values
    }

    /// Returns the immutable aggregate storage owned by this snapshot.
    #[must_use]
    pub fn aggregates(&self) -> &AggHeap {
        &self.aggregates
    }
}

/// Base+staged aggregate view used by staged execution.
///
/// Reads resolve handles against a fixed `base_len` snapshot:
/// - `h < base_len`: read from `base`
/// - `h >= base_len`: read from `staged` at `h - base_len`
///
/// New allocations are always appended to `staged` and returned in staged-encoded form
/// (`base_len + local_index`).
#[derive(Debug)]
pub struct AggOverlay<'a> {
    base: &'a AggHeap,
    base_len: u32,
    staged: &'a mut AggHeap,
}

/// Staged aggregate allocations produced by one execute pass.
///
/// `base_len` is the base snapshot used to encode staged handles (`base_len + local_index`).
#[derive(Clone, Debug)]
pub struct AggDelta {
    base_len: u32,
    staged: AggHeap,
}

impl AggDelta {
    /// Creates an empty delta for an explicit base snapshot length (low-level; see
    /// [`Self::for_base`]).
    fn new(base_len: u32) -> Self {
        Self {
            base_len,
            staged: AggHeap::new(),
        }
    }

    /// Creates an empty delta snapshotting `base`'s current length.
    ///
    /// Deriving `base_len` from `base` keeps the encode ([`Self::overlay`]) and decode
    /// ([`Self::merge_into`]) sides on one snapshot; prefer this in execution code.
    #[must_use]
    pub fn for_base(base: &AggHeap) -> Self {
        Self::new(base.handle_end())
    }

    pub(crate) fn resolve<'a>(
        &'a self,
        base: &'a AggHeap,
        handle: AggHandle,
    ) -> (&'a AggHeap, AggHandle) {
        if handle.0 < self.base_len {
            (base, handle)
        } else {
            (&self.staged, AggHandle(handle.0 - self.base_len))
        }
    }

    pub(crate) fn snapshot(
        &self,
        base: &AggHeap,
        mut values: Vec<Value>,
    ) -> Result<ValueSnapshot, AggError> {
        // Staged nodes use the base heap's shapes, so the snapshot shares them.
        let mut aggregates = base.empty_with_shapes();
        copy_roots_into(
            |handle| {
                let (heap, handle) = self.resolve(base, handle);
                heap.node(handle)
            },
            &mut aggregates,
            &mut values,
            Ok,
        )?;
        Ok(ValueSnapshot { values, aggregates })
    }

    /// Returns the base snapshot length used by this delta.
    #[must_use]
    pub const fn base_len(&self) -> u32 {
        self.base_len
    }

    /// Borrows `base` (read-only) and this delta's staged heap as an [`AggOverlay`].
    ///
    /// The overlay encodes handles with the delta's own `base_len`, so they decode in
    /// [`Self::merge_into`] with no second `base_len` to keep in sync. `base` must be the heap
    /// this delta was snapshotted from.
    pub fn overlay<'a>(&'a mut self, base: &'a AggHeap) -> AggOverlay<'a> {
        debug_assert_eq!(
            self.base_len,
            base.handle_end(),
            "delta base_len must match the base it overlays"
        );
        AggOverlay::new(base, self.base_len, &mut self.staged)
    }

    /// Deterministically merges reachable staged aggregates into `base`.
    ///
    /// Consumes the delta to enforce single-use commit semantics.
    ///
    /// Reachability is traced from `roots`. Only staged nodes reachable from at least one root are
    /// appended, and append order is increasing staged index.
    ///
    /// This is atomic: on error `base` is left unchanged.
    ///
    /// Returns [`AggError::UnresolvedStagedHandle`] if `roots` (or nested values in reachable
    /// staged nodes) contain a staged-domain handle that does not resolve to this delta.
    pub fn merge_into(self, base: &mut AggHeap, roots: &[Value]) -> Result<AggRemap, AggError> {
        let reachable = reachable_nodes(
            &self.staged.nodes,
            self.base_len,
            roots.iter().filter_map(aggregate_handle),
        )
        .map_err(|_| AggError::UnresolvedStagedHandle)?;
        let remap = AggRemap::from_reachable(self.base_len, base.handle_end(), &reachable)?;

        // All validation ran above, before `base` is touched, so this append loop cannot fail
        // and a rejected delta never partially mutates `base`.
        let reachable_count = reachable.iter().filter(|&&r| r).count();
        base.nodes.reserve(reachable_count);
        for (idx, mut node) in self.staged.nodes.into_iter().enumerate() {
            if !reachable[idx] {
                continue;
            }

            remap.remap_values_in_place(node.values_mut())?;
            let pushed = base.push(node);
            // push and from_reachable assign this base handle independently; they agree only
            // because reachable nodes are appended in staged-index order.
            debug_assert_eq!(
                Some(pushed),
                remap.staged_to_base[idx],
                "push/remap handle assignment desynced"
            );
        }

        Ok(remap)
    }

    pub(crate) fn promote_all(mut self, base: &mut AggHeap) -> Result<(), AggError> {
        // Reentry grows the base. Promote every staged handle first, including handles still
        // held by the embedding, so the former overlay domain cannot alias callback allocations.
        if self.base_len != base.handle_end() {
            return Err(AggError::UnresolvedStagedHandle);
        }
        self.base_len
            .checked_add(self.staged.len_u32())
            .ok_or(AggError::HandleOverflow)?;
        // Overlay constructors validated children before insertion. Every node is promoted,
        // at its existing encoded index: no reachability list or remapping is necessary.
        // Move node headers; their owned field/payload allocations keep their addresses.
        base.nodes.append(&mut self.staged.nodes);
        Ok(())
    }
}

/// Finds reachable nodes encoded relative to `base_len`, without visiting the retained base.
///
/// Returns the first root or edge that names a suffix node outside `nodes`.
fn reachable_nodes(
    nodes: &[AggNode],
    base_len: u32,
    roots: impl IntoIterator<Item = AggHandle>,
) -> Result<Vec<bool>, AggHandle> {
    let mut reachable = vec![false; nodes.len()];
    let mut stack = Vec::new();
    for root in roots {
        mark_reachable(root, base_len, &mut reachable, &mut stack)?;
    }
    while let Some(idx) = stack.pop() {
        for value in nodes[idx].values() {
            if let Some(handle) = aggregate_handle(value) {
                mark_reachable(handle, base_len, &mut reachable, &mut stack)?;
            }
        }
    }
    Ok(reachable)
}

fn mark_reachable(
    handle: AggHandle,
    base_len: u32,
    reachable: &mut [bool],
    stack: &mut Vec<usize>,
) -> Result<(), AggHandle> {
    if handle.0 < base_len {
        return Ok(());
    }
    let idx = usize::try_from(handle.0 - base_len)
        .ok()
        .filter(|&idx| idx < reachable.len())
        .ok_or(handle)?;
    if !reachable[idx] {
        reachable[idx] = true;
        stack.push(idx);
    }
    Ok(())
}

/// A planned, order-preserving compaction of a heap suffix: which nodes survive and where.
///
/// Planning validates every root and every edge it reaches without mutating the heap, so
/// applying a plan cannot fail. Survivors keep their relative order, so a retained prefix still
/// cannot refer to a later suffix, and sharing and distinct identity are preserved.
#[derive(Debug)]
pub(crate) struct Compaction {
    /// Maps suffix handles from `remap.base_len` on to survivors from `dest` on.
    remap: AggRemap,
    /// Handle of the first survivor.
    dest: u32,
    /// Surviving nodes of the suffix.
    live: u32,
    /// Survivors whose handle changes.
    moved: u32,
}

impl Compaction {
    /// Plans survivors of the suffix from `source` on to start at `dest`.
    fn new(source: u32, dest: u32, reachable: &[bool]) -> Result<Self, AggError> {
        let remap = AggRemap::from_reachable(source, dest, reachable)?;
        let mut live = 0_u32;
        let mut moved = 0_u32;
        for (local, &survives) in reachable.iter().enumerate() {
            if survives {
                if source != dest || local != live as usize {
                    moved += 1;
                }
                live += 1;
            }
        }
        Ok(Self {
            remap,
            dest,
            live,
            moved,
        })
    }

    /// The mapping from old to new handles; unreachable suffix handles have none.
    pub(crate) fn remap(&self) -> &AggRemap {
        &self.remap
    }

    /// Surviving suffix nodes.
    pub(crate) fn live(&self) -> u32 {
        self.live
    }

    /// Suffix nodes the compaction removes.
    pub(crate) fn reclaimed(&self) -> u32 {
        u32::try_from(self.remap.staged_to_base.len()).expect("heap lengths fit u32") - self.live
    }

    /// Survivors whose handle changes.
    pub(crate) fn moved(&self) -> u32 {
        self.moved
    }

    /// The handles survivors take: their new window.
    pub(crate) fn window(&self) -> core::ops::Range<u32> {
        self.dest..self.dest + self.live
    }

    /// The handle a boundary at `handle` moves to: the base plus the survivors below it.
    ///
    /// Remaps a checkpoint, which separates retained nodes from a later suffix.
    pub(crate) fn boundary(&self, handle: u32) -> u32 {
        let source = self.remap.base_len;
        if handle < source {
            return handle;
        }
        let local = ((handle - source) as usize).min(self.remap.staged_to_base.len());
        let below = self.remap.staged_to_base[..local]
            .iter()
            .filter(|mapped| mapped.is_some())
            .count();
        self.dest + u32::try_from(below).expect("heap lengths fit u32")
    }
}

/// Handle remapping produced by [`AggDelta::merge_into`] or [`AggHeap::into_snapshot`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AggRemap {
    base_len: u32,
    staged_to_base: Vec<Option<AggHandle>>,
}

impl AggRemap {
    fn from_reachable(
        base_len: u32,
        base_start_len: u32,
        reachable: &[bool],
    ) -> Result<Self, AggError> {
        let reachable_count = reachable.iter().filter(|&&r| r).count();
        let reachable_count_u32 =
            u32::try_from(reachable_count).map_err(|_| AggError::HandleOverflow)?;
        let _ = base_start_len
            .checked_add(reachable_count_u32)
            .ok_or(AggError::HandleOverflow)?;

        let mut staged_to_base = vec![None; reachable.len()];
        let mut assigned = 0_u32;

        for (idx, is_reachable) in reachable.iter().copied().enumerate() {
            if !is_reachable {
                continue;
            }
            let mapped = base_start_len + assigned;
            staged_to_base[idx] = Some(AggHandle(mapped));
            assigned = assigned.checked_add(1).ok_or(AggError::HandleOverflow)?;
        }

        Ok(Self {
            base_len,
            staged_to_base,
        })
    }

    /// Remaps one value from its source handle space to the destination handle space.
    pub fn remap_value(&self, value: &Value) -> Result<Value, AggError> {
        let mut value = value.clone();
        self.remap_values_in_place(core::slice::from_mut(&mut value))?;
        Ok(value)
    }

    /// Remaps values in place.
    ///
    /// Returns [`AggError::UnresolvedStagedHandle`] if any staged-domain handle has no resolved
    /// mapping.
    pub fn remap_values_in_place(&self, values: &mut [Value]) -> Result<(), AggError> {
        for value in values {
            match value {
                Value::Agg(handle) => *handle = self.remap_handle(*handle)?,
                Value::Closure(closure) => closure.env = self.remap_handle(closure.env)?,
                _ => {}
            }
        }
        Ok(())
    }

    /// Remaps one aggregate handle, rejecting unreachable or invalid source handles.
    pub fn remap_handle(&self, handle: AggHandle) -> Result<AggHandle, AggError> {
        if handle.0 < self.base_len {
            return Ok(handle);
        }

        let local = handle.0 - self.base_len;
        let Some(idx) = usize::try_from(local).ok() else {
            return Err(AggError::UnresolvedStagedHandle);
        };
        let Some(mapped) = self.staged_to_base.get(idx).and_then(|h| *h) else {
            return Err(AggError::UnresolvedStagedHandle);
        };
        Ok(mapped)
    }
}

#[derive(Copy, Clone, Debug)]
enum OverlayHandle {
    Base(AggHandle),
    Staged(AggHandle),
}

impl<'a> AggOverlay<'a> {
    /// Creates an overlay from a base, an encode-snapshot `base_len`, and a staged heap
    /// (low-level; see [`AggDelta::overlay`]).
    fn new(base: &'a AggHeap, base_len: u32, staged: &'a mut AggHeap) -> Self {
        Self {
            base,
            base_len,
            staged,
        }
    }

    /// Returns the base-length snapshot used for handle routing.
    #[must_use]
    pub const fn base_len(&self) -> u32 {
        self.base_len
    }

    /// Returns the aggregate type for `handle`.
    pub fn agg_type(&self, handle: AggHandle) -> Result<AggType, AggError> {
        match self.classify(handle) {
            OverlayHandle::Base(h) => self.base.agg_type(h),
            OverlayHandle::Staged(h) => self.staged.agg_type(h),
        }
    }

    /// Allocates a tuple in staged storage and returns a staged-encoded handle.
    pub fn tuple_new(&mut self, values: Vec<Value>) -> Result<AggHandle, AggError> {
        for value in &values {
            if let Some(handle) = aggregate_handle(value) {
                self.agg_type(handle)?;
            }
        }
        self.staged.check_capacity()?;
        let encoded = self.encode_staged_handle(AggHandle(self.staged.len_u32()))?;
        self.staged.push(AggNode::Tuple { values });
        Ok(encoded)
    }

    /// Returns tuple element `index`.
    pub fn tuple_get(&self, tuple: AggHandle, index: usize) -> Result<Value, AggError> {
        match self.classify(tuple) {
            OverlayHandle::Base(h) => self.base.tuple_get(h, index),
            OverlayHandle::Staged(h) => self.staged.tuple_get(h, index),
        }
    }

    /// Returns tuple length.
    pub fn tuple_len(&self, tuple: AggHandle) -> Result<usize, AggError> {
        match self.classify(tuple) {
            OverlayHandle::Base(h) => self.base.tuple_len(h),
            OverlayHandle::Staged(h) => self.staged.tuple_len(h),
        }
    }

    /// Allocates a struct of a shape interned in the base heap and returns a staged handle.
    ///
    /// Rejects an unknown or array shape with [`AggError::UnknownShape`], and a field count that
    /// differs from the shape with [`AggError::BadArity`].
    pub fn struct_new(
        &mut self,
        shape: ShapeId,
        values: Vec<Value>,
    ) -> Result<AggHandle, AggError> {
        self.base.check_struct_shape(shape, values.len())?;
        for value in &values {
            if let Some(handle) = aggregate_handle(value) {
                self.agg_type(handle)?;
            }
        }
        self.staged.check_capacity()?;
        let encoded = self.encode_staged_handle(AggHandle(self.staged.len_u32()))?;
        self.staged.push(AggNode::Struct { shape, values });
        Ok(encoded)
    }

    /// Returns struct field `field_index`.
    pub fn struct_get(&self, st: AggHandle, field_index: usize) -> Result<Value, AggError> {
        match self.classify(st) {
            OverlayHandle::Base(h) => self.base.struct_get(h, field_index),
            OverlayHandle::Staged(h) => self.staged.struct_get(h, field_index),
        }
    }

    /// Returns struct field count.
    pub fn struct_field_count(&self, st: AggHandle) -> Result<usize, AggError> {
        match self.classify(st) {
            OverlayHandle::Base(h) => self.base.struct_field_count(h),
            OverlayHandle::Staged(h) => self.staged.struct_field_count(h),
        }
    }

    /// Allocates an array of a shape interned in the base heap and returns a staged handle.
    ///
    /// Rejects an unknown or struct shape with [`AggError::UnknownShape`].
    pub fn array_new(&mut self, shape: ShapeId, values: Vec<Value>) -> Result<AggHandle, AggError> {
        self.base.check_array_shape(shape)?;
        for value in &values {
            if let Some(handle) = aggregate_handle(value) {
                self.agg_type(handle)?;
            }
        }
        self.staged.check_capacity()?;
        let encoded = self.encode_staged_handle(AggHandle(self.staged.len_u32()))?;
        self.staged.push(AggNode::Array { shape, values });
        Ok(encoded)
    }

    /// Returns array element `index`.
    pub fn array_get(&self, arr: AggHandle, index: usize) -> Result<Value, AggError> {
        match self.classify(arr) {
            OverlayHandle::Base(h) => self.base.array_get(h, index),
            OverlayHandle::Staged(h) => self.staged.array_get(h, index),
        }
    }

    /// Returns array length.
    pub fn array_len(&self, arr: AggHandle) -> Result<usize, AggError> {
        match self.classify(arr) {
            OverlayHandle::Base(h) => self.base.array_len(h),
            OverlayHandle::Staged(h) => self.staged.array_len(h),
        }
    }

    #[inline]
    fn classify(&self, handle: AggHandle) -> OverlayHandle {
        if handle.0 < self.base_len {
            OverlayHandle::Base(handle)
        } else {
            OverlayHandle::Staged(AggHandle(handle.0 - self.base_len))
        }
    }

    #[inline]
    fn encode_staged_handle(&self, local: AggHandle) -> Result<AggHandle, AggError> {
        let encoded = self
            .base_len
            .checked_add(local.0)
            .ok_or(AggError::HandleOverflow)?;
        Ok(AggHandle(encoded))
    }
}

impl AggHeap {
    pub(crate) fn node_values(&self) -> impl Iterator<Item = &[Value]> {
        self.nodes.iter().map(AggNode::values)
    }

    /// Moves every function and closure in nodes from `start` onward to `unit`.
    ///
    /// Imported single-program captures use this to name the unit that runs their program.
    pub(crate) fn retarget_units_since(&mut self, start: u32, unit: crate::value::UnitId) {
        let start = self.index(start);
        for node in &mut self.nodes[start..] {
            for value in node.values_mut() {
                match value {
                    Value::Func(function) => function.unit = unit,
                    Value::Closure(closure) => closure.func.unit = unit,
                    _ => {}
                }
            }
        }
    }

    /// Enumerates immediate opaque object references in all allocated aggregate nodes.
    ///
    /// Each item is `(heap-local node, field/element index, object token)`. All nodes are
    /// included, so no graph expansion or deduplication is necessary. This is a conservative
    /// inventory, not a minimal root set or a collection operation; object lifetimes and other
    /// roots remain the embedding runtime's responsibility.
    pub fn object_references(
        &self,
    ) -> impl Iterator<Item = (AggHandle, usize, crate::value::Obj)> + '_ {
        (self.base..).zip(&self.nodes).flat_map(|(handle, node)| {
            let handle = AggHandle(handle);
            node.values()
                .iter()
                .enumerate()
                .filter_map(move |(field, value)| match value {
                    Value::Obj(object) => Some((handle, field, *object)),
                    _ => None,
                })
        })
    }

    /// Creates an empty heap.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Marks whether computations its VM saved hold handles into this heap.
    pub(crate) fn set_pinned(&mut self, pinned: bool) {
        self.pinned = pinned;
    }

    /// Whether computations its VM saved hold handles into this heap.
    pub(crate) fn is_pinned(&self) -> bool {
        self.pinned
    }

    fn check_unpinned(&self) {
        assert!(
            !self.pinned,
            "the VM holds saved computations whose aggregates this would discard; \
             collect with `Vm::collect` or resume them first"
        );
    }

    /// An empty heap sharing this heap's interned shapes.
    pub(crate) fn empty_with_shapes(&self) -> Self {
        Self {
            nodes: Vec::new(),
            base: 0,
            shapes: Arc::clone(&self.shapes),
            pinned: false,
        }
    }

    /// The position in `nodes` of a handle at or above the base, clamped to the end.
    fn index(&self, handle: u32) -> usize {
        (handle.saturating_sub(self.base) as usize).min(self.nodes.len())
    }

    /// Interns `shape`, returning the existing ID for an equal shape.
    ///
    /// Shapes are never removed. A heap shares its table with snapshots taken from it until
    /// either side interns a new shape, which then copies the table.
    pub fn intern_shape(&mut self, shape: AggShape) -> Result<ShapeId, AggError> {
        if let Some(&id) = self.shapes.ids.get(&shape) {
            return Ok(id);
        }
        Arc::make_mut(&mut self.shapes)
            .intern(&shape)
            .ok_or(AggError::HandleOverflow)
    }

    /// Translates a shape of `source` into this heap, interning it if necessary.
    ///
    /// Heaps that still share one shape table (a heap and its snapshots) keep the same ID.
    pub fn import_shape(&mut self, source: &Self, id: ShapeId) -> Result<ShapeId, AggError> {
        if Arc::ptr_eq(&self.shapes, &source.shapes) {
            return Ok(id);
        }
        let shape = source.shape(id).ok_or(AggError::UnknownShape)?;
        if let Some(&id) = self.shapes.ids.get(shape) {
            return Ok(id);
        }
        Arc::make_mut(&mut self.shapes)
            .intern(shape)
            .ok_or(AggError::HandleOverflow)
    }

    /// The shape interned as `id` in this heap.
    #[must_use]
    pub fn shape(&self, id: ShapeId) -> Option<&AggShape> {
        self.shapes.get(id)
    }

    /// Number of shapes interned in this heap.
    #[must_use]
    pub fn shape_count(&self) -> usize {
        self.shapes.shapes.len()
    }

    /// Moves every node into a new heap, leaving this heap empty but keeping its shapes.
    ///
    /// Shape IDs and handles in the returned heap match this heap's, so its values keep their
    /// meaning. This heap's handle window returns to zero, as for a new heap.
    ///
    /// # Panics
    ///
    /// If the heap belongs to a VM holding saved computations, as for [`Self::clear`].
    #[must_use]
    pub fn take_nodes(&mut self) -> Self {
        self.check_unpinned();
        Self {
            nodes: core::mem::take(&mut self.nodes),
            base: core::mem::take(&mut self.base),
            shapes: Arc::clone(&self.shapes),
            pinned: false,
        }
    }

    fn check_struct_shape(&self, shape: ShapeId, fields: usize) -> Result<(), AggError> {
        match self.shape(shape) {
            Some(AggShape::Struct(def)) if def.field_types.len() == fields => Ok(()),
            Some(AggShape::Struct(_)) => Err(AggError::BadArity),
            _ => Err(AggError::UnknownShape),
        }
    }

    fn check_array_shape(&self, shape: ShapeId) -> Result<(), AggError> {
        match self.shape(shape) {
            Some(AggShape::Array(_)) => Ok(()),
            _ => Err(AggError::UnknownShape),
        }
    }

    /// Copies roots and their reachable aggregate graph into an independent owned snapshot.
    ///
    /// Visits only reachable nodes, preserves sharing and distinct node identity, and rejects
    /// dangling handles. Plain byte/string roots are copied. Unreachable heap data is not copied.
    pub fn snapshot(&self, values: &[Value]) -> Result<ValueSnapshot, AggError> {
        self.snapshot_owned(values.to_vec())
    }

    /// Moves roots and their reachable graph into an independent owned snapshot.
    ///
    /// Discards unreachable nodes and remaps handles in place, preserving sharing and distinct
    /// node identity without cloning byte/string payloads or retained aggregate nodes. The
    /// snapshot discards spare node capacity. Dangling roots or edges return an error.
    /// The returned remapping relates original handles to snapshot handles, so callers can
    /// transfer their own per-node metadata. Unreachable handles have no mapping. Function and
    /// nominal type IDs still belong to their original program; host objects remain host-owned.
    pub fn into_snapshot(
        mut self,
        mut values: Vec<Value>,
    ) -> Result<(ValueSnapshot, AggRemap), AggError> {
        let plan = self
            .plan_relocation(values.iter().filter_map(aggregate_handle), 0)
            .map_err(|error| match error {
                PlanError::Dangling(_) => AggError::BadHandle,
                PlanError::Aggregate(error) => error,
            })?;
        self.apply_compaction(&plan);
        let remap = plan.remap;
        remap.remap_values_in_place(&mut values)?;
        self.nodes.shrink_to_fit();
        // The snapshot owns its aggregates; no saved computation holds handles into them.
        self.pinned = false;
        Ok((
            ValueSnapshot {
                values,
                aggregates: self,
            },
            remap,
        ))
    }

    pub(crate) fn snapshot_owned(&self, mut values: Vec<Value>) -> Result<ValueSnapshot, AggError> {
        let mut aggregates = self.empty_with_shapes();
        copy_roots_into(|handle| self.node(handle), &mut aggregates, &mut values, Ok)?;
        Ok(ValueSnapshot { values, aggregates })
    }

    /// Imports a snapshot, returning roots whose aggregate handles belong to this heap.
    ///
    /// Import copies reachable contents and preserves sharing. The heap is unchanged on error.
    pub fn import(&mut self, snapshot: &ValueSnapshot) -> Result<Vec<Value>, AggError> {
        let mut values = snapshot.values.clone();
        let source = &snapshot.aggregates;
        if Arc::ptr_eq(&source.shapes, &self.shapes) {
            copy_roots_into(|handle| source.node(handle), self, &mut values, Ok)?;
            return Ok(values);
        }
        // Intern every shape the snapshot uses before copying, so a failure leaves no nodes.
        let mut translated = BTreeMap::new();
        for node in &source.nodes {
            let (AggNode::Struct { shape, .. } | AggNode::Array { shape, .. }) = node else {
                continue;
            };
            if !translated.contains_key(shape) {
                translated.insert(*shape, self.import_shape(source, *shape)?);
            }
        }
        copy_roots_into(
            |handle| source.node(handle),
            self,
            &mut values,
            |shape| {
                translated
                    .get(&shape)
                    .copied()
                    .ok_or(AggError::UnknownShape)
            },
        )?;
        Ok(values)
    }

    /// Returns how many nodes the heap holds, as `u32`.
    ///
    /// Until a VM collection moves the handle window this is also one past the newest handle;
    /// [`Self::handle_end`] is that bound in general.
    #[must_use]
    pub fn len_u32(&self) -> u32 {
        u32::try_from(self.nodes.len()).unwrap_or(u32::MAX)
    }

    /// Returns one past the newest node's handle: the end of the handle window.
    ///
    /// Handles of this heap lie in `self.handle_end() - self.len_u32()..self.handle_end()`.
    /// The next node allocated gets this handle. See the type documentation for windows.
    #[must_use]
    pub fn handle_end(&self) -> u32 {
        u32::try_from(u64::from(self.base) + self.nodes.len() as u64).unwrap_or(u32::MAX)
    }

    /// Removes all aggregate nodes while preserving allocated capacity.
    ///
    /// The handle window returns to zero, as for a new heap.
    ///
    /// # Panics
    ///
    /// If the heap belongs to a VM holding saved computations: their handles would name the
    /// next aggregates allocated. Collect with [`crate::vm::Vm::collect`] instead.
    pub fn clear(&mut self) {
        self.check_unpinned();
        self.nodes.clear();
        self.base = 0;
    }

    pub(crate) fn truncate(&mut self, len: u32) {
        let len = self.index(len);
        self.nodes.truncate(len);
    }

    /// Compacts only the run-local suffix; retained nodes cannot refer to it.
    pub(crate) fn retain_since(
        &mut self,
        base_len: u32,
        roots: &mut [Value],
    ) -> Result<(), AggError> {
        self.compact_since(base_len, roots, false).map(|_| ())
    }

    fn compact_since(
        &mut self,
        base_len: u32,
        roots: &mut [Value],
        keep_remap: bool,
    ) -> Result<Option<AggRemap>, AggError> {
        let start = self.index(base_len);
        let reachable = reachable_nodes(
            &self.nodes[start..],
            base_len,
            roots.iter().filter_map(aggregate_handle),
        )
        .map_err(|_| AggError::UnresolvedStagedHandle)?;
        if !keep_remap && reachable.iter().all(|&live| live) {
            return Ok(None);
        }
        let plan = Compaction::new(base_len, base_len, &reachable)?;
        self.apply_compaction(&plan);
        plan.remap.remap_values_in_place(roots)?;
        Ok(Some(plan.remap))
    }

    /// Plans moving everything `roots` reach into a window starting at `dest`, without
    /// mutating. Every root must name a node of this heap.
    fn plan_relocation(
        &self,
        roots: impl IntoIterator<Item = AggHandle>,
        dest: u32,
    ) -> Result<Compaction, PlanError> {
        let reachable = self.reachable_from(roots)?;
        Compaction::new(self.base, dest, &reachable).map_err(PlanError::Aggregate)
    }

    /// Which nodes `roots` reach. A root below the window's base names no node either.
    fn reachable_from(
        &self,
        roots: impl IntoIterator<Item = AggHandle>,
    ) -> Result<Vec<bool>, PlanError> {
        let mut stale = None;
        let roots = roots.into_iter().inspect(|&handle| {
            if stale.is_none() && handle.0 < self.base {
                stale = Some(handle);
            }
        });
        let reachable =
            reachable_nodes(&self.nodes, self.base, roots).map_err(PlanError::Dangling)?;
        match stale {
            Some(handle) => Err(PlanError::Dangling(handle)),
            None => Ok(reachable),
        }
    }

    /// Plans a whole-heap collection: survivors move to a fresh handle window, so handles
    /// issued before it name nothing afterwards. Mutates nothing.
    ///
    /// Windows start below `limit`, normally [`WINDOW_LIMIT`]; tests lower it to reach a wrap.
    pub(crate) fn plan_collection(
        &self,
        roots: impl IntoIterator<Item = AggHandle>,
        limit: u32,
    ) -> Result<Compaction, PlanError> {
        let reachable = self.reachable_from(roots)?;
        let live = u32::try_from(reachable.iter().filter(|&&live| live).count())
            .expect("heap lengths fit u32");
        let end = self.handle_end();
        // Otherwise the next window starts above every handle this one issued. Past the limit
        // it wraps to zero, which still leaves the current window empty when the survivors fit
        // below its base; failing that, survivors stay in this window and stale handles go
        // undetected.
        let dest = if live as usize == self.nodes.len() {
            // Nothing is reclaimed, so nothing moves and every handle keeps its node.
            self.base
        } else if end.checked_add(live).is_some_and(|top| top <= limit) {
            end
        } else if live <= self.base {
            0
        } else {
            self.base
        };
        Compaction::new(self.base, dest, &reachable).map_err(PlanError::Aggregate)
    }

    /// Applies a plan made for this heap's current contents. It cannot fail.
    ///
    /// Survivors keep their order and sharing, and the heap keeps its capacity; their own
    /// field and payload allocations do not move.
    pub(crate) fn apply_compaction(&mut self, plan: &Compaction) {
        let source = plan.remap.base_len;
        let identity = plan.live as usize == plan.remap.staged_to_base.len();
        if identity && plan.dest == source {
            // Every node survives in place; every handle maps to itself.
            return;
        }
        let start = self.index(source);
        let mut next = start;
        for (local, mapped) in plan.remap.staged_to_base.iter().enumerate() {
            if mapped.is_some() {
                let current = start + local;
                plan.remap
                    .remap_values_in_place(self.nodes[current].values_mut())
                    .expect("planning traced every edge of a surviving node");
                self.nodes.swap(next, current);
                next += 1;
            }
        }
        self.nodes.truncate(next);
        if source == self.base {
            // The whole heap moved into the plan's window.
            self.base = plan.dest;
        }
    }

    /// Logical bytes of the suffix nodes a plan keeps and removes: node headers, field slots and
    /// byte/string contents, excluding allocator overhead and spare capacity.
    pub(crate) fn measure(&self, plan: &Compaction) -> (u64, u64) {
        let start = self.index(plan.remap.base_len);
        let mut live = 0_u64;
        let mut reclaimed = 0_u64;
        for (node, mapped) in self.nodes[start..].iter().zip(&plan.remap.staged_to_base) {
            let bytes = node_bytes(node);
            if mapped.is_some() {
                live += bytes;
            } else {
                reclaimed += bytes;
            }
        }
        (live, reclaimed)
    }

    /// Returns the aggregate type for `handle`.
    pub fn agg_type(&self, handle: AggHandle) -> Result<AggType, AggError> {
        match self.node(handle)? {
            AggNode::Tuple { values } => Ok(AggType::Tuple {
                arity: u32::try_from(values.len()).unwrap_or(u32::MAX),
            }),
            AggNode::Struct { shape, .. } => Ok(AggType::Struct { shape: *shape }),
            AggNode::Array { shape, .. } => Ok(AggType::Array { shape: *shape }),
        }
    }

    /// Allocates a tuple aggregate.
    ///
    /// Rejects dangling aggregate/closure-environment children and handle overflow before mutation.
    pub fn tuple_new(&mut self, values: Vec<Value>) -> Result<AggHandle, AggError> {
        self.check_children(&values)?;
        self.check_capacity()?;
        Ok(self.push(AggNode::Tuple { values }))
    }

    /// Allocates a struct aggregate.
    ///
    /// Rejects dangling children and handle overflow. Field schemas are checked separately.
    ///
    /// `shape` must be a struct shape interned in this heap with one field per value;
    /// otherwise this returns [`AggError::UnknownShape`] or [`AggError::BadArity`].
    pub fn struct_new(
        &mut self,
        shape: ShapeId,
        values: Vec<Value>,
    ) -> Result<AggHandle, AggError> {
        self.check_struct_shape(shape, values.len())?;
        self.check_children(&values)?;
        self.check_capacity()?;
        Ok(self.push(AggNode::Struct { shape, values }))
    }

    /// Allocates an array aggregate.
    ///
    /// Rejects dangling children and handle overflow. Element schemas are checked separately.
    ///
    /// `shape` must be an array shape interned in this heap; otherwise this returns
    /// [`AggError::UnknownShape`].
    pub fn array_new(&mut self, shape: ShapeId, values: Vec<Value>) -> Result<AggHandle, AggError> {
        self.check_array_shape(shape)?;
        self.check_children(&values)?;
        self.check_capacity()?;
        Ok(self.push(AggNode::Array { shape, values }))
    }

    /// Returns tuple element `index`.
    pub fn tuple_get(&self, tuple: AggHandle, index: usize) -> Result<Value, AggError> {
        self.tuple_get_ref(tuple, index).cloned()
    }

    /// Returns a borrowed tuple element `index`.
    pub fn tuple_get_ref(&self, tuple: AggHandle, index: usize) -> Result<&Value, AggError> {
        match self.node(tuple)? {
            AggNode::Tuple { values } => values.get(index).ok_or(AggError::OutOfBounds),
            _ => Err(AggError::WrongKind),
        }
    }

    /// Returns tuple length.
    pub fn tuple_len(&self, tuple: AggHandle) -> Result<usize, AggError> {
        match self.node(tuple)? {
            AggNode::Tuple { values } => Ok(values.len()),
            _ => Err(AggError::WrongKind),
        }
    }

    /// Returns struct field `field_index` (index into the stable field ordering for `type_id`).
    pub fn struct_get(&self, st: AggHandle, field_index: usize) -> Result<Value, AggError> {
        self.struct_get_ref(st, field_index).cloned()
    }

    /// Returns a borrowed struct field `field_index`.
    pub fn struct_get_ref(&self, st: AggHandle, field_index: usize) -> Result<&Value, AggError> {
        match self.node(st)? {
            AggNode::Struct { values, .. } => values.get(field_index).ok_or(AggError::OutOfBounds),
            _ => Err(AggError::WrongKind),
        }
    }

    /// Returns struct field count.
    pub fn struct_field_count(&self, st: AggHandle) -> Result<usize, AggError> {
        match self.node(st)? {
            AggNode::Struct { values, .. } => Ok(values.len()),
            _ => Err(AggError::WrongKind),
        }
    }

    /// Returns array length.
    pub fn array_len(&self, arr: AggHandle) -> Result<usize, AggError> {
        match self.node(arr)? {
            AggNode::Array { values, .. } => Ok(values.len()),
            _ => Err(AggError::WrongKind),
        }
    }

    /// Returns array element `index`.
    pub fn array_get(&self, arr: AggHandle, index: usize) -> Result<Value, AggError> {
        self.array_get_ref(arr, index).cloned()
    }

    /// Returns a borrowed array element `index`.
    pub fn array_get_ref(&self, arr: AggHandle, index: usize) -> Result<&Value, AggError> {
        match self.node(arr)? {
            AggNode::Array { values, .. } => values.get(index).ok_or(AggError::OutOfBounds),
            _ => Err(AggError::WrongKind),
        }
    }

    /// Returns a debug view of the underlying node for diagnostics.
    pub fn debug_node(&self, handle: AggHandle) -> Result<String, AggError> {
        Ok(match self.node(handle)? {
            AggNode::Tuple { values } => format!("Tuple({})", values.len()),
            AggNode::Struct { shape, values } => {
                format!("Struct(shape={}, fields={})", shape.0, values.len())
            }
            AggNode::Array { shape, values } => {
                format!("Array(shape={}, len={})", shape.0, values.len())
            }
        })
    }

    fn check_children(&self, values: &[Value]) -> Result<(), AggError> {
        for value in values {
            if let Some(handle) = aggregate_handle(value) {
                self.node(handle)?;
            }
        }
        Ok(())
    }

    fn check_capacity(&self) -> Result<(), AggError> {
        if self.handle_end() == u32::MAX {
            Err(AggError::HandleOverflow)
        } else {
            Ok(())
        }
    }

    fn push(&mut self, node: AggNode) -> AggHandle {
        let idx = self.handle_end();
        self.nodes.push(node);
        AggHandle(idx)
    }

    // Kind-specific projection validates the operation before a runtime payload source is stored.
    pub(crate) fn value_ref(&self, handle: AggHandle, index: usize) -> Result<&Value, AggError> {
        self.node(handle)?
            .values()
            .get(index)
            .ok_or(AggError::OutOfBounds)
    }

    fn node(&self, handle: AggHandle) -> Result<&AggNode, AggError> {
        let index = handle.0.checked_sub(self.base).ok_or(AggError::BadHandle)?;
        self.nodes.get(index as usize).ok_or(AggError::BadHandle)
    }
}

fn copy_roots_into<'a>(
    node: impl Fn(AggHandle) -> Result<&'a AggNode, AggError>,
    target: &mut AggHeap,
    roots: &mut [Value],
    mut shape: impl FnMut(ShapeId) -> Result<ShapeId, AggError>,
) -> Result<(), AggError> {
    let base_len = target.handle_end();
    let mut indices = BTreeMap::new();
    let mut pending = Vec::new();
    let remap = |value: &mut Value,
                 indices: &mut BTreeMap<u32, u32>,
                 pending: &mut Vec<u32>|
     -> Result<(), AggError> {
        let handle = match value {
            Value::Agg(h) => h,
            Value::Closure(c) => &mut c.env,
            _ => return Ok(()),
        };
        node(*handle)?;
        let next = u32::try_from(indices.len()).map_err(|_| AggError::HandleOverflow)?;
        let mapped = match indices.entry(handle.0) {
            alloc::collections::btree_map::Entry::Occupied(entry) => *entry.get(),
            alloc::collections::btree_map::Entry::Vacant(entry) => {
                // Leave the final count representable by the heap's u32 length.
                base_len
                    .checked_add(next)
                    .and_then(|x| x.checked_add(1))
                    .ok_or(AggError::HandleOverflow)?;
                pending.push(handle.0);
                *entry.insert(base_len + next)
            }
        };
        *handle = AggHandle(mapped);
        Ok(())
    };
    for root in roots.iter_mut() {
        remap(root, &mut indices, &mut pending)?;
    }
    let mut nodes = Vec::new();
    let mut cursor = 0;
    while cursor < pending.len() {
        let mut current = node(AggHandle(pending[cursor]))?.clone();
        if let Some(id) = current.shape_mut() {
            *id = shape(*id)?;
        }
        for value in current.values_mut() {
            remap(value, &mut indices, &mut pending)?;
        }
        nodes.push(current);
        cursor += 1;
    }
    let delta = AggDelta {
        base_len,
        staged: AggHeap {
            nodes,
            base: 0,
            shapes: Arc::clone(&target.shapes),
            pinned: false,
        },
    };
    let remap = delta.merge_into(target, roots)?;
    remap.remap_values_in_place(roots)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::{Closure, FuncId};
    use crate::value::{FuncRef, UnitId};

    fn struct_shape(heap: &mut AggHeap, fields: usize) -> ShapeId {
        heap.intern_shape(AggShape::Struct(StructTypeDef {
            field_names: (0..fields).map(|i| format!("f{i}")).collect(),
            field_types: vec![ValueType::I64; fields],
        }))
        .unwrap()
    }

    fn shapes_of(fields: usize) -> AggShape {
        AggShape::Struct(StructTypeDef {
            field_names: (0..fields).map(|i| format!("f{i}")).collect(),
            field_types: vec![ValueType::I64; fields],
        })
    }

    fn array_shape(heap: &mut AggHeap, element: ValueType) -> ShapeId {
        heap.intern_shape(AggShape::Array(element)).unwrap()
    }

    #[test]
    fn staging_promotion_keeps_handles_sharing_and_payload_allocations() {
        let mut base = AggHeap::new();
        let original = base.tuple_new(vec![Value::I64(1)]).unwrap();
        let bytes = vec![42; 4096];
        let pointer = bytes.as_ptr();
        let mut delta = AggDelta::for_base(&base);
        let mut overlay = delta.overlay(&base);
        let child = overlay
            .tuple_new(vec![Value::Agg(original), Value::Bytes(bytes)])
            .unwrap();
        let root = overlay
            .tuple_new(vec![
                Value::Agg(child),
                Value::Closure(Closure {
                    func: FuncRef::new(UnitId(0), FuncId(8)),
                    env: child,
                }),
            ])
            .unwrap();
        delta.promote_all(&mut base).unwrap();
        assert_eq!(base.len_u32(), 3);
        assert_eq!(base.tuple_get(root, 0), Ok(Value::Agg(child)));
        assert_eq!(
            base.tuple_get(root, 1),
            Ok(Value::Closure(Closure {
                func: FuncRef::new(UnitId(0), FuncId(8)),
                env: child
            }))
        );
        assert_eq!(base.tuple_get(child, 0), Ok(Value::Agg(original)));
        let Value::Bytes(bytes) = base.tuple_get_ref(child, 1).unwrap() else {
            panic!("moved payload");
        };
        assert_eq!(
            bytes.as_ptr(),
            pointer,
            "promotion must move payload ownership"
        );
    }

    #[test]
    fn staging_promotion_rejects_a_changed_base_before_mutating_it() {
        let mut base = AggHeap::new();
        let mut delta = AggDelta::for_base(&base);
        delta.overlay(&base).tuple_new(vec![Value::I64(1)]).unwrap();
        let new_base = base.tuple_new(vec![Value::I64(2)]).unwrap();
        assert_eq!(
            delta.promote_all(&mut base),
            Err(AggError::UnresolvedStagedHandle)
        );
        assert_eq!(base.len_u32(), 1);
        assert_eq!(base.tuple_get(new_base, 0), Ok(Value::I64(2)));
    }

    #[test]
    fn consuming_snapshot_moves_payloads_and_preserves_aliases() {
        let mut heap = AggHeap::new();
        let discarded = heap.tuple_new(vec![Value::I64(-1)]).unwrap();
        let payload = vec![42_u8; 4096];
        let pointer = payload.as_ptr();
        let child = heap.tuple_new(vec![Value::Bytes(payload)]).unwrap();
        let equal_but_distinct = heap.tuple_new(vec![Value::I64(-1)]).unwrap();
        let root = heap
            .tuple_new(vec![
                Value::Agg(child),
                Value::Agg(child),
                Value::Agg(equal_but_distinct),
            ])
            .unwrap();
        let (snapshot, remap) = heap
            .into_snapshot(vec![
                Value::Agg(root),
                Value::Closure(Closure {
                    func: FuncRef::new(UnitId(0), FuncId(7)),
                    env: child,
                }),
            ])
            .unwrap();
        assert_eq!(snapshot.aggregates().len_u32(), 3);
        let Value::Agg(root) = snapshot.values()[0] else {
            panic!("root")
        };
        let Value::Agg(first) = snapshot.aggregates().tuple_get(root, 0).unwrap() else {
            panic!("child")
        };
        assert_eq!(
            snapshot.aggregates().tuple_get(root, 1).unwrap(),
            Value::Agg(first)
        );
        let Value::Bytes(bytes) = snapshot.aggregates().tuple_get_ref(first, 0).unwrap() else {
            panic!("payload")
        };
        assert_eq!(bytes.as_ptr(), pointer);
        assert_eq!(remap.remap_handle(child), Ok(first));
        assert!(remap.remap_handle(discarded).is_err());
        assert_eq!(
            snapshot.values()[1],
            Value::Closure(Closure {
                func: FuncRef::new(UnitId(0), FuncId(7)),
                env: first
            })
        );
        assert_eq!(discarded.0, 0); // The dead prefix forces root/edge remapping.
    }

    #[test]
    fn consuming_snapshot_rejects_dangling_roots_and_drops_unreachable_nodes() {
        assert!(matches!(
            AggHeap::new().into_snapshot(vec![Value::Agg(AggHandle(0))]),
            Err(AggError::BadHandle)
        ));
        let mut heap = AggHeap::new();
        heap.tuple_new(vec![Value::I64(1)]).unwrap();
        let (snapshot, _) = heap.into_snapshot(vec![Value::I64(2)]).unwrap();
        assert_eq!(snapshot.aggregates().len_u32(), 0);
        assert_eq!(snapshot.aggregates().nodes.capacity(), 0);
        assert_eq!(snapshot.values(), &[Value::I64(2)]);
    }

    use alloc::vec;

    fn agg_handle(v: Value) -> AggHandle {
        match v {
            Value::Agg(h) => h,
            _ => panic!("expected Value::Agg"),
        }
    }

    /// Builds a delta snapshotting `base` and stages aggregates through an overlay, returning the
    /// delta plus whatever `build` returns (typically the staged-encoded handles it allocated).
    fn staged_delta<R>(
        base: &AggHeap,
        build: impl FnOnce(&mut AggOverlay<'_>) -> R,
    ) -> (AggDelta, R) {
        let mut delta = AggDelta::for_base(base);
        let result = {
            let mut overlay = delta.overlay(base);
            build(&mut overlay)
        };
        (delta, result)
    }

    #[test]
    fn snapshots_preserve_sharing_identity_and_contents_across_heaps() {
        let mut source = AggHeap::new();
        let child = source
            .tuple_new(vec![Value::Bytes(vec![1, 2]), Value::Str("é".into())])
            .unwrap();
        let equal_distinct = source
            .tuple_new(vec![Value::Bytes(vec![1, 2]), Value::Str("é".into())])
            .unwrap();
        source.tuple_new(vec![Value::I64(999)]).unwrap();
        let root = source
            .tuple_new(vec![
                Value::Agg(child),
                Value::Agg(child),
                Value::Agg(equal_distinct),
                Value::Closure(Closure {
                    func: FuncRef::new(UnitId(0), FuncId(42)),
                    env: child,
                }),
            ])
            .unwrap();
        let bits = 0x7ff8_0000_0000_0123;
        let snapshot = source
            .snapshot(&[Value::Agg(root), Value::F64(f64::from_bits(bits))])
            .unwrap();
        source.clear();
        assert_eq!(snapshot.aggregates().len_u32(), 3);
        let Value::Agg(root) = snapshot.values()[0] else {
            unreachable!()
        };
        let first = snapshot.aggregates().tuple_get(root, 0).unwrap();
        assert_eq!(first, snapshot.aggregates().tuple_get(root, 1).unwrap());
        assert_ne!(first, snapshot.aggregates().tuple_get(root, 2).unwrap());
        let Value::Agg(first) = first else {
            unreachable!()
        };
        assert_eq!(
            snapshot.aggregates().tuple_get(first, 1),
            Ok(Value::Str("é".into()))
        );
        assert_eq!(
            snapshot.aggregates().tuple_get(root, 3),
            Ok(Value::Closure(Closure {
                func: FuncRef::new(UnitId(0), FuncId(42)),
                env: first
            }))
        );
        let mut target = AggHeap::new();
        let prior = target.tuple_new(vec![Value::Bool(true)]).unwrap();
        let imported = target.import(&snapshot).unwrap();
        assert_eq!(target.len_u32(), 4);
        assert_eq!(target.tuple_get(prior, 0), Ok(Value::Bool(true)));
        let Value::F64(f) = imported[1] else {
            unreachable!()
        };
        assert_eq!(f.to_bits(), bits);
        let Value::Agg(root) = imported[0] else {
            unreachable!()
        };
        assert_eq!(target.tuple_get(root, 0), target.tuple_get(root, 1));
        assert_ne!(target.tuple_get(root, 0), target.tuple_get(root, 2));
    }

    #[test]
    fn snapshot_import_rejects_bad_handles_without_mutating_the_destination() {
        let invalid = ValueSnapshot {
            values: vec![Value::Agg(AggHandle(9))],
            aggregates: AggHeap::new(),
        };
        let mut target = AggHeap::new();
        let old = target.tuple_new(vec![Value::I64(42)]).unwrap();
        assert_eq!(target.import(&invalid), Err(AggError::BadHandle));
        assert_eq!(target.len_u32(), 1);
        assert_eq!(target.tuple_get(old, 0), Ok(Value::I64(42)));
    }

    #[test]
    fn snapshot_traversal_is_iterative_for_deep_graphs() {
        let mut heap = AggHeap::new();
        let mut root = heap.tuple_new(vec![]).unwrap();
        for _ in 0..10_000 {
            root = heap.tuple_new(vec![Value::Agg(root)]).unwrap();
        }
        let snapshot = heap.snapshot(&[Value::Agg(root)]).unwrap();
        assert_eq!(snapshot.aggregates().len_u32(), 10_001);
    }

    #[test]
    fn constructors_reject_dangling_children_and_closure_environments_atomically() {
        for value in [
            Value::Agg(AggHandle(0)),
            Value::Closure(Closure {
                func: FuncRef::new(UnitId(0), FuncId(0)),
                env: AggHandle(0),
            }),
        ] {
            let mut heap = AggHeap::new();
            let st = struct_shape(&mut heap, 1);
            let arr = array_shape(&mut heap, ValueType::Agg);
            assert_eq!(
                heap.tuple_new(vec![value.clone()]),
                Err(AggError::BadHandle)
            );
            assert_eq!(
                heap.struct_new(st, vec![value.clone()]),
                Err(AggError::BadHandle)
            );
            assert_eq!(heap.array_new(arr, vec![value]), Err(AggError::BadHandle));
            assert_eq!(heap.len_u32(), 0);
        }
        let mut base = AggHeap::new();
        let child = base.tuple_new(vec![]).unwrap();
        let mut delta = AggDelta::for_base(&base);
        let mut overlay = delta.overlay(&base);
        assert_eq!(
            overlay.tuple_new(vec![Value::Agg(AggHandle(1))]),
            Err(AggError::BadHandle)
        );
        let parent = overlay.tuple_new(vec![Value::Agg(child)]).unwrap();
        assert_eq!(parent, AggHandle(1));
        assert_eq!(overlay.tuple_get(parent, 0), Ok(Value::Agg(child)));
    }

    #[test]
    fn contract_checks_validate_contents_and_nominal_ids() {
        use crate::asm::ModuleBuilder;
        use crate::contract::{Contract, ContractMismatch};
        use crate::module::{StructTypeDef, ValueType};
        let mut b = ModuleBuilder::new();
        let st_type = b.struct_type(StructTypeDef {
            field_names: vec!["x".into()],
            field_types: vec![ValueType::I64],
        });
        let elem_type = b.array_elem(ValueType::I64);
        let integer = b.contract(Contract::Kind(ValueType::I64)).unwrap();
        let st_contract = b
            .contract(Contract::Struct {
                type_id: st_type,
                fields: &[integer],
            })
            .unwrap();
        let arr_contract = b
            .contract(Contract::Array {
                elem_type_id: elem_type,
                element: integer,
            })
            .unwrap();
        let any_tuple = b.contract(Contract::Tuple(&[None])).unwrap();
        let empty_tuple = b.contract(Contract::Tuple(&[])).unwrap();
        let p = b.build_verified().unwrap();
        let mut heap = AggHeap::new();
        let mut units = crate::vm::UnitTable::default();
        let unit = units.install(Arc::new(p), &mut heap, &[]).unwrap();
        let st_shape = units.unit(unit).struct_shape(st_type).unwrap();
        let elem_shape = units.unit(unit).array_shape(elem_type).unwrap();
        let mut scratch = ContractScratch::default();
        let st = heap.struct_new(st_shape, vec![Value::Bool(true)]).unwrap();
        assert!(matches!(
            scratch.check(&units, unit, &heap, st, st_contract, 100),
            Err(CheckError::Mismatch(crate::contract::ContractViolation {
                mismatch: ContractMismatch::Kind { .. },
                ..
            }))
        ));
        // The heap enforces a struct's field count, so contracts never see a short struct.
        assert_eq!(heap.struct_new(st_shape, vec![]), Err(AggError::BadArity));
        let array = heap
            .array_new(elem_shape, vec![Value::I64(1), Value::Bool(false)])
            .unwrap();
        let Err(CheckError::Mismatch(failure)) =
            scratch.check(&units, unit, &heap, array, arr_contract, 100)
        else {
            panic!("expected wrong array element");
        };
        assert_eq!(failure.path, vec![crate::contract::ContractPath::Member(1)]);
        assert!(matches!(
            scratch.check(&units, unit, &heap, array, st_contract, 100),
            Err(CheckError::Mismatch(crate::contract::ContractViolation {
                mismatch: ContractMismatch::Aggregate { .. },
                ..
            }))
        ));
        let other = array_shape(&mut heap, ValueType::Bool);
        let wrong = heap.array_new(other, vec![]).unwrap();
        assert!(
            scratch
                .check(&units, unit, &heap, wrong, arr_contract, 100)
                .is_err()
        );
        let tuple = heap.tuple_new(vec![Value::Bool(false)]).unwrap();
        assert!(
            scratch
                .check(&units, unit, &heap, tuple, any_tuple, 100)
                .is_ok()
        );
        assert!(
            scratch
                .check(&units, unit, &heap, tuple, empty_tuple, 100)
                .is_err()
        );
    }

    #[test]
    fn tuple_roundtrip() {
        let mut h = AggHeap::new();
        let t = h.tuple_new(vec![Value::I64(1), Value::Bool(true)]).unwrap();
        assert_eq!(h.tuple_get(t, 0), Ok(Value::I64(1)));
        assert_eq!(h.tuple_get_ref(t, 0), Ok(&Value::I64(1)));
        assert_eq!(h.tuple_get(t, 1), Ok(Value::Bool(true)));
        assert_eq!(h.tuple_get(t, 2), Err(AggError::OutOfBounds));
        assert_eq!(h.tuple_get_ref(t, 2), Err(AggError::OutOfBounds));
    }

    #[test]
    fn array_len_get() {
        let mut h = AggHeap::new();
        let shape = array_shape(&mut h, ValueType::U64);
        let a = h
            .array_new(shape, vec![Value::U64(7), Value::U64(8)])
            .unwrap();
        assert_eq!(h.array_len(a), Ok(2));
        assert_eq!(h.array_get(a, 1), Ok(Value::U64(8)));
        assert_eq!(h.array_get_ref(a, 1), Ok(&Value::U64(8)));
    }

    #[test]
    fn struct_get_ref_borrows_field() {
        let mut h = AggHeap::new();
        let shape = struct_shape(&mut h, 1);
        let st = h
            .struct_new(shape, vec![Value::Str("name".into())])
            .unwrap();
        assert_eq!(h.struct_get_ref(st, 0), Ok(&Value::Str("name".into())));
        assert_eq!(h.struct_get_ref(st, 1), Err(AggError::OutOfBounds));
    }

    #[test]
    fn collections_move_survivors_to_a_fresh_window_and_stale_handles_name_nothing() {
        let mut heap = AggHeap::new();
        let dead = heap.tuple_new(vec![]).unwrap();
        let child = heap.tuple_new(vec![Value::I64(1)]).unwrap();
        let parent = heap.tuple_new(vec![Value::Agg(child)]).unwrap();
        let plan = heap.plan_collection([parent], WINDOW_LIMIT).unwrap();
        assert_eq!((plan.live(), plan.reclaimed(), plan.moved()), (2, 1, 2));
        assert_eq!(
            plan.window(),
            3..5,
            "survivors land above every earlier handle"
        );
        let moved = 4; // The parent follows its child, in order.
        heap.apply_compaction(&plan);
        assert_eq!((heap.len_u32(), heap.handle_end()), (2, 5));
        for stale in [dead, child, parent] {
            assert_eq!(heap.agg_type(stale), Err(AggError::BadHandle));
        }
        let Value::Agg(child) = heap.tuple_get(AggHandle(moved), 0).unwrap() else {
            panic!("child edge")
        };
        assert_eq!(heap.tuple_get(child, 0).unwrap(), Value::I64(1));
        assert_eq!(heap.tuple_new(vec![]).unwrap(), AggHandle(5));

        // An owned snapshot starts its own window again.
        let (snapshot, remap) = heap
            .into_snapshot(vec![Value::Agg(AggHandle(moved))])
            .unwrap();
        assert_eq!(snapshot.values(), [Value::Agg(AggHandle(1))]);
        assert_eq!(remap.remap_handle(child), Ok(AggHandle(0)));
        assert_eq!(snapshot.aggregates().len_u32(), 2);
    }

    #[test]
    fn clearing_or_taking_nodes_returns_the_window_to_zero() {
        let mut heap = AggHeap::new();
        heap.tuple_new(vec![]).unwrap();
        let kept = heap.tuple_new(vec![Value::I64(1)]).unwrap();
        let plan = heap.plan_collection([kept], WINDOW_LIMIT).unwrap();
        heap.apply_compaction(&plan);
        assert_eq!((heap.len_u32(), heap.handle_end()), (1, 3));

        // Taken nodes keep their handles; the emptied heap starts again at zero.
        let taken = heap.take_nodes();
        assert_eq!((taken.len_u32(), taken.handle_end()), (1, 3));
        assert_eq!(taken.tuple_get(AggHandle(2), 0).unwrap(), Value::I64(1));
        assert_eq!(heap.handle_end(), 0);
        assert_eq!(heap.tuple_new(vec![]).unwrap(), AggHandle(0));

        let mut cleared = taken;
        cleared.clear();
        assert_eq!(cleared.handle_end(), 0);
        assert_eq!(cleared.tuple_new(vec![]).unwrap(), AggHandle(0));
    }

    #[test]
    fn a_window_past_the_limit_wraps_below_the_old_one() {
        let mut heap = AggHeap::new();
        heap.base = WINDOW_LIMIT - 1;
        let kept = heap.tuple_new(vec![]).unwrap();
        heap.tuple_new(vec![]).unwrap();
        let plan = heap.plan_collection([kept], WINDOW_LIMIT).unwrap();
        assert_eq!(plan.window(), 0..1);
        heap.apply_compaction(&plan);
        assert_eq!(heap.agg_type(kept), Err(AggError::BadHandle));
        assert!(heap.agg_type(AggHandle(0)).is_ok());
    }

    #[test]
    fn len_u32_tracks_nodes() {
        let mut h = AggHeap::new();
        assert_eq!(h.len_u32(), 0);
        let _ = h.tuple_new(vec![]).unwrap();
        assert_eq!(h.len_u32(), 1);
        let shape = array_shape(&mut h, ValueType::U64);
        let _ = h.array_new(shape, vec![]).unwrap();
        assert_eq!(h.len_u32(), 2);
    }

    #[test]
    fn clear_empties_heap_and_preserves_capacity() {
        let mut h = AggHeap::new();
        let _ = h.tuple_new(vec![Value::I64(1)]).unwrap();
        let shape = struct_shape(&mut h, 1);
        let _ = h.struct_new(shape, vec![Value::Bool(true)]).unwrap();
        let cap_before = h.nodes.capacity();
        assert!(cap_before > 0);

        h.clear();

        assert_eq!(h.len_u32(), 0);
        assert_eq!(h.nodes.capacity(), cap_before);
        assert_eq!(h.shape(shape), Some(&shapes_of(1)), "clearing keeps shapes");
    }

    #[test]
    fn overlay_reads_base_and_staged_by_handle_domain() {
        let mut base = AggHeap::new();
        let shape = array_shape(&mut base, ValueType::U64);
        let base_tuple = base.tuple_new(vec![Value::I64(11)]).unwrap();
        let base_array = base
            .array_new(shape, vec![Value::U64(1), Value::U64(2)])
            .unwrap();
        let base_len = base.len_u32();
        let mut staged = AggHeap::new();

        let mut overlay = AggOverlay::new(&base, base_len, &mut staged);
        let staged_tuple = overlay
            .tuple_new(vec![Value::I64(22)])
            .expect("tuple alloc should succeed");
        let staged_array = overlay
            .array_new(shape, vec![Value::U64(9)])
            .expect("array alloc should succeed");

        assert!(staged_tuple.0 >= base_len);
        assert!(staged_array.0 >= base_len);

        assert_eq!(overlay.tuple_get(base_tuple, 0), Ok(Value::I64(11)));
        assert_eq!(overlay.array_len(base_array), Ok(2));
        assert_eq!(overlay.tuple_get(staged_tuple, 0), Ok(Value::I64(22)));
        assert_eq!(overlay.array_get(staged_array, 0), Ok(Value::U64(9)));
    }

    #[test]
    fn overlay_supports_struct_and_agg_type_across_spaces() {
        let mut base = AggHeap::new();
        let pair = struct_shape(&mut base, 2);
        let single = struct_shape(&mut base, 1);
        let base_struct = base
            .struct_new(pair, vec![Value::Bool(true), Value::I64(8)])
            .unwrap();
        let base_len = base.len_u32();
        let mut staged = AggHeap::new();
        let mut overlay = AggOverlay::new(&base, base_len, &mut staged);

        let staged_struct = overlay
            .struct_new(single, vec![Value::I64(33)])
            .expect("struct alloc should succeed");

        assert_eq!(overlay.struct_field_count(base_struct), Ok(2));
        assert_eq!(overlay.struct_get(base_struct, 1), Ok(Value::I64(8)));
        assert_eq!(overlay.struct_field_count(staged_struct), Ok(1));
        assert_eq!(overlay.struct_get(staged_struct, 0), Ok(Value::I64(33)));

        assert_eq!(
            overlay.agg_type(base_struct),
            Ok(AggType::Struct { shape: pair })
        );
        assert_eq!(
            overlay.agg_type(staged_struct),
            Ok(AggType::Struct { shape: single })
        );
    }

    #[test]
    fn overlay_new_allocations_are_staged_encoded() {
        let mut base = AggHeap::new();
        let _ = base.tuple_new(vec![Value::I64(1)]).unwrap();
        let _ = base.tuple_new(vec![Value::I64(2)]).unwrap();
        let base_len = base.len_u32();
        let mut staged = AggHeap::new();
        let mut overlay = AggOverlay::new(&base, base_len, &mut staged);

        let h0 = overlay.tuple_new(vec![]).expect("alloc should succeed");
        let h1 = overlay.tuple_new(vec![]).expect("alloc should succeed");

        assert_eq!(h0.0, base_len);
        assert_eq!(h1.0, base_len + 1);
        assert_eq!(overlay.base_len(), base_len);
    }

    #[test]
    fn overlay_allocations_round_trip_through_merge() {
        let mut base = AggHeap::new();
        let _ = base.tuple_new(vec![Value::I64(1)]).unwrap(); // base node 0
        let pair = struct_shape(&mut base, 2);

        let mut delta = AggDelta::for_base(&base);
        let root = {
            let mut overlay = delta.overlay(&base);
            let leaf = overlay.tuple_new(vec![Value::I64(42)]).expect("alloc");
            overlay
                .struct_new(pair, vec![Value::Agg(leaf), Value::Agg(AggHandle(0))])
                .expect("alloc")
        };

        let mut outputs = vec![Value::Agg(root)];
        let remap = delta.merge_into(&mut base, &outputs).expect("merge");
        remap.remap_values_in_place(&mut outputs).expect("remap");

        let root_h = agg_handle(outputs[0].clone());
        let leaf_h = agg_handle(base.struct_get(root_h, 0).expect("field 0"));
        assert!(root_h.0 < base.len_u32() && leaf_h.0 < base.len_u32());
        assert_eq!(base.tuple_get(leaf_h, 0), Ok(Value::I64(42))); // staged leaf survived
        assert_eq!(base.struct_get(root_h, 1), Ok(Value::Agg(AggHandle(0)))); // base ref kept
    }

    #[test]
    fn overlay_staged_handle_encoding_overflow_returns_error() {
        let base = AggHeap::new();
        let mut staged = AggHeap::new();
        let mut overlay = AggOverlay::new(&base, u32::MAX, &mut staged);

        let first = overlay
            .tuple_new(vec![Value::I64(1)])
            .expect("first staged allocation should fit at u32::MAX");
        assert_eq!(first, AggHandle(u32::MAX));
        assert_eq!(overlay.tuple_len(first), Ok(1));

        let second = overlay.tuple_new(vec![Value::I64(2)]);
        assert_eq!(second, Err(AggError::HandleOverflow));
    }

    #[test]
    fn delta_merge_is_deterministic_for_identical_inputs() {
        let mut base_a = AggHeap::new();
        let _ = base_a.tuple_new(vec![Value::I64(7)]).unwrap();
        let shape = array_shape(&mut base_a, ValueType::Agg);
        let mut base_b = base_a.clone();

        let (delta, root) = staged_delta(&base_a, |o| {
            let leaf = o.tuple_new(vec![Value::I64(1)]).expect("alloc");
            o.array_new(shape, vec![Value::Agg(leaf)]).expect("alloc")
        });
        let roots = vec![Value::Agg(root)];

        let remap_a = delta
            .clone()
            .merge_into(&mut base_a, &roots)
            .expect("merge should succeed");
        let remap_b = delta
            .merge_into(&mut base_b, &roots)
            .expect("merge should succeed");

        assert_eq!(remap_a, remap_b);
        let mapped_root_a = agg_handle(remap_a.remap_value(&roots[0]).expect("remap should work"));
        let mapped_root_b = agg_handle(remap_b.remap_value(&roots[0]).expect("remap should work"));
        assert_eq!(mapped_root_a, mapped_root_b);
        assert_eq!(base_a.len_u32(), base_b.len_u32());
        assert_eq!(
            base_a.array_get(mapped_root_a, 0),
            base_b.array_get(mapped_root_b, 0)
        );
    }

    #[test]
    fn delta_merge_rewrites_nested_staged_handles() {
        let mut base = AggHeap::new();

        let (delta, root) = staged_delta(&base, |o| {
            let leaf = o.tuple_new(vec![Value::I64(3)]).expect("alloc");
            o.tuple_new(vec![Value::Agg(leaf)]).expect("alloc")
        });
        let roots = vec![Value::Agg(root)];

        let remap = delta
            .merge_into(&mut base, &roots)
            .expect("merge should succeed");
        let mapped_root = agg_handle(remap.remap_value(&roots[0]).expect("remap should work"));
        assert_eq!(mapped_root, AggHandle(1));
        assert_eq!(base.tuple_get(mapped_root, 0), Ok(Value::Agg(AggHandle(0))));
        assert_eq!(base.tuple_get(AggHandle(0), 0), Ok(Value::I64(3)));
    }

    #[test]
    fn delta_merge_filters_unreachable_staged_nodes() {
        let mut base = AggHeap::new();

        let (delta, root) = staged_delta(&base, |o| {
            let keep = o.tuple_new(vec![Value::I64(10)]).expect("alloc");
            let _unreachable = o.tuple_new(vec![Value::I64(20)]).expect("alloc");
            o.tuple_new(vec![Value::Agg(keep)]).expect("alloc")
        });
        let roots = vec![Value::Agg(root)];

        let remap = delta
            .merge_into(&mut base, &roots)
            .expect("merge should succeed");
        let mapped_root = agg_handle(remap.remap_value(&roots[0]).expect("remap should work"));

        assert_eq!(base.len_u32(), 2);
        assert_eq!(mapped_root, AggHandle(1));
        assert_eq!(base.tuple_get(AggHandle(0), 0), Ok(Value::I64(10)));
        assert_eq!(
            base.tuple_get(AggHandle(1), 0),
            Ok(Value::Agg(AggHandle(0)))
        );
        assert_eq!(base.tuple_get(AggHandle(2), 0), Err(AggError::BadHandle));
    }

    #[test]
    fn delta_merge_rejects_out_of_range_staged_root_handle() {
        let mut base = AggHeap::new();
        let _ = base.tuple_new(vec![Value::I64(7)]).unwrap();
        let base_len = base.len_u32();
        let (delta, _filler) =
            staged_delta(&base, |o| o.tuple_new(vec![Value::I64(8)]).expect("alloc"));

        let malformed = Value::Agg(AggHandle(base_len + 10));
        let remap = delta.merge_into(&mut base, core::slice::from_ref(&malformed));
        assert_eq!(remap, Err(AggError::UnresolvedStagedHandle));
        assert_eq!(base.len_u32(), base_len);
    }

    #[test]
    fn delta_merge_rejects_reachable_node_with_unresolved_nested_staged_handle() {
        let mut base = AggHeap::new();
        let base_len = base.len_u32();
        // Forge corrupted internal data: public constructors now reject this reference.
        let delta = AggDelta {
            base_len,
            staged: AggHeap {
                base: 0,
                pinned: false,
                shapes: Arc::default(),
                nodes: vec![AggNode::Tuple {
                    values: vec![Value::Agg(AggHandle(base_len + 99))],
                }],
            },
        };
        let root = AggHandle(base_len);
        let roots = vec![Value::Agg(root)];

        let remap = delta.merge_into(&mut base, &roots);
        assert_eq!(remap, Err(AggError::UnresolvedStagedHandle));
        assert_eq!(base.len_u32(), base_len);
    }

    #[test]
    fn delta_merge_does_not_mutate_base_when_a_later_reachable_node_is_malformed() {
        // node 0 -> node 1 -> out-of-range handle: the failure surfaces only on the second
        // (reachable) node, so a non-atomic merge would have already appended node 0 to `base`.
        let mut base = AggHeap::new();
        let base_len = base.len_u32();
        assert_eq!(base_len, 0);

        // Forge invalid nodes directly to exercise defensive merge validation.
        let delta = AggDelta {
            base_len,
            staged: AggHeap {
                base: 0,
                pinned: false,
                shapes: Arc::default(),
                nodes: vec![
                    AggNode::Tuple {
                        values: vec![Value::Agg(AggHandle(base_len + 1))],
                    },
                    AggNode::Tuple {
                        values: vec![Value::Agg(AggHandle(base_len + 99))],
                    },
                ],
            },
        };
        let node0 = AggHandle(base_len);
        let roots = vec![Value::Agg(node0)];

        let result = delta.merge_into(&mut base, &roots);

        assert_eq!(result, Err(AggError::UnresolvedStagedHandle));
        assert_eq!(base.len_u32(), 0, "rejected merge must not mutate base");
    }

    #[test]
    fn delta_merge_handles_u32_max_boundary_for_staged_decode() {
        let mut base = AggHeap::new();
        // A u32::MAX base snapshot can't come from a real base (so `for_base`/`overlay` can't
        // build it); construct the boundary delta directly.
        let mut staged = AggHeap::new();
        let _ = staged.tuple_new(vec![Value::I64(44)]).unwrap();
        let delta = AggDelta {
            base_len: u32::MAX,
            staged,
        };
        let root = Value::Agg(AggHandle(u32::MAX));

        let remap = delta
            .merge_into(&mut base, core::slice::from_ref(&root))
            .expect("merge should succeed at u32 max decode boundary");
        let mut remapped_values = vec![root.clone(), Value::I64(9)];
        remap
            .remap_values_in_place(&mut remapped_values)
            .expect("remap should succeed");

        assert_eq!(base.len_u32(), 1);
        assert_eq!(remapped_values[0], Value::Agg(AggHandle(0)));
        assert_eq!(remapped_values[1], Value::I64(9));
        assert_eq!(base.tuple_get(AggHandle(0), 0), Ok(Value::I64(44)));
    }

    #[test]
    fn remap_overflow_with_multiple_reachable_nodes_returns_error() {
        let remap = AggRemap::from_reachable(0, u32::MAX, &[true, true]);
        assert_eq!(remap, Err(AggError::HandleOverflow));
    }

    #[test]
    fn remapped_outputs_do_not_contain_staged_handles() {
        let mut base = AggHeap::new();
        let _ = base.tuple_new(vec![Value::I64(100)]).unwrap();

        let (delta, (leaf, root)) = staged_delta(&base, |o| {
            let leaf = o.tuple_new(vec![Value::I64(1)]).expect("alloc");
            let root = o.tuple_new(vec![Value::Agg(leaf)]).expect("alloc");
            (leaf, root)
        });

        let outputs = vec![
            Value::Agg(AggHandle(0)), // base node 0
            Value::Agg(root),         // staged node referencing the leaf
            Value::Agg(leaf),         // staged leaf
        ];

        let remap = delta
            .merge_into(&mut base, &outputs)
            .expect("merge should succeed");
        let mut remapped = outputs.clone();
        remap
            .remap_values_in_place(&mut remapped)
            .expect("remap should succeed");

        let merged_len = base.len_u32();
        for value in &remapped {
            if let Value::Agg(handle) = value {
                assert!(
                    handle.0 < merged_len,
                    "remapped output handle {} must be in merged base domain < {}",
                    handle.0,
                    merged_len
                );
            }
        }

        let remapped_root = agg_handle(remapped[1].clone());
        assert_eq!(
            base.tuple_get(remapped_root, 0),
            Ok(Value::Agg(agg_handle(remapped[2].clone())))
        );
    }

    #[test]
    fn delta_merge_traces_and_remaps_root_closure_env() {
        let mut base = AggHeap::new();
        let _ = base.tuple_new(vec![Value::I64(7)]).unwrap(); // base node 0

        // An unreachable filler before the env makes the env's staged encoding (2) differ from
        // its post-merge base index (1), so this proves the closure env is actually rewritten,
        // not just left at a coincidentally-valid handle.
        let (delta, env) = staged_delta(&base, |o| {
            let _unreachable = o.tuple_new(vec![Value::I64(1)]).expect("alloc");
            o.tuple_new(vec![Value::I64(42)]).expect("alloc")
        });
        let mut roots = vec![Value::Closure(Closure {
            func: FuncRef::new(UnitId(0), FuncId(5)),
            env,
        })];

        let remap = delta
            .merge_into(&mut base, &roots)
            .expect("merge should succeed");
        remap
            .remap_values_in_place(&mut roots)
            .expect("remap should succeed");

        let Value::Closure(merged) = &roots[0] else {
            panic!("expected closure root");
        };
        assert_eq!(merged.func.func, FuncId(5)); // function id preserved
        assert_eq!(merged.env, AggHandle(1)); // staged env remapped into base domain
        assert_eq!(base.tuple_get(merged.env, 0), Ok(Value::I64(42)));
    }

    #[test]
    fn delta_merge_rewrites_closure_env_nested_in_staged_aggregate() {
        let mut base = AggHeap::new();

        // The unreachable filler at staged index 0 makes the env's remap non-trivial (encoded 1
        // -> base index 0): a closure left un-remapped would point at the wrong committed node.
        let (delta, root) = staged_delta(&base, |o| {
            let _unreachable = o.tuple_new(vec![Value::I64(7)]).expect("alloc");
            let env = o.tuple_new(vec![Value::I64(3)]).expect("alloc");
            let closure = Value::Closure(Closure {
                func: FuncRef::new(UnitId(0), FuncId(8)),
                env,
            });
            o.tuple_new(vec![closure]).expect("alloc")
        });
        let roots = vec![Value::Agg(root)];

        let remap = delta
            .merge_into(&mut base, &roots)
            .expect("merge should succeed");
        let mapped_root = agg_handle(remap.remap_value(&roots[0]).expect("remap should work"));

        let field = base.tuple_get(mapped_root, 0).expect("field 0");
        let Value::Closure(merged) = field else {
            panic!("expected closure field");
        };
        assert_eq!(merged.func.func, FuncId(8));
        assert!(merged.env.0 < base.len_u32()); // env rewritten into base domain
        assert_eq!(base.tuple_get(merged.env, 0), Ok(Value::I64(3)));
    }
}
