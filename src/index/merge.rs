//! Segment merge abstractions ported from `org.apache.lucene.index`.
//!
//! This module provides [`MergeState`], the container of per-segment readers and
//! doc-id mappings used during merging, and [`DocIDMerger`], the iterator that
//! produces the global document order.

#![deny(unsafe_code)]

use crate::codecs::{
    DocValuesProducer, FieldsProducer, KnnVectorsReader, NormsProducer, PointsReader,
    StoredFieldsReader, TermVectorsReader,
};
use std::sync::Arc;

use crate::error::{LuceneError, Result};
use crate::index::codec_reader::CodecReader;
use crate::index::merge_policy::OneMerge;
use crate::index::{FieldInfos, SegmentInfo};
use crate::search::{Executor, NO_MORE_DOCS};
use crate::util::{Bits, InfoStream, NoOutputInfoStream};

/// Maps document IDs from an old segment to the merged segment.
///
/// Returns the mapped doc ID or `-1` if the document is not mapped (deleted).
///
/// Equivalent to `MergeState.DocMap`, a functional interface.
/// Equivalent to `DocMap.get(int)` when called: the mapped docID, or `-1`
/// if the given doc is not mapped.
pub type DocMap = Arc<dyn Fn(i32) -> i32 + Send + Sync>;

/// A doc map that only adds a constant, with that constant; `None` for any
/// other map. The map is kept to recognise it: see [`MergeState::doc_base`].
type BasedDocMap = Option<(DocMap, i32)>;

/// Helper that builds an identity doc map (no deletions) for a segment of
/// `max_doc` documents, rebasing by `doc_base`.
pub fn identity_doc_map(max_doc: i32, doc_base: i32) -> DocMap {
    Arc::new(move |doc_id: i32| {
        if doc_id < 0 || doc_id >= max_doc {
            -1
        } else {
            doc_base + doc_id
        }
    })
}

/// Helper that builds a doc map skipping deleted documents.
pub fn deletion_doc_map(max_doc: i32, live_docs: Box<dyn Bits>, doc_base: i32) -> DocMap {
    let mut new_doc = 0i32;
    let mut mapping = vec![-1i32; max_doc as usize];
    for old_doc in 0..max_doc {
        if live_docs.get(old_doc as usize) {
            mapping[old_doc as usize] = doc_base + new_doc;
            new_doc += 1;
        }
    }
    Arc::new(move |doc_id: i32| {
        if doc_id < 0 || doc_id >= max_doc {
            -1
        } else {
            mapping[doc_id as usize]
        }
    })
}

/// Common state used during segment merging.
///
/// Equivalent to `org.apache.lucene.index.MergeState`.
///
/// Every reader, live-docs set, doc map and the merged segment's
/// `SegmentInfo` sit behind an [`Arc`], because Java shares them: the public
/// `MergeState(DocMap[], SegmentInfo, FieldInfos, …)` constructor
/// (`MergeState.java:291-326`) stores the references it is given, and
/// `PerFieldMergeState.restrictFields` (`PerFieldMergeState.java:56-73`) builds
/// a restricted state out of the original's own arrays. [`Clone`] is that
/// constructor called with every one of the original's fields: a shallow copy
/// whose readers, live docs, doc maps and `SegmentInfo` are the original's
/// objects, never copies of them.
///
/// Both of Java's constructors have a counterpart: the package-private
/// `MergeState(List<CodecReader>, SegmentInfo, InfoStream, Executor, OneMerge)`
/// (`MergeState.java:103-177`) is [`from_readers`](Self::from_readers), and the
/// public all-arrays `MergeState(DocMap[], SegmentInfo, FieldInfos, …)`
/// (`MergeState.java:291-326`) is [`new`](Self::new).
///
/// Like Java's, the state carries the `intraMergeTaskExecutor` and the
/// `oneMerge` it belongs to (`MergeState.java:88-89,94-100`), through which a
/// codec can parallelise a merge and [`check_aborted`](Self::check_aborted)
/// stops it once the writer aborts the merge.
#[derive(Clone)]
pub struct MergeState {
    /// Maps document IDs from each source segment to the merged segment.
    pub doc_maps: Vec<DocMap>,
    /// The maps of [`doc_maps`](Self::doc_maps) that were built for a reader
    /// without deletions, with their constant; empty when none is known. Read
    /// through [`doc_base`](Self::doc_base).
    pub(crate) based_doc_maps: Vec<BasedDocMap>,
    /// Segment info for the newly merged segment.
    ///
    /// Shared, as Java's `segmentInfo` reference is, with every state
    /// `PerFieldMergeState::restrict_fields` derives from this one.
    pub segment_info: Option<Arc<SegmentInfo>>,
    /// Field infos for the newly merged segment.
    pub merge_field_infos: FieldInfos,
    /// Stored-fields readers for each source segment.
    pub stored_fields_readers: Vec<Option<Arc<dyn StoredFieldsReader>>>,
    /// Term-vectors readers for each source segment.
    pub term_vectors_readers: Vec<Option<Arc<dyn TermVectorsReader>>>,
    /// Norms producers for each source segment.
    pub norms_producers: Vec<Option<Arc<dyn NormsProducer>>>,
    /// Doc-values producers for each source segment.
    pub doc_values_producers: Vec<Option<Arc<dyn DocValuesProducer>>>,
    /// Field infos for each source segment.
    pub field_infos: Vec<FieldInfos>,
    /// Live docs for each source segment.
    pub live_docs: Vec<Option<Arc<dyn Bits>>>,
    /// Postings producers for each source segment.
    pub fields_producers: Vec<Option<Arc<dyn FieldsProducer>>>,
    /// Points readers for each source segment.
    pub points_readers: Vec<Option<Arc<dyn PointsReader>>>,
    /// Vector readers for each source segment.
    pub knn_vectors_readers: Vec<Option<Arc<dyn KnnVectorsReader>>>,
    /// Maximum document count (exclusive) for each source segment.
    pub max_docs: Vec<i32>,
    /// Whether the merged segment needs to preserve index sort order.
    pub needs_index_sort: bool,
    /// The info stream merge components report to.
    ///
    /// Equivalent to `MergeState.infoStream`, which the merging codecs consult
    /// with `isEnabled` before every diagnostic message — for example
    /// `MatchingReaders` and `KnnVectorsWriter.merge`.
    pub info_stream: Arc<dyn InfoStream>,
    /// The executor for intra-merge activity.
    ///
    /// Equivalent to `MergeState.intraMergeTaskExecutor`
    /// (`MergeState.java:88-89`); `None` is Java's `null`.
    pub intra_merge_task_executor: Option<Arc<dyn Executor>>,
    /// The merge this state belongs to, or `None` when it is not an
    /// `IndexWriter` merge.
    ///
    /// Equivalent to `MergeState.oneMerge` (`MergeState.java:94-100`). A
    /// [`OneMerge`] clone shares its abort flag with the writer's, so an abort
    /// the writer sets is the one [`check_aborted`](Self::check_aborted) sees.
    pub one_merge: Option<OneMerge>,
}

