//! Collectors, ported from `org.apache.lucene.search.Collector`,
//! `LeafCollector`, `CollectorManager`, `SimpleCollector`, `FilterCollector`
//! and `FilterLeafCollector`.
//!
//! # Adaptation: where the `Scorable` lives
//!
//! In Java a [`LeafCollector`] keeps the [`Scorable`] handed to
//! `setScorer(Scorable)` in a field and reads it back from `collect(int)`. That
//! is an alias: the bulk scorer driving iteration and the collector reading
//! scores both hold the same live object, and both mutate it.
//!
//! Rust forbids that aliasing, so the scorable is *passed* to every collection
//! call instead of being stored: [`LeafCollector::set_scorer`] still exists and
//! is still called once before collection, exactly where Java calls it — a
//! collector that reacts to the scorer at that point (for instance by calling
//! [`Scorable::set_min_competitive_score`]) behaves identically — but
//! [`LeafCollector::collect`] takes the scorable as a second argument. Nothing
//! else about the contract changes: the scorable is the same object Java would
//! have stored, positioned on the document being collected.
//!
//! [`Scorable`]: crate::search::Scorable

#![deny(unsafe_code)]

use std::sync::Arc;

use crate::error::Result;
use crate::index::LeafReaderContext;
use crate::search::collection_terminated_exception::CollectionResult;
use crate::search::comparators::UpdateableDocIdSetIterator;
use crate::search::doc_id_set_iterator::DocIdSetIterator;
use crate::search::doc_id_stream::{DocIdStream, RangeDocIdStream};
use crate::search::scorable::Scorable;
use crate::search::score_mode::ScoreMode;
use crate::search::weight::Weight;
use crate::util::FixedBitSet;

/// Gathers raw results from a search, implementing sorting, custom result
/// filtering, collation and the like.
///
/// Equivalent to `org.apache.lucene.search.Collector`.
pub trait Collector {
    /// This collector as [`Any`](std::any::Any), for the `instanceof` tests
    /// and casts Java code makes on a `Collector` (`TestCollectorManager`
    /// casts to `MultiCollector` and to its own collector class).
    ///
    /// **This has no counterpart in Lucene 10.6.1.** Java tests the run-time
    /// class of any object; a Rust trait object exposes its concrete type only
    /// through `Any`, which an implementation opts into by returning
    /// `Some(self)`. The default, `None`, answers `false` to every such test.
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        None
    }

    /// Creates a new [`LeafCollector`] to collect the given context.
    ///
    /// Equivalent to `Collector.getLeafCollector(LeafReaderContext)`.
    ///
    /// **Divergence from Lucene 10.6.1.** Java's leaf collector is usually an
    /// inner class holding a live reference to its parent collector, which
    /// outlives the call. Here it borrows the parent for as long as it lives,
    /// which is what Rust requires to express the same object graph and is
    /// exactly how [`IndexSearcher`](crate::search::IndexSearcher) uses it: one
    /// leaf collector at a time, dropped before the next leaf.
    ///
    /// # Errors
    ///
    /// Returns
    /// [`CollectionTerminated`](crate::search::CollectionError::CollectionTerminated)
    /// when there is no document of interest in this reader context, so that
    /// the searcher skips the leaf; propagates any I/O error otherwise.
    fn get_leaf_collector<'a>(
        &'a mut self,
        context: &LeafReaderContext,
    ) -> CollectionResult<Box<dyn LeafCollector + 'a>>;

    /// Indicates what features are required from the scorer.
    ///
    /// Equivalent to `Collector.scoreMode()`.
    fn score_mode(&self) -> ScoreMode;

    /// Sets the [`Weight`] that will be used to produce scorers feeding the
    /// [`LeafCollector`]s.
    ///
    /// Equivalent to `Collector.setWeight(Weight)`, a no-op by default. This is
    /// typically useful to have access to [`Weight::count`] from
    /// [`Collector::get_leaf_collector`].
    fn set_weight(&mut self, _weight: Arc<dyn Weight>) {}
}

