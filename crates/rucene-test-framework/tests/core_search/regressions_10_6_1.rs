//! Cases of the search changes of Lucene 10.6.1 that no Java test covers
//! (rmp #713, #732, #733, #762, #767, #770, #780): each states the Java
//! behaviour it fixes.

use std::any::Any;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::Arc;

use randomizedtesting::jdk::reflect::Class;
use randomizedtesting::junit::Assert;
use rucene::document::{
    Document, DoubleDocValuesField, DoublePoint, FieldValueSetters, FloatDocValuesField,
    FloatPoint, IntPoint, KeywordField, KnnByteVectorField, KnnFloatVectorField, LongPoint,
    NumericDocValuesField, SortedDocValuesField, Store, StringField,
};
use rucene::error::Result;
use rucene::index::directory_reader::{self, DirectoryReader};
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::index::merge_policy::NoMergePolicy;
use rucene::index::multi_reader::MultiReader;
use rucene::index::{IndexReader, LeafReaderContext, QueryTimeout, VectorSimilarityFunction};
use rucene::search::boolean_clause::Occur;
use rucene::search::bulk_scorer::BulkScorer;
use rucene::search::collection_terminated_exception::CollectionError;
use rucene::search::collector::{Collector, CollectorManager, LeafCollector};
use rucene::search::doc_and_score_query::DocAndScoreQuery;
use rucene::search::doc_id_set_iterator::{from_live_docs, DocIdSetIterator, NO_MORE_DOCS};
use rucene::search::field_comparator::SortValue;
use rucene::search::index_searcher::IndexSearcher;
use rucene::search::knn::{KnnCollectorManager, TopKnnCollectorManager};
use rucene::search::pruning::Pruning;
use rucene::search::query_visitor::QueryVisitor;
use rucene::search::scorable::Scorable;
use rucene::search::scorer::Scorer;
use rucene::search::scorer_supplier::ScorerSupplier;
use rucene::search::seeded_knn_vector_query::{SeededCollectorManager, SeededKnnVectorQuery};
use rucene::search::segment_cacheable::SegmentCacheable;
use rucene::search::similarities::Explanation;
use rucene::search::sort::{MissingValue, Sort, SortField, SortFieldType};
use rucene::search::top_field_collector_manager::TopFieldCollectorManager;
use rucene::search::total_hits::{TotalHits, TotalHitsRelation};
use rucene::search::wand_scorer::WANDScorer;
use rucene::search::weight::{DefaultScorerSupplier, Weight};
use rucene::search::{
    double_values_source, long_values_source, query_to_string, AbstractKnnVectorQueryImpl,
    BooleanQueryBuilder, KnnByteVectorQuery, KnnFloatVectorQuery, MatchAllDocsQuery, Query,
    ScoreDoc, ScoreMode, TopDocs,
};
use rucene::store::{ByteBuffersDirectory, Directory};
use rucene::util::{Bits, BytesRef};
use rucene_test_framework::search::query_utils::QueryUtils;
use rucene_test_framework::util::java_exceptions::expect_throws;
use rucene_test_framework::util::{LuceneTestCase, TestUtil};

use crate::core_search::base_knn_vector_query_test_case::{
    CountingQueryTimeout, NullCollectorManager, ISE,
};
use crate::core_search::support::{term, tq};
use crate::core_search::test_top_field_collector_early_termination::sorted_segment;
use crate::core_support::{assert_equals, assert_equals_msg, class, random, test};

/// The class of these cases; it has no Java counterpart.
pub fn class_def() -> Arc<Class> {
    class(
        "org.apache.lucene.search.TestRegressions10_6_1",
        vec![
            test(
                "testMultiReaderSortedSegmentLastTerminatesEarly",
                test_multi_reader_sorted_segment_last_terminates_early,
            ),
            test(
                "testDisableSkippingActsOnOneLeaf",
                test_disable_skipping_acts_on_one_leaf,
            ),
            test(
                "testIndexSortPrefixDisablesSkipping",
                test_index_sort_prefix_disables_skipping,
            ),
            test(
                "testStringSortSkippingKeepsTheTopHits",
                test_string_sort_skipping_keeps_the_top_hits,
            ),
            test("testMustNotReasons", test_must_not_reasons),
            test("testWandAdvanceShallow", test_wand_advance_shallow),
            test(
                "testNullKnnCollectorIsANullPointer",
                test_null_knn_collector_is_a_null_pointer,
            ),
            test("testSeedScorerErrors", test_seed_scorer_errors),
            test(
                "testCountingQueryTimeoutIsThreadSafe",
                test_counting_query_timeout_is_thread_safe,
            ),
            test(
                "testDocAndScoreQueryReader",
                test_doc_and_score_query_reader,
            ),
            test(
                "testDocAndScoreQueryEquality",
                test_doc_and_score_query_equality,
            ),
            test(
                "testContextIdentityOfReadersSharingACore",
                test_context_identity_of_readers_sharing_a_core,
            ),
            test(
                "testSetBytesValueReachesTheIndex",
                test_set_bytes_value_reaches_the_index,
            ),
            test(
                "testQueryUtilsFindsAnAdvanceFault",
                test_query_utils_finds_an_advance_fault,
            ),
        ],
    )
}

