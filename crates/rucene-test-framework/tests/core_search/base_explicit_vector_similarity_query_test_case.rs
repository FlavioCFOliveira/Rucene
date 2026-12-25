//! Port of
//! `lucene/core/src/test/org/apache/lucene/search/BaseExplicitVectorSimilarityQueryTestCase.java`.
//!
//! The private nested classes `CountingQuery` and `CountingQueryTimeout` are
//! the same in this class and in `BaseVectorSimilarityQueryTestCase`; the port
//! shares the ones of the latter.
//!
//! The abstract class becomes the trait [`ExplicitVectorSimilarityCase`] (its
//! abstract methods), the fixture [`ExplicitVectorSimilarityFixture`] (its instance
//! fields) and generic functions (its test methods), which each concrete
//! class lists in its declaration through [`methods`].

use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use randomizedtesting::jdk::reflect::{Class, Method};
use randomizedtesting::junit::Assert;
use rucene::codecs::lucene99::hnsw_vectors_format::{
    Lucene99HnswVectorsFormat, DEFAULT_BEAM_WIDTH, DEFAULT_MAX_CONN, DEFAULT_NUM_MERGE_WORKER,
};
use rucene::document::{Document, IntField, Store};
use rucene::error::Result;
use rucene::index::directory_reader::{self, DirectoryReader};
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::index::VectorSimilarityFunction;
use rucene::index::{IndexReader, IndexableField};
use rucene::search::abstract_vector_similarity_query::AbstractVectorSimilarityQueryImpl;
use rucene::search::boost_query::BoostQuery;
use rucene::search::index_searcher::IndexSearcher;
use rucene::search::match_all_docs_query::MatchAllDocsQuery;
use rucene::search::term_query::TermQuery;
use rucene::search::Query;
use rucene::util::hnsw::util::HnswUtil;
use rucene_test_framework::index::random_index_writer::RandomIndexWriter;
use rucene_test_framework::util::java_exceptions::expect_throws;
use rucene_test_framework::util::lucene_test_case::SuppressCodecs;
use rucene_test_framework::util::{LuceneTestCase, TestUtil};

use crate::core_search::base_vector_similarity_query_test_case::{
    ConstantTimeout, CountingQuery, CountingQueryTimeout,
};
use crate::core_search::support::{assert_query_not_equals, fixture_class_annotated, ftest, term};
use crate::core_search::test_boost_query::assert_query_equals;
use crate::core_support::java_number::int_value;
use crate::core_support::{assert_equals, assert_equals_delta, random, JavaHashSet, IAE};

/// `java.lang.UnsupportedOperationException`.
const UOE: &str = "java.lang.UnsupportedOperationException";

/// The abstract methods of `BaseExplicitVectorSimilarityQueryTestCase<V, F, Q>`.
///
/// `F` (the vector field class) is erased into the `Box<dyn IndexableField>`
/// [`get_vector_field`](Self::get_vector_field) answers.
pub trait ExplicitVectorSimilarityCase: Sized + Send + 'static {
    /// `V`: the vector type.
    type V: Clone;
    /// `Q extends AbstractVectorSimilarityQuery`.
    type Q: AbstractVectorSimilarityQueryImpl + Clone;

    /// The concrete class's simple name (`getClass().getSimpleName()`).
    const SIMPLE_NAME: &'static str;

    /// `abstract V getRandomVector(int dim)`.
    fn get_random_vector(dim: i32) -> Self::V;

    /// `abstract float compare(V vector1, V vector2)`, which reads the
    /// instance field `function`.
    fn compare(
        f: &ExplicitVectorSimilarityFixture<Self>,
        vector1: &Self::V,
        vector2: &Self::V,
    ) -> f32;

    /// `abstract boolean checkEquals(V vector1, V vector2)`.
    fn check_equals(vector1: &Self::V, vector2: &Self::V) -> bool;

    /// `abstract F getVectorField(String name, V vector, VectorSimilarityFunction function)`.
    fn get_vector_field(
        name: &str,
        vector: &Self::V,
        function: VectorSimilarityFunction,
    ) -> Result<Box<dyn IndexableField>>;

    /// `abstract Q getVectorQuery(String field, V vector, float traversalSimilarity, float resultSimilarity, Query filter)`.
    fn get_vector_query(
        field: &str,
        vector: Self::V,
        traversal_similarity: f32,
        result_similarity: f32,
        filter: Option<Arc<dyn Query>>,
    ) -> Result<Self::Q>;

    /// `abstract Q getThrowingVectorQuery(String field, V vector, float traversalSimilarity, float resultSimilarity, Query filter)`.
    ///
    /// Java's anonymous subclass of `Q` is a distinct query type here, so it
    /// is answered as a `Query`.
    fn get_throwing_vector_query(
        field: &str,
        vector: Self::V,
        traversal_similarity: f32,
        result_similarity: f32,
        filter: Option<Arc<dyn Query>>,
    ) -> Result<Arc<dyn Query>>;

    /// The `@Before` method of the concrete class (`setup()`).
    fn setup(f: &mut ExplicitVectorSimilarityFixture<Self>);
}