impl<T: Collector + ?Sized> Collector for Box<T> {
    /// The box is a Rust handle Java does not have: the boxed collector is the
    /// object Java's `instanceof` and casts test.
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        (**self).as_any()
    }

    fn get_leaf_collector<'a>(
        &'a mut self,
        context: &LeafReaderContext,
    ) -> CollectionResult<Box<dyn LeafCollector + 'a>> {
        (**self).get_leaf_collector(context)
    }

    fn score_mode(&self) -> ScoreMode {
        (**self).score_mode()
    }

    fn set_weight(&mut self, weight: Arc<dyn Weight>) {
        (**self).set_weight(weight);
    }
}

/// The iterator [`LeafCollector::competitive_iterator`] and
/// [`LeafFieldComparator::competitive_iterator`](crate::search::LeafFieldComparator::competitive_iterator)
/// hand out: Java's `DocIdSetIterator` reference.
///
/// Java returns the comparator's own iterator object, the same one on every
/// call (`TopFieldCollector.java:146-148`). A comparator's iterator is a shared
/// handle here ([`UpdateableDocIdSetIterator`]), so another handle onto it
/// costs one reference-count increment; any other iterator is owned. Either
/// way the value is a [`DocIdSetIterator`] that delegates every call to the
/// iterator it holds.
pub enum CompetitiveIterator {
    /// A handle onto a comparator's updateable iterator.
    // PERF: handed out without a box; Java's callers ask for the iterator once
    // per scored window (`ConstantScoreBulkScorer.java:68`, `Weight.java:255`).
    Updateable(UpdateableDocIdSetIterator),
    /// Any other iterator, owned.
    Boxed(Box<dyn DocIdSetIterator>),
}

impl CompetitiveIterator {
    /// The iterator as an owned trait object.
    pub fn into_boxed(self) -> Box<dyn DocIdSetIterator> {
        match self {
            CompetitiveIterator::Updateable(iterator) => Box::new(iterator),
            CompetitiveIterator::Boxed(iterator) => iterator,
        }
    }

    fn inner(&self) -> &dyn DocIdSetIterator {
        match self {
            CompetitiveIterator::Updateable(iterator) => iterator,
            CompetitiveIterator::Boxed(iterator) => &**iterator,
        }
    }

    fn inner_mut(&mut self) -> &mut dyn DocIdSetIterator {
        match self {
            CompetitiveIterator::Updateable(iterator) => iterator,
            CompetitiveIterator::Boxed(iterator) => &mut **iterator,
        }
    }
}

impl From<Box<dyn DocIdSetIterator>> for CompetitiveIterator {
    fn from(iterator: Box<dyn DocIdSetIterator>) -> Self {
        CompetitiveIterator::Boxed(iterator)
    }
}

impl From<UpdateableDocIdSetIterator> for CompetitiveIterator {
    fn from(iterator: UpdateableDocIdSetIterator) -> Self {
        CompetitiveIterator::Updateable(iterator)
    }
}

impl DocIdSetIterator for CompetitiveIterator {
    fn java_to_string(&self) -> String {
        self.inner().java_to_string()
    }

    fn wraps_two_phase_iterator(&self) -> bool {
        self.inner().wraps_two_phase_iterator()
    }

    fn doc_id(&self) -> i32 {
        self.inner().doc_id()
    }

    fn next_doc(&mut self) -> Result<i32> {
        self.inner_mut().next_doc()
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        self.inner_mut().advance(target)
    }

    fn cost(&self) -> i64 {
        self.inner().cost()
    }

    fn slow_advance(&mut self, target: i32) -> Result<i32> {
        self.inner_mut().slow_advance(target)
    }

    fn into_bit_set(&mut self, up_to: i32, bit_set: &mut FixedBitSet, offset: i32) -> Result<()> {
        self.inner_mut().into_bit_set(up_to, bit_set, offset)
    }

