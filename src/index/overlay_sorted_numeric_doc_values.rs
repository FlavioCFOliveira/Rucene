//! `OverlaySortedNumericDocValues` ported from `org.apache.lucene.index`.

#![deny(unsafe_code)]

use std::sync::Arc;

use crate::codecs::doc_values::non_null;
use crate::codecs::DocValuesProducer;
use crate::error::Result;
use crate::index::doc_values::{
    DocValues, DocValuesIterator, NumericDocValues, SortedNumericDocValues,
};
use crate::index::doc_values_overlay_merger::DocValuesOverlayMerger;
use crate::index::overlay_numeric_doc_values::OverlayNumericDocValues;
use crate::index::FieldInfo;
use crate::search::DocIdSetIterator;

/// Merges several [`SortedNumericDocValues`] layers, newest generation first and
/// base last, into one view: for a given document the whole value set comes
/// from the newest layer that has it, else the base.
///
/// Unlike [`OverlayNumericDocValues`] this preserves multi-valued documents, so
/// it works whether the base column is single- or multi-valued (a set-only
/// sorted-numeric update writes a single-valued delta on top of a possibly
/// multi-valued base).
///
/// Equivalent to the package-private
/// `org.apache.lucene.index.OverlaySortedNumericDocValues`.
pub struct OverlaySortedNumericDocValues {
    /// The layers, newest first and base last, and their merger.
    merger: DocValuesOverlayMerger<dyn SortedNumericDocValues>,
}

impl OverlaySortedNumericDocValues {
    /// Merges `layers`, newest first and base last.
    pub fn new(layers: Vec<Box<dyn SortedNumericDocValues>>) -> Self {
        Self {
            merger: DocValuesOverlayMerger::new(layers),
        }
    }

    /// The view over what each of `producers`, newest generation first and base
    /// last, answers for `field_info`: a singleton over an
    /// [`OverlayNumericDocValues`] when every layer is single-valued, else an
    /// [`OverlaySortedNumericDocValues`].
    ///
    /// Equivalent to `from(FieldInfo, List<DocValuesProducer>)`.
    ///
    /// # Errors
    ///
    /// Propagates whatever a producer raises, and a `NullPointerException` for
    /// one with no values for the field.
    pub fn from(
        field_info: &FieldInfo,
        producers: &[Arc<dyn DocValuesProducer>],
    ) -> Result<Box<dyn SortedNumericDocValues>> {
        let mut layers = Vec::with_capacity(producers.len());
        let mut all_single_valued = true;
        for producer in producers {
            let layer = non_null(producer.get_sorted_numeric(field_info)?, field_info)?;
            all_single_valued &= DocValues::is_singleton(layer.as_ref());
            layers.push(layer);
        }
        if all_single_valued {
            let mut singleton_layers: Vec<Box<dyn NumericDocValues>> =
                Vec::with_capacity(layers.len());
            for layer in layers {
                singleton_layers.push(non_null(
                    DocValues::unwrap_singleton_numeric(layer)?,
                    field_info,
                )?);
            }
            Ok(Box::new(DocValues::singleton_numeric(Box::new(
                OverlayNumericDocValues::new(singleton_layers),
            ))?))
        } else {
            Ok(Box::new(Self::new(layers)))
        }
    }
}

impl DocIdSetIterator for OverlaySortedNumericDocValues {
    /// `OverlaySortedNumericDocValues` declares no `toString()`, so `java.lang.Object.toString()` applies
    /// ([`java_object_to_string_stand_in`](crate::index::index_reader::java_object_to_string_stand_in)).
    fn java_to_string(&self) -> String {
        crate::index::index_reader::java_object_to_string_stand_in(
            "org.apache.lucene.index.OverlaySortedNumericDocValues",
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

impl DocValuesIterator for OverlaySortedNumericDocValues {
    fn advance_exact(&mut self, target: i32) -> Result<bool> {
        self.merger.advance_exact(target)
    }
}

impl SortedNumericDocValues for OverlaySortedNumericDocValues {
    fn next_value(&mut self) -> Result<i64> {
        self.merger.value_layer_mut()?.next_value()
    }

    fn doc_value_count(&self) -> Result<i32> {
        self.merger.value_layer()?.doc_value_count()
    }
}