/// The instance fields of `BaseExplicitVectorSimilarityQueryTestCase`
/// (`String vectorField, idField; VectorSimilarityFunction function; int
/// numDocs, dim;`).
pub struct ExplicitVectorSimilarityFixture<C: ExplicitVectorSimilarityCase> {
    pub vector_field: Option<String>,
    pub id_field: Option<String>,
    pub function: Option<VectorSimilarityFunction>,
    pub num_docs: i32,
    pub dim: i32,
    case: std::marker::PhantomData<fn() -> C>,
}

impl<C: ExplicitVectorSimilarityCase> Default for ExplicitVectorSimilarityFixture<C> {
    fn default() -> Self {
        ExplicitVectorSimilarityFixture {
            vector_field: None,
            id_field: None,
            function: None,
            num_docs: 0,
            dim: 0,
            case: std::marker::PhantomData,
        }
    }
}

impl<C: ExplicitVectorSimilarityCase> ExplicitVectorSimilarityFixture<C> {
    fn vector_field(&self) -> &str {
        self.vector_field.as_deref().expect("setup ran")
    }

    fn id_field(&self) -> &str {
        self.id_field.as_deref().expect("setup ran")
    }

    /// The instance field `function`, set by `setup()`.
    pub fn function(&self) -> VectorSimilarityFunction {
        self.function.expect("setup ran")
    }
}

/// The class `name`, extending `BaseExplicitVectorSimilarityQueryTestCase`
/// (`@LuceneTestCase.SuppressCodecs("SimpleText")`, an `@Inherited`
/// annotation), with the inherited test methods bound to `C`.
pub fn class_def<C: ExplicitVectorSimilarityCase>(name: &str) -> Arc<Class> {
    fixture_class_annotated::<ExplicitVectorSimilarityFixture<C>>(name, methods::<C>(), |b| {
        b.annotate(SuppressCodecs {
            value: vec!["SimpleText".to_string()],
        })
    })
}

/// The `@Before setup()` of the concrete class and the 14 test methods of
/// `BaseExplicitVectorSimilarityQueryTestCase`.
pub fn methods<C: ExplicitVectorSimilarityCase>() -> Vec<Method> {
    vec![
        Method::new("setup")
            .annotate(randomizedtesting::junit::Before)
            .body(|f: &mut ExplicitVectorSimilarityFixture<C>| C::setup(f)),
        ftest("testEquals", test_equals::<C>),
        ftest("testEmptyIndex", test_empty_index::<C>),
        ftest("testExtremes", test_extremes::<C>),
        ftest("testRandomFilter", test_random_filter::<C>),
        ftest("testFilterWithNoMatches", test_filter_with_no_matches::<C>),
        ftest("testDimensionMismatch", test_dimension_mismatch::<C>),
        ftest("testNonVectorsField", test_non_vectors_field::<C>),
        ftest("testSomeDeletes", test_some_deletes::<C>),
        ftest("testAllDeletes", test_all_deletes::<C>),
        ftest("testBoostQuery", test_boost_query::<C>),
        ftest(
            "testVectorsAboveSimilarity",
            test_vectors_above_similarity::<C>,
        ),
        ftest("testFallbackToExact", test_fallback_to_exact::<C>),
        ftest("testApproximate", test_approximate::<C>),
        ftest("testTimeout", test_timeout::<C>),
    ]
}

fn as_query<Q: Query>(q: Q) -> Arc<dyn Query> {
    Arc::new(q)
}

