//! This crate ports Apache Lucene 10.6.1 `lucene/replicator` to Rust:
//! provides index files replication capabilities.
//!
//! [`nrt`] is the near-real-time replication framework: one
//! [`PrimaryNode`](nrt::PrimaryNode) indexes, and after each refresh its
//! [`ReplicaNode`](nrt::ReplicaNode)s copy the new index files from it and
//! search the same point in time without indexing.
//!
//! # What an application implements
//!
//! The crate holds the algorithm only. It has no transport, as Lucene's module
//! has none: the application decides how the nodes exchange messages and
//! files, and implements
//!
//! * for the primary,
//!   [`PrimaryNode::pre_copy_merged_segment_files`](nrt::PrimaryNode::pre_copy_merged_segment_files),
//!   which copies a merged segment to the replicas before the primary searches
//!   it;
//! * for a replica,
//!   [`ReplicaNode::new_copy_job`](nrt::ReplicaNode::new_copy_job), which
//!   builds the job that fetches files from the primary,
//!   [`ReplicaNode::launch`](nrt::ReplicaNode::launch), which runs a job in the
//!   background, and
//!   [`ReplicaNode::send_new_replica`](nrt::ReplicaNode::send_new_replica),
//!   which tells the primary that a replica started;
//! * the [`CopyJob`](nrt::CopyJob) that `new_copy_job` returns.
//!
//! The transport of the primary takes the files of a point in time with
//! [`PrimaryNode::get_copy_state`](nrt::PrimaryNode::get_copy_state) and gives
//! them back with
//! [`PrimaryNode::release_copy_state`](nrt::PrimaryNode::release_copy_state).
//! That of a replica calls [`ReplicaNode::start`](nrt::ReplicaNode::start)
//! once, then [`ReplicaNode::new_nrt_point`](nrt::ReplicaNode::new_nrt_point)
//! for each new point. The documentation of [`nrt`] states how a Rust type
//! takes the place of a Java subclass and how a node is built. The nodes of
//! Lucene's tests, ported in the crate's `tests/nrt` directory, are a complete
//! example over TCP.
//!
//! # Modules
//!
//! The module tree mirrors the Java package `org.apache.lucene.replicator`:
//! each Java source file of `org.apache.lucene.replicator.nrt` is one module
//! of [`nrt`], named in snake_case (`CopyJob.java` is [`nrt::copy_job`]).
//! [`jdk`] and [`nrt::monitor`] have no Java source file: they are the parts
//! of the JDK the module relies on.

#![deny(unsafe_code)]

pub mod jdk;
pub mod nrt;
