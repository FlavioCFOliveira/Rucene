/*
 * Licensed to the Apache Software Foundation (ASF) under one or more
 * contributor license agreements.  See the NOTICE file distributed with
 * this work for additional information regarding copyright ownership.
 * The ASF licenses this file to You under the Apache License, Version 2.0
 * (the "License"); you may not use this file except in compliance with
 * the License.  You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

//! The types declared in `DocMaker.java`, of the Java package
//! `org.apache.lucene.benchmark.byTask.feeds`.

use std::any::Any;
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use rucene::document::{
    DoublePoint, Field, FieldType, FieldValueSetters, FloatPoint, IntPoint, LongPoint, Store,
    StringField, TextField,
};
use rucene::error::Result;
use rucene::index::{IndexOptions, IndexableField};
use rucene::util::java_random::JavaRandom;
use rucene_queryparser::jdk::calendar::{self, Calendar};
use rucene_queryparser::jdk::date::Date;
use rucene_queryparser::jdk::format::ParsePosition;
use rucene_queryparser::jdk::locale::Locale;
use rucene_queryparser::jdk::simple_date_format::SimpleDateFormat;
use rucene_queryparser::jdk::time_zone::TimeZone;

use crate::by_task::feeds::content_source::ContentSource;
use crate::by_task::feeds::doc_data::DocData;
use crate::by_task::utils::config::Config;
use crate::jdk::{self, ThreadLocal};

pub use rucene::document::Document;

/// `DocMaker.LeftOver`.
#[derive(Debug, Default)]
struct LeftOver {
    /// `docdata`: `None` stands for the thread's `DocState.docData` object
    /// (Java's alias of it); `Some` for a `DocData` of its own.
    docdata: Option<DocData>,
    cnt: i32,
}

/// A field `DocState` keeps: Java's `Field` and the subclasses it stores
/// (`StringField`, `IntPoint`, `LongPoint`, `FloatPoint`, `DoublePoint`).
#[derive(Clone)]
pub enum DocField {
    /// `new Field(name, "", ft)`.
    Field(Arc<Field>),
    /// `new StringField(name, "", Field.Store.YES)`.
    String(Arc<StringField>),
    /// `new IntPoint(name, 0)`.
    Int(Arc<IntPoint>),
    /// `new LongPoint(name, 0L)`.
    Long(Arc<LongPoint>),
    /// `new FloatPoint(name, 0.0F)`.
    Float(Arc<FloatPoint>),
    /// `new DoublePoint(name, 0.0)`.
    Double(Arc<DoublePoint>),
}

impl DocField {
    /// The field as the document holds it.
    pub fn indexable(&self) -> Arc<dyn IndexableField> {
        match self {
            DocField::Field(f) => Arc::clone(f) as Arc<dyn IndexableField>,
            DocField::String(f) => Arc::clone(f) as Arc<dyn IndexableField>,
            DocField::Int(f) => Arc::clone(f) as Arc<dyn IndexableField>,
            DocField::Long(f) => Arc::clone(f) as Arc<dyn IndexableField>,
            DocField::Float(f) => Arc::clone(f) as Arc<dyn IndexableField>,
            DocField::Double(f) => Arc::clone(f) as Arc<dyn IndexableField>,
        }
    }

    /// Whether `field`, an entry of a document, is this field object.
    fn is_entry(&self, field: &Arc<dyn IndexableField>) -> bool {
        let entry = Arc::as_ptr(field);
        match self {
            DocField::Field(f) => std::ptr::addr_eq(Arc::as_ptr(f), entry),
            DocField::String(f) => std::ptr::addr_eq(Arc::as_ptr(f), entry),
            DocField::Int(f) => std::ptr::addr_eq(Arc::as_ptr(f), entry),
            DocField::Long(f) => std::ptr::addr_eq(Arc::as_ptr(f), entry),
            DocField::Float(f) => std::ptr::addr_eq(Arc::as_ptr(f), entry),
            DocField::Double(f) => std::ptr::addr_eq(Arc::as_ptr(f), entry),
        }
    }

    fn setters(&self) -> &dyn FieldValueSetters {
        match self {
            DocField::Field(f) => &**f,
            DocField::String(f) => &**f,
            DocField::Int(f) => &**f,
            DocField::Long(f) => &**f,
            DocField::Float(f) => &**f,
            DocField::Double(f) => &**f,
        }
    }

    /// `setStringValue(String)`.
    ///
    /// # Errors
    ///
    /// `IllegalArgumentException` when the field holds another type.
    pub fn set_string_value(&self, value: String) -> Result<()> {
        self.setters().set_string_value(value)
    }

    /// `setLongValue(long)`.
    ///
    /// # Errors
    ///
    /// `IllegalArgumentException` when the field holds another type.
    pub fn set_long_value(&self, value: i64) -> Result<()> {
        self.setters().set_long_value(value)
    }

    /// `setIntValue(int)`.
    ///
    /// # Errors
    ///
    /// `IllegalArgumentException` when the field holds another type.
    pub fn set_int_value(&self, value: i32) -> Result<()> {
        self.setters().set_int_value(value)
    }

    /// `setBytesValue(byte[])`.
    ///
    /// # Errors
    ///
    /// `IllegalArgumentException` when the field holds another type.
    pub fn set_bytes_value(&self, value: &[u8]) -> Result<()> {
        self.setters()
            .set_bytes_value(rucene::util::BytesRef::new(value.to_vec()))
    }
}

/// The `Class<? extends Number>` `DocState.getNumericField` takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NumericType {
    /// `Integer.class`.
    Integer,
    /// `Long.class`.
    Long,
    /// `Float.class`.
    Float,
    /// `Double.class`.
    Double,
}

/// `doc.clear()` and the `doc.add(field)` calls of `createDocument` on the
/// reused document.
///
/// PERF: Java clears a list of references and adds the same reused field
/// objects again. Doing so on shared handles takes two locked reference
/// counts per field; an entry that already is the field to add is kept
/// instead, so a document with the fields of the one before costs none
/// (rmp #786).
struct DocFields<'a> {
    doc: &'a mut Document,
    /// The number of fields added since `doc.clear()`; the entries from here
    /// on are those of the previous document.
    added: usize,
}

impl<'a> DocFields<'a> {
    /// `doc.clear()`.
    fn clear(doc: &'a mut Document) -> Self {
        DocFields { doc, added: 0 }
    }

    /// `doc.add(field)`.
    fn add(&mut self, field: &DocField) {
        let kept = self
            .doc
            .get_fields()
            .get(self.added)
            .is_some_and(|entry| field.is_entry(entry));
        if !kept {
            self.drop_previous();
            self.doc.add_shared(field.indexable());
        }
        self.added += 1;
    }

    /// Drops the entries of the previous document that no `add` kept.
    fn drop_previous(&mut self) {
        if self.doc.get_fields().len() > self.added {
            let mut doc = Document::new();
            for field in &self.doc.get_fields()[..self.added] {
                doc.add_shared(Arc::clone(field));
            }
            *self.doc = doc;
        }
    }
}

/// A multiply-rotate hash over the words of a field name, the hasher of
/// [`DocState`]'s maps.
///
/// PERF: Java's `HashMap<String, Field>` hashes with the name's cached
/// `String.hashCode`, so the per-document lookups of the constant field
/// names cost no hashing; std's default SipHash costs ~7 % of `createDocument`
/// here, and a byte-wise hash two multiplications per four characters more
/// than this one. The maps are never iterated, so the hasher changes no
/// behaviour.
#[derive(Default)]
struct FieldNameHasher(u64);

impl FieldNameHasher {
    fn add(&mut self, word: u64) {
        self.0 = (self.0.rotate_left(26) ^ word).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
}

impl Hasher for FieldNameHasher {
    fn write(&mut self, bytes: &[u8]) {
        let mut rest = bytes;
        while let Some((word, tail)) = rest.split_first_chunk::<8>() {
            self.add(u64::from_le_bytes(*word));
            rest = tail;
        }
        if let Some((word, tail)) = rest.split_first_chunk::<4>() {
            self.add(u64::from(u32::from_le_bytes(*word)));
            rest = tail;
        }
        for &b in rest {
            self.add(u64::from(b));
        }
    }

    /// The `0xff` that ends the hash of a `str`: it keeps the names of a
    /// composite key apart, which these maps do not have.
    fn write_u8(&mut self, _byte: u8) {}

    fn finish(&self) -> u64 {
        self.0 ^ (self.0 >> 32)
    }
}

/// A map keyed by field name, with [`FieldNameHasher`].
type FieldMap = HashMap<String, DocField, BuildHasherDefault<FieldNameHasher>>;

/// Equivalent to `org.apache.lucene.benchmark.byTask.feeds.DocMaker.DocState`:
/// document state, supports reuse of field instances across documents (see
/// `reuseFields` parameter).
pub struct DocState {
    fields: Option<FieldMap>,
    numeric_fields: Option<FieldMap>,
    reuse_fields: bool,
    /// `doc`.
    ///
    /// The object `makeDocument` returns, shared with the caller as Java
    /// shares it. A caller that still holds the previous document when the
    /// next one is made keeps it as it is, and this state starts a new one.
    pub(crate) doc: Option<Arc<Document>>,
    /// `docData`.
    pub doc_data: DocData,
    /// The doc maker's settings as of the `setConfig` this state belongs to
    /// (see [`DocMaker::get_doc_state`]); `None` for a state not made by a
    /// doc maker.
    settings: Option<DocSettings>,
    /// The thread's `dateParsers` value: Java keeps it in a thread-local of
    /// its own, which `setConfig` does not reset, so a renewed state takes it
    /// over from the one it replaces.
    date_util: Option<DateUtil>,
}

/// The fields of `DocMaker` that `makeDocument` and `createDocument` read,
/// as `setConfig` last set them.
///
/// PERF (rmp #689, round 14): Java reads them as plain fields of the shared
/// doc maker. The port's settings sit behind a [`Mutex`], and every read
/// was a lock round trip plus a reference-count round trip per `Arc`
/// field, about 20 locked read-modify-writes per document (F14-2). A
/// thread's [`DocState`] is rebuilt after every `setConfig` (Java replaces
/// the `docState` thread-local), so it carries a copy of these fields made
/// with it, and a document reads them from the state it already holds.
/// Measured on `collation.alg` (one-word documents): -2.6 % cycles, -0.8 %
/// instructions (rmp #689 round 15, F15-2).
#[derive(Clone)]
struct DocSettings {
    /// The `setConfig` generation ([`DocMaker::generation`]) this copy is of.
    generation: u64,
    val_type: Arc<FieldType>,
    body_val_type: Arc<FieldType>,
    source: Option<Arc<dyn ContentSource>>,
    index_properties: bool,
    store_bytes: bool,
    /// `r != null` (`doc.random.id.limit`); `r` itself stays shared.
    random_ids: bool,
}

impl DocState {
    /// `DocState(boolean reuseFields, FieldType ft, FieldType bodyFt)`.
    ///
    /// # Errors
    ///
    /// The `IllegalArgumentException` of building a field.
    pub fn new(reuse_fields: bool, ft: &Arc<FieldType>, body_ft: &Arc<FieldType>) -> Result<Self> {
        if reuse_fields {
            let mut fields = FieldMap::default();
            let mut numeric_fields = FieldMap::default();
            // Initialize the map with the default fields.
            fields.insert(
                DocMaker::BODY_FIELD.to_string(),
                DocField::Field(Arc::new(Field::new(
                    DocMaker::BODY_FIELD,
                    String::new(),
                    Arc::clone(body_ft),
                )?)),
            );
            fields.insert(
                DocMaker::TITLE_FIELD.to_string(),
                DocField::Field(Arc::new(Field::new(
                    DocMaker::TITLE_FIELD,
                    String::new(),
                    Arc::clone(ft),
                )?)),
            );
            fields.insert(
                DocMaker::DATE_FIELD.to_string(),
                DocField::Field(Arc::new(Field::new(
                    DocMaker::DATE_FIELD,
                    String::new(),
                    Arc::clone(ft),
                )?)),
            );
            fields.insert(
                DocMaker::ID_FIELD.to_string(),
                DocField::String(Arc::new(StringField::new(
                    DocMaker::ID_FIELD,
                    String::new(),
                    Store::YES,
                )?)),
            );
            fields.insert(
                DocMaker::NAME_FIELD.to_string(),
                DocField::Field(Arc::new(Field::new(
                    DocMaker::NAME_FIELD,
                    String::new(),
                    Arc::clone(ft),
                )?)),
            );
            numeric_fields.insert(
                DocMaker::DATE_MSEC_FIELD.to_string(),
                DocField::Long(Arc::new(LongPoint::new(DocMaker::DATE_MSEC_FIELD, &[0])?)),
            );
            numeric_fields.insert(
                DocMaker::TIME_SEC_FIELD.to_string(),
                DocField::Int(Arc::new(IntPoint::new(DocMaker::TIME_SEC_FIELD, &[0])?)),
            );
            Ok(DocState {
                fields: Some(fields),
                numeric_fields: Some(numeric_fields),
                reuse_fields,
                doc: Some(Arc::new(Document::new())),
                doc_data: DocData::new(),
                settings: None,
                date_util: None,
            })
        } else {
            Ok(DocState {
                fields: None,
                numeric_fields: None,
                reuse_fields,
                doc: None,
                doc_data: DocData::new(),
                settings: None,
                date_util: None,
            })
        }
    }

    /// `getField(String name, FieldType ft)`: a field corresponding to the
    /// field name. If `reuseFields` was set to true, then it attempts to
    /// reuse a Field instance. If such a field does not exist, it creates a
    /// new one.
    ///
    /// # Errors
    ///
    /// The `IllegalArgumentException` of building the field.
    pub fn get_field(&mut self, name: &str, ft: &Arc<FieldType>) -> Result<DocField> {
        if !self.reuse_fields {
            return Ok(DocField::Field(Arc::new(Field::new(
                name.to_string(),
                String::new(),
                Arc::clone(ft),
            )?)));
        }
        let fields = self.fields.as_mut().expect("reuseFields");
        if let Some(f) = fields.get(name) {
            return Ok(f.clone());
        }
        let f = DocField::Field(Arc::new(Field::new(
            name.to_string(),
            String::new(),
            Arc::clone(ft),
        )?));
        fields.insert(name.to_string(), f.clone());
        Ok(f)
    }

    /// Runs `f` on [`get_field`](Self::get_field)`(name, ft)`, borrowing a
    /// reused field from the map rather than cloning its handle.
    ///
    /// PERF: the caller adds the field to the document through
    /// [`DocFields::add`], which takes the one reference the document
    /// needs; the clone `get_field` returns was a second, port-only
    /// reference count round trip per field and document (rmp #679).
    fn with_field<R>(
        &mut self,
        name: &str,
        ft: &Arc<FieldType>,
        f: impl FnOnce(&DocField) -> Result<R>,
    ) -> Result<R> {
        if self.reuse_fields {
            if let Some(field) = self.fields.as_ref().expect("reuseFields").get(name) {
                return f(field);
            }
        }
        let field = self.get_field(name, ft)?;
        f(&field)
    }

    /// [`with_field`](Self::with_field) with the field type built only when
    /// the field is: Java builds `ft` before `getField`, which ignores it for
    /// a reused field, so building it is unobservable there.
    fn with_field_lazy_type<R>(
        &mut self,
        name: &str,
        ft: impl FnOnce() -> Result<Arc<FieldType>>,
        f: impl FnOnce(&DocField) -> Result<R>,
    ) -> Result<R> {
        if self.reuse_fields {
            if let Some(field) = self.fields.as_ref().expect("reuseFields").get(name) {
                return f(field);
            }
        }
        let field = self.get_field(name, &ft()?)?;
        f(&field)
    }

    /// [`with_field`](Self::with_field) for
    /// [`get_numeric_field`](Self::get_numeric_field).
    fn with_numeric_field<R>(
        &mut self,
        name: &str,
        numeric_type: NumericType,
        f: impl FnOnce(&DocField) -> Result<R>,
    ) -> Result<R> {
        if self.reuse_fields {
            if let Some(field) = self.numeric_fields.as_ref().and_then(|m| m.get(name)) {
                return f(field);
            }
        }
        let field = self.get_numeric_field(name, numeric_type)?;
        f(&field)
    }

    /// `getNumericField(String name, Class<? extends Number> numericType)`.
    ///
    /// # Errors
    ///
    /// The `IllegalArgumentException` of building the field.
    pub fn get_numeric_field(&mut self, name: &str, numeric_type: NumericType) -> Result<DocField> {
        let existing = if self.reuse_fields {
            self.numeric_fields
                .as_ref()
                .and_then(|m| m.get(name).cloned())
        } else {
            None
        };
        if let Some(f) = existing {
            return Ok(f);
        }
        let f = match numeric_type {
            NumericType::Integer => DocField::Int(Arc::new(IntPoint::new(name.to_string(), &[0])?)),
            NumericType::Long => DocField::Long(Arc::new(LongPoint::new(name.to_string(), &[0])?)),
            NumericType::Float => {
                DocField::Float(Arc::new(FloatPoint::new(name.to_string(), &[0.0])?))
            }
            NumericType::Double => {
                DocField::Double(Arc::new(DoublePoint::new(name.to_string(), &[0.0])?))
            }
        };
        if self.reuse_fields {
            self.numeric_fields
                .as_mut()
                .expect("reuseFields")
                .insert(name.to_string(), f.clone());
        }
        Ok(f)
    }
}

/// `DocMaker.DateUtil`.
struct DateUtil {
    parser: SimpleDateFormat,
    cal: Calendar,
    pos: ParsePosition,
}

impl DateUtil {
    fn new() -> Result<Self> {
        let parser = SimpleDateFormat::new("dd-MMM-yyyy HH:mm:ss", &Locale::english())?;
        parser.set_lenient(true);
        Ok(DateUtil {
            parser,
            cal: Calendar::get_instance(&TimeZone::get_time_zone("GMT"), &Locale::root())?,
            pos: ParsePosition::new(0),
        })
    }
}

/// The settings `setConfig` computes.
struct Settings {
    config: Option<Arc<Config>>,
    val_type: Arc<FieldType>,
    body_val_type: Arc<FieldType>,
    source: Option<Arc<dyn ContentSource>>,
    reuse_fields: bool,
    index_properties: bool,
    store_bytes: bool,
    update_doc_id_limit: i32,
    r: Option<JavaRandom>,
}

/// Equivalent to `org.apache.lucene.benchmark.byTask.feeds.DocMaker`
/// (`public class DocMaker implements Closeable`): creates [`Document`]
/// objects. Uses a [`ContentSource`] to generate [`DocData`] objects.
/// Supports the following parameters:
///
/// * **content.source** - specifies the [`ContentSource`] class to use
///   (default **SingleDocSource**).
/// * **doc.stored** - specifies whether fields should be stored (default
///   **false**).
/// * **doc.body.stored** - specifies whether the body field should be stored
///   (default = **doc.stored**).
/// * **doc.tokenized** - specifies whether fields should be tokenized
///   (default **true**).
/// * **doc.body.tokenized** - specifies whether the body field should be
///   tokenized (default = **doc.tokenized**).
/// * **doc.body.offsets** - specifies whether to add offsets into the
///   postings index for the body field. It is useful for highlighting.
///   (default **false**)
/// * **doc.tokenized.norms** - specifies whether norms should be stored in
///   the index or not. (default **false**).
/// * **doc.body.tokenized.norms** - specifies whether norms should be stored
///   in the index for the body field. This can be set to true, while
///   `doc.tokenized.norms` is set to false, to allow norms storing just for
///   the body field. (default **true**).
/// * **doc.term.vector** - specifies whether term vectors should be stored
///   for fields (default **false**).
/// * **doc.term.vector.positions** - specifies whether term vectors should
///   be stored with positions (default **false**).
/// * **doc.term.vector.offsets** - specifies whether term vectors should be
///   stored with offsets (default **false**).
/// * **doc.store.body.bytes** - specifies whether to store the raw bytes of
///   the document's content in the document (default **false**).
/// * **doc.reuse.fields** - specifies whether Field and Document objects
///   should be reused (default **true**).
/// * **doc.index.props** - specifies whether the properties returned by
///   [`DocData::get_props`] will be indexed. (default **false**).
/// * **doc.random.id.limit** - if specified, docs will be assigned random
///   IDs from 0 to this limit. This is useful with UpdateDoc for testing
///   performance of IndexWriter.updateDocument.
///
/// A doc maker is shared by every thread of a run; its per-thread state
/// (`leftovr`, `docState`, `dateParsers`) is thread-local, as in Java
/// (`dateParsers` as a part of the `docState` value).
pub struct DocMaker {
    settings: Mutex<Settings>,
    /// `docState`. Java replaces the thread-local in `setConfig` "to reset
    /// the cache of all threads"; here `setConfig` advances
    /// [`generation`](Self::generation) instead, and a thread whose state is
    /// of an older generation gets a new one, as it would from a new
    /// thread-local.
    doc_state: ThreadLocal<DocState>,
    /// The number of `setConfig` calls so far.
    generation: AtomicU64,
    /// `leftovr`: leftovers are thread local, because it is unsafe to share
    /// residues between threads.
    leftovr: ThreadLocal<LeftOver>,
    num_docs_created: AtomicI32,
}

impl Default for DocMaker {
    fn default() -> Self {
        Self::new()
    }
}

impl DocMaker {
    /// `BODY_FIELD`.
    pub const BODY_FIELD: &'static str = "body";
    /// `TITLE_FIELD`.
    pub const TITLE_FIELD: &'static str = "doctitle";
    /// `DATE_FIELD`.
    pub const DATE_FIELD: &'static str = "docdate";
    /// `DATE_MSEC_FIELD`.
    pub const DATE_MSEC_FIELD: &'static str = "docdatenum";
    /// `TIME_SEC_FIELD`.
    pub const TIME_SEC_FIELD: &'static str = "doctimesecnum";
    /// `ID_FIELD`.
    pub const ID_FIELD: &'static str = "docid";
    /// `BYTES_FIELD`.
    pub const BYTES_FIELD: &'static str = "bytes";
    /// `NAME_FIELD`.
    pub const NAME_FIELD: &'static str = "docname";

    /// `new DocMaker()`.
    pub fn new() -> Self {
        DocMaker {
            settings: Mutex::new(Settings {
                config: None,
                val_type: Arc::new(TextField::type_not_stored().clone()),
                body_val_type: Arc::new(TextField::type_not_stored().clone()),
                source: None,
                reuse_fields: false,
                index_properties: false,
                store_bytes: false,
                update_doc_id_limit: 0,
                r: None,
            }),
            doc_state: ThreadLocal::new(),
            generation: AtomicU64::new(0),
            leftovr: ThreadLocal::new(),
            num_docs_created: AtomicI32::new(0),
        }
    }

    fn settings(&self) -> MutexGuard<'_, Settings> {
        jdk::lock(&self.settings)
    }

    /// `source`.
    pub fn source(&self) -> Arc<dyn ContentSource> {
        Arc::clone(
            self.settings()
                .source
                .as_ref()
                .expect("setConfig was called"),
        )
    }

    /// `config`.
    pub fn config(&self) -> Option<Arc<Config>> {
        self.settings().config.clone()
    }

    /// `createDocument(DocData docData, int size, int cnt)`: create a doc;
    /// use only part of the body, modify it to keep the rest (or use all if
    /// size==0); reset the docdata properties so they are not added more
    /// than once.
    fn create_document(
        &self,
        ds: &mut DocState,
        doc_data: &mut DocData,
        size: i32,
        cnt: i32,
    ) -> Result<Arc<Document>> {
        // PERF (F14-2): the settings are the copy the thread's state holds.
        let settings = ds
            .settings
            .take()
            .expect("INVARIANT: a DocMaker's DocState carries its settings");
        let result = self.create_document_with(ds, &settings, doc_data, size, cnt);
        ds.settings = Some(settings);
        result
    }

    /// The body of [`create_document`](Self::create_document), over the
    /// settings of `ds`.
    fn create_document_with(
        &self,
        ds: &mut DocState,
        settings: &DocSettings,
        doc_data: &mut DocData,
        mut size: i32,
        cnt: i32,
    ) -> Result<Arc<Document>> {
        let DocSettings {
            val_type,
            body_val_type,
            index_properties,
            store_bytes,
            random_ids,
            ..
        } = settings;
        let (index_properties, store_bytes) = (*index_properties, *store_bytes);
        let reuse_fields = ds.reuse_fields;
        let mut shared = if reuse_fields {
            ds.doc.take().unwrap_or_default()
        } else {
            Arc::default()
        };
        if Arc::get_mut(&mut shared).is_none() {
            // The caller still holds the previous document.
            shared = Arc::default();
        }
        let document = Arc::get_mut(&mut shared).expect("INVARIANT: held only here");
        let mut doc = DocFields::clear(document);

        // Set ID_FIELD
        let random_id = if *random_ids {
            let mut s = self.settings();
            let limit = s.update_doc_id_limit;
            s.r.as_mut().map(|r| r.next_int_bound(limit))
        } else {
            None
        };
        let id = match random_id {
            Some(id) => id,
            None => {
                let id = doc_data.get_id();
                if id == -1 {
                    self.num_docs_created.fetch_add(1, Ordering::SeqCst)
                } else {
                    id
                }
            }
        };
        // `FieldType ft = new FieldType(valType); ft.setStored(true);`
        // (`DocMaker.java:226-229`), built when the field is.
        // PERF: no field type built and dropped per document.
        let id_ft = || {
            let ft = FieldType::new_from(&**val_type);
            ft.set_stored(true)?;
            Ok(Arc::new(ft))
        };
        ds.with_field_lazy_type(Self::ID_FIELD, id_ft, |id_field| {
            id_field.set_string_value(id.to_string())?;
            doc.add(id_field);
            Ok(())
        })?;

        // Set NAME_FIELD
        let name = doc_data.get_name().unwrap_or("");
        let name = if cnt < 0 {
            name.to_string()
        } else {
            // PERF (rmp #689, F9-6): Java's `name + "_" + cnt`
            // (`DocMaker.java:245`) as one sized string; `format!` cost
            // 338 cycles per document in `fmt::format_inner`.
            let mut joined = String::with_capacity(name.len() + 12);
            joined.push_str(name);
            joined.push('_');
            push_decimal(&mut joined, cnt);
            joined
        };
        ds.with_field(Self::NAME_FIELD, val_type, |name_field| {
            name_field.set_string_value(name)?;
            doc.add(name_field);
            Ok(())
        })?;

        // Set DATE_FIELD
        let mut util = match ds.date_util.take() {
            Some(util) => util,
            None => DateUtil::new()?,
        };
        let mut date: Option<Date> = None;
        let date_string = match doc_data.get_date() {
            Some(date_string) => {
                util.pos.index = 0;
                let DateUtil { parser, pos, .. } = &mut util;
                date = parser.parse_position(date_string, pos)?;
                date_string.to_string()
            }
            None => String::new(),
        };
        ds.with_field(Self::DATE_FIELD, val_type, |date_string_field| {
            date_string_field.set_string_value(date_string)?;
            doc.add(date_string_field);
            Ok(())
        })?;

        // just set to right now
        let date = date.unwrap_or_else(Date::now);

        ds.with_numeric_field(Self::DATE_MSEC_FIELD, NumericType::Long, |date_field| {
            date_field.set_long_value(date.get_time())?;
            doc.add(date_field);
            Ok(())
        })?;

        util.cal.set_time(date);
        let sec = util.cal.get(calendar::HOUR_OF_DAY)? * 3600
            + util.cal.get(calendar::MINUTE)? * 60
            + util.cal.get(calendar::SECOND)?;
        ds.date_util = Some(util);

        ds.with_numeric_field(
            Self::TIME_SEC_FIELD,
            NumericType::Integer,
            |time_sec_field| {
                time_sec_field.set_int_value(sec)?;
                doc.add(time_sec_field);
                Ok(())
            },
        )?;

        // Set TITLE_FIELD
        // The field holds the Java String; Lucene indexes it as
        // `UnicodeUtil.UTF16toUTF8` of it.
        let title = doc_data.get_title_string().unwrap_or_default();
        ds.with_field(Self::TITLE_FIELD, val_type, |title_field| {
            title_field.set_string_value(title)?;
            doc.add(title_field);
            Ok(())
        })?;

        // `body != null && body.length() > 0`, then `size <= 0 || size >=
        // body.length()`.
        let body_present = doc_data.body().is_some_and(|body| !body.is_empty());
        let use_all = body_present
            && (size <= 0
                || doc_data
                    .body()
                    .is_some_and(|body| body.utf16_len_at_most(size as usize)));
        if use_all {
            // use all: `body` itself, which leaves nothing (`DocMaker.java:296-299`).
            // PERF: a body set as Rust text is used as it is, with no round
            // trip through UTF-16 (see `DocData`'s `JavaText`).
            let body = doc_data
                .take_body()
                .expect("INVARIANT: checked non-empty above");
            doc_data.set_body_utf16(Some(Vec::new())); // nothing left
            let stored_bytes = store_bytes.then(|| match body.text() {
                // `String.getBytes(UTF_8)` of text that holds no lone
                // surrogate is its UTF-8.
                Some(text) => text.as_bytes().to_vec(),
                None => jdk::string_get_bytes_utf8(&body.clone().take_units()),
            });
            let text = body.into_text();
            ds.with_field(Self::BODY_FIELD, body_val_type, |body_field| {
                body_field.set_string_value(text)?;
                doc.add(body_field);
                Ok(())
            })?;
            if let Some(stored_bytes) = stored_bytes {
                let stored = Arc::new(StringField::type_stored().clone());
                let bytes_field = ds.get_field(Self::BYTES_FIELD, &stored)?;
                bytes_field.set_bytes_value(&stored_bytes)?;
                doc.add(&bytes_field);
            }
        } else if body_present {
            // PERF: the body is moved out of `doc_data` rather than copied
            // first; the leftover is one copy, as Java's `body.substring(size)`.
            let mut body = doc_data
                .take_body_utf16()
                .expect("INVARIANT: checked non-empty above");
            // `0 < size < body.length()`: attempt not to break words - if
            // whitespace found within next 20 chars...
            let mut n = size - 1;
            while n < size + 20 && (n as usize) < body.len() {
                if rucene_queryparser::jdk::character::is_whitespace(i32::from(body[n as usize])) {
                    size = n;
                    break;
                }
                n += 1;
            }
            let left = body.split_off(size as usize); // use part
            doc_data.set_body_utf16(Some(left)); // some left
            let bdy: &[u16] = &body;
            ds.with_field(Self::BODY_FIELD, body_val_type, |body_field| {
                body_field.set_string_value(jdk::utf16_to_string(bdy))?;
                doc.add(body_field);
                Ok(())
            })?;

            if store_bytes {
                let stored = Arc::new(StringField::type_stored().clone());
                let bytes_field = ds.get_field(Self::BYTES_FIELD, &stored)?;
                bytes_field.set_bytes_value(&jdk::string_get_bytes_utf8(bdy))?;
                doc.add(&bytes_field);
            }
        }

        if index_properties {
            if let Some(props) = doc_data.get_props() {
                for (key, value) in props.entries() {
                    ds.with_field(key, val_type, |f| {
                        f.set_string_value(value.to_string())?;
                        doc.add(f);
                        Ok(())
                    })?;
                }
                doc_data.set_props(None);
            }
        }

        // The document Java returns is the reused object itself.
        doc.drop_previous();
        if reuse_fields {
            ds.doc = Some(Arc::clone(&shared));
        }
        Ok(shared)
    }

    /// `resetLeftovers()`.
    fn reset_leftovers(&self) {
        self.leftovr.set(None);
    }

    /// `getDocState()`.
    ///
    /// # Errors
    ///
    /// The `IllegalArgumentException` of building the reused fields.
    pub fn get_doc_state(&self) -> Result<Arc<Mutex<DocState>>> {
        let ds = self.doc_state.get();
        if let Some(ds) = &ds {
            self.renew_doc_state(&mut jdk::lock(ds))?;
        }
        match ds {
            Some(ds) => Ok(ds),
            None => {
                let ds = self.new_doc_state()?;
                Ok(self.doc_state.set(Some(ds)).expect("just set"))
            }
        }
    }

    /// `new DocState(reuseFields, valType, bodyValType)`, with the settings
    /// it reads ([`DocSettings`]).
    fn new_doc_state(&self) -> Result<DocState> {
        // The generation is read before the settings: a `setConfig` racing
        // with this leaves an older generation, so the state is rebuilt on
        // its next use.
        let generation = self.generation.load(Ordering::Acquire);
        let s = self.settings();
        let mut ds = DocState::new(s.reuse_fields, &s.val_type, &s.body_val_type)?;
        ds.settings = Some(DocSettings {
            generation,
            val_type: Arc::clone(&s.val_type),
            body_val_type: Arc::clone(&s.body_val_type),
            source: s.source.clone(),
            index_properties: s.index_properties,
            store_bytes: s.store_bytes,
            random_ids: s.r.is_some(),
        });
        Ok(ds)
    }

    /// Replaces the thread's state `ds` with a new one when a `setConfig`
    /// has run since it was made (Java's new `docState` thread-local, whose
    /// first `get()` returns `null`).
    fn renew_doc_state(&self, ds: &mut DocState) -> Result<()> {
        let current = self.generation.load(Ordering::Acquire);
        if ds.settings.as_ref().map(|s| s.generation) != Some(current) {
            let mut renewed = self.new_doc_state()?;
            renewed.date_util = ds.date_util.take();
            *ds = renewed;
        }
        Ok(())
    }

    /// The thread's `docState` object, made on first use; the caller locks
    /// it and [renews](Self::renew_doc_state) it.
    fn thread_doc_state(&self) -> Result<Arc<Mutex<DocState>>> {
        match self.doc_state.get() {
            Some(ds) => Ok(ds),
            None => {
                let ds = self.new_doc_state()?;
                Ok(self.doc_state.set(Some(ds)).expect("just set"))
            }
        }
    }

    /// The content source of the settings `settings` of a thread's state.
    fn settings_source(settings: &Option<DocSettings>) -> &Arc<dyn ContentSource> {
        settings
            .as_ref()
            .and_then(|s| s.source.as_ref())
            .expect("setConfig was called")
    }

    /// `makeDocument()`: creates a [`Document`] object ready for indexing.
    /// This method uses the [`ContentSource`] to get the next document from
    /// the source, and creates a [`Document`] object from the returned
    /// fields. If `reuseFields` was set to true, it will reuse [`Document`]
    /// and `Field` instances.
    ///
    /// # Errors
    ///
    /// The `NoMoreDataException` or `IOException` of the source.
    pub fn make_document(&self) -> Result<Arc<Document>> {
        self.reset_leftovers();
        let ds_cell = self.thread_doc_state()?;
        let mut guard = jdk::lock(&ds_cell);
        self.renew_doc_state(&mut guard)?;
        let ds = &mut *guard;
        Self::settings_source(&ds.settings).get_next_doc_data(&mut ds.doc_data)?;
        let mut doc_data = std::mem::take(&mut ds.doc_data);
        let doc = self.create_document(ds, &mut doc_data, 0, -1);
        ds.doc_data = doc_data;
        doc
    }

    /// `makeDocument(int size)`: same as [`make_document`](Self::make_document),
    /// only this method creates a document of the given size input by
    /// `size`.
    ///
    /// # Errors
    ///
    /// As [`make_document`](Self::make_document).
    pub fn make_document_of_size(&self, size: i32) -> Result<Arc<Document>> {
        let lvr = self.leftovr.get();
        let lvr_usable = lvr.as_ref().is_some_and(|l| {
            let l = jdk::lock(l);
            match &l.docdata {
                Some(dd) => dd.get_body().is_some_and(|b| !b.is_empty()),
                None => true,
            }
        });
        let ds_cell = self.thread_doc_state()?;
        let mut guard = jdk::lock(&ds_cell);
        self.renew_doc_state(&mut guard)?;
        let ds = &mut *guard;
        if lvr.is_none() || !lvr_usable {
            self.reset_leftovers();
        }
        // PERF (F14-2): the source is the thread's settings copy, lent.
        let source = Self::settings_source(&ds.settings);
        // `dd`: `None` while it is the DocState's own `docData` object.
        let mut dd: Option<DocData>;
        let mut cnt;
        match &lvr {
            None => {
                source.get_next_doc_data(&mut ds.doc_data)?;
                dd = None;
                cnt = 0;
            }
            Some(l) => {
                let mut l = jdk::lock(l);
                dd = l.docdata.take();
                cnt = l.cnt;
                if dd.is_some() {
                    // Java's `lvr.docdata` and `dd` are one object.
                    l.docdata = None;
                }
            }
        }
        loop {
            let body = match &dd {
                Some(d) => d.get_body(),
                None => ds.doc_data.get_body(),
            };
            if body.is_some_and(|b| b.len() >= size as usize) {
                break;
            }
            let dd2_body = body.map(<[u16]>::to_vec);
            let mut next = DocData::new();
            source.get_next_doc_data(&mut next)?;
            cnt = 0;
            // `dd2.getBody() + dd.getBody()`: Java string concatenation, a
            // `null` operand appending "null".
            const NULL: [u16; 4] = [b'n' as u16, b'u' as u16, b'l' as u16, b'l' as u16];
            let mut joined = dd2_body.unwrap_or_else(|| NULL.to_vec());
            joined.extend_from_slice(next.get_body().unwrap_or(&NULL));
            next.set_body_utf16(Some(joined));
            dd = Some(next);
        }
        let doc = match dd.as_mut() {
            Some(d) => self.create_document(ds, d, size, cnt)?,
            None => {
                let mut own = std::mem::take(&mut ds.doc_data);
                let doc = self.create_document(ds, &mut own, size, cnt);
                ds.doc_data = own;
                doc?
            }
        };
        let remaining_empty = match &dd {
            Some(d) => d.get_body().is_none_or(<[u16]>::is_empty),
            None => ds.doc_data.get_body().is_none_or(<[u16]>::is_empty),
        };
        if remaining_empty {
            self.reset_leftovers();
        } else {
            let lvr = match lvr {
                Some(l) => l,
                None => self
                    .leftovr
                    .set(Some(LeftOver::default()))
                    .expect("just set"),
            };
            let mut l = jdk::lock(&lvr);
            l.docdata = dd;
            cnt += 1;
            l.cnt = cnt;
        }
        Ok(doc)
    }

    /// `setConfig(Config config, ContentSource source)`: set the
    /// configuration parameters of this doc maker.
    ///
    /// # Errors
    ///
    /// The exception of reading the configuration.
    pub fn set_config(&self, config: Arc<Config>, source: Arc<dyn ContentSource>) -> Result<()> {
        let stored = config.get_bool("doc.stored", false)?;
        let body_stored = config.get_bool("doc.body.stored", stored)?;
        let tokenized = config.get_bool("doc.tokenized", true)?;
        let body_tokenized = config.get_bool("doc.body.tokenized", tokenized)?;
        let norms = config.get_bool("doc.tokenized.norms", false)?;
        let body_norms = config.get_bool("doc.body.tokenized.norms", true)?;
        let body_offsets = config.get_bool("doc.body.offsets", false)?;
        let term_vec = config.get_bool("doc.term.vector", false)?;
        let term_vec_positions = config.get_bool("doc.term.vector.positions", false)?;
        let term_vec_offsets = config.get_bool("doc.term.vector.offsets", false)?;

        let val_type = FieldType::new_from(TextField::type_not_stored());
        val_type.set_stored(stored)?;
        val_type.set_tokenized(tokenized)?;
        val_type.set_omit_norms(!norms)?;
        val_type.set_store_term_vectors(term_vec)?;
        val_type.set_store_term_vector_positions(term_vec_positions)?;
        val_type.set_store_term_vector_offsets(term_vec_offsets)?;
        val_type.freeze();

        let body_val_type = FieldType::new_from(TextField::type_not_stored());
        body_val_type.set_stored(body_stored)?;
        body_val_type.set_tokenized(body_tokenized)?;
        body_val_type.set_omit_norms(!body_norms)?;
        if body_tokenized && body_offsets {
            body_val_type
                .set_index_options(IndexOptions::DOCS_AND_FREQS_AND_POSITIONS_AND_OFFSETS)?;
        }
        body_val_type.set_store_term_vectors(term_vec)?;
        body_val_type.set_store_term_vector_positions(term_vec_positions)?;
        body_val_type.set_store_term_vector_offsets(term_vec_offsets)?;
        body_val_type.freeze();

        let store_bytes = config.get_bool("doc.store.body.bytes", false)?;
        let reuse_fields = config.get_bool("doc.reuse.fields", true)?;
        let index_properties = config.get_bool("doc.index.props", false)?;
        let update_doc_id_limit = config.get_int("doc.random.id.limit", -1)?;

        let mut s = self.settings();
        s.config = Some(config);
        s.source = Some(source);
        s.val_type = Arc::new(val_type);
        s.body_val_type = Arc::new(body_val_type);
        s.store_bytes = store_bytes;
        s.reuse_fields = reuse_fields;
        s.index_properties = index_properties;
        s.update_doc_id_limit = update_doc_id_limit;
        if update_doc_id_limit != -1 {
            s.r = Some(JavaRandom::new(179));
        }
        // In a multi-rounds run, it is important to reset DocState since settings
        // of fields may change between rounds, and this is the only way to reset
        // the cache of all threads.
        // `docState = new ThreadLocal<>()` (see `doc_state`).
        self.generation.fetch_add(1, Ordering::Release);
        Ok(())
    }

    /// `close()`: closes the [`DocMaker`]. The base implementation closes the
    /// [`ContentSource`].
    ///
    /// # Errors
    ///
    /// The `IOException` of closing the source.
    pub fn close(&self) -> Result<()> {
        self.source().close()
    }
}

/// The virtual methods of `DocMaker`, through which a run calls the doc
/// maker its `doc.maker` property names: [`DocMaker`] itself or a subclass
/// such as [`SpatialDocMaker`](crate::by_task::feeds::spatial_doc_maker::SpatialDocMaker).
pub trait DocMakerClass: Send + Sync + Any {
    /// The `DocMaker` part of this object.
    fn doc_maker(&self) -> &DocMaker;

    /// `makeDocument()`.
    ///
    /// # Errors
    ///
    /// As [`DocMaker::make_document`].
    fn make_document(&self) -> Result<Arc<Document>> {
        self.doc_maker().make_document()
    }

    /// `makeDocument(int size)`.
    ///
    /// # Errors
    ///
    /// As [`DocMaker::make_document_of_size`].
    fn make_document_of_size(&self, size: i32) -> Result<Arc<Document>> {
        self.doc_maker().make_document_of_size(size)
    }

    /// `resetInputs()`: reset inputs so that the test run would behave,
    /// input wise, as if it just started.
    ///
    /// # Errors
    ///
    /// The exception of `setConfig` or of the source's `resetInputs`.
    fn reset_inputs(&self) -> Result<()> {
        let source = self.doc_maker().source();
        source.print_statistics("docs");
        let config = self.doc_maker().config().expect("setConfig was called");
        self.set_config(config, Arc::clone(&source))?;
        source.reset_inputs()?;
        self.doc_maker().num_docs_created.store(0, Ordering::SeqCst);
        self.doc_maker().reset_leftovers();
        Ok(())
    }

    /// `setConfig(Config, ContentSource)`.
    ///
    /// # Errors
    ///
    /// As [`DocMaker::set_config`].
    fn set_config(&self, config: Arc<Config>, source: Arc<dyn ContentSource>) -> Result<()> {
        self.doc_maker().set_config(config, source)
    }

    /// `close()`.
    ///
    /// # Errors
    ///
    /// As [`DocMaker::close`].
    fn close(&self) -> Result<()> {
        self.doc_maker().close()
    }

    /// This doc maker as `Any`.
    fn as_any(&self) -> &dyn Any;
}

impl DocMakerClass for DocMaker {
    fn doc_maker(&self) -> &DocMaker {
        self
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Appends `value` in decimal, as Java's `String.valueOf(int)`.
fn push_decimal(out: &mut String, value: i32) {
    let mut v = i64::from(value);
    if v < 0 {
        out.push('-');
        v = -v;
    }
    let mut digits = [0u8; 20];
    let mut start = digits.len();
    loop {
        start -= 1;
        digits[start] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    for &d in &digits[start..] {
        out.push(char::from(d));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::by_task::feeds::content_items_source::{ContentItemsSource, ContentItemsSourceBase};
    use crate::jdk::properties::Properties;

    /// A source of numbered documents: every third has no body.
    #[derive(Default)]
    struct Numbered {
        base: ContentItemsSourceBase,
        next: AtomicI32,
    }

    impl ContentItemsSource for Numbered {
        fn items_base(&self) -> &ContentItemsSourceBase {
            &self.base
        }

        fn java_simple_name(&self) -> &'static str {
            "Numbered"
        }

        fn close(&self) -> Result<()> {
            Ok(())
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    impl ContentSource for Numbered {
        fn get_next_doc_data(&self, doc_data: &mut DocData) -> Result<()> {
            let n = self.next.fetch_add(1, Ordering::SeqCst);
            doc_data.clear();
            doc_data.set_id(n);
            doc_data.set_name(Some(format!("name{n}")));
            doc_data.set_title(Some(format!("title{n}")));
            doc_data.set_date(Some("15-DEC-2009 10:11:12".to_string()));
            doc_data.set_body((n % 3 != 2).then(|| format!("body{n}")));
            Ok(())
        }
    }

    fn doc_maker(reuse_fields: bool) -> DocMaker {
        let mut props = Properties::new();
        props.set_property("doc.reuse.fields", reuse_fields.to_string());
        let dm = DocMaker::new();
        dm.set_config(
            Arc::new(Config::from_properties(props)),
            Arc::new(Numbered::default()),
        )
        .unwrap();
        dm
    }

    fn values(doc: &Document) -> Vec<(String, Option<String>)> {
        doc.get_fields()
            .iter()
            .map(|f| (f.name().to_string(), f.string_value()))
            .collect()
    }

    /// The reused document holds, for every document, the fields and values
    /// of a document built anew, when a body comes and goes and across a
    /// `setConfig`, and it is one object while the caller releases it.
    #[test]
    fn reused_document_equals_a_new_one() {
        let (reused, fresh) = (doc_maker(true), doc_maker(false));
        let mut first = None;
        for n in 0..12 {
            if n == 7 {
                for dm in [&reused, &fresh] {
                    dm.set_config(dm.config().unwrap(), dm.source()).unwrap();
                }
                first = None;
            }
            let doc = reused.make_document().unwrap();
            assert_eq!(values(&doc), values(&fresh.make_document().unwrap()));
            assert_eq!(doc.get_fields().len(), if n % 3 == 2 { 6 } else { 7 });
            assert_eq!(doc.get("doctitle").as_deref(), Some(&*format!("title{n}")));
            assert_eq!(*first.get_or_insert(Arc::as_ptr(&doc)), Arc::as_ptr(&doc));
        }
    }

    /// A document the caller still holds keeps its fields when the next one
    /// is made.
    #[test]
    fn held_document_keeps_its_fields() {
        let dm = doc_maker(true);
        let held = dm.make_document().unwrap();
        assert_eq!(held.get_fields().len(), 7);
        dm.make_document().unwrap();
        let without_body = dm.make_document().unwrap();
        assert_eq!(without_body.get_fields().len(), 6);
        assert_eq!(held.get_fields().len(), 7);
        assert!(!Arc::ptr_eq(&held, &without_body));
    }
}