impl MergeState {
    /// Creates a merge state from per-segment components.
    ///
    /// Equivalent to the public `MergeState(DocMap[], SegmentInfo, FieldInfos,
    /// StoredFieldsReader[], TermVectorsReader[], NormsProducer[],
    /// DocValuesProducer[], FieldInfos[], Bits[], FieldsProducer[],
    /// PointsReader[], KnnVectorsReader[], int[], InfoStream, Executor,
    /// boolean, OneMerge)` (`MergeState.java:291-326`), less the info stream,
    /// which this constructor sets to [`NoOutputInfoStream`].
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        doc_maps: Vec<DocMap>,
        segment_info: SegmentInfo,
        merge_field_infos: FieldInfos,
        stored_fields_readers: Vec<Option<Box<dyn StoredFieldsReader>>>,
        term_vectors_readers: Vec<Option<Box<dyn TermVectorsReader>>>,
        norms_producers: Vec<Option<Arc<dyn NormsProducer>>>,
        doc_values_producers: Vec<Option<Arc<dyn DocValuesProducer>>>,
        field_infos: Vec<FieldInfos>,
        live_docs: Vec<Option<Box<dyn Bits>>>,
        fields_producers: Vec<Option<Arc<dyn FieldsProducer>>>,
        points_readers: Vec<Option<Arc<dyn PointsReader>>>,
        knn_vectors_readers: Vec<Option<Arc<dyn KnnVectorsReader>>>,
        max_docs: Vec<i32>,
        intra_merge_task_executor: Option<Arc<dyn Executor>>,
        needs_index_sort: bool,
        one_merge: Option<OneMerge>,
    ) -> Self {
        Self {
            doc_maps,
            based_doc_maps: Vec::new(),
            segment_info: Some(Arc::new(segment_info)),
            merge_field_infos,
            stored_fields_readers: stored_fields_readers
                .into_iter()
                .map(|reader| reader.map(Arc::from))
                .collect(),
            term_vectors_readers: term_vectors_readers
                .into_iter()
                .map(|reader| reader.map(Arc::from))
                .collect(),
            norms_producers,
            doc_values_producers,
            field_infos,
            live_docs: live_docs
                .into_iter()
                .map(|bits| bits.map(Arc::from))
                .collect(),
            fields_producers,
            points_readers,
            knn_vectors_readers,
            max_docs,
            needs_index_sort,
            info_stream: Arc::new(NoOutputInfoStream),
            intra_merge_task_executor,
            one_merge,
        }
    }

    /// Builds the doc map of a reader with deletions: the mapping from its own
    /// document ids to those of the merged segment.
    ///
    /// Equivalent to the static `MergeState.removeDeletes(int, Bits)`, which
    /// Java stores in a monotonic `PackedLongValues`; a plain vector holds the
    /// same values here.
    pub fn remove_deletes(max_doc: i32, live_docs: &dyn Bits) -> Vec<i32> {
        let mut doc_map = Vec::with_capacity(max_doc.max(0) as usize);
        let mut del = 0i32;
        for i in 0..max_doc {
            doc_map.push(i - del);
            if !live_docs.get(i as usize) {
                del += 1;
            }
        }
        doc_map
    }

    /// Builds one doc map per reader, remapping around deletions and rebasing
    /// into the merged segment's document-id space.
    ///
    /// Equivalent to the private `MergeState.buildDeletionDocMaps(List)`. Each
    /// map answers `-1` for a document the reader has deleted.
    pub fn build_deletion_doc_maps(
        live_docs: &[Option<Box<dyn Bits>>],
        max_docs: &[i32],
        num_docs: &[i32],
    ) -> Vec<DocMap> {
        Self::build_based_deletion_doc_maps(live_docs, max_docs, num_docs).0
    }

    /// [`build_deletion_doc_maps`](Self::build_deletion_doc_maps), with the
    /// constant of each map of a reader without deletions.
    fn build_based_deletion_doc_maps(
        live_docs: &[Option<Box<dyn Bits>>],
        max_docs: &[i32],
        num_docs: &[i32],
    ) -> (Vec<DocMap>, Vec<BasedDocMap>) {
        let mut total_docs = 0i32;
        let mut doc_maps: Vec<DocMap> = Vec::with_capacity(live_docs.len());
        let mut based_doc_maps = Vec::with_capacity(live_docs.len());
        for i in 0..live_docs.len() {
            let doc_base = total_docs;
            let doc_map: DocMap = match live_docs[i].as_ref() {
                None => Arc::new(move |doc_id: i32| doc_base + doc_id),
                Some(bits) => {
                    let del_doc_map = Self::remove_deletes(max_docs[i], bits.as_ref());
                    // Java's lambda closes over the reader's live docs; the
                    // vector of set bits is captured here instead, because a
                    // `Box<dyn Bits>` cannot be shared into a closure.
                    let present: Vec<bool> =
                        (0..max_docs[i]).map(|d| bits.get(d as usize)).collect();
                    Arc::new(move |doc_id: i32| {
                        if present.get(doc_id as usize).copied().unwrap_or(false) {
                            doc_base + del_doc_map[doc_id as usize]
                        } else {
                            -1
                        }
                    })
                }
            };
            based_doc_maps.push(
                live_docs[i]
                    .is_none()
                    .then(|| (Arc::clone(&doc_map), doc_base)),
            );
            doc_maps.push(doc_map);
            total_docs += num_docs[i];
        }
        (doc_maps, based_doc_maps)
    }

    /// The constant that the doc map of source segment `index` adds to every
    /// document, or `None` when the map does anything else.
    ///
    /// PERF: for a reader without deletions Java's map is the lambda
    /// `docBase + docID` (`MergeState.java:197-206`), which the JIT inlines
    /// into `DocIDMerger.Sub.nextMappedDoc`. A [`DocMap`] is a boxed closure
    /// here, so the merge adds the constant itself. [`doc_maps`](Self::doc_maps)
    /// is public and its maps can be replaced: the constant is only answered
    /// for the very map it was recorded with.
    #[doc(hidden)]
    pub fn doc_base(&self, index: usize) -> Option<i32> {
        let (map, doc_base) = self.based_doc_maps.get(index)?.as_ref()?;
        Arc::ptr_eq(map, self.doc_maps.get(index)?).then_some(*doc_base)
    }

    /// Builds the doc maps of a merge over `readers`, and reports whether the
    /// merged segment needs its documents reordered by the index sort.
    ///
    /// Equivalent to the private `MergeState.buildDocMaps(List<CodecReader>,
    /// Sort)` (`MergeState.java:214-241`), together with the `needsIndexSort`
    /// flag it sets. Without an index sort the readers are only remapped around
    /// their deletions. With one, `MultiSorter.sort` merge-sorts the incoming
    /// leaves; when concatenating them already yields the sorted order it
    /// answers no maps, and the deletion maps are used, with `needsIndexSort`
    /// left `false`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument) when a sort field cannot sort
    /// an index, and propagates whatever reading the sort values raises.
    pub fn build_doc_maps_for(
        readers: &[Arc<dyn CodecReader>],
        index_sort: Option<&crate::search::Sort>,
        info_stream: &dyn InfoStream,
    ) -> Result<(Vec<DocMap>, bool)> {
        let (doc_maps, _, needs_index_sort) =
            Self::build_based_doc_maps(readers, index_sort, info_stream)?;
        Ok((doc_maps, needs_index_sort))
    }

    /// [`build_doc_maps_for`](Self::build_doc_maps_for), with the constants
    /// [`doc_base`](Self::doc_base) answers.
    fn build_based_doc_maps(
        readers: &[Arc<dyn CodecReader>],
        index_sort: Option<&crate::search::Sort>,
        info_stream: &dyn InfoStream,
    ) -> Result<(Vec<DocMap>, Vec<BasedDocMap>, bool)> {
        let deletion_doc_maps = || {
            let live_docs: Vec<Option<Box<dyn Bits>>> = readers
                .iter()
                .map(|reader| reader.get_live_docs())
                .collect();
            let max_docs: Vec<i32> = readers.iter().map(|reader| reader.max_doc()).collect();
            let num_docs: Vec<i32> = readers.iter().map(|reader| reader.num_docs()).collect();
            Self::build_based_deletion_doc_maps(&live_docs, &max_docs, &num_docs)
        };
        // `if (indexSort == null)` (`MergeState.java:216-219`): the absent
        // index sort is `None`, as `SegmentInfo::index_sort` reports it.
        let Some(index_sort) = index_sort else {
            // No index sort ... we only must map around deletions, and rebase
            // to the merged segment's docID space.
            let (doc_maps, based_doc_maps) = deletion_doc_maps();
            return Ok((doc_maps, based_doc_maps, false));
        };
        // Do a merge sort of the incoming leaves.
        let t0 = std::time::Instant::now();
        let mut sorters = Vec::with_capacity(index_sort.fields().len());
        let mut reverse_muls = Vec::with_capacity(index_sort.fields().len());
        for field in index_sort.fields() {
            let sorter = field.get_index_sorter().ok_or_else(|| {
                LuceneError::illegal_argument(format!(
                    "Cannot use sort field {field} for index sorting"
                ))
            })?;
            sorters.push(sorter);
            reverse_muls.push(if field.reverse() { -1 } else { 1 });
        }
        // `MultiSorter.sort` takes the codec readers themselves; the port's
        // sorters read through `LeafReader`, which a delegating
        // `FilterCodecReader` provides without trait upcasting.
        let leaves: Vec<Arc<dyn crate::index::LeafReader>> = readers
            .iter()
            .map(|reader| {
                Arc::new(crate::index::filter_reader::FilterCodecReader::new(
                    Arc::clone(reader),
                )) as Arc<dyn crate::index::LeafReader>
            })
            .collect();
        let Some(doc_maps) =
            crate::index::index_sorter::MultiSorter::sort(&sorters, &reverse_muls, &leaves)?
        else {
            // Already sorted so we can switch back to map around deletions.
            let (doc_maps, based_doc_maps) = deletion_doc_maps();
            return Ok((doc_maps, based_doc_maps, false));
        };
        if info_stream.is_enabled("SM") {
            info_stream.message(
                "SM",
                &format!(
                    "{:.2} msec to build merge sorted DocMaps",
                    t0.elapsed().as_secs_f64() * 1000.0
                ),
            );
        }
        Ok((doc_maps, Vec::new(), true))
    }

    /// Refuses a merge whose readers do not all carry a sort congruent with
    /// the merged segment's.
    ///
    /// Equivalent to the private static
    /// `MergeState.verifyIndexSort(List<CodecReader>, SegmentInfo)`.
    ///
    /// # Errors
    ///
    /// Returns [`crate::error::LuceneErrorKind::IllegalArgument`] naming both sorts
    /// when one does not match.
    pub fn verify_index_sort(
        index_sort: Option<&crate::search::Sort>,
        segment_sorts: &[Option<crate::search::Sort>],
    ) -> crate::error::Result<()> {
        let Some(index_sort) = index_sort else {
            return Ok(());
        };
        for segment_sort in segment_sorts {
            let congruent = match segment_sort {
                None => false,
                Some(sort) => {
                    crate::index::index_writer::IndexWriter::is_congruent_sort(index_sort, sort)
                }
            };
            if !congruent {
                return Err(crate::error::LuceneError::illegal_argument(format!(
                    "index sort mismatch: merged segment has sort={index_sort} but to-be-merged \
                     segment has sort={}",
                    match segment_sort {
                        None => "null".to_string(),
                        Some(sort) => sort.to_string(),
                    }
                )));
            }
        }
        Ok(())
    }

    /// Creates a merge state carrying only the postings producers and document
    /// counts, for a codec that merges one kind of data.
    pub fn from_fields_producers(
        fields_producers: Vec<Option<Arc<dyn FieldsProducer>>>,
        max_docs: Vec<i32>,
    ) -> Self {
        let n = fields_producers.len();
        Self {
            doc_maps: Vec::new(),
            based_doc_maps: Vec::new(),
            segment_info: None,
            merge_field_infos: FieldInfos::default(),
            stored_fields_readers: (0..n).map(|_| None).collect(),
            term_vectors_readers: (0..n).map(|_| None).collect(),
            norms_producers: (0..n).map(|_| None).collect(),
            doc_values_producers: (0..n).map(|_| None).collect(),
            field_infos: Vec::new(),
            live_docs: (0..n).map(|_| None).collect(),
            fields_producers,
            points_readers: (0..n).map(|_| None).collect(),
            knn_vectors_readers: (0..n).map(|_| None).collect(),
            max_docs,
            needs_index_sort: false,
            info_stream: Arc::new(NoOutputInfoStream),
            intra_merge_task_executor: None,
            one_merge: None,
        }
    }

    /// Attaches per-segment and merged field metadata to this merge state.
    pub fn with_field_infos(
        mut self,
        field_infos: Vec<FieldInfos>,
        merge_field_infos: FieldInfos,
    ) -> Self {
        self.field_infos = field_infos;
        self.merge_field_infos = merge_field_infos;
        self
    }

    /// Called periodically by a long-running merge so it can stop early.
    ///
    /// Equivalent to `MergeState.checkAborted()` (`MergeState.java:247-251`):
    /// once the writer has aborted [`one_merge`](Self::one_merge), this fails
    /// with [`LuceneErrorKind::MergeAborted`](crate::error::LuceneErrorKind::MergeAborted), Java's
    /// `MergePolicy.MergeAbortedException`. It is a no-op when the state
    /// belongs to no merge.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::MergeAborted`](crate::error::LuceneErrorKind::MergeAborted) once the merge was aborted.
    pub fn check_aborted(&self) -> Result<()> {
        if let Some(one_merge) = &self.one_merge {
            one_merge.check_aborted()?;
        }
        Ok(())
    }

    /// Builds a `MergeState` from the readers being merged.
    ///
    /// Equivalent to Lucene 10.6.1's package-private
    /// `MergeState(List<CodecReader> readers, SegmentInfo segmentInfo, InfoStream
    /// infoStream, Executor intraMergeTaskExecutor, OneMerge oneMerge)`
    /// (`MergeState.java:103-177`): it checks the readers' index sorts, keeps
    /// the *merge instance* of each producer — the stored-fields,
    /// term-vectors, norms, doc-values, postings, points and vectors readers
    /// alike — exactly as `MergeState.java:135-168` replaces every non-null
    /// reader with its `getMergeInstance()`, stamps the merged segment's
    /// `maxDoc` as the sum of the readers' live documents
    /// (`MergeState.java:170-173`), and builds the doc maps from the merged
    /// segment's index sort (`MergeState.java:176, 214-241`), which also sets
    /// [`needs_index_sort`](Self::needs_index_sort). A merge therefore reads
    /// through instances built for one sequential pass, never through the
    /// ones searches share. The merged field infos are left empty — Java's
    /// `mergeFieldInfos` is `null` here — until `SegmentMerger` builds them
    /// (`SegmentMerger.java:232-239`).
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument) when a reader's index sort is
    /// not congruent with the merged segment's, or a sort field cannot sort an
    /// index; [`LuceneErrorKind::IllegalState`](crate::error::LuceneErrorKind::IllegalState) when `segment_info`'s `maxDoc` is
    /// already set; and propagates whatever pulling a reader, building its
    /// merge instance or reading the sort values raises.
    pub fn from_readers(
        readers: &[Arc<dyn CodecReader>],
        mut segment_info: SegmentInfo,
        info_stream: Arc<dyn InfoStream>,
        intra_merge_task_executor: Option<Arc<dyn Executor>>,
        one_merge: Option<OneMerge>,
    ) -> Result<Self> {
        // `segmentInfo.getIndexSort()`, `null` for an unsorted segment.
        let index_sort = segment_info.index_sort().cloned();
        // `verifyIndexSort(readers, segmentInfo)`, the constructor's first
        // statement (`MergeState.java:110`).
        let segment_sorts: Vec<Option<crate::search::Sort>> = readers
            .iter()
            .map(|reader| reader.get_meta_data().sort().cloned())
            .collect();
        Self::verify_index_sort(index_sort.as_ref(), &segment_sorts)?;
        let n = readers.len();
        let mut stored_fields_readers = Vec::with_capacity(n);
        let mut term_vectors_readers = Vec::with_capacity(n);
        let mut norms_producers = Vec::with_capacity(n);
        let mut doc_values_producers = Vec::with_capacity(n);
        let mut field_infos = Vec::with_capacity(n);
        let mut live_docs = Vec::with_capacity(n);
        let mut fields_producers = Vec::with_capacity(n);
        let mut points_readers = Vec::with_capacity(n);
        let mut knn_vectors_readers = Vec::with_capacity(n);
        let mut max_docs = Vec::with_capacity(n);

        let mut num_docs = 0i32;
        for reader in readers {
            max_docs.push(reader.max_doc());
            live_docs.push(reader.get_live_docs().map(Arc::from));
            field_infos.push(reader.get_field_infos().clone());

            norms_producers.push(match reader.get_norms_reader()? {
                Some(producer) => Some(Arc::from(producer.get_merge_instance()?)),
                None => None,
            });
            doc_values_producers.push(match reader.get_doc_values_reader()? {
                Some(producer) => Some(Arc::from(producer.get_merge_instance()?)),
                None => None,
            });
            stored_fields_readers.push(match reader.get_fields_reader()? {
                Some(fields_reader) => Some(Arc::from(fields_reader.get_merge_instance()?)),
                None => None,
            });
            term_vectors_readers.push(match reader.get_term_vectors_reader()? {
                Some(vectors_reader) => Some(Arc::from(vectors_reader.get_merge_instance()?)),
                None => None,
            });
            fields_producers.push(match reader.get_postings_reader()? {
                Some(producer) => Some(Arc::from(producer.get_merge_instance()?)),
                None => None,
            });
            points_readers.push(match reader.get_points_reader()? {
                Some(points_reader) => Some(Arc::from(points_reader.get_merge_instance()?)),
                None => None,
            });
            knn_vectors_readers.push(match reader.get_vector_reader()? {
                Some(vectors_reader) => Some(Arc::from(vectors_reader.get_merge_instance()?)),
                None => None,
            });

            num_docs += reader.num_docs();
        }

        // `segmentInfo.setMaxDoc(numDocs)` (`MergeState.java:173`).
        segment_info.set_max_doc(num_docs)?;
        // `this.docMaps = buildDocMaps(readers, segmentInfo.getIndexSort())`
        // (`MergeState.java:176`).
        let (doc_maps, based_doc_maps, needs_index_sort) =
            Self::build_based_doc_maps(readers, index_sort.as_ref(), info_stream.as_ref())?;

        Ok(Self {
            doc_maps,
            based_doc_maps,
            segment_info: Some(Arc::new(segment_info)),
            // Java's `null` until `SegmentMerger.mergeFieldInfos()` sets it.
            merge_field_infos: FieldInfos::default(),
            stored_fields_readers,
            term_vectors_readers,
            norms_producers,
            doc_values_producers,
            field_infos,
            live_docs,
            fields_producers,
            points_readers,
            knn_vectors_readers,
            max_docs,
            needs_index_sort,
            info_stream,
            intra_merge_task_executor,
            one_merge,
        })
    }

    /// Returns the number of source segments.
    pub fn num_readers(&self) -> usize {
        self.max_docs.len()
    }
}