fn match_all() -> Arc<dyn Query> {
    Arc::new(MatchAllDocsQuery::instance())
}

fn dir() -> Arc<dyn Directory> {
    Arc::new(ByteBuffersDirectory::new())
}

/// Writes one segment per element of `segments`, with the default codec and
/// without merges.
fn write_segments(
    dir: &Arc<dyn Directory>,
    sort: Option<Sort>,
    segments: &[Vec<Document>],
) -> Result<Arc<dyn DirectoryReader>> {
    let config = IndexWriterConfig::new();
    config.set_merge_policy(Some(NoMergePolicy::instance()))?;
    if let Some(sort) = sort {
        config.set_index_sort(sort)?;
    }
    let w = IndexWriter::new(Arc::clone(dir), config)?;
    for segment in segments {
        for doc in segment {
            w.add_document(doc)?;
        }
        w.commit()?;
    }
    w.close()?;
    directory_reader::open(Arc::clone(dir))
}

fn as_reader(reader: &Arc<dyn DirectoryReader>) -> Arc<dyn IndexReader> {
    Arc::clone(reader) as Arc<dyn IndexReader>
}

fn sf(field: &str, t: SortFieldType) -> SortField {
    SortField::new(Some(field.to_string()), t).expect("a named field")
}

// ---------------------------------------------------------------------------
// #713: skipping and early termination are decided per leaf
// ---------------------------------------------------------------------------

/// The indexes of `testMultiReaderWithDifferentIndexSorts` in the opposite
/// order: the segment sorted the other way comes first and is collected
/// whole; the one whose index sort is the search sort then stops at its first
/// document, which cannot compete.
fn test_multi_reader_sorted_segment_last_terminates_early() -> Result<()> {
    let asc = Sort::new_fields(vec![sf("ndv", SortFieldType::Long)])?;
    let desc = Sort::new_fields(vec![SortField::new_reverse(
        Some("ndv".to_string()),
        SortFieldType::Long,
        true,
    )?])?;
    let dir_a = LuceneTestCase::new_directory();
    sorted_segment(&dir_a, &asc, &[50; 20])?;
    let dir_b = LuceneTestCase::new_directory();
    let mut values = [90; 21];
    values[20] = 1;
    sorted_segment(&dir_b, &desc, &values)?;

    let reader_a = directory_reader::open(dir_a.as_directory())?;
    let reader_b = directory_reader::open(dir_b.as_directory())?;
    let multi: Arc<dyn IndexReader> = Arc::new(MultiReader::new_closing(vec![
        as_reader(&reader_b),
        as_reader(&reader_a),
    ])?);
    let searcher = IndexSearcher::new(Arc::clone(&multi))?;
    assert_equals(&1, &searcher.get_slices()?.len());
    let manager = TopFieldCollectorManager::new(asc, 1, None, 1)?;
    let td = searcher.search_with_manager(match_all(), &manager)?;

    assert_equals(&1, &td.score_docs.len());
    Assert::assert_true(td.score_docs[0].fields == Some(vec![SortValue::Long(1)]));
    // The 21 documents of the first leaf, and one of the second.
    assert_equals(&22, &td.total_hits.value());
    assert_equals(
        &TotalHitsRelation::GREATER_THAN_OR_EQUAL_TO,
        &td.total_hits.relation(),
    );
    drop(searcher);
    multi.close()?;
    reader_a.close()?;
    reader_b.close()?;
    dir_a.close()?;
    dir_b.close()
}

