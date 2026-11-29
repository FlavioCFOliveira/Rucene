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

//! The types declared in `LegacyPrefixTree.java`, of the Java package
//! `org.apache.lucene.spatial.prefix.tree`.

use rucene::util::java_math;
use std::sync::Arc;

use rucene::error::{LuceneError, Result};
use rucene::util::BytesRef;
use spatial4j::shape::point::Point;
use spatial4j::shape::shape::Shape;

use crate::prefix::tree::cell::CellRef;
use crate::prefix::tree::cell_iterator::{CellIterator, ListCellIterator};
use crate::prefix::tree::filter_cell_iterator::FilterCellIterator;
use crate::prefix::tree::legacy_cell::{
    as_legacy_cell, as_legacy_cell_mut, legacy_token_bytes_shared,
};
use crate::prefix::tree::spatial_prefix_tree::{default_get_tree_cell_iterator, SpatialPrefixTree};

/// Equivalent to `org.apache.lucene.spatial.prefix.tree.LegacyPrefixTree`
/// (package-private `abstract class LegacyPrefixTree extends
/// SpatialPrefixTree`): the base of the geohash and quad trees, whose cells
/// are [`LegacyCell`](crate::prefix::tree::legacy_cell::LegacyCell)s. Its
/// method bodies are the `legacy_*` functions of this module, which the
/// subclasses' [`SpatialPrefixTree`] implementations call.
pub(crate) trait LegacyPrefixTree: SpatialPrefixTree {
    /// `getCell(Point p, int level)`: the cell at `level` containing `p`.
    fn get_cell(&self, p: &dyn Point, level: i32) -> CellRef;
}

/// The body of `LegacyPrefixTree.getDistanceForLevel(int level)`.
///
/// # Errors
///
/// `IllegalArgumentException("Level must be in 1 to maxLevels range")`.
pub(crate) fn legacy_get_distance_for_level<T: LegacyPrefixTree + ?Sized>(
    tree: &T,
    level: i32,
) -> Result<f64> {
    if level < 1 || level > tree.get_max_levels() {
        return Err(LuceneError::illegal_argument(
            "Level must be in 1 to maxLevels range",
        ));
    }
    // TODO cache for each level
    let center = tree.get_spatial_context().get_world_bounds().get_center();
    let cell = tree.get_cell(&*center, level);
    let bbox = cell.get_shape().get_bounding_box();
    let width = bbox.get_width();
    let height = bbox.get_height();
    // Use standard cartesian hypotenuse. For geospatial, this answer is larger
    // than the correct one but it's okay to over-estimate.
    Ok(java_math::sqrt(width * width + height * height))
}

/// The body of `LegacyPrefixTree.readCell(BytesRef term, Cell scratch)`.
///
/// **Divergence from Lucene 10.5.0.** Java reads into `scratch` in place
/// even when other references to it exist. `readCell` takes the cell
/// exclusively here (see [`LegacyCell::read_cell`]); the callers' scratch
/// cells are unshared, and a scratch that is still referenced elsewhere is
/// left as it is and a new world cell is read instead, so those references
/// keep the cell they hold.
///
/// [`LegacyCell::read_cell`]: crate::prefix::tree::legacy_cell::LegacyCell::read_cell
pub(crate) fn legacy_read_cell<T: LegacyPrefixTree + ?Sized>(
    tree: &T,
    term: &BytesRef,
    scratch: Option<CellRef>,
) -> CellRef {
    let mut cell = scratch
        .filter(|c| Arc::strong_count(c) == 1 && Arc::weak_count(c) == 0)
        .unwrap_or_else(|| tree.get_world_cell());
    let exclusive =
        Arc::get_mut(&mut cell).expect("INVARIANT: a new or unshared cell is held exclusively");
    as_legacy_cell_mut(exclusive).read_cell(term);
    cell
}

