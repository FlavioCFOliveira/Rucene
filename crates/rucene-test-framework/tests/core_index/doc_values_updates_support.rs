//! Plumbing shared by the ports of the doc-values update tests Lucene 10.6
//! added (`TestIncrementalDocValuesUpdates`,
//! `TestSortedNumericDocValuesUpdates`, `TestMergeCarryOverFromDisk`,
//! `TestMergeDocValuesCarryOverRace`,
//! `TestMergeDuringUnfinishedDocValuesUpdate`).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use randomizedtesting::junit::Assert;
use rucene::document::{
    Document, Field, NumericDocValuesField, NumericValue, SortedNumericDocValuesField, Store,
    StringField,
};
use rucene::error::Result;
use rucene::index::directory_reader::{self, DirectoryReader};
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::index::terms::Term;
use rucene::index::{LeafReader, POSTINGS_ENUM_NONE};
use rucene::search::NO_MORE_DOCS;
use rucene::store::{Directory, IOContext, IndexInput, IndexOutput, Lock};
use rucene::util::BytesRef;
use rucene_test_framework::analysis::MockAnalyzer;
use rucene_test_framework::util::LuceneTestCase;

use crate::core_support::{assert_equals_msg, random};
use crate::support::npe;

/// `new NumericDocValuesField(name, value)` as the `Field` an update takes;
/// `None` is Java's `null` value.
pub fn ndv_update(name: &str, value: Option<i64>) -> Result<Field> {
    let field_type = NumericDocValuesField::type_().clone();
    match value {
        Some(v) => Field::new_with_number(name.to_string(), NumericValue::Long(v), field_type),
        None => Field::new_with_type(name.to_string(), field_type),
    }
}

/// `new SortedNumericDocValuesField(name, value)` as the `Field` an update
/// takes.
pub fn sndv_update(name: &str, value: i64) -> Result<Field> {
    Field::new_with_number(
        name.to_string(),
        NumericValue::Long(value),
        SortedNumericDocValuesField::type_().clone(),
    )
}

/// `new Term("id", id)`.
pub fn id_term(id: &str) -> Term {
    Term::from_text("id", id)
}

/// `new IndexWriterConfig(new MockAnalyzer(random()))`.
pub fn plain_iwc() -> IndexWriterConfig {
    IndexWriterConfig::with_analyzer(Some(Arc::new(MockAnalyzer::new(&*random()))))
}

/// `newIndexWriterConfig(new MockAnalyzer(random()))`.
pub fn random_iwc() -> IndexWriterConfig {
    LuceneTestCase::new_index_writer_config_analyzer(Some(Arc::new(MockAnalyzer::new(&*random()))))
}

/// A document holding only `new StringField("id", id, Store.NO)`.
pub fn id_doc(id: &str) -> Result<Document> {
    let mut d = Document::new();
    d.add(StringField::new("id", id.to_string(), Store::NO)?);
    Ok(d)
}

/// `reader.leaves().get(i).reader()` for every leaf.
pub fn leaf_readers(reader: &Arc<dyn DirectoryReader>) -> Result<Vec<Arc<dyn LeafReader>>> {
    Ok(Arc::clone(reader)
        .leaves()?
        .iter()
        .map(|ctx| ctx.leaf_reader())
        .collect())
}

/// `try (DirectoryReader r = DirectoryReader.open(w)) { assertNotNull(r); }`:
/// resolves the buffered updates into generations.
pub fn open_and_close(w: &IndexWriter) -> Result<()> {
    directory_reader::open_with_writer(w)?.close()
}

/// The document `id` of `leaf`, or `None` when no term of field `id` is `id`:
/// `te.seekExact(new BytesRef(id))`, then `te.postings(null).nextDoc()`.
pub fn first_doc_of(leaf: &Arc<dyn LeafReader>, id: &str) -> Result<Option<i32>> {
    let terms = leaf.terms("id")?.unwrap_or_else(|| npe("terms(\"id\")"));
    let mut te = terms.iterator()?;
    if !te.seek_exact(&BytesRef::from_char_sequence(id))? {
        return Ok(None);
    }
    let mut pe = te
        .postings(None, rucene::index::POSTINGS_ENUM_FREQS)?
        .unwrap_or_else(|| npe("postings"));
    Ok(Some(pe.next_doc()?))
}

/// The `idByDoc` map of the Java tests: the term of field `id` of every
/// document of `leaf`.
pub fn id_by_doc(leaf: &Arc<dyn LeafReader>) -> Result<HashMap<i32, String>> {
    let mut result = HashMap::new();
    let Some(terms) = leaf.terms("id")? else {
        return Ok(result);
    };
    let mut te = terms.iterator()?;
    while let Some(term) = te.next()? {
        let id = term.utf8_to_string()?;
        let mut pe = te
            .postings(None, POSTINGS_ENUM_NONE)?
            .unwrap_or_else(|| npe("postings"));
        loop {
            let doc = pe.next_doc()?;
            if doc == NO_MORE_DOCS {
                break;
            }
            result.insert(doc, id.clone());
        }
    }
    Ok(result)
}

