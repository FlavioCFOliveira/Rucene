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

//! The types declared in `CellIterator.java`, of the Java package
//! `org.apache.lucene.spatial.prefix.tree`.

use crate::prefix::tree::cell::{Cell, CellRef};

/// Equivalent to `org.apache.lucene.spatial.prefix.tree.CellIterator`
/// (`public abstract class CellIterator implements Iterator<Cell>`): an
/// iterator of cells with the extra method [`this_cell`](Self::this_cell).
///
/// Java's `next()` returns a reference to a cell the iterator also keeps
/// (its protected `thisCell` field) and may re-use. Here the iterator owns
/// that cell and lends it: [`next`](Self::next) and
/// [`this_cell`](Self::this_cell) return the same cell, valid until the
/// iterator is advanced, as Java's re-used instances are. Java's protected
/// fields `nextCell` and `thisCell` are each implementation's own state.
///
/// **Divergence.** `next()` past the end throws
/// `java.util.NoSuchElementException` in Java (`CellIterator.java:66-71`);
/// that is a broken caller invariant (every caller tests `hasNext()` first),
/// so the port panics with the exception's name instead of making every
/// iteration fallible.
pub trait CellIterator: Send + Sync {
    /// `hasNext()`.
    fn has_next(&mut self) -> bool;

    /// `next()`: the next cell, lent until the iterator is advanced.
    ///
    /// # Panics
    ///
    /// `java.util.NoSuchElementException` when there is no next cell.
    fn next(&mut self) -> &dyn Cell;

    /// `thisCell()`: the cell last returned by [`next`](Self::next). Only
    /// call it after `next()`, not after `hasNext()`.
    ///
    /// # Panics
    ///
    /// When there is no current cell (Java's `assert`, followed by the `null`
    /// it returns).
    fn this_cell(&self) -> &dyn Cell;

    /// `nextFrom(Cell fromCell)`: advances to the first cell at or after
    /// `from_cell` (disregarding leaf status); `None` (Java `null`) when there
    /// is none.
    fn next_from(&mut self, from_cell: &dyn Cell) -> Option<&dyn Cell> {
        loop {
            if !self.has_next() {
                return None;
            }
            // will update thisCell
            if self.next().compare_to_no_leaf(from_cell) >= 0 {
                return Some(self.this_cell());
            }
        }
    }

    /// `remove()`: this method is implemented in some iterators as a hint
    /// not to descend into the current cell.
    fn remove(&mut self) {}
}

/// A holder of one cell an iterator lends: a cell type held by value, or
/// an owned [`CellRef`].
pub trait AsCell: Send + Sync {
    /// The cell, lent.
    fn as_cell(&self) -> &dyn Cell;
}

impl<C: Cell> AsCell for C {
    #[inline]
    fn as_cell(&self) -> &dyn Cell {
        self
    }
}

impl AsCell for CellRef {
    #[inline]
    fn as_cell(&self) -> &dyn Cell {
        &**self
    }
}

/// The message of Java's `thisCell()` assertion.
pub(crate) const THIS_CELL_AFTER_NEXT: &str = "Only call thisCell() after next(), not hasNext()";

/// An iterator over a list of cells: Java's `List<Cell>.iterator()`, which
/// `SpatialPrefixTree` implementations wrap or return where Java uses a
/// plain `Iterator<Cell>`. The list owns its cells (Java's list holds
/// references to them) and lends each one; PERF (rmp #689): a list of cells
/// held by value is one allocation for all of them.
pub(crate) struct ListCellIterator<C: AsCell = CellRef> {
    cells: Vec<C>,
    next: usize,              // index of the next cell
    this_cell: Option<usize>, // index of the cell last returned
}

impl<C: AsCell> ListCellIterator<C> {
    /// `cells.iterator()`.
    pub(crate) fn new(cells: Vec<C>) -> Self {
        Self {
            cells,
            next: 0,
            this_cell: None,
        }
    }
}

impl<C: AsCell> CellIterator for ListCellIterator<C> {
    #[inline]
    fn has_next(&mut self) -> bool {
        self.next < self.cells.len()
    }

    #[inline]
    fn next(&mut self) -> &dyn Cell {
        let Some(cell) = self.cells.get(self.next) else {
            panic!("java.util.NoSuchElementException");
        };
        self.this_cell = Some(self.next);
        self.next += 1;
        cell.as_cell()
    }

    #[inline]
    fn this_cell(&self) -> &dyn Cell {
        self.cells[self.this_cell.expect(THIS_CELL_AFTER_NEXT)].as_cell()
    }
}

/// A boxed iterator iterates as the iterator it holds.
impl CellIterator for Box<dyn CellIterator> {
    fn has_next(&mut self) -> bool {
        (**self).has_next()
    }

    fn next(&mut self) -> &dyn Cell {
        (**self).next()
    }

    fn this_cell(&self) -> &dyn Cell {
        (**self).this_cell()
    }

    fn next_from(&mut self, from_cell: &dyn Cell) -> Option<&dyn Cell> {
        (**self).next_from(from_cell)
    }

    fn remove(&mut self) {
        (**self).remove()
    }
}