/// The body of `LegacyPrefixTree.getTreeCellIterator(Shape shape, int
/// detailLevel)`.
///
/// # Errors
///
/// `IllegalArgumentException` from the default implementation.
pub(crate) fn legacy_get_tree_cell_iterator<T: LegacyPrefixTree + ?Sized>(
    tree: &T,
    shape: Arc<dyn Shape>,
    detail_level: i32,
) -> Result<Box<dyn CellIterator>> {
    let Some(point) = shape.as_point() else {
        return default_get_tree_cell_iterator(tree, shape, detail_level);
    };
    // This specialization is here because the legacy implementations don't have a fast
    // implementation of cell.getSubCells(point). It's fastest here to encode the full bytes for
    // detailLevel, and create subcells from the bytesRef in a loop. This avoids an O(N^2) encode,
    // and we have O(N) instead.
    let cell = tree.get_cell(point, detail_level);
    // `cell.getTokenBytesNoLeaf(null)`: Java's BytesRef shares the cell's
    // array, and so do the parent cells read from it.
    let (full_bytes, offset, _) = legacy_token_bytes_shared(as_legacy_cell(&*cell));
    // fill in reverse order to be sorted
    let mut cells: Vec<CellRef> = Vec::with_capacity(detail_level.max(0) as usize);
    for i in 1..detail_level {
        // `fullBytes.length = i; readCell(fullBytes, null)`, as
        // `legacy_read_cell` (a new world cell, read from `fullBytes`).
        let mut parent_cell = tree.get_world_cell();
        let exclusive =
            Arc::get_mut(&mut parent_cell).expect("INVARIANT: a new world cell is unshared");
        as_legacy_cell_mut(exclusive).read_cell_shared(&full_bytes, offset, i as usize);
        cells.push(parent_cell);
    }
    cells.push(cell);
    Ok(Box::new(FilterCellIterator::new(
        Box::new(ListCellIterator::new(cells)),
        None,
    ))) // null filter
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rucene::util::BytesRef;
    use spatial4j::context::spatial_context::SpatialContext;
    use spatial4j::shape::shape::Shape;

    use super::LegacyPrefixTree;
    use crate::prefix::tree::quad_prefix_tree::QuadPrefixTree;
    use crate::prefix::tree::spatial_prefix_tree::SpatialPrefixTree;

    /// The parent cells `getTreeCellIterator` reads from the point cell's
    /// shared array are the cells `readCell` reads from each prefix of its
    /// bytes, as Java's loop reads them (`LegacyPrefixTree.java`
    /// `getTreeCellIterator`), the point cell last.
    #[test]
    fn point_tree_cells_equal_cells_read_from_prefixes() {
        let ctx = SpatialContext::geo();
        let tree = QuadPrefixTree::new(Arc::clone(&ctx), 12);
        let point = ctx.get_shape_factory().point_xy(-73.25, 41.5).unwrap();
        for detail_level in [1, 2, 7, 12] {
            let mut cells = tree
                .get_tree_cell_iterator(Arc::clone(&point) as Arc<dyn Shape>, detail_level)
                .unwrap();
            let p = &*point;
            let full = tree.get_cell(p, detail_level).get_token_bytes_no_leaf(None);
            let mut level = 0;
            while cells.has_next() {
                let cell = cells.next();
                level += 1;
                let expected = if level == detail_level as usize {
                    tree.get_cell(p, detail_level)
                } else {
                    let mut prefix = BytesRef::new(full.bytes.clone());
                    prefix.length = level;
                    tree.read_cell(&prefix, None)
                };
                assert_eq!(cell.get_level(), expected.get_level());
                assert_eq!(cell.is_leaf(), expected.is_leaf());
                assert_eq!(cell.get_shape_rel(), expected.get_shape_rel());
                assert!(cell
                    .get_token_bytes_with_leaf(None)
                    .bytes_equals(&expected.get_token_bytes_with_leaf(None)));
                assert!(cell.is_prefix_of(&*expected) && expected.is_prefix_of(&*cell));
                assert_eq!(cell.compare_to_no_leaf(&*expected), 0);
            }
            assert_eq!(level, detail_level as usize);
        }
    }
}