/// `FieldComparator.disableSkipping()` became
/// `LeafFieldComparator.disableSkipping()`: it stops the skipping of its own
/// leaf only, for every comparator that skips. The comparators of the
/// double-values and long-values sources never skip, before or after.
fn test_disable_skipping_acts_on_one_leaf() -> Result<()> {
    let docs = |from: i32| -> Result<Vec<Document>> {
        (from..from + 300)
            .map(|i| {
                let mut d = Document::new();
                d.add(IntPoint::new("int", &[i])?);
                d.add(NumericDocValuesField::new("int", i64::from(i)));
                d.add(LongPoint::new("long", &[i64::from(i)])?);
                d.add(NumericDocValuesField::new("long", i64::from(i)));
                d.add(FloatPoint::new("float", &[i as f32])?);
                d.add(FloatDocValuesField::new("float", i as f32));
                d.add(DoublePoint::new("double", &[f64::from(i)])?);
                d.add(DoubleDocValuesField::new("double", f64::from(i)));
                d.add(NumericDocValuesField::indexed_field("skip", i64::from(i)));
                let value = format!("{i:05}");
                d.add(StringField::new("string", value.clone(), Store::NO)?);
                d.add(SortedDocValuesField::new(
                    "string",
                    BytesRef::from_char_sequence(&value),
                ));
                d.add(SortedDocValuesField::indexed_field(
                    "stringskip",
                    BytesRef::from_char_sequence(&value),
                ));
                Ok(d)
            })
            .collect()
    };
    let dir = dir();
    let reader = write_segments(&dir, None, &[docs(0)?, docs(300)?])?;
    let leaves = as_reader(&reader).leaves()?;
    assert_equals(&2, &leaves.len());

    let skipping = [
        sf("int", SortFieldType::Int),
        sf("skip", SortFieldType::Int),
        sf("long", SortFieldType::Long),
        sf("skip", SortFieldType::Long),
        sf("float", SortFieldType::Float),
        sf("double", SortFieldType::Double),
        sf("string", SortFieldType::String),
        sf("stringskip", SortFieldType::String),
    ];
    for field in &skipping {
        let mut comparator = field.get_comparator(1, Pruning::GREATER_THAN_OR_EQUAL_TO)?;
        for (first, second) in [(0, 1), (1, 0)] {
            let mut leaf = comparator.get_leaf_comparator(&leaves[first])?;
            assert_equals_msg(
                Some(&format!("{field} skips")),
                &true,
                &leaf.competitive_iterator()?.is_some(),
            );
            leaf.disable_skipping();
            assert_equals_msg(
                Some(&format!("{field} stops skipping on its leaf")),
                &true,
                &leaf.competitive_iterator()?.is_none(),
            );
            drop(leaf);
            let mut leaf = comparator.get_leaf_comparator(&leaves[second])?;
            assert_equals_msg(
                Some(&format!("{field} skips on the next leaf")),
                &true,
                &leaf.competitive_iterator()?.is_some(),
            );
        }
    }

    let sources = [
        double_values_source::get_sort_field(
            double_values_source::from_double_field("double"),
            false,
        )?,
        long_values_source::get_sort_field(long_values_source::from_long_field("long"), false)?,
    ];
    for field in &sources {
        let mut comparator = field.get_comparator(1, Pruning::GREATER_THAN_OR_EQUAL_TO)?;
        for context in &leaves {
            let mut leaf = comparator.get_leaf_comparator(context)?;
            Assert::assert_true(leaf.competitive_iterator()?.is_none());
            leaf.disable_skipping();
            Assert::assert_true(leaf.competitive_iterator()?.is_none());
        }
    }
    drop(leaves);
    reader.close()
}