    fn into_array(&mut self, up_to: i32, docs: &mut [i32]) -> Result<usize> {
        self.inner_mut().into_array(up_to, docs)
    }

    fn doc_id_run_end(&mut self) -> Result<i32> {
        self.inner_mut().doc_id_run_end()
    }

    fn disi_as_any(&self) -> Option<&dyn std::any::Any> {
        self.inner().disi_as_any()
    }

    fn disi_as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        self.inner_mut().disi_as_any_mut()
    }

    fn disi_into_any(self: Box<Self>) -> Option<Box<dyn std::any::Any>> {
        self.into_boxed().disi_into_any()
    }
}

/// Decouples the score from the collected doc: the score computation is skipped
/// entirely if it is not needed.
///
/// Equivalent to `org.apache.lucene.search.LeafCollector`. See the module
/// documentation for how the [`Scorable`] reaches the collection calls.
///
/// The doc passed to [`collect`](Self::collect) is relative to the current
/// reader. A collector that needs to resolve it into the doc ID space of the
/// top-level reader must re-base it by recording the doc base of the
/// [`LeafReaderContext`] passed to
/// [`Collector::get_leaf_collector`].
pub trait LeafCollector {
    /// Called before successive calls to [`collect`](Self::collect).
    ///
    /// Equivalent to `LeafCollector.setScorer(Scorable)`.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while preparing for collection.
    fn set_scorer(&mut self, scorer: &mut dyn Scorable) -> Result<()>;

    /// Called once for every document matching a query, with the unbased
    /// document number.
    ///
    /// Equivalent to `LeafCollector.collect(int)`, plus the scorable that Java
    /// would have stored in [`set_scorer`](Self::set_scorer).
    ///
    /// This is called in an inner search loop; for good search performance
    /// implementations of this method should not read stored fields on every
    /// hit, which can slow searches by an order of magnitude or more.
    ///
    /// # Errors
    ///
    /// Returns
    /// [`CollectionTerminated`](crate::search::CollectionError::CollectionTerminated)
    /// to end collection of the current leaf early; propagates any I/O error
    /// otherwise.
    fn collect(&mut self, doc: i32, scorer: &mut dyn Scorable) -> CollectionResult<()>;

    /// Collects a range of doc IDs, between `min` inclusive and `max`
    /// exclusive. `max` is guaranteed to be greater than `min`.
    ///
    /// Equivalent to `LeafCollector.collectRange(int, int)`, whose default
    /// delegates to [`collect_stream`](Self::collect_stream) over a range
    /// stream. Overriding it is typically useful to take advantage of
    /// pre-aggregated data exposed in a
    /// [`DocValuesSkipper`](crate::index::DocValuesSkipper).
    ///
    /// The position of `scorer` is undefined within this method. Overrides must
    /// not call [`Scorable::score`], and if the scorable is a
    /// [`Scorer`](crate::search::Scorer) must not assume its doc ID corresponds
    /// to any document being collected. Use [`collect`](Self::collect) if
    /// per-document scores are needed.
    ///
    /// # Errors
    ///
    /// As [`collect`](Self::collect).
    fn collect_range(
        &mut self,
        min: i32,
        max: i32,
        scorer: &mut dyn Scorable,
    ) -> CollectionResult<()> {
        let mut stream = RangeDocIdStream::new(min, max)?;
        self.collect_stream(&mut stream, scorer)
    }

    /// Bulk-collects doc IDs.
    ///
    /// Equivalent to `LeafCollector.collect(DocIdStream)`, whose default calls
    /// `stream.forEach(this::collect)`. Rust has no overloading, so the name
    /// carries a `_stream` suffix.
    ///
    /// The provided stream may be reused across calls and should be consumed
    /// immediately. It typically only holds a small subset of the query
    /// matches, so this method may be called multiple times per segment. As
    /// with [`collect`](Self::collect), doc IDs are collected in order, and
    /// callers may freely mix calls to the two methods.
    ///
    /// The position of `scorer` is undefined within this method; see
    /// [`collect_range`](Self::collect_range).
    ///
    /// # Errors
    ///
    /// As [`collect`](Self::collect).
    fn collect_stream(
        &mut self,
        stream: &mut dyn DocIdStream,
        scorer: &mut dyn Scorable,
    ) -> CollectionResult<()> {
        let mut consumer = |doc: i32| self.collect(doc, &mut *scorer);
        stream.for_each(&mut consumer)
    }