fn test_equals<C: ExplicitVectorSimilarityCase>(
    f: &mut ExplicitVectorSimilarityFixture<C>,
) -> Result<()> {
    let (field1, field2) = ("f1", "f2");

    let vector1 = C::get_random_vector(f.dim);
    let mut vector2;
    loop {
        vector2 = C::get_random_vector(f.dim);
        if !C::check_equals(&vector1, &vector2) {
            break;
        }
    }

    let (traversal_similarity1, traversal_similarity2) = (0.3f32, 0.4f32);
    let (result_similarity1, result_similarity2) = (0.4f32, 0.5f32);

    let filter1: Arc<dyn Query> = Arc::new(TermQuery::new(term("t1", "v1")));
    let filter2: Arc<dyn Query> = Arc::new(TermQuery::new(term("t2", "v2")));

    let query = as_query(C::get_vector_query(
        field1,
        vector1.clone(),
        traversal_similarity1,
        result_similarity1,
        Some(Arc::clone(&filter1)),
    )?);

    // Everything is equal
    assert_query_equals(
        &query,
        &as_query(C::get_vector_query(
            field1,
            vector1.clone(),
            traversal_similarity1,
            result_similarity1,
            Some(Arc::clone(&filter1)),
        )?),
    );

    // Null check
    // `assertNotEquals(null, query)`: `query` is a value, never `null`, so
    // `Objects.equals(null, query)` is false by construction.
    Assert::assert_false(false);

    // Different field
    assert_query_not_equals(
        &query,
        &as_query(C::get_vector_query(
            field2,
            vector1.clone(),
            traversal_similarity1,
            result_similarity1,
            Some(Arc::clone(&filter1)),
        )?),
    );

    // Different vector
    assert_query_not_equals(
        &query,
        &as_query(C::get_vector_query(
            field1,
            vector2,
            traversal_similarity1,
            result_similarity1,
            Some(Arc::clone(&filter1)),
        )?),
    );

    // Different traversalSimilarity
    assert_query_not_equals(
        &query,
        &as_query(C::get_vector_query(
            field1,
            vector1.clone(),
            traversal_similarity2,
            result_similarity1,
            Some(Arc::clone(&filter1)),
        )?),
    );

    // Different resultSimilarity
    assert_query_not_equals(
        &query,
        &as_query(C::get_vector_query(
            field1,
            vector1.clone(),
            traversal_similarity1,
            result_similarity2,
            Some(Arc::clone(&filter1)),
        )?),
    );

    // Different filter
    assert_query_not_equals(
        &query,
        &as_query(C::get_vector_query(
            field1,
            vector1,
            traversal_similarity1,
            result_similarity1,
            Some(filter2),
        )?),
    );
    Ok(())
}

/// `try (Directory indexStore = getIndexStore(vectors); IndexReader reader
/// = DirectoryReader.open(indexStore)) { body }`.
fn with_index<C: ExplicitVectorSimilarityCase, T>(
    f: &ExplicitVectorSimilarityFixture<C>,
    vectors: &[C::V],
    body: impl FnOnce(&Arc<dyn DirectoryReader>) -> Result<T>,
) -> Result<T> {
    let index_store = get_index_store(f, vectors)?;
    let reader = directory_reader::open(index_store.as_directory())?;
    // try-with-resources closes both resources on a throwable too (an
    // `assumeTrue` failure included), suppressing close failures.
    let result = match std::panic::catch_unwind(AssertUnwindSafe(|| body(&reader))) {
        Ok(result) => result,
        Err(payload) => {
            let _ = reader.close();
            let _ = index_store.close();
            std::panic::resume_unwind(payload)
        }
    };
    reader.close()?;
    index_store.close()?;
    result
}

fn test_empty_index<C: ExplicitVectorSimilarityCase>(
    f: &mut ExplicitVectorSimilarityFixture<C>,
) -> Result<()> {
    // Do not index any vectors
    f.num_docs = 0;

    let vectors = get_random_vectors::<C>(f.num_docs, f.dim);
    with_index(f, &vectors, |reader| {
        let searcher = LuceneTestCase::new_searcher(Arc::clone(reader));

        let query = as_query(C::get_vector_query(
            f.vector_field(),
            C::get_random_vector(f.dim),
            f32::NEG_INFINITY,
            f32::NEG_INFINITY,
            None,
        )?);

        // Check that no vectors are found
        assert_equals(&0, &searcher.count(query)?);
        Ok(())
    })
}

/// `HnswUtil.graphIsRooted(reader, vectorField)` over the test's
/// `DirectoryReader`.
fn graph_is_rooted(reader: &Arc<dyn DirectoryReader>, vector_field: &str) -> Result<bool> {
    HnswUtil::graph_is_rooted(Arc::clone(reader) as Arc<dyn IndexReader>, vector_field)
}