/// `TopFieldCollector` disables the skipping of the leaf comparator when the
/// search sort is a prefix of the index sort of that segment, with one leaf
/// comparator and with several (`MultiLeafFieldComparator.disableSkipping`).
fn test_index_sort_prefix_disables_skipping() -> Result<()> {
    let docs = || -> Result<Vec<Document>> {
        (0..300)
            .map(|i| {
                let mut d = Document::new();
                for name in ["a", "b", "c"] {
                    d.add(IntPoint::new(name, &[i])?);
                    d.add(NumericDocValuesField::new(name, i64::from(i)));
                }
                Ok(d)
            })
            .collect()
    };
    let sort = |names: &[&str]| {
        Sort::new_fields(names.iter().map(|n| sf(n, SortFieldType::Int)).collect())
    };
    for sorted in [true, false] {
        let dir = dir();
        let index_sort = sorted.then(|| sort(&["a", "b", "c"])).transpose()?;
        let reader = write_segments(&dir, index_sort, &[docs()?])?;
        let leaves = as_reader(&reader).leaves()?;
        for names in [&["a"][..], &["a", "b"][..], &["b"][..], &["b", "a"][..]] {
            let manager = TopFieldCollectorManager::new(sort(names)?, 1, None, 1)?;
            let mut collector = manager.new_collector()?;
            let mut leaf = collector
                .get_leaf_collector(&leaves[0])
                .map_err(CollectionError::into_lucene_error)?;
            let skips = leaf.competitive_iterator()?.is_some();
            assert_equals_msg(
                Some(&format!("sorted index: {sorted}, search sort {names:?}")),
                &!(sorted && names[0] == "a"),
                &skips,
            );
        }
        drop(leaves);
        reader.close()?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// #762: a string sort skips missing values
// ---------------------------------------------------------------------------

/// The hits of a string sort are the same with skipping on and off, for both
/// directions and both positions of the missing values, with and without a
/// second sort field, over postings and over a doc values skipper, when the
/// field is absent, sparse or dense in a segment.
fn test_string_sort_skipping_keeps_the_top_hits() -> Result<()> {
    let mut skipped = 0;
    for _iter in 0..LuceneTestCase::at_least(4) {
        let cardinality = [1, 3, 50, 5000][random().next_int_bound(4) as usize];
        let segments: Vec<Vec<Document>> = (0..TestUtil::next_int(&*random(), 2, 5))
            .map(|segment| {
                // The first segments cover the three densities.
                let density = match segment {
                    0..=2 => segment,
                    _ => random().next_int_bound(3),
                };
                (0..TestUtil::next_int(&*random(), 500, 1500))
                    .map(|_| {
                        let mut d = Document::new();
                        let present = match density {
                            0 => false,
                            1 => random().next_int_bound(10) == 0,
                            _ => true,
                        };
                        if present {
                            let value = format!("{:05}", random().next_int_bound(cardinality));
                            let bytes = BytesRef::from_char_sequence(&value);
                            d.add(SortedDocValuesField::new("s", bytes.clone()));
                            d.add(StringField::new("s", value, Store::NO)?);
                            d.add(SortedDocValuesField::indexed_field("k", bytes));
                        }
                        d.add(NumericDocValuesField::new(
                            "n",
                            i64::from(random().next_int_bound(100)),
                        ));
                        Ok(d)
                    })
                    .collect::<Result<Vec<_>>>()
            })
            .collect::<Result<_>>()?;
        let dir = dir();
        let reader = write_segments(&dir, None, &segments)?;
        let searcher = IndexSearcher::new(as_reader(&reader))?;
        for field in ["s", "k"] {
            for reverse in [false, true] {
                for missing in [MissingValue::StringFirst, MissingValue::StringLast] {
                    for two_fields in [false, true] {
                        let num_hits = TestUtil::next_int(&*random(), 1, 30);
                        let run = |skipping: bool| {
                            let mut first = SortField::new_with_missing(
                                Some(field.to_string()),
                                SortFieldType::String,
                                reverse,
                                Some(missing),
                            )?;
                            first.set_optimize_sort_with_indexed_data(skipping);
                            let mut fields = vec![first];
                            if two_fields {
                                fields.push(sf("n", SortFieldType::Int));
                            }
                            let manager = TopFieldCollectorManager::new(
                                Sort::new_fields(fields)?,
                                num_hits,
                                None,
                                1,
                            )?;
                            searcher.search_with_manager(match_all(), &manager)
                        };
                        let (on, off) = (run(true)?, run(false)?);
                        let hits = |td: &rucene::search::TopFieldDocs| -> Vec<_> {
                            td.score_docs
                                .iter()
                                .map(|d| (d.score_doc.doc, d.fields.clone()))
                                .collect()
                        };
                        Assert::assert_true_msg(
                            &format!(
                                "{field} reverse={reverse} {missing:?} two fields={two_fields} \
                                 hits={num_hits} cardinality={cardinality}"
                            ),
                            hits(&on) == hits(&off),
                        );
                        if on.total_hits.value() < off.total_hits.value() {
                            skipped += 1;
                        }
                    }
                }
            }
        }
        drop(searcher);
        reader.close()?;
    }
    Assert::assert_true_msg("some sort must skip documents", skipped > 0);
    Ok(())
}

// ---------------------------------------------------------------------------
// #767: MUST and FILTER clauses that are also MUST_NOT
// ---------------------------------------------------------------------------

/// `BooleanQuery.rewrite` names the kind of the clause that is also excluded.
fn test_must_not_reasons() -> Result<()> {
    let dir = dir();
    let reader = write_segments(&dir, None, &[vec![Document::new()]])?;
    let searcher = IndexSearcher::new(as_reader(&reader))?;
    for (occur, reason) in [
        (Occur::FILTER, "FILTER clause also in MUST_NOT"),
        (Occur::MUST, "MUST clause also in MUST_NOT"),
    ] {
        let mut builder = BooleanQueryBuilder::new();
        builder.add(tq("foo", "bar"), occur)?;
        builder.add(tq("foo", "baz"), Occur::MUST)?;
        builder.add(tq("foo", "bar"), Occur::MUST_NOT)?;
        let rewritten = searcher.rewrite(Arc::new(builder.build()))?;
        assert_equals(
            format!("MatchNoDocsQuery(\"{reason}\")").as_str(),
            query_to_string(&*rewritten).as_str(),
        );
    }
    drop(searcher);
    reader.close()
}

// ---------------------------------------------------------------------------
// #770: WANDScorer.advanceShallow
// ---------------------------------------------------------------------------

/// A scorer over fixed documents whose score blocks span `block` documents.
struct FixedBlockScorer {
    docs: Vec<i32>,
    next: usize,
    block: i32,
}

impl FixedBlockScorer {
    fn boxed(docs: &[i32], block: i32) -> Box<dyn Scorer> {
        Box::new(FixedBlockScorer {
            docs: docs.to_vec(),
            next: 0,
            block,
        })
    }
}

impl DocIdSetIterator for FixedBlockScorer {
    fn doc_id(&self) -> i32 {
        match self.next {
            0 => -1,
            n => self.docs.get(n - 1).copied().unwrap_or(NO_MORE_DOCS),
        }
    }

    fn next_doc(&mut self) -> Result<i32> {
        self.next += 1;
        Ok(DocIdSetIterator::doc_id(self))
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        while self.next_doc()? < target {}
        Ok(DocIdSetIterator::doc_id(self))
    }

    fn cost(&self) -> i64 {
        self.docs.len() as i64
    }
}

impl Scorable for FixedBlockScorer {
    fn score(&mut self) -> Result<f32> {
        Ok(1.0)
    }
}

impl Scorer for FixedBlockScorer {
    fn doc_id(&self) -> i32 {
        DocIdSetIterator::doc_id(self)
    }

    fn iterator(&mut self) -> &mut dyn DocIdSetIterator {
        self
    }

    fn advance_shallow(&mut self, target: i32) -> Result<i32> {
        Ok(target / self.block * self.block + (self.block - 1))
    }

    fn get_max_score(&mut self, _up_to: i32) -> Result<f32> {
        Ok(1.0)
    }
}

/// The boundary `WANDScorer.advanceShallow` answers: the nearest block end of
/// the clauses at or before the target, bounded by the document before the
/// first one of every other clause; `NO_MORE_DOCS` once all are exhausted.
/// Lucene 10.5.0 answered `NO_MORE_DOCS` past the scorer's own block.
fn test_wand_advance_shallow() -> Result<()> {
    let mut wand = WANDScorer::new(
        vec![
            FixedBlockScorer::boxed(&[5, 100], 16),
            FixedBlockScorer::boxed(&[10, 50], 32),
        ],
        0,
        ScoreMode::TOP_SCORES,
        i64::MAX,
    )?;
    assert_equals(&5, &wand.iterator().next_doc()?);
    // Every clause is beyond the target: the first is on 5.
    assert_equals(&4, &wand.advance_shallow(3)?);
    // The first clause is on the target, and the second, on 10, is beyond it.
    assert_equals(&9, &wand.advance_shallow(5)?);
    assert_equals(&9, &wand.advance_shallow(7)?);
    // Both clauses are at or before the target: the nearest block end.
    assert_equals(&15, &wand.advance_shallow(10)?);
    assert_equals(&31, &wand.advance_shallow(16)?);
    assert_equals(&47, &wand.advance_shallow(33)?);
    assert_equals(&NO_MORE_DOCS, &wand.iterator().advance(101)?);
    assert_equals(&NO_MORE_DOCS, &wand.advance_shallow(101)?);
    Ok(())
}

// ---------------------------------------------------------------------------
// #733: absent collectors, seed errors and the shared timeout
// ---------------------------------------------------------------------------

/// One segment of `n` documents with the vector fields `f` and `b`.
fn vector_reader(dir: &Arc<dyn Directory>, n: i32) -> Result<Arc<dyn DirectoryReader>> {
    let docs = (0..n)
        .map(|i| {
            let mut d = Document::new();
            d.add(KnnFloatVectorField::new(
                "f",
                [i as f32, 1.0],
                VectorSimilarityFunction::EUCLIDEAN,
            )?);
            d.add(KnnByteVectorField::new(
                "b",
                [i as u8, 1],
                VectorSimilarityFunction::EUCLIDEAN,
            )?);
            d.add(StringField::new("id", i.to_string(), Store::NO)?);
            Ok(d)
        })
        .collect::<Result<Vec<_>>>()?;
    write_segments(dir, None, &[docs])
}

/// `KnnCollectorManager.newCollector` may answer `null`; the leaf search of a
/// kNN query dereferences it, so both kinds fail with a
/// `NullPointerException`.
fn test_null_knn_collector_is_a_null_pointer() -> Result<()> {
    let dir = dir();
    let reader = vector_reader(&dir, 5)?;
    let leaves = as_reader(&reader).leaves()?;
    let float: Arc<dyn AbstractKnnVectorQueryImpl> =
        Arc::new(KnnFloatVectorQuery::new("f", vec![1.0, 1.0], 3)?);
    let byte: Arc<dyn AbstractKnnVectorQueryImpl> =
        Arc::new(KnnByteVectorQuery::new("b", vec![1, 1], 3)?);
    for query in [float, byte] {
        expect_throws("java.lang.NullPointerException", || {
            query.approximate_search(
                &leaves[0],
                &mut from_live_docs(None, 5)?,
                i32::MAX,
                &NullCollectorManager,
            )
        });
    }
    drop(leaves);
    reader.close()
}

/// The weight of a seed query whose bulk scorer fails with `error`.
#[derive(Debug)]
struct FailingWeight {
    timeout: bool,
}

impl SegmentCacheable for FailingWeight {
    fn is_cacheable(&self, _ctx: &LeafReaderContext) -> bool {
        false
    }
}

impl Weight for FailingWeight {
    fn get_query(&self) -> Arc<dyn Query> {
        match_all()
    }

    fn explain(&self, _context: &LeafReaderContext, _doc: i32) -> Result<Explanation> {
        Ok(Explanation::no_match("no match".to_string(), Vec::new()))
    }

    fn scorer_supplier(
        &self,
        _context: &LeafReaderContext,
    ) -> Result<Option<Box<dyn ScorerSupplier>>> {
        Ok(None)
    }

    fn bulk_scorer(&self, _context: &LeafReaderContext) -> Result<Option<Box<dyn BulkScorer>>> {
        Ok(Some(Box::new(FailingBulkScorer {
            timeout: self.timeout,
        })))
    }
}

/// See [`FailingWeight`].
#[derive(Debug)]
struct FailingBulkScorer {
    timeout: bool,
}

impl BulkScorer for FailingBulkScorer {
    fn score(
        &mut self,
        _collector: &mut dyn LeafCollector,
        _accept_docs: Option<&dyn Bits>,
        _min: i32,
        _max: i32,
    ) -> std::result::Result<i32, CollectionError> {
        Err(if self.timeout {
            CollectionError::TimeExceeded
        } else {
            CollectionError::CollectionTerminated
        })
    }

    fn cost(&self) -> i64 {
        1
    }
}

/// `SeededCollectorManager.newCollector` catches
/// `CollectionTerminatedException` from the seed scorer and nothing else: a
/// `TimeExceededException` leaves it.
fn test_seed_scorer_errors() -> Result<()> {
    let dir = dir();
    let reader = vector_reader(&dir, 5)?;
    let searcher = IndexSearcher::new(as_reader(&reader))?;
    let knn: Arc<dyn AbstractKnnVectorQueryImpl> =
        Arc::new(KnnFloatVectorQuery::new("f", vec![1.0, 1.0], 3)?);
    let inner = TopKnnCollectorManager::new(3, &searcher);
    let new_collector = |timeout: bool| {
        let query = SeededKnnVectorQuery::from_query(
            Arc::clone(&knn),
            match_all(),
            Some(Arc::new(FailingWeight { timeout })),
        )?;
        SeededCollectorManager::new(&query, &inner)
            .new_collector(i32::MAX, None, &searcher.get_leaf_contexts()[0])
            .map(|collector| collector.is_some())
    };
    Assert::assert_true(new_collector(false)?);
    expect_throws(
        "org.apache.lucene.search.TimeLimitingBulkScorer$TimeExceededException",
        || new_collector(true),
    );
    drop(searcher);
    reader.close()
}

/// `CountingQueryTimeout` answers `false` exactly `count` times, whatever the
/// number of threads that share it.
fn test_counting_query_timeout_is_thread_safe() -> Result<()> {
    const COUNT: i32 = 10_000;
    let timeout = CountingQueryTimeout::new(COUNT);
    let continued = AtomicI32::new(0);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                for _ in 0..COUNT {
                    if !timeout.should_exit() {
                        continued.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });
        }
    });
    assert_equals(&COUNT, &continued.load(Ordering::Relaxed));
    Assert::assert_true(timeout.should_exit());
    Ok(())
}

