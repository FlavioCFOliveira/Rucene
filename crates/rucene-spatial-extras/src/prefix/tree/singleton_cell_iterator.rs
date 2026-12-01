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

//! The types declared in `SingletonCellIterator.java`, of the Java package
//! `org.apache.lucene.spatial.prefix.tree`.

use crate::prefix::tree::cell::{Cell, CellRef};
use crate::prefix::tree::cell_iterator::{AsCell, CellIterator, THIS_CELL_AFTER_NEXT};

/// Equivalent to `org.apache.lucene.spatial.prefix.tree.SingletonCellIterator`
/// (package-private `class SingletonCellIterator extends CellIterator`): a
/// singleton (one-element) cell iterator. It owns its cell and lends it;
/// Java's `nextCell` and `thisCell` fields, which only ever reference that
/// cell, are flags.
pub(crate) struct SingletonCellIterator<C: AsCell = CellRef> {
    cell: C,
    next_cell: bool,
    this_cell: bool,
}

impl<C: AsCell> SingletonCellIterator<C> {
    /// `SingletonCellIterator(Cell cell)`.
    pub(crate) fn new(cell: C) -> Self {
        Self {
            cell,
            next_cell: true, // preload nextCell
            this_cell: false,
        }
    }
}

impl<C: AsCell> CellIterator for SingletonCellIterator<C> {
    fn has_next(&mut self) -> bool {
        self.this_cell = false;
        self.next_cell
    }

    fn next(&mut self) -> &dyn Cell {
        // `CellIterator.next()`
        if !self.next_cell {
            panic!("java.util.NoSuchElementException");
        }
        self.this_cell = true;
        self.next_cell = false;
        self.cell.as_cell()
    }

    fn this_cell(&self) -> &dyn Cell {
        assert!(self.this_cell, "{THIS_CELL_AFTER_NEXT}");
        self.cell.as_cell()
    }
}