    /// Internal hook: the per-document loop of
    /// `BooleanScorer.scoreWindowSingleScorer` (`BooleanScorer.java:284-289`),
    /// run by the collector itself. Not part of Lucene's API; not meant to be
    /// overridden.
    ///
    /// ```java
    /// for (; doc < end; doc = it.nextDoc()) {
    ///   if (acceptDocs == null || acceptDocs.get(doc)) {
    ///     collector.collect(doc);
    ///   }
    /// }
    /// ```
    ///
    /// Starting on `doc`, it calls [`collect`](Self::collect) for every
    /// document of `scorer`'s iterator below `end` that `accept_docs`
    /// accepts, and returns the first document at or past `end`. The calls
    /// are exactly Java's: one `collect(doc)` per accepted document, in
    /// order, with the scorer positioned on it.
    ///
    /// **Internal deviation from Lucene 10.6.1 (user decision P1, sprint 21).**
    /// Java's loop sits in `BooleanScorer`; its call to `collect` is
    /// monomorphic and the JIT inlines it. In Rust that call is a dynamic
    /// call per document. This default method is compiled once per collector
    /// type, so inside it `collect` is a static, inlinable call: the window
    /// pays one dynamic call instead of one per document. Behaviour, call
    /// order and arguments are unchanged.
    ///
    /// When the scorer is a [`TermScorer`](crate::search::TermScorer), the
    /// loop also hoists the iterator as Java's `it = w.iterator`
    /// (`BooleanScorer.java:279`): `TermScorer::iterator` is then a static,
    /// inlined call, and `nextDoc` on the core's block postings is static too
    /// (`TermScorer::next_doc_in_window`), as Java's JIT inlines both. The
    /// scorer handed to `collect` is the same `TermScorer` either way.
    ///
    /// # Errors
    ///
    /// As [`collect`](Self::collect), and any I/O error raised while
    /// advancing the iterator.
    #[doc(hidden)]
    fn collect_single_scorer_window(
        &mut self,
        scorer: &mut dyn crate::search::scorer::Scorer,
        accept_docs: Option<&dyn crate::util::Bits>,
        mut doc: i32,
        end: i32,
    ) -> CollectionResult<i32> {
        // PERF: `self.collect` is statically dispatched here (see the doc).
        // A `TermScorer` (found once per window) is iterated through its
        // concrete type, so the per-document `iterator()` call is static.
        if let Some(term) = scorer
            .as_any_mut()
            .and_then(|any| any.downcast_mut::<crate::search::TermScorer>())
        {
            while doc < end {
                if accept_docs.is_none_or(|bits| bits.get(doc as usize)) {
                    self.collect(
                        doc,
                        &mut crate::search::scorer::ScorerAsScorable::new(&mut *term),
                    )?;
                }
                doc = term.next_doc_in_window()?;
            }
            return Ok(doc);
        }
        while doc < end {
            if accept_docs.is_none_or(|bits| bits.get(doc as usize)) {
                self.collect(
                    doc,
                    &mut crate::search::scorer::ScorerAsScorable::new(&mut *scorer),
                )?;
            }
            doc = scorer.iterator().next_doc()?;
        }
        Ok(doc)
    }

    /// Optionally returns an iterator over competitive documents.
    ///
    /// Equivalent to `LeafCollector.competitiveIterator()`, which returns
    /// `null` by default — interpreted as "this collector provides no
    /// competitive iterator". Collectors should delegate this method to their
    /// comparators when those provide skipping over non-competitive docs.
    ///
    /// **Divergence from Lucene 10.6.1.** Java returns a live view onto the
    /// collector's own state, which the caller then advances while also calling
    /// back into the collector. Rust cannot hand out that alias, so the
    /// iterator is returned by value; a collector whose competitive iterator
    /// must observe its comparators has to share that state explicitly.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while building the iterator.
    fn competitive_iterator(&mut self) -> Result<Option<CompetitiveIterator>> {
        Ok(None)
    }