impl std::fmt::Debug for MergeState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MergeState")
            .field("num_readers", &self.num_readers())
            .field("max_docs", &self.max_docs)
            .field("needs_index_sort", &self.needs_index_sort)
            .finish_non_exhaustive()
    }
}

/// A sub-reader being merged by [`DocIDMerger`].
///
/// Equivalent to `DocIDMerger.Sub`.
pub trait DocIDMergerSub {
    /// Returns the next document ID from this sub reader, or [`NO_MORE_DOCS`]
    /// when exhausted.
    fn next_doc(&mut self) -> Result<i32>;

    /// Returns the doc-map used by this sub.
    fn doc_map(&self) -> &DocMap;

    /// The constant that [`doc_map`](Self::doc_map) adds to every document, or
    /// `None` when the map does anything else or the sub does not know it.
    ///
    /// **This has no counterpart in Lucene**: see
    /// [`MergeState::doc_base`].
    #[doc(hidden)]
    #[inline]
    fn doc_base(&self) -> Option<i32> {
        None
    }

    /// Returns the current mapped doc ID.
    fn mapped_doc_id(&self) -> i32;

    /// Sets the current mapped doc ID.
    fn set_mapped_doc_id(&mut self, doc_id: i32);

    /// Advances to the next mapped document, skipping unmapped (deleted) docs.
    // PERF (rmp #691, F22-2-2): forced inline, with the `Box<T>` forwarder
    // and `MappingPostingsSub::next_doc`, so that the whole sub step lands
    // in `DocIDMerger::next_sub`, as the JIT inlines `nextMappedDoc`
    // (`DocIDMerger.java:57-69`).
    #[inline(always)]
    fn next_mapped_doc(&mut self) -> Result<i32> {
        loop {
            let doc = self.next_doc()?;
            if doc == NO_MORE_DOCS {
                self.set_mapped_doc_id(NO_MORE_DOCS);
                return Ok(NO_MORE_DOCS);
            }
            // PERF: `docMap.get(doc)`, without the dynamic call for a map that
            // only adds a constant.
            let mapped = match self.doc_base() {
                Some(doc_base) => doc_base + doc,
                None => (self.doc_map())(doc),
            };
            if mapped != -1 {
                self.set_mapped_doc_id(mapped);
                return Ok(mapped);
            }
        }
    }
}

