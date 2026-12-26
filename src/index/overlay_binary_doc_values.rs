//! `OverlayBinaryDocValues` ported from `org.apache.lucene.index`.

#![deny(unsafe_code)]

use crate::error::Result;
use crate::index::doc_values::{BinaryDocValues, DocValuesIterator};
use crate::index::doc_values_overlay_merger::DocValuesOverlayMerger;
use crate::search::DocIdSetIterator;
use crate::util::BytesRef;

/// Binary counterpart of
/// [`OverlayNumericDocValues`](crate::index::overlay_numeric_doc_values::OverlayNumericDocValues);
/// see it for the layering and the invariant.
///
/// Equivalent to the package-private
/// `org.apache.lucene.index.OverlayBinaryDocValues`.
pub struct OverlayBinaryDocValues {
    /// The layers, newest first and base last, and their merger.
    merger: DocValuesOverlayMerger<dyn BinaryDocValues>,
}

impl OverlayBinaryDocValues {
    /// Merges `layers`, newest first and base last.
    pub fn new(layers: Vec<Box<dyn BinaryDocValues>>) -> Self {
        Self {
            merger: DocValuesOverlayMerger::new(layers),
        }
    }
}

impl DocIdSetIterator for OverlayBinaryDocValues {
    /// `OverlayBinaryDocValues` declares no `toString()`, so `java.lang.Object.toString()` applies
    /// ([`java_object_to_string_stand_in`](crate::index::index_reader::java_object_to_string_stand_in)).
    fn java_to_string(&self) -> String {
        crate::index::index_reader::java_object_to_string_stand_in(
            "org.apache.lucene.index.OverlayBinaryDocValues",
        )
    }

    fn doc_id(&self) -> i32 {
        self.merger.doc_id()
    }

    fn next_doc(&mut self) -> Result<i32> {
        self.merger.next_doc()
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        self.merger.advance(target)
    }

    fn cost(&self) -> i64 {
        self.merger.cost()
    }
}

impl DocValuesIterator for OverlayBinaryDocValues {
    fn advance_exact(&mut self, target: i32) -> Result<bool> {
        self.merger.advance_exact(target)
    }
}

impl BinaryDocValues for OverlayBinaryDocValues {
    fn binary_value(&self) -> Result<BytesRef> {
        self.merger.value_layer()?.binary_value()
    }
}
