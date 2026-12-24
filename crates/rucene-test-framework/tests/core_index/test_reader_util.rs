//! Port of `lucene/core/src/test/org/apache/lucene/index/TestReaderUtil.java`.

use std::sync::Arc;

use randomizedtesting::jdk::reflect::Class;
use randomizedtesting::junit::Assert;
use rucene::document::Document;
use rucene::error::Result;
use rucene::index::directory_reader;
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::index::merge_policy::NoMergePolicy;
use rucene::index::multi_reader::reader_util;
use rucene::index::IndexReader;
use rucene::util::IOUtils;
use rucene_test_framework::util::LuceneTestCase;

use crate::core_support::{assert_array_equals, assert_equals, class, random, test, JavaHashSet};

/// `TestReaderUtil`.
pub fn class_def() -> Arc<Class> {
    class(
        "org.apache.lucene.index.TestReaderUtil",
        vec![
            test("testEmpty", test_empty),
            test(
                "testTracksOriginalPositions",
                test_tracks_original_positions,
            ),
            test(
                "testSkipsSegmentsWithNoHits",
                test_skips_segments_with_no_hits,
            ),
            test("testDoesNotMutateInput", test_does_not_mutate_input),
            test("testRandomized", test_randomized),
        ],
    )
}

/// The case of this port that Java's class does not cover.
pub fn port_class_def() -> Arc<Class> {
    class(
        "org.apache.lucene.index.TestReaderUtilPort",
        vec![test("testDuplicateDocIds", test_duplicate_doc_ids)],
    )
}

/// `new IndexWriterConfig().setMergePolicy(NoMergePolicy.INSTANCE)`.
fn no_merge_iwc() -> Result<IndexWriterConfig> {
    let iwc = IndexWriterConfig::new();
    iwc.set_merge_policy(Some(NoMergePolicy::instance()))?;
    Ok(iwc)
}

/// `try (Directory dir = newDirectory(); IndexWriter writer = new
/// IndexWriter(dir, iwc)) { body; try (DirectoryReader reader =
/// DirectoryReader.open(writer)) { check } }`: the resources close in reverse
/// order, the first failure winning.
fn with_index(
    iwc: IndexWriterConfig,
    body: impl FnOnce(&IndexWriter) -> Result<()>,
    check: impl FnOnce(&Arc<dyn IndexReader>) -> Result<()>,
) -> Result<()> {
    let dir = LuceneTestCase::new_directory();
    let result = (|| -> Result<()> {
        let writer = IndexWriter::new(dir.as_directory(), iwc)?;
        let result = (|| -> Result<()> {
            body(&writer)?;
            let reader: Arc<dyn IndexReader> = directory_reader::open_with_writer(&*writer)?;
            let result = check(&reader);
            let closed = reader.close();
            result.and(closed)
        })();
        let closed = writer.close();
        result.and(closed)
    })();
    let closed = IOUtils::close([IOUtils::closeable(|| dir.close())]);
    result.and(closed)
}

/// Adds `count` empty documents.
fn add_docs(writer: &IndexWriter, count: i32) -> Result<()> {
    for _i in 0..count {
        writer.add_document(&Document::new())?;
    }
    Ok(())
}

/// Port of `TestReaderUtil.testEmpty`.
fn test_empty() -> Result<()> {
    with_index(
        IndexWriterConfig::new(),
        |writer| add_docs(writer, 2),
        |reader| {
            let leaves = Arc::clone(reader).leaves()?;
            let partitioned = reader_util::partition_by_leaf(&[], &leaves);
            assert_equals(&leaves.len(), &partitioned.doc_ids_by_leaf.len());
            assert_equals(&leaves.len(), &partitioned.ordinals_by_leaf.len());
            for i in 0..leaves.len() {
                assert_equals(&0, &partitioned.doc_ids_by_leaf[i].len());
                assert_equals(&0, &partitioned.ordinals_by_leaf[i].len());
            }
            Ok(())
        },
    )
}