    /// Hook called once the leaf associated with this collector has finished
    /// collecting successfully, including when collection was terminated early.
    ///
    /// Equivalent to `LeafCollector.finish()`, which does nothing by default.
    /// It is typically useful to compile data collected on this leaf, for
    /// instance to convert facet counts on leaf ordinals into facet counts on
    /// global ordinals. It is called at most once per leaf collector instance.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while finishing the leaf.
    fn finish(&mut self) -> Result<()> {
        Ok(())
    }
}

impl<T: LeafCollector + ?Sized> LeafCollector for &mut T {
    fn set_scorer(&mut self, scorer: &mut dyn Scorable) -> Result<()> {
        (**self).set_scorer(scorer)
    }

    fn collect(&mut self, doc: i32, scorer: &mut dyn Scorable) -> CollectionResult<()> {
        (**self).collect(doc, scorer)
    }

    fn collect_range(
        &mut self,
        min: i32,
        max: i32,
        scorer: &mut dyn Scorable,
    ) -> CollectionResult<()> {
        (**self).collect_range(min, max, scorer)
    }

    fn collect_stream(
        &mut self,
        stream: &mut dyn DocIdStream,
        scorer: &mut dyn Scorable,
    ) -> CollectionResult<()> {
        (**self).collect_stream(stream, scorer)
    }

    fn competitive_iterator(&mut self) -> Result<Option<CompetitiveIterator>> {
        (**self).competitive_iterator()
    }

    fn finish(&mut self) -> Result<()> {
        (**self).finish()
    }
}

/// Port of `org.apache.lucene.search.CollectorManager`.
///
/// A manager of collectors, used to parallelise the execution of a search
/// request.
///
/// Equivalent to `org.apache.lucene.search.CollectorManager<C extends
/// Collector, T>`; the two Java type parameters become the associated types
/// [`Collector`](CollectorManager::Collector) and
/// [`Output`](CollectorManager::Output).
///
/// Multiple [`LeafCollector`]s may be requested for the same
/// [`LeafReaderContext`] across the different collectors returned by
/// [`new_collector`](Self::new_collector). Any computation that must happen
/// once per segment therefore requires specific handling in the manager,
/// because the collection of an entire segment may be split across threads.
pub trait CollectorManager {
    /// The collector type this manager produces.
    type Collector: Collector;

    /// The type the individual collections reduce to.
    type Output;

    /// Returns a new collector. This must return a different instance on each
    /// call.
    ///
    /// Equivalent to `CollectorManager.newCollector()`.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while creating the collector.
    fn new_collector(&self) -> Result<Self::Collector>;

    /// Reduces the results of the individual collectors into a meaningful
    /// result. This must be called after collection has finished on all the
    /// provided collectors.
    ///
    /// Equivalent to `CollectorManager.reduce(Collection<C>)`.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while reducing.
    fn reduce(&self, collectors: Vec<Self::Collector>) -> Result<Self::Output>;
}

/// The behaviour a [`SimpleCollector`] is built from.
///
/// Equivalent to what a Java subclass of
/// `org.apache.lucene.search.SimpleCollector` overrides. Java expresses
/// "collector and leaf collector in one object" by having the abstract class
/// implement both interfaces and return `this` from `getLeafCollector`; Rust
/// has no implementation inheritance, so the collecting half is this trait and
/// [`SimpleCollector`] supplies the `Collector` half around it.
pub trait SimpleCollectorImpl: LeafCollector {
    // `SimpleCollector.collect(int)` is the `LeafCollector::collect` this
    // trait's supertrait already requires. Java redeclares it abstract only so
    // that the javadoc is inherited on subclasses, which the `@Override`
    // comment above it states; it carries no behaviour of its own.

