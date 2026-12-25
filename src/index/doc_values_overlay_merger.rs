//! `DocValuesOverlayMerger` ported from `org.apache.lucene.index`.

#![deny(unsafe_code)]

use crate::error::{LuceneError, Result};
use crate::index::doc_values::DocValuesIterator;
use crate::search::doc_id_set_iterator::NO_MORE_DOCS;

/// Merges the doc iterators of several doc-values layers, ordered newest
/// first, into the union of their documents, and tracks which layer supplies
/// the current value: the newest one positioned on the current document.
///
/// Backed by a binary min-heap keyed by `(doc ID, layer index)`, so advancing
/// only re-positions the layers sitting on the current document (the rest keep
/// their place) instead of scanning every layer per document. Shared by
/// [`OverlayNumericDocValues`](crate::index::overlay_numeric_doc_values::OverlayNumericDocValues),
/// [`OverlayBinaryDocValues`](crate::index::overlay_binary_doc_values::OverlayBinaryDocValues)
/// and
/// [`OverlaySortedNumericDocValues`](crate::index::overlay_sorted_numeric_doc_values::OverlaySortedNumericDocValues).
/// Layers are advanced with `advance` only, never `advance_exact`, so
/// iteration and random access can be interleaved on the same instance.
///
/// Equivalent to the package-private
/// `org.apache.lucene.index.DocValuesOverlayMerger`. In Java the view and the
/// merger reference one array of layers; here the merger owns it and the view
/// reads the winning layer through [`value_layer`](Self::value_layer).
pub struct DocValuesOverlayMerger<D: DocValuesIterator + ?Sized> {
    /// The layers, newest first.
    layers: Vec<Box<D>>,
    /// 1-based; holds layer indices, ordered by `(doc ID, index)`.
    heap: Vec<usize>,
    doc_id: i32,
    winner: Option<usize>,
}

impl<D: DocValuesIterator + ?Sized> DocValuesOverlayMerger<D> {
    /// Merges `layers`, newest first; none of them may be positioned yet.
    ///
    /// Equivalent to `DocValuesOverlayMerger(DocValuesIterator[])`.
    pub fn new(layers: Vec<Box<D>>) -> Self {
        // `assert layers != null && layers.length > 0` of every view.
        debug_assert!(!layers.is_empty());
        // All layers start at doc ID -1, so indices in natural order are
        // already a valid min-heap.
        let mut heap = Vec::with_capacity(layers.len() + 1);
        heap.push(0);
        heap.extend(0..layers.len());
        Self {
            layers,
            heap,
            doc_id: -1,
            winner: None,
        }
    }

    /// The current document.
    pub fn doc_id(&self) -> i32 {
        self.doc_id
    }

    /// The layer supplying the current value: Java's
    /// `layers[merger.valueLayer()]`.
    ///
    /// # Errors
    ///
    /// The `ArrayIndexOutOfBoundsException` of the `-1` that `valueLayer()`
    /// answers when the current document has no value.
    pub fn value_layer(&self) -> Result<&D> {
        match self.winner {
            Some(layer) => Ok(self.layers[layer].as_ref()),
            None => Err(self.no_value_layer()),
        }
    }

    /// [`value_layer`](Self::value_layer), for a layer whose values are read
    /// by moving it.
    ///
    /// # Errors
    ///
    /// As [`value_layer`](Self::value_layer).
    pub fn value_layer_mut(&mut self) -> Result<&mut D> {
        match self.winner {
            Some(layer) => Ok(self.layers[layer].as_mut()),
            None => Err(self.no_value_layer()),
        }
    }

    #[cold]
    fn no_value_layer(&self) -> LuceneError {
        LuceneError::unchecked(
            "java.lang.ArrayIndexOutOfBoundsException",
            format!("Index -1 out of bounds for length {}", self.layers.len()),
        )
    }

    /// Moves to the next document any layer has.
    ///
    /// # Errors
    ///
    /// Propagates whatever advancing a layer raises.
    pub fn next_doc(&mut self) -> Result<i32> {
        self.advance(self.doc_id.wrapping_add(1))
    }

    /// Moves to the first document at or after `target` any layer has.
    ///
    /// # Errors
    ///
    /// Propagates whatever advancing a layer raises.
    pub fn advance(&mut self, target: i32) -> Result<i32> {
        let doc = self.advance_layers(target)?;
        self.doc_id = doc;
        self.winner = (doc != NO_MORE_DOCS).then(|| self.heap[1]);
        Ok(doc)
    }

    /// Moves to `target` and returns whether any layer has it.
    ///
    /// # Errors
    ///
    /// Propagates whatever advancing a layer raises.
    pub fn advance_exact(&mut self, target: i32) -> Result<bool> {
        let doc = self.advance_layers(target)?;
        self.doc_id = target;
        self.winner = (doc == target).then(|| self.heap[1]);
        Ok(self.winner.is_some())
    }

    /// The sum of the layers' costs, which over-estimates the union (a
    /// document in several layers counts once per layer): `cost()` is only an
    /// upper-bound hint.
    pub fn cost(&self) -> i64 {
        self.layers.iter().map(|layer| layer.cost()).sum()
    }

    /// The loop `advance` and `advanceExact` share: advances the root layer
    /// while its document is below `target`, and returns the root's document.
    fn advance_layers(&mut self, target: i32) -> Result<i32> {
        loop {
            let top = &mut self.layers[self.heap[1]];
            let doc = top.doc_id();
            if doc >= target {
                return Ok(doc);
            }
            top.advance(target)?;
            self.sift_down();
        }
    }

    /// Restores the heap after the root layer advanced; its doc ID only ever
    /// increases.
    fn sift_down(&mut self) {
        let size = self.layers.len();
        let mut i = 1;
        let node = self.heap[1];
        loop {
            let left = i << 1;
            if left > size {
                break;
            }
            let right = left + 1;
            let child = if right <= size && self.less(self.heap[right], self.heap[left]) {
                right
            } else {
                left
            };
            if !self.less(self.heap[child], node) {
                break;
            }
            self.heap[i] = self.heap[child];
            i = child;
        }
        self.heap[i] = node;
    }

    fn less(&self, a: usize, b: usize) -> bool {
        // Same document: the newer layer (smaller index) wins.
        (self.layers[a].doc_id(), a) < (self.layers[b].doc_id(), b)
    }
}