// ---------------------------------------------------------------------------
// #732: DocAndScoreQuery and the identity of a reader context
// ---------------------------------------------------------------------------

/// A `DocAndScoreQuery` is bound to its reader, not to the searcher that
/// built it: it outlives that searcher and is refused by any other reader.
fn test_doc_and_score_query_reader() -> Result<()> {
    let dir = dir();
    let reader = vector_reader(&dir, 5)?;
    let other = directory_reader::open(Arc::clone(&dir))?;
    let knn = || -> Result<Arc<dyn Query>> {
        Ok(Arc::new(KnnFloatVectorQuery::new("f", vec![1.0, 1.0], 3)?))
    };
    let first = IndexSearcher::new(as_reader(&reader))?;
    let rewritten = first.rewrite(knn()?)?;
    Assert::assert_true(rewritten.as_any().is::<DocAndScoreQuery>());
    drop(first);

    let second = IndexSearcher::new(as_reader(&reader))?;
    assert_equals(
        &3,
        &second.search(Arc::clone(&rewritten), 5)?.score_docs.len(),
    );
    // Another rewrite on the same reader gives an equal query.
    Assert::assert_true(rewritten.query_eq(&*second.rewrite(knn()?)?));
    let foreign = IndexSearcher::new(as_reader(&other))?;
    let e = expect_throws(ISE, || foreign.search(Arc::clone(&rewritten), 5));
    assert_equals(
        &Some("This DocAndScore query was created by a different reader"),
        &e.message(),
    );
    Assert::assert_false(rewritten.query_eq(&*foreign.rewrite(knn()?)?));
    drop((second, foreign));
    reader.close()?;
    other.close()
}

