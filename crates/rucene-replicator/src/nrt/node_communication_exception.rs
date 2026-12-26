//! Port of `org.apache.lucene.replicator.nrt.NodeCommunicationException`.

use std::sync::Arc;

use rucene::error::{JavaThrowable, LuceneError, LuceneErrorKind};

/// Should be thrown by subclasses of [`PrimaryNode`](super::PrimaryNode) and
/// [`ReplicaNode`](super::ReplicaNode) if a non-fatal exception occurred while
/// communicating between nodes.
///
/// Equivalent to `NodeCommunicationException`
/// (`NodeCommunicationException.java:26`), a `RuntimeException`. It is raised
/// as the [`LuceneError`] it converts into; [`is_instance`](Self::is_instance)
/// is what `catch (NodeCommunicationException nce)` tests.
#[derive(Debug, Clone)]
pub struct NodeCommunicationException {
    when: String,
    cause: Arc<LuceneError>,
}

impl NodeCommunicationException {
    /// Equivalent to `NodeCommunicationException(String, Throwable)`
    /// (`NodeCommunicationException.java:27`). Java asserts that the cause is
    /// not `null`; the type says so here.
    pub fn new(when: impl Into<String>, cause: Arc<LuceneError>) -> Self {
        Self {
            when: when.into(),
            cause,
        }
    }

    /// `error instanceof NodeCommunicationException`.
    pub fn is_instance(error: &LuceneError) -> bool {
        matches!(error.kind(), LuceneErrorKind::Throwable(throwable)
            if throwable.as_any().is::<NodeCommunicationException>())
    }
}

impl JavaThrowable for NodeCommunicationException {
    fn java_class(&self) -> &'static str {
        "org.apache.lucene.replicator.nrt.NodeCommunicationException"
    }

    fn get_message(&self) -> Option<&str> {
        Some(&self.when)
    }

    fn get_cause(&self) -> Option<&Arc<LuceneError>> {
        Some(&self.cause)
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl From<NodeCommunicationException> for LuceneError {
    fn from(exception: NodeCommunicationException) -> Self {
        LuceneErrorKind::Throwable(Arc::new(exception)).into()
    }
}