fn test_extremes<C: ExplicitVectorSimilarityCase>(
    f: &mut ExplicitVectorSimilarityFixture<C>,
) -> Result<()> {
    let vectors = get_random_vectors::<C>(f.num_docs, f.dim);
    with_index(f, &vectors, |reader| {
        let searcher = LuceneTestCase::new_searcher(Arc::clone(reader));
        LuceneTestCase::assume_true(
            "graph is disconnected",
            graph_is_rooted(reader, f.vector_field())?,
        );

        // All vectors are above -Infinity
        let query1 = as_query(C::get_vector_query(
            f.vector_field(),
            C::get_random_vector(f.dim),
            f32::NEG_INFINITY,
            f32::NEG_INFINITY,
            None,
        )?);

        // Check that all vectors are found
        assert_equals(&f.num_docs, &searcher.count(query1)?);

        // No vectors are above +Infinity
        let query2 = as_query(C::get_vector_query(
            f.vector_field(),
            C::get_random_vector(f.dim),
            f32::INFINITY,
            f32::INFINITY,
            None,
        )?);

        // Check that no vectors are found
        assert_equals(&0, &searcher.count(query2)?);
        Ok(())
    })
}

fn test_random_filter<C: ExplicitVectorSimilarityCase>(
    f: &mut ExplicitVectorSimilarityFixture<C>,
) -> Result<()> {
    // Filter a sub-range from 0 to numDocs
    let start_index = random().next_int_bound(f.num_docs);
    let end_index = random().next_int_range(start_index, f.num_docs);
    let filter = IntField::new_range_query(f.id_field(), start_index, end_index)?;

    let vectors = get_random_vectors::<C>(f.num_docs, f.dim);
    with_index(f, &vectors, |reader| {
        LuceneTestCase::assume_true(
            "graph is disconnected",
            graph_is_rooted(reader, f.vector_field())?,
        );
        let searcher = LuceneTestCase::new_searcher(Arc::clone(reader));

        let query = as_query(C::get_vector_query(
            f.vector_field(),
            C::get_random_vector(f.dim),
            f32::NEG_INFINITY,
            f32::NEG_INFINITY,
            Some(filter),
        )?);

        let score_docs = searcher.search(query, f.num_docs)?.score_docs;
        for score_doc in &score_docs {
            let id = get_id(f, &searcher, score_doc.doc)?;

            // Check that returned document is in selected range
            Assert::assert_true(id >= start_index && id <= end_index);
        }
        // Check that all filtered vectors are found
        assert_equals(&(end_index - start_index + 1), &(score_docs.len() as i32));
        Ok(())
    })
}

fn test_filter_with_no_matches<C: ExplicitVectorSimilarityCase>(
    f: &mut ExplicitVectorSimilarityFixture<C>,
) -> Result<()> {
    let vectors = get_random_vectors::<C>(f.num_docs, f.dim);
    with_index(f, &vectors, |reader| {
        let searcher = LuceneTestCase::new_searcher(Arc::clone(reader));

        // Non-existent field
        let filter1: Arc<dyn Query> =
            Arc::new(TermQuery::new(term("random_field", "random_value")));
        let query1 = as_query(C::get_vector_query(
            f.vector_field(),
            C::get_random_vector(f.dim),
            f32::NEG_INFINITY,
            f32::NEG_INFINITY,
            Some(filter1),
        )?);

        // Check that no vectors are found
        assert_equals(&0, &searcher.count(query1)?);

        // Field exists, but value of -1 is not indexed
        let filter2 = IntField::new_exact_query(f.id_field(), -1)?;
        let query2 = as_query(C::get_vector_query(
            f.vector_field(),
            C::get_random_vector(f.dim),
            f32::NEG_INFINITY,
            f32::NEG_INFINITY,
            Some(filter2),
        )?);

        // Check that no vectors are found
        assert_equals(&0, &searcher.count(query2)?);
        Ok(())
    })
}

fn test_dimension_mismatch<C: ExplicitVectorSimilarityCase>(
    f: &mut ExplicitVectorSimilarityFixture<C>,
) -> Result<()> {
    // Different dimension
    let new_dim = LuceneTestCase::at_least(f.dim + 1);

    let vectors = get_random_vectors::<C>(f.num_docs, f.dim);
    with_index(f, &vectors, |reader| {
        let searcher = LuceneTestCase::new_searcher(Arc::clone(reader));

        let query = as_query(C::get_vector_query(
            f.vector_field(),
            C::get_random_vector(new_dim),
            f32::NEG_INFINITY,
            f32::NEG_INFINITY,
            None,
        )?);

        // Check that an exception for differing dimensions is thrown
        let e = expect_throws(IAE, || searcher.count(Arc::clone(&query)));
        assert_equals(
            format!(
                "vector query dimension: {} differs from field dimension: {}",
                new_dim, f.dim
            )
            .as_str(),
            e.message().unwrap_or_default(),
        );
        Ok(())
    })
}