/// `DocAndScoreQuery.equals` compares the scores with `Arrays.equals(float[],
/// float[])` — every `NaN` equal, `0.0` and `-0.0` different — and leaves the
/// `NoMatchExplainer` out, as `hashCode` does.
fn test_doc_and_score_query_equality() -> Result<()> {
    let query = |score: f32| DocAndScoreQuery::new(vec![1], vec![score], 1.0, vec![0, 1], 1, 7);
    let nans = [f32::from_bits(0x7fc0_0001), f32::from_bits(0xffc0_0002)];
    Assert::assert_true(query(nans[0]).query_eq(&query(nans[1])));
    assert_equals(&query(nans[0]).query_hash(), &query(nans[1]).query_hash());
    Assert::assert_false(query(0.0).query_eq(&query(-0.0)));
    Assert::assert_true(query(0.5).query_eq(&query(0.5)));

    // One built by a kNN query, with its explainer, and one built without.
    let dir = dir();
    let reader = vector_reader(&dir, 5)?;
    let searcher = IndexSearcher::new(as_reader(&reader))?;
    let explained =
        searcher.rewrite(Arc::new(KnnFloatVectorQuery::new("f", vec![1.0, 1.0], 1)?))?;
    let plain = DocAndScoreQuery::create_doc_and_score_query(
        &as_reader(&reader),
        TopDocs {
            total_hits: TotalHits::new(1, TotalHitsRelation::EQUAL_TO)?,
            score_docs: vec![ScoreDoc::new(1, 1.0)],
        },
    )?;
    Assert::assert_true(explained.query_eq(&*plain));
    assert_equals(&explained.query_hash(), &plain.query_hash());
    // Without an explainer, a miss is explained by the generic text.
    assert_equals(
        "Not in top 1 doc(s)",
        searcher.explain(plain, 0)?.description(),
    );
    drop(searcher);
    reader.close()
}