/// A boxed sub merges as the sub it holds: Java's subs are references.
impl<T: DocIDMergerSub + ?Sized> DocIDMergerSub for Box<T> {
    #[inline]
    fn next_doc(&mut self) -> Result<i32> {
        (**self).next_doc()
    }

    #[inline]
    fn doc_map(&self) -> &DocMap {
        (**self).doc_map()
    }

    #[inline]
    fn doc_base(&self) -> Option<i32> {
        (**self).doc_base()
    }

    #[inline]
    fn mapped_doc_id(&self) -> i32 {
        (**self).mapped_doc_id()
    }

    #[inline]
    fn set_mapped_doc_id(&mut self, doc_id: i32) {
        (**self).set_mapped_doc_id(doc_id);
    }

    #[inline(always)]
    fn next_mapped_doc(&mut self) -> Result<i32> {
        (**self).next_mapped_doc()
    }
}

/// The `NullPointerException` Java's `DocIDMerger.next()` raises when it is
/// called again after it answered `null`.
fn exhausted_merger() -> LuceneError {
    LuceneError::null_pointer_with_message(
        "Cannot invoke \"org.apache.lucene.index.DocIDMerger$Sub.nextMappedDoc()\" because \"this.current\" is null"
            .to_string(),
    )
}

/// Produces the global doc-id order during a merge.
///
/// Equivalent to `org.apache.lucene.index.DocIDMerger`. Java's two private
/// subclasses, `SequentialDocIDMerger` and `SortedDocIDMerger`, are the two
/// shapes of its private `MergerState`; which one a merger is, is fixed when it is built
/// ([`of`](Self::of)) and kept across [`reset`](Self::reset), as Java's object
/// keeps its class.
///
/// Java's merger holds the caller's `List<T>` and reads it on every `reset()`,
/// so a caller that reuses the merger refills that list first
/// (`MappingMultiPostingsEnum.reset`, `MappingMultiPostingsEnum.java:65-77`).
/// Here the merger owns the list, and lends it out through
/// [`subs_mut`](Self::subs_mut) for that refill.
pub struct DocIDMerger<T: DocIDMergerSub> {
    subs: Vec<T>,
    /// `true` for Java's `SortedDocIDMerger`, `false` for its
    /// `SequentialDocIDMerger` (`DocIDMerger.java:73-81`).
    sorted: bool,
    state: MergerState,
}