/// Worked two-segment example with deliberately unsorted input: verifies
/// per-leaf doc IDs are sorted, ordinals point back into the original input
/// array, and the round-trip invariant holds.
///
/// Port of `TestReaderUtil.testTracksOriginalPositions`.
fn test_tracks_original_positions() -> Result<()> {
    with_index(
        no_merge_iwc()?,
        |writer| {
            add_docs(writer, 10)?;
            writer.commit()?;
            add_docs(writer, 10)?;
            writer.commit()?;
            Ok(())
        },
        |reader| {
            let leaves = Arc::clone(reader).leaves()?;
            assert_equals(&2, &leaves.len());

            // Input order is intentionally not docId-sorted; we want to verify ordinals point back
            // into this array (and that the per-leaf doc IDs come out sorted).
            let doc_ids = [18, 2, 10, 9];
            let partitioned = reader_util::partition_by_leaf(&doc_ids, &leaves);

            // Leaf 0 holds docs 0-9: {2 (ord 1), 9 (ord 3)}
            assert_array_equals(&[2, 9], &partitioned.doc_ids_by_leaf[0]);
            assert_array_equals(&[1, 3], &partitioned.ordinals_by_leaf[0]);

            // Leaf 1 holds docs 10-19: {10 (ord 2), 18 (ord 0)}
            assert_array_equals(&[10, 18], &partitioned.doc_ids_by_leaf[1]);
            assert_array_equals(&[2, 0], &partitioned.ordinals_by_leaf[1]);

            // Round-trip: docIdsByLeaf[k][i] == globalDocIds[ordinalsByLeaf[k][i]]
            for k in 0..leaves.len() {
                let leaf_docs = &partitioned.doc_ids_by_leaf[k];
                let leaf_ords = &partitioned.ordinals_by_leaf[k];
                assert_equals(&leaf_docs.len(), &leaf_ords.len());
                for i in 0..leaf_docs.len() {
                    assert_equals(&doc_ids[leaf_ords[i] as usize], &leaf_docs[i]);
                }
            }
            Ok(())
        },
    )
}

/// Leaves with no hits (including an empty middle leaf and trailing empty
/// leaves) come back empty.
///
/// Port of `TestReaderUtil.testSkipsSegmentsWithNoHits`.
fn test_skips_segments_with_no_hits() -> Result<()> {
    with_index(
        no_merge_iwc()?,
        |writer| {
            // Create 4 segments (docs 0-9, 10-19, 20-29, 30-39).
            for _seg in 0..4 {
                add_docs(writer, 10)?;
                writer.commit()?;
            }
            Ok(())
        },
        |reader| {
            let leaves = Arc::clone(reader).leaves()?;
            assert_equals(&4, &leaves.len());

            // Hits only in the first and third segments: empty middle leaf (1) and trailing empty
            // leaf (3). Input unsorted to also exercise sorting/ordinals.
            let partitioned = reader_util::partition_by_leaf(&[25, 3], &leaves);

            assert_equals(&4, &partitioned.doc_ids_by_leaf.len());
            assert_equals(&4, &partitioned.ordinals_by_leaf.len());

            assert_array_equals(&[3], &partitioned.doc_ids_by_leaf[0]);
            assert_array_equals(&[1], &partitioned.ordinals_by_leaf[0]); // 3 was input index 1
            assert_equals(&0, &partitioned.doc_ids_by_leaf[1].len()); // empty middle leaf
            assert_equals(&0, &partitioned.ordinals_by_leaf[1].len());
            assert_array_equals(&[25], &partitioned.doc_ids_by_leaf[2]);
            assert_array_equals(&[0], &partitioned.ordinals_by_leaf[2]); // 25 was input index 0
            assert_equals(&0, &partitioned.doc_ids_by_leaf[3].len()); // trailing empty leaf
            assert_equals(&0, &partitioned.ordinals_by_leaf[3].len());
            Ok(())
        },
    )
}

/// Port of `TestReaderUtil.testDoesNotMutateInput`.
fn test_does_not_mutate_input() -> Result<()> {
    with_index(
        IndexWriterConfig::new(),
        |writer| add_docs(writer, 10),
        |reader| {
            let leaves = Arc::clone(reader).leaves()?;
            let doc_ids = [9, 3, 0, 5];
            let copy = doc_ids;
            reader_util::partition_by_leaf(&doc_ids, &leaves);
            assert_array_equals(&copy, &doc_ids);
            Ok(())
        },
    )
}