/// `IndexReaderContext.id()` belongs to the reader: it is the same each time
/// the context is asked for, and two readers that share a segment core have
/// two.
fn test_context_identity_of_readers_sharing_a_core() -> Result<()> {
    let dir = dir();
    let before = vector_reader(&dir, 5)?;
    let config = IndexWriterConfig::new();
    config.set_merge_policy(Some(NoMergePolicy::instance()))?;
    let w = IndexWriter::new(Arc::clone(&dir), config)?;
    w.delete_documents_by_terms(vec![term("id", "0")])?;
    w.close()?;
    let after = directory_reader::open_if_changed(Arc::clone(&before))?.expect("a new reader");

    let segment = |reader: &Arc<dyn DirectoryReader>| -> Result<Arc<dyn IndexReader>> {
        Ok(as_reader(reader).leaves()?[0]
            .leaf_reader()
            .as_index_reader())
    };
    let id = |reader: &Arc<dyn IndexReader>| -> Result<usize> {
        Ok(Arc::clone(reader).get_context()?.id())
    };
    let readers = [
        as_reader(&before),
        as_reader(&after),
        segment(&before)?,
        segment(&after)?,
    ];
    let ids = readers.iter().map(id).collect::<Result<Vec<_>>>()?;
    let again = readers.iter().map(id).collect::<Result<Vec<_>>>()?;
    assert_equals(&ids, &again);
    let distinct: std::collections::HashSet<usize> = ids.iter().copied().collect();
    assert_equals(&readers.len(), &distinct.len());
    drop(readers);
    after.close()?;
    before.close()
}

/// `StringField` and `KeywordField` keep one binary value: `setBytesValue`
/// changes what is indexed, stored and written to the doc values.
fn test_set_bytes_value_reaches_the_index() -> Result<()> {
    let bytes = BytesRef::from_char_sequence;
    let string = StringField::new_with_bytes("string", bytes("old"), Store::YES)?;
    let keyword = KeywordField::new_with_bytes("keyword", bytes("old"), Store::YES)?;
    string.set_bytes_value(bytes("new"))?;
    keyword.set_bytes_value(bytes("new"))?;
    let mut d = Document::new();
    d.add(string);
    d.add(keyword);
    let dir = dir();
    let reader = write_segments(&dir, None, &[vec![d]])?;
    let searcher = IndexSearcher::new(as_reader(&reader))?;
    for field in ["string", "keyword"] {
        assert_equals(&1, &searcher.count(tq(field, "new"))?);
        assert_equals(&0, &searcher.count(tq(field, "old"))?);
        let stored = searcher.stored_fields()?.document(0)?;
        assert_equals(&Some(bytes("new")), &stored.get_binary_value(field));
    }
    let leaf = as_reader(&reader).leaves()?[0].leaf_reader();
    let mut values = leaf
        .get_sorted_set_doc_values("keyword")?
        .expect("KeywordField has doc values");
    assert_equals(&bytes("new"), &values.lookup_ord(0)?.clone());
    drop(searcher);
    reader.close()
}

// ---------------------------------------------------------------------------
// #780: the checks of QueryUtils
// ---------------------------------------------------------------------------

/// What `advance` of [`FaultyQuery`]'s scorer does wrong.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
    /// Nothing.
    None,
    /// It misses the documents on 3 modulo 5.
    SkipsAMatch,
    /// The document it lands on scores 2 instead of 1.
    ChangesTheScore,
}