fn test_non_vectors_field<C: ExplicitVectorSimilarityCase>(
    f: &mut ExplicitVectorSimilarityFixture<C>,
) -> Result<()> {
    let vectors = get_random_vectors::<C>(f.num_docs, f.dim);
    with_index(f, &vectors, |reader| {
        let searcher = LuceneTestCase::new_searcher(Arc::clone(reader));

        // Non-existent field
        let query1 = as_query(C::get_vector_query(
            "random_field",
            C::get_random_vector(f.dim),
            f32::NEG_INFINITY,
            f32::NEG_INFINITY,
            None,
        )?);
        assert_equals(&0, &searcher.count(query1)?);

        // Indexed as int field
        let query2 = as_query(C::get_vector_query(
            f.id_field(),
            C::get_random_vector(f.dim),
            f32::NEG_INFINITY,
            f32::NEG_INFINITY,
            None,
        )?);
        assert_equals(&0, &searcher.count(query2)?);
        Ok(())
    })
}

fn test_some_deletes<C: ExplicitVectorSimilarityCase>(
    f: &mut ExplicitVectorSimilarityFixture<C>,
) -> Result<()> {
    // Delete a sub-range from 0 to numDocs
    let start_index = random().next_int_bound(f.num_docs);
    let end_index = random().next_int_range(start_index, f.num_docs);
    let delete = IntField::new_range_query(f.id_field(), start_index, end_index)?;

    let vectors = get_random_vectors::<C>(f.num_docs, f.dim);
    let index_store = get_index_store(f, &vectors)?;
    let w = IndexWriter::new(
        index_store.as_directory(),
        LuceneTestCase::new_index_writer_config(),
    )?;

    w.delete_documents_by_queries(vec![delete])?;
    w.commit()?;

    let reader = directory_reader::open(index_store.as_directory())?;
    let result = std::panic::catch_unwind(AssertUnwindSafe(|| -> Result<()> {
        LuceneTestCase::assume_true(
            "graph is disconnected",
            graph_is_rooted(&reader, f.vector_field())?,
        );
        let searcher = LuceneTestCase::new_searcher(Arc::clone(&reader));

        let query = as_query(C::get_vector_query(
            f.vector_field(),
            C::get_random_vector(f.dim),
            f32::NEG_INFINITY,
            f32::NEG_INFINITY,
            None,
        )?);

        let score_docs = searcher.search(query, f.num_docs)?.score_docs;
        for score_doc in &score_docs {
            let id = get_id(f, &searcher, score_doc.doc)?;

            // Check that returned document is not deleted
            Assert::assert_false(id >= start_index && id <= end_index);
        }
        // Check that all live docs are returned
        assert_equals(
            &(f.num_docs - end_index + start_index - 1),
            &(score_docs.len() as i32),
        );
        Ok(())
    }));
    // The nested try-with-resources close reader, w and indexStore on a
    // throwable too (an `assumeTrue` failure included), suppressing close
    // failures.
    let result = match result {
        Ok(result) => result,
        Err(payload) => {
            let _ = reader.close();
            let _ = w.close();
            let _ = index_store.close();
            std::panic::resume_unwind(payload)
        }
    };
    reader.close()?;
    w.close()?;
    index_store.close()?;
    result
}

fn test_all_deletes<C: ExplicitVectorSimilarityCase>(
    f: &mut ExplicitVectorSimilarityFixture<C>,
) -> Result<()> {
    let vectors = get_random_vectors::<C>(f.num_docs, f.dim);
    let dir = get_index_store(f, &vectors)?;
    let w = IndexWriter::new(
        dir.as_directory(),
        LuceneTestCase::new_index_writer_config(),
    )?;
    // Delete all documents
    w.delete_documents_by_queries(vec![Arc::new(MatchAllDocsQuery::instance())])?;
    w.commit()?;

    let reader = directory_reader::open(dir.as_directory())?;
    let result = (|| -> Result<()> {
        let searcher = LuceneTestCase::new_searcher(Arc::clone(&reader));

        let query = as_query(C::get_vector_query(
            f.vector_field(),
            C::get_random_vector(f.dim),
            f32::NEG_INFINITY,
            f32::NEG_INFINITY,
            None,
        )?);

        // Check that no vectors are found
        assert_equals(&0, &searcher.count(query)?);
        Ok(())
    })();
    reader.close()?;
    w.close()?;
    dir.close()?;
    result
}

