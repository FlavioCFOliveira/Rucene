//! `OverlayNumericDocValues` ported from `org.apache.lucene.index`.

#![deny(unsafe_code)]

use crate::error::Result;
use crate::index::doc_values::{DocValuesIterator, NumericDocValues};
use crate::index::doc_values_overlay_merger::DocValuesOverlayMerger;
use crate::search::DocIdSetIterator;

/// Merges several [`NumericDocValues`] layers, newest first and base last, into
/// one view: the value of a document comes from the newest layer that has it,
/// else the base.
///
/// The delta layers are set-only (removals go through the dense rewrite), so a
/// document has a value if and only if some layer has it, and the newest wins,
/// which makes iteration a plain union-merge.
///
/// Equivalent to the package-private
/// `org.apache.lucene.index.OverlayNumericDocValues`.
pub struct OverlayNumericDocValues {
    /// The layers, newest first and base last, and their merger.
    merger: DocValuesOverlayMerger<dyn NumericDocValues>,
}

impl OverlayNumericDocValues {
    /// Merges `layers`, newest first and base last.
    pub fn new(layers: Vec<Box<dyn NumericDocValues>>) -> Self {
        Self {
            merger: DocValuesOverlayMerger::new(layers),
        }
    }
}

impl DocIdSetIterator for OverlayNumericDocValues {
    /// `OverlayNumericDocValues` declares no `toString()`, so `java.lang.Object.toString()` applies
    /// ([`java_object_to_string_stand_in`](crate::index::index_reader::java_object_to_string_stand_in)).
    fn java_to_string(&self) -> String {
        crate::index::index_reader::java_object_to_string_stand_in(
            "org.apache.lucene.index.OverlayNumericDocValues",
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

impl DocValuesIterator for OverlayNumericDocValues {
    fn advance_exact(&mut self, target: i32) -> Result<bool> {
        self.merger.advance_exact(target)
    }
}

impl NumericDocValues for OverlayNumericDocValues {
    fn long_value(&self) -> Result<i64> {
        self.merger.value_layer()?.long_value()
    }
}
