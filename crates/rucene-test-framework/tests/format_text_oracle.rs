//! The text of the reader of `PerFieldPostingsFormat` and of every
//! `KnnVectorsFormat` of the workspace, against Lucene 10.6.1.
//!
//! `FormatTextOracle` (`crates/randomizedtesting/tests/fixtures/oracle/`)
//! records `toString()` of the same objects as `format_text.tsv`, once per
//! vectorization provider of the JVM, because a vectors format names the
//! `FlatVectorsScorer` the provider answers. The rows compared are those of
//! the provider whose scorer this build answers.

mod oracle_support;

use std::sync::Arc;

use oracle_support::{mask, rows};
use rucene::codecs::hnsw::FlatVectorScorerUtil;
use rucene::codecs::lucene104::scalar_quantized_vectors::{
    Lucene104HnswScalarQuantizedVectorsFormat, Lucene104ScalarQuantizedVectorsFormat,
};
use rucene::codecs::lucene99::{Lucene99FlatVectorsFormat, Lucene99HnswVectorsFormat};
use rucene::codecs::postings::postings_for_name;
use rucene::codecs::{EmptyKnnVectorsFormat, KnnVectorsFormat};
use rucene::document::{Document, StringField};
use rucene::index::directory_reader;
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::store::{ByteBuffersDirectory, Directory};
use rucene::util::quantization::ScalarEncoding;
use rucene_codecs::bitvectors::HnswBitVectorsFormat;
use rucene_codecs::simpletext::SimpleTextKnnVectorsFormat;
use rucene_test_framework::codecs::asserting::{AssertingCodec, AssertingKnnVectorsFormat};

/// The text of the postings reader of one segment and of its merge instance:
/// three fields, one in format `Direct` and two in format `Lucene104`.
fn postings_texts() -> [String; 2] {
    let loader = rucene_test_framework::class_loader();
    rucene::codecs::reload_codecs(loader).unwrap();
    rucene::codecs::postings::reload_postings_formats(loader).unwrap();
    rucene::codecs::knn_vectors::reload_knn_vectors_format(loader).unwrap();
    rucene::codecs::doc_values::reload_doc_values_formats(loader).unwrap();

    let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
    let config = IndexWriterConfig::new();
    config
        .set_codec(Arc::new(AssertingCodec::with_formats_for_field(
            Some(Arc::new(|field: &str| {
                let name = if field == "direct" {
                    "Direct"
                } else {
                    "Lucene104"
                };
                postings_for_name(name).expect("a registered postings format")
            })),
            None,
            None,
        )))
        .unwrap();
    let writer = IndexWriter::new(Arc::clone(&dir), config).unwrap();
    let mut doc = Document::new();
    for (field, value) in [("direct", "a"), ("first", "b"), ("second", "c")] {
        doc.add(StringField::new(field, value.to_string(), rucene::document::Store::NO).unwrap());
    }
    writer.add_document(&doc).unwrap();
    writer.close().unwrap();

    let reader = directory_reader::open(dir).unwrap();
    let leaves = Arc::clone(&reader).leaves().unwrap();
    let leaf = leaves[0].leaf_reader();
    let segment = leaf.as_segment_reader().expect("a SegmentReader");
    let postings = segment.get_postings_reader().unwrap().unwrap();
    [
        postings.to_java_string(),
        postings.get_merge_instance().unwrap().to_java_string(),
    ]
}

#[test]
fn the_texts_are_those_of_lucene() {
    let scorer = FlatVectorScorerUtil::get_lucene99_flat_vectors_scorer();
    let [postings, postings_merge] = postings_texts();
    let format = |format: &dyn KnnVectorsFormat| format.to_java_string();
    let actual = [
        ("scorer", scorer.to_string()),
        ("postings", postings),
        ("postings_merge", postings_merge),
        ("empty", format(&EmptyKnnVectorsFormat::new("EMPTY"))),
        (
            "flat",
            format(&Lucene99FlatVectorsFormat::with_shared_scorer(Arc::clone(
                &scorer,
            ))),
        ),
        ("hnsw", format(&Lucene99HnswVectorsFormat::new())),
        (
            "hnsw_params",
            format(&Lucene99HnswVectorsFormat::with_max_conn_beam_width_threshold(20, 50, 7)),
        ),
        (
            "quantized",
            format(&Lucene104ScalarQuantizedVectorsFormat::new()),
        ),
        (
            "quantized_nibble",
            format(&Lucene104ScalarQuantizedVectorsFormat::with_encoding(
                ScalarEncoding::PackedNibble,
            )),
        ),
        (
            "quantized_hnsw",
            format(&Lucene104HnswScalarQuantizedVectorsFormat::new()),
        ),
        (
            "quantized_hnsw_params",
            format(
                &Lucene104HnswScalarQuantizedVectorsFormat::with_merge_exec(
                    ScalarEncoding::SingleBitQueryNibble,
                    20,
                    50,
                    1,
                    None,
                    7,
                )
                .unwrap(),
            ),
        ),
        ("bits", format(&HnswBitVectorsFormat::new())),
        (
            "bits_params",
            format(&HnswBitVectorsFormat::with_params(20, 50).unwrap()),
        ),
        ("simpletext", format(&SimpleTextKnnVectorsFormat::new())),
        ("asserting", format(&AssertingKnnVectorsFormat::new())),
    ];

    let recorded = rows("format_text.tsv");
    let provider = recorded
        .iter()
        .find(|row| row[1] == "scorer" && row[2] == actual[0].1)
        .map(|row| row[0].clone())
        .expect("a provider with the scorer of this build");
    let expected: Vec<(&str, &str)> = recorded
        .iter()
        .filter(|row| row[0] == provider)
        .map(|row| (row[1].as_str(), row[2].as_str()))
        .collect();
    let masked: Vec<(&str, String)> = actual
        .iter()
        .map(|(label, text)| (*label, mask(text, "\0", None)))
        .collect();
    let actual: Vec<(&str, &str)> = masked
        .iter()
        .map(|(label, text)| (*label, text.as_str()))
        .collect();
    assert_eq!(actual, expected);
}