enum MergerState {
    Sequential {
        current: Option<usize>,
        next_index: usize,
    },
    Sorted {
        current: Option<usize>,
        queue: Vec<usize>,
        queue_min_doc_id: i32,
    },
}

impl<T: DocIDMergerSub> DocIDMerger<T> {
    /// Creates a merger for the given sub-readers.
    ///
    /// Equivalent to `DocIDMerger.of(List<T>, boolean)`, which forwards to the
    /// three-argument [`of`](Self::of) with `maxCount = subs.size()`.
    pub fn new(subs: Vec<T>, index_is_sorted: bool) -> Result<Self> {
        let max_count = subs.len();
        Self::of(subs, max_count, index_is_sorted)
    }

    /// Creates a merger for the given sub-readers, specifying the maximum
    /// number of sub-readers it will ever see.
    ///
    /// Equivalent to `DocIDMerger.of(List<T>, int, boolean)`. Java picks
    /// `SortedDocIDMerger` when the index is sorted and `maxCount > 1`, and
    /// `SequentialDocIDMerger` otherwise; `max_count` is what decides, not the
    /// current length of `subs`, because a reused merger may be reset with more
    /// subs later. Both constructors end with `reset()`.
    pub fn of(subs: Vec<T>, max_count: usize, index_is_sorted: bool) -> Result<Self> {
        let mut merger = Self {
            subs,
            sorted: index_is_sorted && max_count > 1,
            // Java's fields before the constructor's `reset()` assigns them.
            state: MergerState::Sequential {
                current: None,
                next_index: 0,
            },
        };
        merger.reset()?;
        Ok(merger)
    }

    /// Returns every sub-reader handed to this merger, in construction order.
    ///
    /// Java's `DocIDMerger` keeps the caller's `List<Sub>` alive and lets the
    /// caller walk it (for example `MappingMultiPostingsEnum.cost()`); here the
    /// merger owns the subs, so it exposes them instead.
    pub fn subs(&self) -> &[T] {
        &self.subs
    }

    /// Returns the list of sub-readers for the caller to refill before
    /// [`reset`](Self::reset).
    ///
    /// Equivalent to the caller's own reference to the `List<T>` it handed to
    /// `DocIDMerger.of`, which `MappingMultiPostingsEnum.reset` clears and
    /// refills before calling `docIDMerger.reset()`
    /// (`MappingMultiPostingsEnum.java:69-75`).
    pub fn subs_mut(&mut self) -> &mut Vec<T> {
        &mut self.subs
    }

    /// Returns the sub positioned by the most recent [`Self::next_sub`] call,
    /// or `None` once the merge is exhausted.
    ///
    /// Before the first call to [`Self::next_sub`] this reports the first sub,
    /// which is not yet positioned on a document; callers that need Java's
    /// "no current sub yet" state must track it themselves, exactly as
    /// `MappingMultiPostingsEnum` does with its own `current` field.
    pub fn current_sub(&self) -> Option<&T> {
        self.current_index().map(|idx| &self.subs[idx])
    }

    /// Mutable counterpart of [`Self::current_sub`].
    pub fn current_sub_mut(&mut self) -> Option<&mut T> {
        self.current_index().map(|idx| &mut self.subs[idx])
    }

