//! A document whose field fails when it is finished
//! (`IndexingChain.processDocument` and the columnar batch method,
//! `IndexingChain.java`, 10.6.1): the stored fields and the term vectors of
//! the documents around it stay whole.

use std::sync::Arc;

use randomizedtesting::jdk::reflect::Class;
use randomizedtesting::junit::Assert;
use rucene::document::{Document, Field, FieldType, Store, StoredValueType, StringField};
use rucene::error::Result;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::index::indexing_chain::FieldInvertState;
use rucene::index::merge_policy::NoMergePolicy;
use rucene::index::IndexOptions;
use rucene::search::similarities::{
    BM25Similarity, CollectionStatistics, SimScorer, Similarity, TermStatistics,
};
use rucene_test_framework::util::java_exceptions::expect_throws;
use rucene_test_framework::util::{LuceneTestCase, TestUtil};

use super::column_batch_test_util::{
    count_term, frozen, ft, nbr, nn, searcher, simple_batch, string_like, AnyColumn,
    ArrayBinaryColumn, Ctx,
};
use crate::core_support::{assert_equals, assert_equals_msg, class, test, IAE};

const ISE: &str = "java.lang.IllegalStateException";

/// `TestRuceneFailedFinishRegressions`.
pub fn class_def() -> Arc<Class> {
    class(
        "org.apache.lucene.index.TestRuceneFailedFinishRegressions",
        vec![
            test("testDocuments", test_documents),
            test("testBatches", test_batches),
            test("testBackwardsRowCursor", test_backwards_row_cursor),
        ],
    )
}

/// Answers 0, an invalid norm, for the field `two` of a document that holds
/// four terms there.
#[derive(Debug)]
struct FourTermsFail(BM25Similarity);

impl Similarity for FourTermsFail {
    fn java_class_name(&self) -> &'static str {
        "org.apache.lucene.index.TestRuceneFailedFinishRegressions$FourTermsFail"
    }

    fn compute_norm(&self, state: &FieldInvertState) -> Result<i64> {
        if state.name() == "two" && state.length() == 4 {
            return Ok(0);
        }
        self.0.compute_norm(state)
    }

    fn scorer<'a>(
        &'a self,
        boost: f32,
        collection_stats: &CollectionStatistics,
        term_stats: &[TermStatistics],
    ) -> Box<dyn SimScorer + 'a> {
        self.0.scorer(boost, collection_stats, term_stats)
    }
}