    /// Indicates what features are required from the scorer.
    ///
    /// Equivalent to `Collector.scoreMode()`, which `SimpleCollector` leaves
    /// abstract.
    fn score_mode(&self) -> ScoreMode;

    /// Called before collecting `context`.
    ///
    /// Equivalent to `SimpleCollector.doSetNextReader(LeafReaderContext)`,
    /// which does nothing by default.
    ///
    /// # Errors
    ///
    /// Returns
    /// [`CollectionError::CollectionTerminated`](crate::search::CollectionError::CollectionTerminated)
    /// when this collector does not need the documents of the leaf — Java
    /// throws `CollectionTerminatedException`, and the searcher goes on with
    /// the next leaf — and propagates any I/O error raised while preparing for
    /// the leaf.
    fn do_set_next_reader(&mut self, _context: &LeafReaderContext) -> CollectionResult<()> {
        Ok(())
    }

    /// Sets the weight that will produce the scorers feeding this collector.
    ///
    /// Equivalent to `Collector.setWeight(Weight)`.
    fn set_weight(&mut self, _weight: Arc<dyn Weight>) {}
}

/// Base [`Collector`] implementation that collects every context with a single
/// leaf collector: itself.
///
/// Equivalent to `org.apache.lucene.search.SimpleCollector`. Supply the
/// collecting behaviour as a [`SimpleCollectorImpl`] and wrap it here.
#[derive(Debug, Clone, Copy, Default)]
pub struct SimpleCollector<T: SimpleCollectorImpl> {
    inner: T,
}

impl<T: SimpleCollectorImpl> SimpleCollector<T> {
    /// Wraps the given collecting behaviour.
    pub fn new(inner: T) -> Self {
        Self { inner }
    }
}

impl<T: SimpleCollectorImpl> Collector for SimpleCollector<T> {
    fn get_leaf_collector<'a>(
        &'a mut self,
        context: &LeafReaderContext,
    ) -> CollectionResult<Box<dyn LeafCollector + 'a>> {
        self.inner.do_set_next_reader(context)?;
        Ok(Box::new(&mut self.inner))
    }

    fn score_mode(&self) -> ScoreMode {
        self.inner.score_mode()
    }

    fn set_weight(&mut self, weight: Arc<dyn Weight>) {
        self.inner.set_weight(weight);
    }
}

/// [`Collector`] delegator.
///
/// Equivalent to `org.apache.lucene.search.FilterCollector`, which delegates
/// every method to the wrapped collector. Java leaves the class abstract so
/// that a subclass must exist to change something; Rust composition makes the
/// wrapper concrete and a "subclass" is a type that holds one.
#[derive(Debug, Clone, Copy, Default)]
pub struct FilterCollector<C: Collector> {
    /// The wrapped collector.
    ///
    /// Equivalent to the `protected final Collector in` field.
    pub inner: C,
}

impl<C: Collector> FilterCollector<C> {
    /// Wraps the given collector.
    ///
    /// Equivalent to `new FilterCollector(Collector)`.
    pub fn new(inner: C) -> Self {
        Self { inner }
    }

    /// Unwraps this collector.
    pub fn into_inner(self) -> C {
        self.inner
    }
}

impl<C: Collector + std::fmt::Display> std::fmt::Display for FilterCollector<C> {
    /// Equivalent to `FilterCollector.toString()`, which is
    /// `getClass().getSimpleName() + "(" + in + ")"`.
    ///
    /// Java's class is abstract, so the simple name it prints is always that of
    /// a subclass — empty for the anonymous ones. Here the type is concrete and
    /// a "subclass" is a type that holds one, so the name is always
    /// `FilterCollector`, which is what Java prints for a runtime class that is
    /// `FilterCollector` itself.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "FilterCollector({})", self.inner)
    }
}