/// A query that matches every document with a score of 1 when it is iterated
/// with `nextDoc`, and has `Fault` in `advance`.
#[derive(Debug, Clone)]
struct FaultyQuery(Fault);

impl Query for FaultyQuery {
    fn to_query_string(&self, _field: &str) -> String {
        format!("FaultyQuery({:?})", self.0)
    }

    fn visit(&self, visitor: &mut dyn QueryVisitor) {
        visitor.visit_leaf(self);
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn create_weight(
        &self,
        _searcher: &IndexSearcher,
        _score_mode: ScoreMode,
        _boost: f32,
    ) -> Result<Arc<dyn Weight>> {
        Ok(Arc::new(FaultyWeight(self.clone())))
    }

    fn query_eq(&self, other: &dyn Query) -> bool {
        other
            .as_any()
            .downcast_ref::<FaultyQuery>()
            .is_some_and(|other| self.0 == other.0)
    }

    fn query_hash(&self) -> i32 {
        self.class_hash()
    }
}

/// The weight of [`FaultyQuery`].
#[derive(Debug)]
struct FaultyWeight(FaultyQuery);

impl SegmentCacheable for FaultyWeight {
    fn is_cacheable(&self, _ctx: &LeafReaderContext) -> bool {
        false
    }
}

impl Weight for FaultyWeight {
    fn get_query(&self) -> Arc<dyn Query> {
        Arc::new(self.0.clone())
    }

    fn explain(&self, _context: &LeafReaderContext, _doc: i32) -> Result<Explanation> {
        Ok(Explanation::no_match(
            "not explained".to_string(),
            Vec::new(),
        ))
    }

    fn scorer_supplier(
        &self,
        context: &LeafReaderContext,
    ) -> Result<Option<Box<dyn ScorerSupplier>>> {
        Ok(Some(Box::new(DefaultScorerSupplier::new(Box::new(
            FaultyScorer {
                fault: self.0 .0,
                doc: -1,
                max_doc: context.leaf_reader().max_doc(),
                advanced: false,
            },
        )))))
    }
}

/// The scorer of [`FaultyQuery`].
struct FaultyScorer {
    fault: Fault,
    doc: i32,
    max_doc: i32,
    advanced: bool,
}

impl FaultyScorer {
    fn land(&mut self, target: i32) -> i32 {
        self.doc = if target < self.max_doc {
            target
        } else {
            NO_MORE_DOCS
        };
        self.doc
    }
}

impl DocIdSetIterator for FaultyScorer {
    fn doc_id(&self) -> i32 {
        self.doc
    }

    fn next_doc(&mut self) -> Result<i32> {
        self.advanced = false;
        Ok(self.land(self.doc + 1))
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        self.advanced = true;
        let skips = self.fault == Fault::SkipsAMatch && target % 5 == 3;
        Ok(self.land(target.saturating_add(i32::from(skips))))
    }

    fn cost(&self) -> i64 {
        i64::from(self.max_doc)
    }
}

impl Scorable for FaultyScorer {
    fn score(&mut self) -> Result<f32> {
        Ok(if self.fault == Fault::ChangesTheScore && self.advanced {
            2.0
        } else {
            1.0
        })
    }
}

impl Scorer for FaultyScorer {
    fn doc_id(&self) -> i32 {
        self.doc
    }

    fn iterator(&mut self) -> &mut dyn DocIdSetIterator {
        self
    }

    fn get_max_score(&mut self, _up_to: i32) -> Result<f32> {
        Ok(f32::INFINITY)
    }
}

/// `QueryUtils.checkSkipTo` and `checkFirstSkipTo`, whose bodies changed in
/// 10.6.1, still fail on a scorer whose `advance` skips a match, and on one
/// whose score differs after `advance`.
fn test_query_utils_finds_an_advance_fault() -> Result<()> {
    const ASSERTION_ERROR: &str = "java.lang.AssertionError";
    let dir = dir();
    let docs = || (0..60).map(|_| Document::new()).collect::<Vec<_>>();
    let reader = write_segments(&dir, None, &[docs(), docs()])?;
    let searcher = IndexSearcher::new(as_reader(&reader))?;
    let query = |fault| Arc::new(FaultyQuery(fault)) as Arc<dyn Query>;

    QueryUtils::check_skip_to(&query(Fault::None), &searcher)?;
    QueryUtils::check_first_skip_to(&query(Fault::None), &searcher)?;
    for fault in [Fault::SkipsAMatch, Fault::ChangesTheScore] {
        expect_throws(ASSERTION_ERROR, || {
            QueryUtils::check_skip_to(&query(fault), &searcher)
        });
        expect_throws(ASSERTION_ERROR, || {
            QueryUtils::check_first_skip_to(&query(fault), &searcher)
        });
    }
    drop(searcher);
    reader.close()
}
