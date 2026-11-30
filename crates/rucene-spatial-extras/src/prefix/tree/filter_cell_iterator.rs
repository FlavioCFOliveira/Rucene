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

//! The types declared in `FilterCellIterator.java`, of the Java package
//! `org.apache.lucene.spatial.prefix.tree`.

use std::sync::Arc;

use spatial4j::shape::shape::Shape;
use spatial4j::shape::spatial_relation::SpatialRelation;

use crate::prefix::tree::cell::Cell;
use crate::prefix::tree::cell_iterator::{CellIterator, THIS_CELL_AFTER_NEXT};

/// Equivalent to `org.apache.lucene.spatial.prefix.tree.FilterCellIterator`
/// (package-private `class FilterCellIterator extends CellIterator`): a
/// filtering iterator of cells. Does not include cells that are disjoint
/// from the shape filter, and sets the shape relation of the cells it
/// returns (a `WITHIN` cell becomes a leaf).
///
/// Java's `nextCell` and `thisCell` reference the cell `baseIter.next()`
/// returned; here that cell stays lent by `base_iter`, and the two fields
/// are flags.
///
/// PERF (rmp #689): generic over the base iterator, so the list of sub-cells
/// a legacy cell filters is held inline and called statically; Java's
/// `baseIter` is an `Iterator<Cell>`.
pub(crate) struct FilterCellIterator<I: CellIterator = Box<dyn CellIterator>> {
    base_iter: I,
    shape_filter: Option<Arc<dyn Shape>>,
    next_cell: bool, // nextCell != null: base_iter's current cell is next
    this_cell: bool, // thisCell != null: base_iter's current cell is this
}

impl<I: CellIterator> FilterCellIterator<I> {
    /// `FilterCellIterator(Iterator<Cell> baseIter, Shape shapeFilter)`.
    pub(crate) fn new(base_iter: I, shape_filter: Option<Arc<dyn Shape>>) -> Self {
        Self {
            base_iter,
            shape_filter,
            next_cell: false,
            this_cell: false,
        }
    }
}

impl<I: CellIterator> CellIterator for FilterCellIterator<I> {
    fn has_next(&mut self) -> bool {
        self.this_cell = false;
        if self.next_cell {
            // calling hasNext twice in a row
            return true;
        }
        while self.base_iter.has_next() {
            let next_cell = self.base_iter.next();
            match &self.shape_filter {
                None => {
                    self.next_cell = true;
                    return true;
                }
                Some(shape_filter) => {
                    let rel = next_cell.relate_shape(&**shape_filter);
                    if rel.intersects() {
                        next_cell.set_shape_rel(Some(rel));
                        if rel == SpatialRelation::Within {
                            next_cell.set_leaf();
                        }
                        self.next_cell = true;
                        return true;
                    }
                }
            }
        }
        false
    }

    fn next(&mut self) -> &dyn Cell {
        // `CellIterator.next()`
        if !self.next_cell && !self.has_next() {
            panic!("java.util.NoSuchElementException");
        }
        self.this_cell = true;
        self.next_cell = false;
        self.base_iter.this_cell()
    }

    fn this_cell(&self) -> &dyn Cell {
        assert!(self.this_cell, "{THIS_CELL_AFTER_NEXT}");
        self.base_iter.this_cell()
    }
}