    /// Resets the merger to the beginning of its current list of subs.
    ///
    /// Equivalent to `DocIDMerger.reset()`, the "reuse API, currently only
    /// used by postings during merge" (`DocIDMerger.java:88-89`):
    ///
    /// * `SequentialDocIDMerger.reset()` (`DocIDMerger.java:110-119`) makes the
    ///   first sub current and the second the next;
    /// * `SortedDocIDMerger.reset()` (`DocIDMerger.java:166-184`) empties the
    ///   queue, makes the first sub current with `mappedDocID = -1` — so the
    ///   first [`next_sub`](Self::next_sub) advances it — and queues every
    ///   other sub that still has a mapped document, after positioning it on
    ///   that document.
    ///
    /// An empty list leaves `current` `null` in both kinds
    /// (`DocIDMerger.java:115-117`, `DocIDMerger.java:169-183`), so the next
    /// [`next_sub`](Self::next_sub) reports Java's `NullPointerException`.
    ///
    /// # Errors
    ///
    /// Propagates whatever positioning a sub of a sorted merger raises.
    pub fn reset(&mut self) -> Result<()> {
        self.state = if self.subs.is_empty() {
            if self.sorted {
                // queue.clear(); current = null; setQueueMinDocID()
                MergerState::Sorted {
                    current: None,
                    queue: Vec::new(),
                    queue_min_doc_id: NO_MORE_DOCS,
                }
            } else {
                // current = null; nextIndex = 0
                MergerState::Sequential {
                    current: None,
                    next_index: 0,
                }
            }
        } else if self.sorted {
            let mut queue = Vec::with_capacity(self.subs.len() - 1);
            // by setting mappedDocID = -1, this entry is guaranteed to be the
            // top of the queue so the first call to next() will advance it
            self.subs[0].set_mapped_doc_id(-1);
            for i in 1..self.subs.len() {
                if self.subs[i].next_mapped_doc()? != NO_MORE_DOCS {
                    queue.push(i);
                } // else all docs in this sub were deleted; do not add it to the queue!
            }
            queue.sort_by_key(|&idx| self.subs[idx].mapped_doc_id());
            let queue_min_doc_id = queue
                .first()
                .map(|&idx| self.subs[idx].mapped_doc_id())
                .unwrap_or(NO_MORE_DOCS);
            MergerState::Sorted {
                current: Some(0),
                queue,
                queue_min_doc_id,
            }
        } else {
            MergerState::Sequential {
                current: Some(0),
                next_index: 1,
            }
        };
        Ok(())
    }

    /// Returns the next sub reader in merge order, or `None` when done.
    ///
    /// Equivalent to `DocIDMerger.next()`. Its contract forbids a call after
    /// it has answered `null`; both of Java's mergers then dereference their
    /// `null` `current` (`DocIDMerger.java:123`, `DocIDMerger.java:188`),
    /// as they do on the first call over an empty list, and the
    /// `NullPointerException` is reported here as
    /// [`LuceneErrorKind::IllegalState`](crate::error::LuceneErrorKind::IllegalState) with the JDK's message.
    pub fn next_sub(&mut self) -> Result<Option<&mut T>> {
        match &mut self.state {
            MergerState::Sequential {
                current,
                next_index,
            } => loop {
                let idx = current.ok_or_else(exhausted_merger)?;
                if self.subs[idx].next_mapped_doc()? != NO_MORE_DOCS {
                    return Ok(Some(&mut self.subs[idx]));
                }
                if *next_index >= self.subs.len() {
                    *current = None;
                    return Ok(None);
                }
                *current = Some(*next_index);
                *next_index += 1;
            },
            MergerState::Sorted {
                current,
                queue,
                queue_min_doc_id,
            } => {
                let current_idx = current.ok_or_else(exhausted_merger)?;
                let next_doc = self.subs[current_idx].next_mapped_doc()?;
                if next_doc < *queue_min_doc_id {
                    return Ok(Some(&mut self.subs[current_idx]));
                }

                if next_doc == NO_MORE_DOCS {
                    if queue.is_empty() {
                        *current = None;
                    } else {
                        *current = Some(queue.remove(0));
                    }
                } else {
                    // Replace the top of the queue with current and re-sort.
                    if let Some(top) = queue.first().copied() {
                        let old_top_doc = self.subs[top].mapped_doc_id();
                        assert_eq!(*queue_min_doc_id, old_top_doc);
                        assert!(next_doc > old_top_doc);
                    }
                    if let Some(top) = queue.first_mut() {
                        let previous_top = *top;
                        *top = current_idx;
                        self.subs[current_idx].set_mapped_doc_id(next_doc);
                        *current = Some(previous_top);
                    }
                    queue.sort_by_key(|&idx| self.subs[idx].mapped_doc_id());
                    // `assert a.mappedDocID != b.mappedDocID` in the queue's
                    // `lessThan` (`DocIDMerger.java:151`).
                    debug_assert!(queue.windows(2).all(|pair| {
                        self.subs[pair[0]].mapped_doc_id() != self.subs[pair[1]].mapped_doc_id()
                    }));
                }

                *queue_min_doc_id = queue
                    .first()
                    .map(|&idx| self.subs[idx].mapped_doc_id())
                    .unwrap_or(NO_MORE_DOCS);

                Ok(current.map(|idx| &mut self.subs[idx]))
            }
        }
    }

    /// Returns the index of the sub the last [`next_sub`](Self::next_sub) call
    /// returned, or `None` once the merger is exhausted.
    ///
    /// Java reads the current sub straight off the reference `DocIDMerger.next()`
    /// returns and keeps holding it while it pulls values. Rust's borrow rules do
    /// not allow a merged view to hold that `&mut` across later calls, so the
    /// view records the index instead and reaches the sub through
    /// [`sub`](Self::sub) when it needs a value.
    pub fn current_index(&self) -> Option<usize> {
        match &self.state {
            MergerState::Sequential { current, .. } => *current,
            MergerState::Sorted { current, .. } => *current,
        }
    }

    /// Returns the sub at `index` for reading.
    pub fn sub(&self, index: usize) -> &T {
        &self.subs[index]
    }
}

