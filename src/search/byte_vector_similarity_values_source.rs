//! Byte vector similarity as a value source, ported from
//! `org.apache.lucene.search.ByteVectorSimilarityValuesSource`.

#![deny(unsafe_code)]

use std::any::Any;
use std::sync::Arc;

use crate::error::Result;
use crate::index::{check_byte_field, LeafReaderContext};
use crate::search::double_values::DoubleValues;
use crate::search::double_values_source::DoubleValuesSource;
use crate::search::index_searcher::IndexSearcher;
use crate::search::segment_cacheable::SegmentCacheable;
use crate::search::vector_scorer::VectorScorer;
use crate::search::vector_similarity_values_source::{
    vector_similarity_values, VectorSimilarityValuesSource,
};

/// A [`DoubleValuesSource`] computing the vector similarity between a query
/// vector and a `KnnByteVectorField`.
///
/// Equivalent to the package-private
/// `org.apache.lucene.search.ByteVectorSimilarityValuesSource`.
#[derive(Debug, Clone)]
pub struct ByteVectorSimilarityValuesSource {
    query_vector: Vec<u8>,
    field_name: String,
}

impl ByteVectorSimilarityValuesSource {
    /// Creates a source over `field_name` for the given query vector.
    ///
    /// Equivalent to
    /// `new ByteVectorSimilarityValuesSource(byte[], String)`.
    pub fn new(vector: Vec<u8>, field_name: impl Into<String>) -> Self {
        Self {
            query_vector: vector,
            field_name: field_name.into(),
        }
    }
}

impl SegmentCacheable for ByteVectorSimilarityValuesSource {
    fn is_cacheable(&self, _ctx: &LeafReaderContext) -> bool {
        true
    }
}

impl VectorSimilarityValuesSource for ByteVectorSimilarityValuesSource {
    fn field_name(&self) -> &str {
        &self.field_name
    }

    fn get_scorer(&self, ctx: &LeafReaderContext) -> Result<Option<Box<dyn VectorScorer>>> {
        let reader = ctx.leaf_reader();
        let vector_values = reader.get_byte_vector_values(&self.field_name)?;
        match vector_values {
            None => {
                check_byte_field(reader.as_ref(), &self.field_name)?;
                Ok(None)
            }
            Some(values) => values.scorer(&self.query_vector),
        }
    }
}

impl DoubleValuesSource for ByteVectorSimilarityValuesSource {
    fn java_class_name(&self) -> &'static str {
        "org.apache.lucene.search.ByteVectorSimilarityValuesSource"
    }

    fn get_values<'a>(
        self: Arc<Self>,
        ctx: &LeafReaderContext,
        _scores: Option<Box<dyn DoubleValues + 'a>>,
    ) -> Result<Box<dyn DoubleValues + 'a>> {
        Ok(vector_similarity_values(self.get_scorer(ctx)?))
    }

    fn needs_scores(&self) -> bool {
        false
    }

    fn rewrite(self: Arc<Self>, _searcher: &IndexSearcher) -> Result<Arc<dyn DoubleValuesSource>> {
        Ok(self)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn source_eq(&self, other: &dyn DoubleValuesSource) -> bool {
        match other
            .as_any()
            .downcast_ref::<ByteVectorSimilarityValuesSource>()
        {
            Some(other) => {
                self.field_name == other.field_name && self.query_vector == other.query_vector
            }
            None => false,
        }
    }

    fn source_hash(&self) -> i32 {
        // `Objects.hash(fieldName, Arrays.hashCode(queryVector))`.
        crate::util::java_collections::java_arrays_hash_code_ints(&[
            crate::util::java_collections::java_string_hash_code(&self.field_name),
            crate::util::java_collections::java_arrays_hash_code_bytes(&self.query_vector),
        ])
    }

    fn to_source_string(&self) -> String {
        format!(
            "ByteVectorSimilarityValuesSource(fieldName={} queryVector={:?})",
            self.field_name, self.query_vector
        )
    }
}
