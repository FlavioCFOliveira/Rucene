//! Near-real-time replication framework.
//!
//! Equivalent to the package `org.apache.lucene.replicator.nrt`.
//!
//! # Abstract classes
//!
//! `Node`, `PrimaryNode`, `ReplicaNode` and `CopyJob` are abstract classes in
//! Java. Here each is a trait and a core struct holding the Java fields
//! ([`NodeCore`], [`PrimaryNodeCore`], [`ReplicaNodeCore`], [`CopyJobCore`]).
//! A subclass owns the core and returns it from the trait's `*_core` method,
//! implements the abstract methods, and may override the provided ones. The
//! concrete methods an override may call as `super.method(…)` have their body
//! in a public function of the class's module: [`replica_node::close`] is
//! `super.close()` of a `ReplicaNode` subclass.
//!
//! # Construction
//!
//! The Java constructors hand `this` out before the subclass is built. Here a
//! subclass builds its core, puts itself in an `Arc`, then calls the module's
//! `init` ([`primary_node::init`], [`replica_node::init`], [`copy_job::init`]),
//! which runs the body of the Java constructor. The object must not be used
//! before `init` returns `Ok`.
//!
//! **Divergence from Lucene 10.6.1.** The fields a subclass declares are
//! therefore assigned before the body of the superclass constructor runs, not
//! after it. A method that body calls and the subclass overrides (`message`,
//! `close`, `cancel`) finds them assigned where Java's finds `null`.
//!
//! # References
//!
//! Java's garbage collector frees cycles; `Arc` does not. The references from
//! an owned object back to its node are [`Weak`](std::sync::Weak): merge
//! warmer to primary; `OnceDone` callbacks, copy jobs and file copies to
//! replica; searcher manager and file deleter to node.
//!
//! **Divergence from Lucene 10.6.1.** A Java object keeps the node it refers
//! to alive. Here, once every `Arc` of a node is dropped, a job, copy or
//! warmer that still runs gets `AlreadyClosedException` where it needs the
//! node.

pub mod copy_job;
pub mod copy_one_file;
pub mod copy_state;
pub mod file_meta_data;
pub mod monitor;
pub mod node;
pub mod node_communication_exception;
pub mod pre_copy_merged_segment_warmer;
pub mod primary_node;
pub mod replica_file_deleter;
pub mod replica_node;
pub mod segment_infos_searcher_manager;

pub use copy_job::{CopyJob, CopyJobCore, OnceDone};
pub use copy_one_file::CopyOneFile;
pub use copy_state::CopyState;
pub use file_meta_data::{FileMetaData, FileMetaDataMap};
pub use monitor::{Monitor, MonitorGuard, Synchronized};
pub use node::{Node, NodeCore};
pub use node_communication_exception::NodeCommunicationException;
pub use pre_copy_merged_segment_warmer::PreCopyMergedSegmentWarmer;
pub use primary_node::{PrimaryNode, PrimaryNodeCore};
pub use replica_file_deleter::ReplicaFileDeleter;
pub use replica_node::{ReplicaNode, ReplicaNodeCore};
pub use segment_infos_searcher_manager::SegmentInfosSearcherManager;

#[cfg(test)]
mod fidelity_tests;