// -----------------------------------------------------------------------------
// Tests
// -----------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::LuceneErrorKind;
    use crate::util::MatchAllBits;

    struct VecSub {
        docs: Vec<i32>,
        idx: i32,
        map: DocMap,
        mapped: i32,
    }

    impl VecSub {
        fn new(docs: Vec<i32>, map: DocMap) -> Self {
            Self {
                docs,
                idx: -1,
                map,
                mapped: -1,
            }
        }
    }

    impl DocIDMergerSub for VecSub {
        fn next_doc(&mut self) -> Result<i32> {
            self.idx += 1;
            if self.idx as usize >= self.docs.len() {
                Ok(NO_MORE_DOCS)
            } else {
                Ok(self.docs[self.idx as usize])
            }
        }

        fn doc_map(&self) -> &DocMap {
            &self.map
        }

        fn mapped_doc_id(&self) -> i32 {
            self.mapped
        }

        fn set_mapped_doc_id(&mut self, doc_id: i32) {
            self.mapped = doc_id;
        }
    }

    fn drain_merger(merger: &mut DocIDMerger<VecSub>) -> Vec<i32> {
        let mut order = Vec::new();
        while let Some(sub) = merger.next_sub().unwrap() {
            order.push(sub.mapped_doc_id());
        }
        order
    }

    /// Asserts that a step reported the `NullPointerException` both of Java's
    /// mergers raise on their `null` `current`.
    fn assert_npe(step: Result<Option<&mut VecSub>>) {
        let err = match step {
            Err(err) => err,
            Ok(_) => panic!("a merger whose `current` is null must not step"),
        };
        assert_eq!(
            err.to_string(),
            exhausted_merger().to_string(),
            "the JDK's message for `current.nextMappedDoc()`"
        );
    }

    /// Java's `SequentialDocIDMerger.reset()` and `SortedDocIDMerger.reset()`
    /// leave `current` `null` over an empty list (`DocIDMerger.java:115-117`,
    /// `:169-183`), so the first `next()` throws `NullPointerException`
    /// (`DocIDMerger.java:123`, `:188`); it does not answer `null`.
    #[test]
    fn stepping_a_merger_over_no_sub_reports_javas_npe_for_both_kinds() {
        for (max_count, sorted) in [(0, false), (2, false), (0, true), (2, true)] {
            let mut merger: DocIDMerger<VecSub> =
                DocIDMerger::of(Vec::new(), max_count, sorted).unwrap();
            assert!(merger.current_index().is_none());
            assert_npe(merger.next_sub());
        }
    }

    /// `MappingMultiPostingsEnum` builds its merger over an empty list with
    /// `maxCount` = the number of segments, then refills the list and resets
    /// it for every term: the kind `of` chose must survive, as the class of
    /// Java's object does.
    #[test]
    fn a_merger_built_empty_keeps_its_sorted_kind_across_reset() {
        let mut merger: DocIDMerger<VecSub> = DocIDMerger::of(Vec::new(), 2, true).unwrap();
        // Stepping it while its list is empty dereferences Java's `null`
        // `current` (`DocIDMerger.java:188`); `reset` below recovers it.
        assert_npe(merger.next_sub());

        merger
            .subs_mut()
            .push(VecSub::new(vec![0, 1], Arc::new(|doc: i32| doc * 2)));
        merger
            .subs_mut()
            .push(VecSub::new(vec![0, 1], Arc::new(|doc: i32| doc * 2 + 1)));
        merger.reset().unwrap();
        assert_eq!(
            drain_merger(&mut merger),
            vec![0, 1, 2, 3],
            "a SortedDocIDMerger interleaves by mapped doc id"
        );
    }

    #[test]
    fn a_merger_built_for_one_sub_stays_sequential_across_reset() {
        let mut merger: DocIDMerger<VecSub> = DocIDMerger::of(Vec::new(), 1, true).unwrap();
        merger
            .subs_mut()
            .push(VecSub::new(vec![0, 1], Arc::new(|doc: i32| doc * 2 + 1)));
        merger
            .subs_mut()
            .push(VecSub::new(vec![0, 1], Arc::new(|doc: i32| doc * 2)));
        merger.reset().unwrap();
        assert_eq!(
            drain_merger(&mut merger),
            vec![1, 3, 0, 2],
            "`maxCount <= 1` picks SequentialDocIDMerger, which concatenates"
        );
    }

    #[test]
    fn stepping_an_exhausted_merger_reports_javas_npe_for_both_kinds() {
        for sorted in [false, true] {
            let subs = vec![
                VecSub::new(vec![0], identity_doc_map(1, 0)),
                VecSub::new(vec![0], identity_doc_map(1, 1)),
            ];
            let mut merger = DocIDMerger::new(subs, sorted).unwrap();
            assert_eq!(drain_merger(&mut merger), vec![0, 1]);
            let err = match merger.next_sub() {
                Err(err) => err,
                Ok(_) => panic!("an exhausted merger must not be stepped again"),
            };
            assert!(
                err.to_string().contains("because \"this.current\" is null"),
                "sorted={sorted}: {err:?}"
            );
        }
    }

    #[test]
    fn sequential_merger_concatenates_segments() {
        let subs = vec![
            VecSub::new(vec![0, 1, 2], identity_doc_map(3, 0)),
            VecSub::new(vec![0, 1], identity_doc_map(2, 3)),
        ];
        let mut merger = DocIDMerger::new(subs, false).unwrap();
        let mut order = Vec::new();
        while let Some(sub) = merger.next_sub().unwrap() {
            order.push(sub.mapped_doc_id());
        }
        assert_eq!(order, vec![0, 1, 2, 3, 4]);
    }

    #[test]
    fn sequential_merger_skips_deleted_docs() {
        #[derive(Debug)]
        struct SparseBits {
            len: usize,
            deleted: Vec<bool>,
        }
        impl Bits for SparseBits {
            fn get(&self, index: usize) -> bool {
                !self.deleted[index]
            }
            fn length(&self) -> usize {
                self.len
            }
        }
        // First segment: docs 0 and 2 are live, doc 1 is deleted.
        let live_a = Box::new(SparseBits {
            len: 3,
            deleted: vec![false, true, false],
        }) as Box<dyn Bits>;
        // Second segment: all docs live.
        let live_b = Box::new(MatchAllBits::new(2)) as Box<dyn Bits>;
        let subs = vec![
            VecSub::new(vec![0, 1, 2], deletion_doc_map(3, live_a, 0)),
            VecSub::new(vec![0, 1], deletion_doc_map(2, live_b, 2)),
        ];
        let mut merger = DocIDMerger::new(subs, false).unwrap();
        let mut order = Vec::new();
        while let Some(sub) = merger.next_sub().unwrap() {
            order.push(sub.mapped_doc_id());
        }
        assert_eq!(order, vec![0, 1, 2, 3]);
    }

    /// A sub that takes its map and its constant from a merge state, as the
    /// codecs' subs do.
    struct StateSub {
        sub: VecSub,
        doc_base: Option<i32>,
    }

    impl DocIDMergerSub for StateSub {
        fn next_doc(&mut self) -> Result<i32> {
            self.sub.next_doc()
        }
        fn doc_map(&self) -> &DocMap {
            self.sub.doc_map()
        }
        fn doc_base(&self) -> Option<i32> {
            self.doc_base
        }
        fn mapped_doc_id(&self) -> i32 {
            self.sub.mapped_doc_id()
        }
        fn set_mapped_doc_id(&mut self, doc_id: i32) {
            self.sub.set_mapped_doc_id(doc_id);
        }
    }

    /// The merged ids of every document of `state`'s segments, through subs
    /// that know the constants of `state`, and through subs that do not.
    fn merged_ids(state: &MergeState) -> (Vec<i32>, Vec<i32>) {
        let subs = |with_base: bool| -> Vec<StateSub> {
            (0..state.max_docs.len())
                .map(|i| StateSub {
                    sub: VecSub::new(
                        (0..state.max_docs[i]).collect(),
                        Arc::clone(&state.doc_maps[i]),
                    ),
                    doc_base: with_base.then(|| state.doc_base(i)).flatten(),
                })
                .collect()
        };
        let ids = |with_base: bool| {
            let mut merger = DocIDMerger::new(subs(with_base), state.needs_index_sort).unwrap();
            let mut ids = Vec::new();
            while let Some(sub) = merger.next_sub().unwrap() {
                ids.push(sub.mapped_doc_id());
            }
            ids
        };
        (ids(true), ids(false))
    }

    /// The maps of `MergeState.buildDeletionDocMaps` (`MergeState.java:180-212`)
    /// that only add `docBase` answer it, those that go around deletions do
    /// not, and the merge order is the one the maps give.
    #[test]
    fn doc_base_is_known_for_readers_without_deletions_only() {
        let mut deleted = crate::util::FixedBitSet::new(4);
        deleted.set(0);
        deleted.set(2);
        deleted.set(3);
        let live_docs: Vec<Option<Box<dyn Bits>>> = vec![None, Some(Box::new(deleted)), None];
        let (doc_maps, based_doc_maps) =
            MergeState::build_based_deletion_doc_maps(&live_docs, &[2, 4, 3], &[2, 3, 3]);
        let mut state = MergeState::from_fields_producers(Vec::new(), vec![2, 4, 3]);
        state.doc_maps = doc_maps;
        state.based_doc_maps = based_doc_maps;
        assert_eq!(
            (0..4).map(|i| state.doc_base(i)).collect::<Vec<_>>(),
            vec![Some(0), None, Some(5), None]
        );
        assert_eq!(
            (0..4).map(|d| (state.doc_maps[1])(d)).collect::<Vec<_>>(),
            vec![2, -1, 3, 4]
        );
        let expected: Vec<i32> = (0..8).collect();
        assert_eq!(merged_ids(&state), (expected.clone(), expected.clone()));
        assert_eq!(merged_ids(&state.clone()).0, expected);
    }

    /// `docMaps` is a public field: a constant recorded for one map is never
    /// used for the map that replaced it, wherever the first one went.
    #[test]
    fn a_replaced_doc_map_is_the_one_the_merge_reads() {
        let live_docs: Vec<Option<Box<dyn Bits>>> = vec![None, None, None];
        let (doc_maps, based_doc_maps) =
            MergeState::build_based_deletion_doc_maps(&live_docs, &[2, 2, 2], &[2, 2, 2]);
        let mut state = MergeState::from_fields_producers(Vec::new(), vec![2, 2, 2]);
        state.doc_maps = doc_maps;
        state.based_doc_maps = based_doc_maps;
        state.needs_index_sort = true;

        state.doc_maps.swap(0, 1);
        state.doc_maps[2] = Arc::new(|doc: i32| if doc == 0 { -1 } else { 4 });
        assert_eq!(
            (0..3).map(|i| state.doc_base(i)).collect::<Vec<_>>(),
            vec![None; 3]
        );
        let expected: Vec<i32> = (0..5).collect();
        assert_eq!(merged_ids(&state), (expected.clone(), expected));

        state.doc_maps.clear();
        assert_eq!(state.doc_base(0), None);
    }

    #[test]
    fn sorted_merger_interleaves_by_mapped_id() {
        // Sub 0 maps docs 0,1,2 -> 0,2,4 (even)
        // Sub 1 maps docs 0,1,2 -> 1,3,5 (odd)
        let subs = vec![
            VecSub::new(vec![0, 1, 2], Arc::new(|doc: i32| doc * 2)),
            VecSub::new(vec![0, 1, 2], Arc::new(|doc: i32| doc * 2 + 1)),
        ];
        let mut merger = DocIDMerger::new(subs, true).unwrap();
        let mut order = Vec::new();
        while let Some(sub) = merger.next_sub().unwrap() {
            order.push(sub.mapped_doc_id());
        }
        assert_eq!(order, vec![0, 1, 2, 3, 4, 5]);
    }

    #[test]
    fn single_sub_sorted_is_sequential() {
        // A single sub in sorted mode still follows the sub's own order.
        let subs = vec![VecSub::new(vec![0, 2, 3], identity_doc_map(4, 0))];
        let mut merger = DocIDMerger::new(subs, true).unwrap();
        let mut order = Vec::new();
        while let Some(sub) = merger.next_sub().unwrap() {
            order.push(sub.mapped_doc_id());
        }
        assert_eq!(order, vec![0, 2, 3]);
    }

    #[test]
    fn current_sub_tracks_the_sub_returned_by_the_last_step() {
        let subs = vec![
            VecSub::new(vec![0, 1], identity_doc_map(2, 0)),
            VecSub::new(vec![0], identity_doc_map(1, 2)),
        ];
        let mut merger = DocIDMerger::new(subs, false).unwrap();
        assert_eq!(merger.subs().len(), 2);

        assert_eq!(merger.next_sub().unwrap().unwrap().mapped_doc_id(), 0);
        assert_eq!(merger.current_sub().unwrap().mapped_doc_id(), 0);
        assert_eq!(merger.next_sub().unwrap().unwrap().mapped_doc_id(), 1);
        assert_eq!(merger.next_sub().unwrap().unwrap().mapped_doc_id(), 2);
        assert_eq!(
            merger.current_sub_mut().unwrap().mapped_doc_id(),
            2,
            "the mutable accessor sees the same sub"
        );
        assert!(merger.next_sub().unwrap().is_none());
        assert!(
            merger.current_sub().is_none(),
            "an exhausted merger has no current sub"
        );
    }

    #[test]
    fn current_sub_is_none_for_an_empty_merger() {
        let subs: Vec<VecSub> = vec![];
        let merger = DocIDMerger::new(subs, false).unwrap();
        assert!(merger.current_sub().is_none());
        assert!(merger.subs().is_empty());
    }

    #[test]
    fn deletion_doc_map_skips_unmapped() {
        #[derive(Debug)]
        struct SparseBits {
            len: usize,
            deleted: Vec<bool>,
        }
        impl Bits for SparseBits {
            fn get(&self, index: usize) -> bool {
                !self.deleted[index]
            }
            fn length(&self) -> usize {
                self.len
            }
        }
        let bits = Box::new(SparseBits {
            len: 5,
            deleted: vec![false, true, false, false, true],
        }) as Box<dyn Bits>;
        let map = deletion_doc_map(5, bits, 10);
        assert_eq!(map(0), 10);
        assert_eq!(map(1), -1);
        assert_eq!(map(2), 11);
        assert_eq!(map(3), 12);
        assert_eq!(map(4), -1);
    }

    /// `MergeState.checkAborted()` (`MergeState.java:247-251`) is a no-op
    /// without a `oneMerge`, and otherwise throws once the writer has aborted
    /// that merge (`MergePolicy.java:406-410`), even through a clone of it.
    #[test]
    fn check_aborted_fails_once_the_merge_is_aborted() {
        use crate::index::SegmentCommitInfo;
        use crate::store::{ByteBuffersDirectory, Directory};
        use crate::util::Version;

        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::default());
        let info = SegmentInfo::new(
            dir,
            Version::LUCENE_10_5_0,
            Some(Version::LUCENE_10_5_0),
            "_0".to_string(),
            1,
            false,
            false,
            Arc::new(crate::codecs::Lucene104Codec::new()),
            std::collections::HashMap::new(),
            [0u8; crate::util::string_helper::ID_LENGTH],
            std::collections::HashMap::new(),
            None,
        )
        .unwrap();
        let commit = SegmentCommitInfo::new(info, 0, 0, -1, -1, -1, [0u8; 16]).unwrap();
        let merge = OneMerge::new(vec![commit]).unwrap();

        let mut state = MergeState::from_fields_producers(vec![None], vec![1]);
        state.check_aborted().unwrap();
        state.one_merge = Some(merge.clone());
        state.check_aborted().unwrap();

        merge.set_aborted();
        match state.check_aborted() {
            Err(error) if matches!(error.kind, LuceneErrorKind::MergeAborted(_)) => {
                // `MergeAbortedException.getMessage()`, with nothing added.
                let message = error.to_string();
                assert_eq!(message, format!("merge is aborted: {}", merge.seg_string()));
                assert!(message.ends_with(" [ABORTED]"), "{message}");
            }
            other => panic!("expected MergeAborted, got {other:?}"),
        }

        state.one_merge = None;
        state.check_aborted().unwrap();
    }
}
