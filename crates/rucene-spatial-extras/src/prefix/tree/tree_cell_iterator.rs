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

//! The types declared in `TreeCellIterator.java`, of the Java package
//! `org.apache.lucene.spatial.prefix.tree`.

use std::sync::Arc;

use spatial4j::shape::shape::Shape;

use crate::prefix::tree::cell::Cell;
use crate::prefix::tree::cell_iterator::{CellIterator, THIS_CELL_AFTER_NEXT};

/// Equivalent to `org.apache.lucene.spatial.prefix.tree.TreeCellIterator`
/// (package-private `class TreeCellIterator extends CellIterator`): navigates
/// a [`SpatialPrefixTree`](crate::prefix::tree::spatial_prefix_tree::SpatialPrefixTree)
/// from a given cell (typically the world cell) down to a maximum number of
/// configured levels, filtered by a given shape. Intermediate non-leaf cells
/// are returned. It supports [`remove`](CellIterator::remove) for skipping
/// traversal of children of the current cell.
///
/// Java's `nextCell` and `thisCell` reference the cell the iterator at the
/// top of the stack returned; here that iterator keeps lending it, and the
/// two fields are flags.
pub(crate) struct TreeCellIterator {
    shape_filter: Option<Arc<dyn Shape>>,           // possibly null
    iter_stack: Vec<Option<Box<dyn CellIterator>>>, // starts at level 1
    stack_idx: i32,                                 // -1 when done
    descend: bool,
    next_cell: bool, // nextCell != null: the top iterator's current cell
    this_cell: bool, // thisCell != null: the top iterator's current cell
}

impl TreeCellIterator {
    /// `TreeCellIterator(Shape shapeFilter, int detailLevel, Cell parentCell)`.
    pub(crate) fn new(
        shape_filter: Option<Arc<dyn Shape>>,
        detail_level: i32,
        parent_cell: &dyn Cell,
    ) -> Self {
        debug_assert_eq!(parent_cell.get_level(), 0);
        let mut iter_stack: Vec<Option<Box<dyn CellIterator>>> =
            (0..detail_level.max(0)).map(|_| None).collect();
        iter_stack[0] = Some(parent_cell.get_next_level_cells(shape_filter.clone()));
        Self {
            shape_filter,
            iter_stack,
            stack_idx: 0, // always points to an iter (non-null)
            // note: not obvious but needed to visit the first cell before trying to descend
            descend: false,
            next_cell: false,
            this_cell: false,
        }
    }

    fn iter(&mut self, idx: i32) -> &mut Box<dyn CellIterator> {
        self.iter_stack[idx as usize]
            .as_mut()
            .expect("iterStack[stackIdx] is non-null")
    }

    fn top(&self) -> &dyn CellIterator {
        &**self.iter_stack[self.stack_idx as usize]
            .as_ref()
            .expect("iterStack[stackIdx] is non-null")
    }
}

impl CellIterator for TreeCellIterator {
    fn has_next(&mut self) -> bool {
        if self.next_cell {
            return true;
        }
        // The top iterator is about to move: Java's `thisCell` keeps the
        // previous cell, which is only read after `next()`.
        self.this_cell = false;
        let len = self.iter_stack.len() as i32;
        loop {
            if self.stack_idx == -1 {
                // the only condition in which we return false
                return false;
            }
            // If we can descend...
            if self.descend
                && !(self.stack_idx == len - 1 || self.iter(self.stack_idx).this_cell().is_leaf())
            {
                let next_iter = self.iter_stack[self.stack_idx as usize]
                    .as_ref()
                    .expect("iterStack[stackIdx] is non-null")
                    .this_cell()
                    .get_next_level_cells(self.shape_filter.clone());
                // push stack
                self.stack_idx += 1;
                self.iter_stack[self.stack_idx as usize] = Some(next_iter);
            }
            // Get sibling...
            let idx = self.stack_idx;
            if self.iter(idx).has_next() {
                let at_bottom = self.stack_idx == len - 1
                    && !self
                        .shape_filter
                        .as_ref()
                        .is_some_and(|s| s.as_point().is_some());
                let next_cell = self.iter(idx).next();
                // at detailLevel
                if at_bottom {
                    // point check is a kludge
                    next_cell.set_leaf(); // because at bottom
                }
                self.next_cell = true;
                break;
            }
            // Couldn't get next; go up...
            // pop stack
            self.iter_stack[self.stack_idx as usize] = None;
            self.stack_idx -= 1;
            self.descend = false; // so that we don't re-descend where we just were
        }
        debug_assert!(self.next_cell);
        self.descend = true; // reset
        true
    }

    fn next(&mut self) -> &dyn Cell {
        // `CellIterator.next()`
        if !self.next_cell && !self.has_next() {
            panic!("java.util.NoSuchElementException");
        }
        self.this_cell = true;
        self.next_cell = false;
        self.top().this_cell()
    }

    fn this_cell(&self) -> &dyn Cell {
        assert!(self.this_cell, "{THIS_CELL_AFTER_NEXT}");
        self.top().this_cell()
    }

    fn remove(&mut self) {
        debug_assert!(self.this_cell && !self.next_cell);
        self.descend = false;
    }
}