/// `id`, then the values of the fields `one`, `two` and `three`.
type Row = [&'static str; 4];

const NAMES: [&str; 3] = ["one", "two", "three"];
const BAD: Row = ["bad", "alpha beta", "a b c d", "zeta"];
const GOOD: [Row; 3] = [
    ["g0", "alpha beta", "gamma", "delta"],
    ["g1", "beta beta", "theta iota", "kappa"],
    ["g2", "lambda", "mu nu xi", "omicron pi"],
];

fn text_type() -> Result<FieldType> {
    frozen(|t| {
        t.set_index_options(IndexOptions::DOCS_AND_FREQS_AND_POSITIONS)?;
        t.set_tokenized(true)?;
        t.set_stored(true)?;
        t.set_store_term_vectors(true)?;
        t.set_store_term_vector_positions(true)
    })
}

fn config() -> Result<IndexWriterConfig> {
    let iwc = LuceneTestCase::new_index_writer_config();
    iwc.set_merge_policy(Some(NoMergePolicy::instance()))?;
    iwc.set_similarity(Some(Arc::new(FourTermsFail(BM25Similarity::new()))))?;
    Ok(iwc)
}

/// The rows as the columns of one batch.
fn columns(rows: &[Row]) -> Result<Vec<AnyColumn>> {
    let docs: Vec<i32> = (0..rows.len() as i32).collect();
    let column = |name: &str, at: usize, field_type: &FieldType| -> Result<AnyColumn> {
        Ok(ArrayBinaryColumn::with_stored_type(
            name,
            ft(field_type),
            docs.clone(),
            rows.iter().map(|row| nbr(row[at])).collect(),
            StoredValueType::STRING,
        )?
        .into())
    };
    let mut result = vec![column(
        "id",
        0,
        &string_like(|t| t.set_stored(true).map(|_| ()))?,
    )?];
    for (i, name) in NAMES.iter().enumerate() {
        result.push(column(name, i + 1, &text_type()?)?);
    }
    Ok(result)
}

/// The live documents are exactly `rows`, whole; the index passes the slow
/// checks, which compare the vectors with the postings.
fn assert_rows(c: Ctx, rows: &[Row]) -> Result<()> {
    c.w.commit()?;
    let reader = c.reader()?;
    assert_equals(&(rows.len() as i32), &reader.num_docs());
    let s = searcher(&reader)?;
    for row in rows {
        assert_equals_msg(Some(row[0]), &1, &count_term(&s, "id", row[0])?);
    }
    let mut seen = 0;
    for context in Arc::clone(&reader).leaves()?.iter() {
        let leaf = context.leaf_reader();
        let live = leaf.get_live_docs();
        let stored = leaf.stored_fields()?;
        let vectors = leaf.term_vectors()?;
        for doc in 0..leaf.max_doc() {
            if live.as_ref().is_some_and(|live| !live.get(doc as usize)) {
                continue;
            }
            seen += 1;
            let document = stored.document(doc)?;
            let id = nn(document.get("id")).to_string();
            let row = nn(rows.iter().find(|row| row[0] == id));
            for (i, name) in NAMES.iter().enumerate() {
                assert_equals_msg(
                    Some(&id),
                    &Some(row[i + 1].to_string()),
                    &document.get(name).map(|v| v.to_string()),
                );
                let terms = nn(vectors.get_field(doc, name)?);
                let mut te = terms.iterator()?;
                let mut actual = Vec::new();
                while let Some(term) = te.next()? {
                    actual.push(term.utf8_to_string()?);
                }
                let mut expected: Vec<String> = row[i + 1].split(' ').map(str::to_string).collect();
                expected.sort();
                expected.dedup();
                assert_equals_msg(Some(&format!("{id}.{name}")), &expected, &actual);
            }
        }
    }
    assert_equals(&rows.len(), &seen);
    let dir = c.dir.as_directory();
    reader.close()?;
    c.w.close()?;
    let status = TestUtil::check_index(dir)?;
    Assert::assert_true(status.clean);
    c.dir.close()
}

/// A good document, one whose second of three fields fails, a good one.
fn test_documents() -> Result<()> {
    let c = Ctx::open_with(config()?)?;
    let doc = |row: &Row| -> Result<Document> {
        let mut d = Document::new();
        d.add(StringField::new("id", row[0].to_string(), Store::YES)?);
        for (i, name) in NAMES.iter().enumerate() {
            d.add(Field::new(
                name.to_string(),
                row[i + 1].to_string(),
                Arc::new(text_type()?),
            )?);
        }
        Ok(d)
    };
    c.w.add_document(&doc(&GOOD[0])?)?;
    let bad = doc(&BAD)?;
    expect_throws(ISE, || c.w.add_document(&bad));
    c.w.add_document(&doc(&GOOD[1])?)?;
    assert_rows(c, &GOOD[..2])
}

/// The same through `addBatch`: the batch that holds the bad row between two
/// others fails as a whole, and the batches around it stay whole.
fn test_batches() -> Result<()> {
    let c = Ctx::open_with(config()?)?;
    c.add_batch(&simple_batch(2, columns(&GOOD[..2])?))?;
    let bad = simple_batch(
        3,
        columns(&[["x", "a", "b", "c"], BAD, ["y", "d", "e", "f"]])?,
    );
    expect_throws(ISE, || c.add_batch(&bad));
    c.add_batch(&simple_batch(1, columns(&GOOD[2..])?))?;
    assert_rows(c, &GOOD)
}

/// A row column whose cursor goes backwards fails its batch in the middle of a
/// document, which is finished all the same.
fn test_backwards_row_cursor() -> Result<()> {
    let c = Ctx::open_with(config()?)?;
    c.add_batch(&simple_batch(2, columns(&GOOD[..2])?))?;
    let rows = [
        ["x", "a", "b", "c"],
        ["y", "d", "e", "f"],
        ["z", "g", "h", "i"],
    ];
    let mut bad = columns(&rows)?;
    bad[3] = ArrayBinaryColumn::with_stored_type(
        "three",
        ft(&text_type()?),
        vec![1, 0],
        vec![nbr("c"), nbr("f")],
        StoredValueType::STRING,
    )?
    .into();
    let error = expect_throws(IAE, || c.add_batch(&simple_batch(3, bad)));
    assert_equals(
        &Some("Row column \"three\" returned out-of-order batch doc-id 0".to_string()),
        &error.message().map(|m| m.to_string()),
    );
    c.add_batch(&simple_batch(1, columns(&GOOD[2..])?))?;
    assert_rows(c, &GOOD)
}