fn test_boost_query<C: ExplicitVectorSimilarityCase>(
    f: &mut ExplicitVectorSimilarityFixture<C>,
) -> Result<()> {
    // Define the boost and allowed delta
    let boost = random().next_float_range(5.0, 10.0);
    let delta = 1e-3f32;

    let vectors = get_random_vectors::<C>(f.num_docs, f.dim);
    with_index(f, &vectors, |reader| {
        let searcher = LuceneTestCase::new_searcher(Arc::clone(reader));

        let query1 = as_query(C::get_vector_query(
            f.vector_field(),
            C::get_random_vector(f.dim),
            f32::NEG_INFINITY,
            f32::NEG_INFINITY,
            None,
        )?);
        let score_docs1 = searcher.search(Arc::clone(&query1), f.num_docs)?.score_docs;

        let query2: Arc<dyn Query> = Arc::new(BoostQuery::new(query1, boost)?);
        let score_docs2 = searcher.search(query2, f.num_docs)?.score_docs;

        // Check that original scores and boosted scores are equal considering the delta to account
        // for floating point precision limitations. Don't take the exact result order into
        // consideration as for small original scores with tiny differences
        // the boosted scores can be become the same, which might affect the result order.
        assert_equals(&score_docs1.len(), &score_docs2.len());
        for i in 0..score_docs1.len() {
            let idx = i;
            let boosted_doc = score_docs2.iter().find(|d| d.doc == score_docs1[idx].doc);

            Assert::assert_true(boosted_doc.is_some());
            assert_equals_delta(
                (boost * score_docs1[i].score) as f64,
                boosted_doc.expect("present").score as f64,
                delta as f64,
            );
        }
        Ok(())
    })
}

fn test_vectors_above_similarity<C: ExplicitVectorSimilarityCase>(
    f: &mut ExplicitVectorSimilarityFixture<C>,
) -> Result<()> {
    // Pick number of docs to accept
    let num_accepted = random().next_int_range(f.num_docs / 3, f.num_docs / 2);
    let delta = 1e-3f32;

    let vectors = get_random_vectors::<C>(f.num_docs, f.dim);
    let query_vector = C::get_random_vector(f.dim);

    // Find score above which we get (at least) numAccepted vectors
    let result_similarity = get_similarity(f, &vectors, &query_vector, num_accepted);

    // Cache scores of vectors
    // `Map<Integer, Float>`: only `containsKey`, `get` and `size` are used,
    // so iteration order is irrelevant.
    let mut scores: std::collections::HashMap<i32, f32> = std::collections::HashMap::new();
    for i in 0..f.num_docs {
        let score = C::compare(f, &query_vector, &vectors[i as usize]);
        if score >= result_similarity {
            scores.insert(i, score);
        }
    }

    with_index(f, &vectors, |reader| {
        let searcher = LuceneTestCase::new_searcher(Arc::clone(reader));

        let query = as_query(C::get_vector_query(
            f.vector_field(),
            query_vector.clone(),
            f32::NEG_INFINITY,
            result_similarity,
            None,
        )?);

        let score_docs = searcher.search(query, f.num_docs)?.score_docs;
        for score_doc in &score_docs {
            let id = get_id(f, &searcher, score_doc.doc)?;

            // Check that the collected result is above accepted similarity
            Assert::assert_true(scores.contains_key(&id));

            // Check that the score is correct
            assert_equals_delta(scores[&id] as f64, score_doc.score as f64, delta as f64);
        }

        // Check that all results are collected
        assert_equals(&scores.len(), &score_docs.len());
        Ok(())
    })
}

