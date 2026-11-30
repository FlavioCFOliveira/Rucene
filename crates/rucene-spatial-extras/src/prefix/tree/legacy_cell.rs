/*
 * Licensed to the Apache Software Foundation (ASF) under one or more
 * contributor license agreements.  See the NOTICE file distributed with
 * this work for additional information regarding copyright ownership.
 * The ASF licenses this file to You under the Apache License, Version 2.0
 * (the "License"); you may not use this file except in compliance with
 * the License.  You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

//! The types declared in `LegacyCell.java`, of the Java package
//! `org.apache.lucene.spatial.prefix.tree`.

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};

use rucene::util::BytesRef;
use spatial4j::shape::point::Point;
use spatial4j::shape::r#impl::rectangle_impl::RectangleImpl;
use spatial4j::shape::shape::Shape;
use spatial4j::shape::shape_factory::FactoryRect;
use spatial4j::shape::spatial_relation::SpatialRelation;

use crate::prefix::tree::cell::Cell;
use crate::prefix::tree::cell_can_prune::CellCanPrune;
use crate::prefix::tree::cell_iterator::{CellIterator, ListCellIterator};
use crate::prefix::tree::filter_cell_iterator::FilterCellIterator;
use crate::prefix::tree::geohash_prefix_tree::GhCell;
use crate::prefix::tree::packed_quad_prefix_tree::PackedQuadCell;
use crate::prefix::tree::quad_prefix_tree::QuadCell;
use crate::prefix::tree::singleton_cell_iterator::SingletonCellIterator;

/// `LEAF_BYTE`: must sort before letters & numbers.
pub(crate) const LEAF_BYTE: u8 = b'+';

/// The `byte[] bytes` array of a [`LegacyCellState`], owned by its cell.
///
/// Java's cell keeps a reference to an array (its own, or the one it was
/// read from). PERF (rmp #689): the port's cell owns a copy, held inline up
/// to [`CellBytes::INLINE`] bytes (heap beyond, no length limit), so making
/// or re-reading a cell allocates no array. The bytes and their offsets are
/// Java's; only the storage differs.
#[derive(Clone, Default)]
pub struct CellBytes {
    len: usize,
    inline: [u8; CellBytes::INLINE],
    heap: Vec<u8>,
}

impl CellBytes {
    /// The longest array kept inline.
    pub const INLINE: usize = 32;

    /// A copy of `src`.
    pub fn from_slice(src: &[u8]) -> Self {
        let mut bytes = CellBytes::default();
        bytes.assign(src);
        bytes
    }

    /// `src` followed by `tail`, as one array.
    pub fn concat(src: &[u8], tail: &[u8]) -> Self {
        let len = src.len() + tail.len();
        let mut bytes = CellBytes::default();
        if len <= Self::INLINE {
            bytes.inline[..src.len()].copy_from_slice(src);
            bytes.inline[src.len()..len].copy_from_slice(tail);
        } else {
            bytes.heap.reserve_exact(len);
            bytes.heap.extend_from_slice(src);
            bytes.heap.extend_from_slice(tail);
        }
        bytes.len = len;
        bytes
    }

    /// Replaces the array with a copy of `src`, reusing this storage.
    #[inline]
    pub fn assign(&mut self, src: &[u8]) {
        if src.len() <= Self::INLINE {
            self.inline[..src.len()].copy_from_slice(src);
        } else {
            self.heap.clear();
            self.heap.extend_from_slice(src);
        }
        self.len = src.len();
    }
}

impl std::ops::Deref for CellBytes {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        if self.len <= Self::INLINE {
            &self.inline[..self.len]
        } else {
            &self.heap
        }
    }
}

impl std::fmt::Debug for CellBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&**self, f)
    }
}

/// The fields of `LegacyCell`. A `LegacyCell` doesn't share state for
/// `getNextLevelCells()`, and the legacy trees assume this in their
/// simplify-tree logic.
///
/// Java's fields are plain fields of a plain object, read and written
/// without synchronisation. A cell has several holders here as in Java (an
/// iterator keeps the cell it returns and lends it), so the fields Java
/// writes on a shared cell — `isLeaf` (`setLeaf`), `shapeRel` (`setShapeRel`) and the
/// cached `shape` — are single-word cells read and written with relaxed
/// ordering, Java's plain-field semantics, and need no lock. The bytes are
/// rewritten only by `readCell`, which takes the cell exclusively
/// ([`LegacyCell::read_cell`]).
///
/// A clone is a copy with the same field values (see
/// [`Cell::clone_cell`](crate::prefix::tree::cell::Cell::clone_cell)).
#[derive(Debug, Default)]
pub struct LegacyCellState {
    /// `bytes`: generally bigger to potentially hold a leaf. A copy of the
    /// array Java's cell references ([`CellBytes`]); the port never writes
    /// into it outside `readCell`.
    pub bytes: CellBytes,
    /// `b_off`.
    pub b_off: usize,
    /// `b_len`: doesn't reflect leaf; same as `getLevel()`.
    pub b_len: usize,
    /// `isLeaf`.
    is_leaf: AtomicBool,
    /// `shapeRel`: `0` for `null`, else `1 +` the relation's ordinal.
    shape_rel: AtomicU8,
    /// `shape`: cached ([`CellShape`]).
    shape: OnceLock<CellShape>,
    /// The cached shape once `getShape()` has handed it out as an [`Arc`]
    /// (see [`CellShape`]); from then on it is the cell's shape.
    shared: OnceLock<Arc<dyn Shape>>,
}

/// A legacy cell's cached `shape`.
///
/// Internal deviation (rmp #689): Java caches the object `makeShape()`
/// returns (a `RectangleImpl` from the shape factory, or Lucene's own
/// `new RectangleImpl` in `PackedQuadCell`), allocated by the JVM with a
/// thread-local bump. Here a rectangle of the default shape factory is held
/// by value in the cell ([`Rect`](CellShape::Rect); see
/// [`rect_by_value`](spatial4j::shape::shape_factory::rect_by_value)), and the
/// relate path ([`Cell::relate_shape`]) lends it, with no allocation per cell.
/// `getShape()` must return a shared [`Arc`]: the first call moves an equal
/// copy into [`LegacyCellState::shared`], which is the cell's shape from then
/// on, so every `getShape()` returns the same object, as Java's cache does.
/// A clone of the cell copies a by-value rectangle (Java has no cell copies;
/// see [`Cell::clone_cell`]). Any other shape (another factory's) is
/// [`Shared`](CellShape::Shared), as before.
#[derive(Debug)]
pub enum CellShape {
    /// A rectangle held by value.
    Rect(RectangleImpl),
    /// A shared shape.
    Shared(Arc<dyn Shape>),
}

impl CellShape {
    /// The shape, lent.
    #[inline]
    fn as_shape(&self) -> &dyn Shape {
        match self {
            CellShape::Rect(rect) => rect,
            CellShape::Shared(shape) => &**shape,
        }
    }
}

impl Clone for CellShape {
    fn clone(&self) -> Self {
        match self {
            CellShape::Rect(rect) => CellShape::Rect(rect.copy_value()),
            CellShape::Shared(shape) => CellShape::Shared(Arc::clone(shape)),
        }
    }
}

impl From<FactoryRect> for CellShape {
    #[inline]
    fn from(rect: FactoryRect) -> Self {
        match rect {
            FactoryRect::Value(rect) => CellShape::Rect(rect),
            FactoryRect::Shared(rect) => CellShape::Shared(rect),
        }
    }
}

impl From<Arc<dyn Shape>> for CellShape {
    #[inline]
    fn from(shape: Arc<dyn Shape>) -> Self {
        CellShape::Shared(shape)
    }
}

impl Clone for LegacyCellState {
    fn clone(&self) -> Self {
        Self {
            bytes: self.bytes.clone(),
            b_off: self.b_off,
            b_len: self.b_len,
            is_leaf: AtomicBool::new(self.is_leaf()),
            shape_rel: AtomicU8::new(self.shape_rel.load(Ordering::Relaxed)),
            shape: self.shape.clone(),
            shared: self.shared.clone(),
        }
    }
}

impl LegacyCellState {
    /// `LegacyCell(byte[] bytes, int off, int len)` before `readLeafAdjust()`.
    pub fn new(bytes: impl AsRef<[u8]>, off: usize, len: usize) -> Self {
        Self::with_bytes(CellBytes::from_slice(bytes.as_ref()), off, len)
    }

    /// [`new`](Self::new) over an array already copied into a [`CellBytes`].
    pub fn with_bytes(bytes: CellBytes, off: usize, len: usize) -> Self {
        Self {
            bytes,
            b_off: off,
            b_len: len,
            is_leaf: AtomicBool::new(false),
            shape_rel: AtomicU8::new(0),
            shape: OnceLock::new(),
            shared: OnceLock::new(),
        }
    }

    /// `isLeaf`.
    #[inline]
    pub fn is_leaf(&self) -> bool {
        self.is_leaf.load(Ordering::Relaxed)
    }

    /// `isLeaf = leaf`.
    #[inline]
    pub fn set_is_leaf(&self, leaf: bool) {
        self.is_leaf.store(leaf, Ordering::Relaxed);
    }

    /// `shapeRel`.
    #[inline]
    pub fn shape_rel(&self) -> Option<SpatialRelation> {
        match self.shape_rel.load(Ordering::Relaxed) {
            0 => None,
            1 => Some(SpatialRelation::Within),
            2 => Some(SpatialRelation::Contains),
            3 => Some(SpatialRelation::Disjoint),
            _ => Some(SpatialRelation::Intersects),
        }
    }

    /// `shapeRel = rel`.
    #[inline]
    pub fn set_shape_rel(&self, rel: Option<SpatialRelation>) {
        let code = match rel {
            None => 0,
            Some(SpatialRelation::Within) => 1,
            Some(SpatialRelation::Contains) => 2,
            Some(SpatialRelation::Disjoint) => 3,
            Some(SpatialRelation::Intersects) => 4,
        };
        self.shape_rel.store(code, Ordering::Relaxed);
    }

    /// `if (shape == null) shape = make(); return shape;`: the cached shape,
    /// made on first use, shared (see [`CellShape`]).
    #[inline]
    pub fn shape_or_init(&self, make: impl FnOnce() -> CellShape) -> Arc<dyn Shape> {
        if let Some(shared) = self.shared.get() {
            return Arc::clone(shared);
        }
        match self.shape.get_or_init(make) {
            CellShape::Shared(shape) => Arc::clone(shape),
            CellShape::Rect(rect) => {
                Arc::clone(self.shared.get_or_init(|| rect.copy_value().into_shared()))
            }
        }
    }

    /// The cached shape, made by `make` on first use, lent.
    #[inline]
    pub fn shape_ref_or_init(&self, make: impl FnOnce() -> CellShape) -> &dyn Shape {
        if let Some(shared) = self.shared.get() {
            return &**shared;
        }
        self.shape.get_or_init(make).as_shape()
    }

    /// `shape = null`, for `readCell`.
    #[inline]
    pub(crate) fn clear_shape(&mut self) {
        self.shape = OnceLock::new();
        self.shared = OnceLock::new();
    }

    /// The cell's bytes, `bytes[b_off..b_off + b_len]`.
    #[inline]
    pub fn token(&self) -> &[u8] {
        &self.bytes[self.b_off..self.b_off + self.b_len]
    }
}

/// Equivalent to `org.apache.lucene.spatial.prefix.tree.LegacyCell`
/// (`public abstract class LegacyCell implements CellCanPrune`): the base
/// for the cell implementations of the trees that use a whole number of
/// bytes per level (geohash and quad). Public for RPT `pruneLeafyBranches`
/// code.
///
/// The fields are the [`LegacyCellState`] behind [`state`](Self::state);
/// the shared method bodies are the `legacy_*` functions of this module,
/// which the subclasses' [`Cell`] implementations call.
pub trait LegacyCell: CellCanPrune {
    /// The `LegacyCell` fields.
    fn state(&self) -> &LegacyCellState;

    /// The `LegacyCell` fields, for `readCell`.
    fn state_mut(&mut self) -> &mut LegacyCellState;

    /// `getMaxLevels()`.
    fn get_max_levels(&self) -> i32;

    /// `getGrid().getMaxLevels()`.
    fn get_grid_max_levels(&self) -> i32 {
        self.get_max_levels()
    }

    /// `readCell(BytesRef bytes)`.
    ///
    /// It takes the cell exclusively (`&mut`): the trees read into a cell
    /// they just made or into the caller's owned scratch cell (see
    /// `legacy_prefix_tree::legacy_read_cell`), as Java reads into
    /// `scratch` in place.
    fn read_cell(&mut self, bytes: &BytesRef) {
        legacy_read_cell(self, bytes);
    }

    /// `readCell(BytesRef bytes)` for a `bytes` whose array is `shared`
    /// (`bytes.bytes`), `off` and `len`: Java's cell keeps a reference to
    /// that array. By default the bytes are copied into a [`BytesRef`] for
    /// [`read_cell`](Self::read_cell), so that a subclass's override runs;
    /// a cell whose `readCell` is `LegacyCell`'s keeps the shared array.
    #[doc(hidden)]
    fn read_cell_shared(&mut self, shared: &[u8], off: usize, len: usize) {
        let mut bytes = BytesRef::new(shared.to_vec());
        bytes.offset = off;
        bytes.length = len;
        self.read_cell(&bytes);
    }

    /// `readLeafAdjust()`.
    fn read_leaf_adjust(&mut self) {
        legacy_read_leaf_adjust(self);
    }

    /// `getSubCell(Point p)`: performant implementations are expected to
    /// implement this efficiently by considering the current cell's
    /// boundary. The cell is returned by value (Java returns a new cell).
    fn get_sub_cell(&self, p: &dyn Point) -> Self
    where
        Self: Sized;

    /// `getSubCells()`: the sub-cells of this cell, sorted. PERF (rmp
    /// #689): returned by value in one list (Java returns a list of new
    /// cells), which the iterator of `getNextLevelCells` owns and lends.
    fn get_sub_cells(&self) -> Vec<Self>
    where
        Self: Sized;
}

/// `(LegacyCell) c`: the legacy cell types of this crate.
///
/// # Panics
///
/// `java.lang.ClassCastException` for another cell type.
pub(crate) fn as_legacy_cell(c: &dyn Cell) -> &dyn LegacyCell {
    let any = c.as_any();
    if let Some(cell) = any.downcast_ref::<QuadCell>() {
        return cell;
    }
    if let Some(cell) = any.downcast_ref::<PackedQuadCell>() {
        return cell;
    }
    if let Some(cell) = any.downcast_ref::<GhCell>() {
        return cell;
    }
    panic!("java.lang.ClassCastException: {c:?} cannot be cast to class org.apache.lucene.spatial.prefix.tree.LegacyCell")
}

/// `(LegacyCell) c` for a cell held exclusively, for `readCell`.
///
/// # Panics
///
/// `java.lang.ClassCastException` for another cell type.
pub(crate) fn as_legacy_cell_mut(c: &mut dyn Cell) -> &mut dyn LegacyCell {
    let any = c.as_any();
    let (quad, packed, gh) = (
        any.is::<QuadCell>(),
        any.is::<PackedQuadCell>(),
        any.is::<GhCell>(),
    );
    if !(quad || packed || gh) {
        panic!("java.lang.ClassCastException: {c:?} cannot be cast to class org.apache.lucene.spatial.prefix.tree.LegacyCell")
    }
    let any = c
        .as_any_mut()
        .expect("INVARIANT: the legacy cells answer as_any_mut");
    if quad {
        any.downcast_mut::<QuadCell>().expect("checked")
    } else if packed {
        any.downcast_mut::<PackedQuadCell>().expect("checked")
    } else {
        any.downcast_mut::<GhCell>().expect("checked")
    }
}

/// The body of `LegacyCell.readCell(BytesRef bytes)`.
pub fn legacy_read_cell<C: LegacyCell + ?Sized>(cell: &mut C, bytes: &BytesRef) {
    set_read_cell_fields(
        cell.state_mut(),
        bytes.bytes.as_slice(),
        bytes.offset,
        bytes.length,
    );
    cell.read_leaf_adjust();
}

/// The body of `LegacyCell.readCell(BytesRef bytes)` for a cell whose
/// `readLeafAdjust()` is `LegacyCell`'s, keeping the `shared` array.
pub(crate) fn legacy_read_cell_shared_default<C: LegacyCell + ?Sized>(
    cell: &mut C,
    shared: &[u8],
    off: usize,
    len: usize,
) {
    let max_levels = cell.get_max_levels();
    let s = cell.state_mut();
    set_read_cell_fields(s, shared, off, len);
    read_leaf_adjust_state(s, max_levels);
}

/// The field assignments of `LegacyCell.readCell(BytesRef bytes)`.
fn set_read_cell_fields(s: &mut LegacyCellState, bytes: &[u8], off: usize, len: usize) {
    s.set_shape_rel(None);
    s.clear_shape();
    // PERF (rmp #689): copied into the cell's own storage, reused across
    // reads of a scratch cell (Java keeps a reference to `bytes.bytes`).
    s.bytes.assign(bytes);
    s.b_off = off;
    s.b_len = len as i16 as u16 as usize; // (short) bytes.length
}

/// The body of `LegacyCell.readLeafAdjust()`.
pub fn legacy_read_leaf_adjust<C: LegacyCell + ?Sized>(cell: &mut C) {
    let max_levels = cell.get_max_levels();
    read_leaf_adjust_state(cell.state_mut(), max_levels);
}

/// The body of `LegacyCell.readLeafAdjust()` over the cell's fields, for
/// the grid's `max_levels`.
pub(crate) fn read_leaf_adjust_state(s: &mut LegacyCellState, max_levels: i32) {
    let mut is_leaf = s.b_len > 0 && s.bytes[s.b_off + s.b_len - 1] == LEAF_BYTE;
    if is_leaf {
        s.b_len -= 1;
    }
    if s.b_len as i32 == max_levels {
        is_leaf = true;
    }
    s.set_is_leaf(is_leaf);
}

/// `getTokenBytesNoLeaf(null)` as Java returns it, `new BytesRef(bytes,
/// b_off, b_len)`: (a copy of) the cell's array, offset and length.
pub(crate) fn legacy_token_bytes_shared(cell: &dyn LegacyCell) -> (Vec<u8>, usize, usize) {
    let s = cell.state();
    (s.bytes.to_vec(), s.b_off, s.b_len)
}

/// The body of `LegacyCell.getTokenBytesWithLeaf(BytesRef result)`.
pub fn legacy_get_token_bytes_with_leaf<C: LegacyCell + ?Sized>(
    cell: &C,
    result: Option<BytesRef>,
) -> BytesRef {
    let max_levels = cell.get_max_levels();
    let s = cell.state();
    let mut result = token_bytes_no_leaf_state(s, result);
    let (is_leaf, level) = (s.is_leaf(), s.b_len as i32);
    if !is_leaf || level == max_levels {
        return result;
    }
    // Java writes LEAF_BYTE into the cell's own array, just past its bytes
    // (which never changes what the cell reads); the copy gets it appended.
    let end = result.offset + result.length;
    if result.bytes.len() < end + 1 {
        result.bytes.resize(end + 1, 0);
    }
    result.bytes[end] = LEAF_BYTE;
    result.length += 1;
    result
}

/// The body of `LegacyCell.getTokenBytesNoLeaf(BytesRef result)`.
pub fn legacy_get_token_bytes_no_leaf<C: LegacyCell + ?Sized>(
    cell: &C,
    result: Option<BytesRef>,
) -> BytesRef {
    token_bytes_no_leaf_state(cell.state(), result)
}

/// The body of `LegacyCell.getTokenBytesNoLeaf(BytesRef result)` over the
/// cell's fields.
fn token_bytes_no_leaf_state(s: &LegacyCellState, result: Option<BytesRef>) -> BytesRef {
    let mut result = result.unwrap_or_else(|| BytesRef::new(Vec::new()));
    result.bytes.clear();
    result.bytes.extend_from_slice(&s.bytes);
    result.offset = s.b_off;
    result.length = s.b_len;
    result
}

/// The body of `LegacyCell.getNextLevelCells(Shape shapeFilter)`.
pub fn legacy_get_next_level_cells<C: LegacyCell + Cell>(
    cell: &C,
    shape_filter: Option<Arc<dyn Shape>>,
) -> Box<dyn CellIterator> {
    debug_assert!(cell.get_level() < cell.get_grid_max_levels());
    match &shape_filter {
        Some(filter) if filter.as_point().is_some() => {
            let sub_cell = cell.get_sub_cell(filter.as_point().expect("checked"));
            sub_cell.set_shape_rel(Some(SpatialRelation::Contains));
            Box::new(SingletonCellIterator::new(sub_cell))
        }
        _ => Box::new(FilterCellIterator::new(
            ListCellIterator::new(cell.get_sub_cells()),
            shape_filter,
        )),
    }
}

/// The body of `LegacyCell.isPrefixOf(Cell c)`. Note: this only works when
/// each level uses a whole number of bytes.
pub fn legacy_is_prefix_of<C: LegacyCell + ?Sized>(this: &C, c: &dyn Cell) -> bool {
    let o = as_legacy_cell(c).state();
    let s = this.state();
    slice_equals(&o.bytes, o.b_off, o.b_len, &s.bytes, s.b_off, s.b_len)
}

fn slice_equals(
    slice_to_test_bytes: &[u8],
    slice_to_test_offset: usize,
    slice_to_test_length: usize,
    other_bytes: &[u8],
    other_offset: usize,
    other_length: usize,
) -> bool {
    if slice_to_test_length < other_length {
        return false;
    }
    let mut i = slice_to_test_offset;
    let mut j = other_offset;
    let k = other_offset + other_length;
    while j < k {
        if slice_to_test_bytes[i] != other_bytes[j] {
            return false;
        }
        i += 1;
        j += 1;
    }
    true
}

/// The body of `LegacyCell.compareToNoLeaf(Cell fromCell)`.
pub fn legacy_compare_to_no_leaf<C: LegacyCell + ?Sized>(this: &C, from_cell: &dyn Cell) -> i32 {
    let b = as_legacy_cell(from_cell).state();
    let s = this.state();
    compare(&s.bytes, s.b_off, s.b_len, &b.bytes, b.b_off, b.b_len)
}

/// `LegacyCell.compare(byte[] aBytes, int aUpto, int a_length, byte[] bBytes,
/// int bUpto, int b_length)`.
pub fn compare(
    a_bytes: &[u8],
    mut a_upto: usize,
    a_length: usize,
    b_bytes: &[u8],
    mut b_upto: usize,
    b_length: usize,
) -> i32 {
    let a_stop = a_upto + a_length.min(b_length);
    while a_upto < a_stop {
        let a_byte = i32::from(a_bytes[a_upto]);
        let b_byte = i32::from(b_bytes[b_upto]);
        a_upto += 1;
        b_upto += 1;
        let diff = a_byte - b_byte;
        if diff != 0 {
            return diff;
        }
    }
    // One is a prefix of the other, or, they are equal:
    a_length as i32 - b_length as i32
}

/// The body of `LegacyCell.equals(Object obj)`: this method isn't
/// "normally" called; just in asserts/tests.
pub fn legacy_equals<C: LegacyCell + ?Sized>(this: &C, cell: &dyn Cell) -> bool {
    this.get_token_bytes_with_leaf(None)
        .bytes_equals(&cell.get_token_bytes_with_leaf(None))
}

/// The body of `LegacyCell.hashCode()`.
pub fn legacy_hash_code<C: LegacyCell + ?Sized>(this: &C) -> i32 {
    this.get_token_bytes_with_leaf(None).hash_code()
}

/// The body of `LegacyCell.toString()`: this method isn't "normally"
/// called; just in asserts/tests.
pub fn legacy_to_string<C: LegacyCell + ?Sized>(this: &C) -> String {
    let b = this.get_token_bytes_with_leaf(None);
    b.utf8_to_string().unwrap_or_else(|_| {
        String::from_utf8_lossy(&b.bytes[b.offset..b.offset + b.length]).into_owned()
    })
}

/// Implements the [`Cell`] methods every legacy cell shares with
/// `LegacyCell`, over the `legacy_*` bodies.
#[macro_export]
#[doc(hidden)]
macro_rules! legacy_cell_common {
    () => {
        fn get_shape_rel(&self) -> Option<spatial4j::shape::spatial_relation::SpatialRelation> {
            $crate::prefix::tree::legacy_cell::LegacyCell::state(self).shape_rel()
        }

        fn set_shape_rel(&self, rel: Option<spatial4j::shape::spatial_relation::SpatialRelation>) {
            $crate::prefix::tree::legacy_cell::LegacyCell::state(self).set_shape_rel(rel);
        }

        fn is_leaf(&self) -> bool {
            $crate::prefix::tree::legacy_cell::LegacyCell::state(self).is_leaf()
        }

        fn set_leaf(&self) {
            $crate::prefix::tree::legacy_cell::LegacyCell::state(self).set_is_leaf(true);
        }

        fn get_next_level_cells(
            &self,
            shape_filter: Option<std::sync::Arc<dyn spatial4j::shape::shape::Shape>>,
        ) -> Box<dyn $crate::prefix::tree::cell_iterator::CellIterator> {
            $crate::prefix::tree::legacy_cell::legacy_get_next_level_cells(self, shape_filter)
        }

        fn cell_equals(&self, other: &dyn $crate::prefix::tree::cell::Cell) -> bool {
            $crate::prefix::tree::legacy_cell::legacy_equals(self, other)
        }

        fn cell_hash_code(&self) -> i32 {
            $crate::prefix::tree::legacy_cell::legacy_hash_code(self)
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }

        fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
            Some(self)
        }

        fn as_cell_can_prune(
            &self,
        ) -> Option<&dyn $crate::prefix::tree::cell_can_prune::CellCanPrune> {
            Some(self)
        }
        fn clone_cell(&self) -> $crate::prefix::tree::cell::CellRef {
            Box::new(self.clone())
        }
    };
}