/// The same doc ID given several times keeps one entry per occurrence, in
/// input order: Java sorts the packed `(docId, ordinal)` pairs.
fn test_duplicate_doc_ids() -> Result<()> {
    with_index(
        no_merge_iwc()?,
        |writer| {
            for _seg in 0..2 {
                add_docs(writer, 10)?;
                writer.commit()?;
            }
            Ok(())
        },
        |reader| {
            let leaves = Arc::clone(reader).leaves()?;
            assert_equals(&2, &leaves.len());
            let partitioned = reader_util::partition_by_leaf(&[12, 4, 12, 9, 4, 4], &leaves);
            assert_array_equals(&[4, 4, 4, 9], &partitioned.doc_ids_by_leaf[0]);
            assert_array_equals(&[1, 4, 5, 3], &partitioned.ordinals_by_leaf[0]);
            assert_array_equals(&[12, 12], &partitioned.doc_ids_by_leaf[1]);
            assert_array_equals(&[0, 2], &partitioned.ordinals_by_leaf[1]);
            Ok(())
        },
    )
}

/// Port of `TestReaderUtil.testRandomized`.
fn test_randomized() -> Result<()> {
    for _iter in 0..100 {
        let num_segments = random().next_int_bound(10) + 1;
        let mut total_docs = 0;
        let mut docs_per_segment = vec![0i32; num_segments as usize];
        for i in 0..num_segments as usize {
            docs_per_segment[i] = random().next_int_bound(100) + 1;
            total_docs += docs_per_segment[i];
        }

        with_index(
            no_merge_iwc()?,
            |writer| {
                for seg in 0..num_segments as usize {
                    for _i in 0..docs_per_segment[seg] {
                        writer.add_document(&Document::new())?;
                    }
                    writer.commit()?;
                }
                Ok(())
            },
            |reader| {
                let leaves = Arc::clone(reader).leaves()?;
                assert_equals(&(num_segments as usize), &leaves.len());

                // Generate random hits (0 to totalDocs inclusive - covers empty and all-match)
                let num_hits = random().next_int_bound(total_docs + 1) as usize;
                let mut hit_set: JavaHashSet<i32> = JavaHashSet::new();
                while hit_set.size() < num_hits {
                    hit_set.add(random().next_int_bound(total_docs));
                }
                let doc_ids: Vec<i32> = hit_set.iter().copied().collect();

                let partitioned = reader_util::partition_by_leaf(&doc_ids, &leaves);
                let result = &partitioned.doc_ids_by_leaf;
                let ordinals = &partitioned.ordinals_by_leaf;

                // Verify: result length matches leaves
                assert_equals(&(num_segments as usize), &result.len());
                assert_equals(&(num_segments as usize), &ordinals.len());

                // Verify: total hits preserved
                let total_result_docs: usize = result.iter().map(Vec::len).sum();
                assert_equals(&doc_ids.len(), &total_result_docs);

                // Verify: each doc in correct leaf and sorted
                for leaf_idx in 0..result.len() {
                    let leaf_docs = &result[leaf_idx];
                    let leaf_ords = &ordinals[leaf_idx];
                    assert_equals(&leaf_docs.len(), &leaf_ords.len());
                    let leaf = &leaves[leaf_idx];
                    let doc_base = leaf.doc_base();
                    let max_doc = leaf.leaf_reader().max_doc();
                    for i in 0..leaf_docs.len() {
                        let doc_id = leaf_docs[i];
                        Assert::assert_true(doc_id >= doc_base && doc_id < doc_base + max_doc);
                        if i > 0 {
                            Assert::assert_true(leaf_docs[i] > leaf_docs[i - 1]);
                        }
                        // ordinal points back to the original input
                        assert_equals(&doc_ids[leaf_ords[i] as usize], &doc_id);
                    }
                }
                Ok(())
            },
        )?;
    }
    Ok(())
}