fn test_fallback_to_exact<C: ExplicitVectorSimilarityCase>(
    f: &mut ExplicitVectorSimilarityFixture<C>,
) -> Result<()> {
    // Restrictive filter, along with similarity to visit a large number of nodes
    let num_filtered = f.num_docs / 5;
    let target_visited = f.num_docs;

    let vectors = get_random_vectors::<C>(f.num_docs, f.dim);
    let query_vector = C::get_random_vector(f.dim);

    let result_similarity = get_similarity(f, &vectors, &query_vector, target_visited);
    let filter = IntField::new_set_query(f.id_field(), &get_filtered(f, num_filtered))?;

    with_index(f, &vectors, |reader| {
        let searcher = LuceneTestCase::new_searcher(Arc::clone(reader));

        let query = C::get_throwing_vector_query(
            f.vector_field(),
            query_vector.clone(),
            result_similarity,
            result_similarity,
            Some(filter),
        )?;

        // Falls back to exact search
        expect_throws(UOE, || searcher.count(Arc::clone(&query)));
        Ok(())
    })
}

fn test_approximate<C: ExplicitVectorSimilarityCase>(
    f: &mut ExplicitVectorSimilarityFixture<C>,
) -> Result<()> {
    // Non-restrictive filter, along with similarity to visit a small number of nodes
    let num_filtered = f.num_docs - 1;
    let target_visited = random().next_int_range(1, num_filtered / 10);

    let vectors = get_random_vectors::<C>(f.num_docs, f.dim);
    let query_vector = C::get_random_vector(f.dim);

    let result_similarity = get_similarity(f, &vectors, &query_vector, target_visited);
    let filter = IntField::new_set_query(f.id_field(), &get_filtered(f, num_filtered))?;

    let index_store = get_index_store(f, &vectors)?;
    let iwc = LuceneTestCase::new_index_writer_config();
    iwc.set_codec(hnsw_codec())?;
    let w = IndexWriter::new(index_store.as_directory(), iwc)?;
    // Force merge because smaller segments have few filtered docs and often fall back to exact
    // search, making this test flaky
    w.force_merge(1)?;
    w.commit()?;

    let reader = directory_reader::open(index_store.as_directory())?;
    let result = (|| -> Result<()> {
        let searcher = LuceneTestCase::new_searcher(Arc::clone(&reader));

        let query = C::get_throwing_vector_query(
            f.vector_field(),
            query_vector,
            result_similarity,
            result_similarity,
            Some(filter),
        )?;

        // Does not fall back to exact search
        Assert::assert_true(searcher.count(query)? <= num_filtered);
        Ok(())
    })();
    reader.close()?;
    w.close()?;
    index_store.close()?;
    result
}

/// Test that the query times out correctly.
fn test_timeout<C: ExplicitVectorSimilarityCase>(
    f: &mut ExplicitVectorSimilarityFixture<C>,
) -> Result<()> {
    let vectors = get_random_vectors::<C>(f.num_docs, f.dim);
    let query_vector = C::get_random_vector(f.dim);

    with_index(f, &vectors, |reader| {
        let mut searcher = LuceneTestCase::new_searcher(Arc::clone(reader));

        // This query is cacheable, explicitly prevent it
        searcher.set_query_cache(None);

        let query: Arc<dyn Query> = Arc::new(CountingQuery::new(as_query(C::get_vector_query(
            f.vector_field(),
            query_vector.clone(),
            f32::NEG_INFINITY,
            f32::NEG_INFINITY,
            None,
        )?)));
        assert_equals(&f.num_docs, &searcher.count(Arc::clone(&query))?); // Expect some results without timeout

        searcher.set_timeout(Some(Arc::new(ConstantTimeout(true)))); // Immediately timeout
        assert_equals(&0, &searcher.count(Arc::clone(&query))?); // Expect no results with the timeout

        searcher.set_timeout(Some(Arc::new(CountingQueryTimeout::new(f.num_docs - 1)))); // Do not score all docs
        let count = searcher.count(Arc::clone(&query))?;
        Assert::assert_true_msg(
            &format!("0 < count={} < numDocs={}", count, f.num_docs),
            count > 0 && count < f.num_docs,
        ); // Expect partial results

        // Test timeout with filter
        let num_filtered = random().next_int_range(f.num_docs / 2, f.num_docs);
        let filter = IntField::new_set_query(f.id_field(), &get_filtered(f, num_filtered))?;
        let filtered_query: Arc<dyn Query> =
            Arc::new(CountingQuery::new(as_query(C::get_vector_query(
                f.vector_field(),
                query_vector.clone(),
                f32::NEG_INFINITY,
                f32::NEG_INFINITY,
                Some(filter),
            )?)));

        searcher.set_timeout(Some(Arc::new(ConstantTimeout(false)))); // Set a timeout which is never met
        assert_equals(&num_filtered, &searcher.count(Arc::clone(&filtered_query))?);

        searcher.set_timeout(Some(Arc::new(CountingQueryTimeout::new(num_filtered - 1)))); // Timeout before scoring all filtered docs
        let filtered_count = searcher.count(Arc::clone(&filtered_query))?;
        Assert::assert_true_msg(
            &format!(
                "0 < filteredCount={} < numFiltered={}",
                filtered_count, num_filtered
            ),
            filtered_count > 0 && filtered_count < num_filtered,
        ); // Expect partial results
        Ok(())
    })
}