/// `TestIncrementalDocValuesUpdates.assertNumericField(reader, id, field,
/// expected)`.
pub fn assert_numeric_field(
    reader: &Arc<dyn DirectoryReader>,
    id: &str,
    field: &str,
    expected: i64,
) -> Result<()> {
    for leaf in leaf_readers(reader)? {
        if let Some(doc) = first_doc_of(&leaf, id)? {
            let mut dv = leaf
                .get_numeric_doc_values(field)?
                .unwrap_or_else(|| npe("getNumericDocValues"));
            let message = format!("{id}.{field}");
            Assert::assert_true_msg(&message, dv.advance_exact(doc)?);
            assert_equals_msg(Some(&message), &expected, &dv.long_value()?);
            return Ok(());
        }
    }
    Assert::fail(&format!("id not found: {id}"))
}

/// What [`HookedDirectory`] runs before `createOutput(name, context)`; an
/// error is thrown instead of creating the file.
pub type CreateOutputHook = Box<dyn Fn(&str, &dyn IOContext) -> Result<()> + Send + Sync>;

/// What [`HookedDirectory`] answers `openInput(name, context)` with: `None`
/// calls `super.openInput`.
pub type OpenInputHook =
    Box<dyn Fn(&dyn Directory, &str, &dyn IOContext) -> Option<OpenedInput> + Send + Sync>;

/// The outcome of an overridden `openInput`.
pub type OpenedInput = Result<Box<dyn IndexInput>>;

/// An anonymous `FilterDirectory` overriding `createOutput` and/or
/// `openInput`. `close()` leaves the wrapped directory open: the test closes
/// the `TestDirectory` it came from, as Java's `dir.close()` reaches it
/// through the wrapper.
pub struct HookedDirectory {
    r#in: Arc<dyn Directory>,
    before_create_output: Option<CreateOutputHook>,
    open_input: Option<OpenInputHook>,
}

impl HookedDirectory {
    /// `new FilterDirectory(in) { createOutput(...) { hook; super } }`.
    pub fn on_create_output(
        r#in: Arc<dyn Directory>,
        hook: impl Fn(&str, &dyn IOContext) -> Result<()> + Send + Sync + 'static,
    ) -> Self {
        HookedDirectory {
            r#in,
            before_create_output: Some(Box::new(hook)),
            open_input: None,
        }
    }

    /// `new FilterDirectory(in) { openInput(...) { hook } }`.
    pub fn on_open_input(
        r#in: Arc<dyn Directory>,
        hook: impl Fn(&dyn Directory, &str, &dyn IOContext) -> Option<OpenedInput>
            + Send
            + Sync
            + 'static,
    ) -> Self {
        HookedDirectory {
            r#in,
            before_create_output: None,
            open_input: Some(Box::new(hook)),
        }
    }
}

impl Directory for HookedDirectory {
    fn list_all(&self) -> Result<Vec<String>> {
        self.r#in.list_all()
    }
    fn delete_file(&self, name: &str) -> Result<()> {
        self.r#in.delete_file(name)
    }
    fn file_length(&self, name: &str) -> Result<i64> {
        self.r#in.file_length(name)
    }
    fn create_output(&self, name: &str, context: &dyn IOContext) -> Result<Box<dyn IndexOutput>> {
        if let Some(hook) = &self.before_create_output {
            hook(name, context)?;
        }
        self.r#in.create_output(name, context)
    }
    fn create_temp_output(
        &self,
        prefix: &str,
        suffix: &str,
        context: &dyn IOContext,
    ) -> Result<Box<dyn IndexOutput>> {
        self.r#in.create_temp_output(prefix, suffix, context)
    }
    fn sync(&self, names: &[&str]) -> Result<()> {
        self.r#in.sync(names)
    }
    fn sync_metadata(&self) -> Result<()> {
        self.r#in.sync_metadata()
    }
    fn rename(&self, source: &str, dest: &str) -> Result<()> {
        self.r#in.rename(source, dest)
    }
    fn open_input(&self, name: &str, context: &dyn IOContext) -> OpenedInput {
        if let Some(opened) = self
            .open_input
            .as_ref()
            .and_then(|hook| hook(&*self.r#in, name, context))
        {
            return opened;
        }
        self.r#in.open_input(name, context)
    }
    fn obtain_lock(&self, name: &str) -> Result<Box<dyn Lock>> {
        self.r#in.obtain_lock(name)
    }
    fn close(&self) -> Result<()> {
        Ok(())
    }
    fn get_pending_deletions(&self) -> Result<HashSet<String>> {
        self.r#in.get_pending_deletions()
    }
    fn as_filter_directory(&self) -> Option<&dyn Directory> {
        Some(&*self.r#in)
    }
    fn directory_to_string(&self) -> String {
        format!("FilterDirectory({})", self.r#in.directory_to_string())
    }
}