impl<C: Collector> Collector for FilterCollector<C> {
    fn get_leaf_collector<'a>(
        &'a mut self,
        context: &LeafReaderContext,
    ) -> CollectionResult<Box<dyn LeafCollector + 'a>> {
        self.inner.get_leaf_collector(context)
    }

    fn score_mode(&self) -> ScoreMode {
        self.inner.score_mode()
    }

    fn set_weight(&mut self, weight: Arc<dyn Weight>) {
        self.inner.set_weight(weight);
    }
}

/// [`LeafCollector`] delegator.
///
/// Equivalent to `org.apache.lucene.search.FilterLeafCollector`. Note that Java
/// overrides only `setScorer`, `collect` and `finish`: the bulk collection
/// paths and `competitiveIterator()` keep [`LeafCollector`]'s defaults rather
/// than delegating, and this port reproduces that exactly.
#[derive(Debug, Clone, Copy, Default)]
pub struct FilterLeafCollector<L: LeafCollector> {
    /// The wrapped leaf collector.
    ///
    /// Equivalent to the `protected final LeafCollector in` field.
    pub inner: L,
}

impl<L: LeafCollector> FilterLeafCollector<L> {
    /// Wraps the given leaf collector.
    ///
    /// Equivalent to `new FilterLeafCollector(LeafCollector)`.
    pub fn new(inner: L) -> Self {
        Self { inner }
    }
}

impl<L: LeafCollector + std::fmt::Display> std::fmt::Display for FilterLeafCollector<L> {
    /// Equivalent to `FilterLeafCollector.toString()`, which is
    /// `getClass().getSimpleName() + "(" + in + ")"` with `FilterLeafCollector`
    /// substituted when the simple name is empty — the case of Java's anonymous
    /// subclasses. This port has one concrete type, whose name is exactly the
    /// substitute, so both of Java's branches produce the same text here.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "FilterLeafCollector({})", self.inner)
    }
}

impl<L: LeafCollector> LeafCollector for FilterLeafCollector<L> {
    fn set_scorer(&mut self, scorer: &mut dyn Scorable) -> Result<()> {
        self.inner.set_scorer(scorer)
    }

    fn collect(&mut self, doc: i32, scorer: &mut dyn Scorable) -> CollectionResult<()> {
        self.inner.collect(doc, scorer)
    }

    fn finish(&mut self) -> Result<()> {
        self.inner.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::doc_id_set_iterator::{range, NO_MORE_DOCS};

    /// The comparator's handle is handed out as is: the collector's view and
    /// the comparator's are one iterator, as Java's single object is
    /// (`TopFieldCollector.java:146-148`), and an update the comparator makes
    /// is seen through it.
    #[test]
    fn an_updateable_competitive_iterator_is_the_comparators_own() {
        let own = UpdateableDocIdSetIterator::new();
        own.update(Box::new(range(2, 6).unwrap()));
        let mut handed_out = CompetitiveIterator::from(own.clone());
        assert!(matches!(handed_out, CompetitiveIterator::Updateable(_)));
        assert_eq!(handed_out.next_doc().unwrap(), 2);
        assert_eq!(own.doc_id(), 2, "the comparator sees the collector's move");
        own.update(Box::new(range(4, 5).unwrap()));
        assert_eq!(handed_out.advance(3).unwrap(), 4);
        assert_eq!(handed_out.next_doc().unwrap(), NO_MORE_DOCS);
    }

    /// Any other iterator is owned and every call reaches it.
    #[test]
    fn a_boxed_competitive_iterator_delegates_every_call() {
        let mut it =
            CompetitiveIterator::from(Box::new(range(1, 4).unwrap()) as Box<dyn DocIdSetIterator>);
        assert_eq!(it.cost(), 3);
        assert_eq!(it.doc_id(), -1);
        assert_eq!(it.advance(2).unwrap(), 2);
        assert_eq!(it.doc_id_run_end().unwrap(), 4);
        assert_eq!(it.next_doc().unwrap(), 3);
        let boxed = it.into_boxed();
        assert_eq!(boxed.doc_id(), 3);
    }
}