fn get_similarity<C: ExplicitVectorSimilarityCase>(
    f: &ExplicitVectorSimilarityFixture<C>,
    vectors: &[C::V],
    query_vector: &C::V,
    target_visited: i32,
) -> f32 {
    Assert::assert_true(target_visited >= 0 && target_visited <= f.num_docs);
    if target_visited == 0 {
        return f32::INFINITY;
    }

    let mut scores = vec![0f32; f.num_docs as usize];
    for i in 0..f.num_docs as usize {
        scores[i] = C::compare(f, query_vector, &vectors[i]);
    }
    // `Arrays.sort(float[])`: `Float.compare` order.
    scores.sort_by(|a, b| a.total_cmp(b));

    scores[(f.num_docs - target_visited) as usize]
}

fn get_filtered<C: ExplicitVectorSimilarityCase>(
    f: &ExplicitVectorSimilarityFixture<C>,
    num_filtered: i32,
) -> Vec<i32> {
    let mut accepted: JavaHashSet<i32> = JavaHashSet::new();
    let mut i = 0;
    while i < num_filtered {
        let index = random().next_int_bound(f.num_docs);
        if !accepted.contains(&index) {
            accepted.add(index);
            i += 1;
        }
    }
    accepted.to_vec()
}

fn get_id<C: ExplicitVectorSimilarityCase>(
    f: &ExplicitVectorSimilarityFixture<C>,
    searcher: &IndexSearcher,
    doc: i32,
) -> Result<i32> {
    let document = searcher.stored_fields()?.document(doc)?;
    // `Objects.requireNonNull(...getField(idField)).numericValue().intValue()`
    let field = match document.get_field(f.id_field()) {
        Some(field) => field,
        None => {
            randomizedtesting::jdk::exception::Throwable::new("java.lang.NullPointerException", "")
                .throw()
        }
    };
    Ok(int_value(field.numeric_value()))
}

/// `V[] getRandomVectors(int numDocs, int dim)`.
pub fn get_random_vectors<C: ExplicitVectorSimilarityCase>(num_docs: i32, dim: i32) -> Vec<C::V> {
    (0..num_docs).map(|_| C::get_random_vector(dim)).collect()
}

/// `TestUtil.alwaysKnnVectorsFormat(new Lucene99HnswVectorsFormat(DEFAULT_MAX_CONN, DEFAULT_BEAM_WIDTH, 0))`.
fn hnsw_codec() -> Arc<dyn rucene::codecs::Codec> {
    TestUtil::always_knn_vectors_format(Arc::new(
        Lucene99HnswVectorsFormat::with_merge_exec_and_threshold(
            DEFAULT_MAX_CONN,
            DEFAULT_BEAM_WIDTH,
            DEFAULT_NUM_MERGE_WORKER,
            None,
            0,
        ),
    ))
}

/// `final Directory getIndexStore(V... vectors)`.
pub fn get_index_store<C: ExplicitVectorSimilarityCase>(
    f: &ExplicitVectorSimilarityFixture<C>,
    vectors: &[C::V],
) -> Result<rucene_test_framework::util::lucene_test_case::TestDirectory> {
    let dir = LuceneTestCase::new_directory();
    let iwc: IndexWriterConfig = LuceneTestCase::new_index_writer_config();
    iwc.set_codec(hnsw_codec())?;
    let writer = RandomIndexWriter::new_with_config(&*random(), dir.as_directory(), iwc)?;
    let result = (|| -> Result<()> {
        for i in 0..vectors.len() {
            let mut doc = Document::new();
            doc.add_shared(std::sync::Arc::from(C::get_vector_field(
                f.vector_field(),
                &vectors[i],
                f.function(),
            )?));
            doc.add(IntField::new(
                f.id_field().to_string(),
                i as i32,
                Store::YES,
            ));
            writer.add_document(&doc)?;
        }
        Ok(())
    })();
    writer.close()?;
    result?;
    Ok(dir)
}
