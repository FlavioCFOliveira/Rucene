//! This crate ports Apache Lucene 10.6.1 `lucene/replicator` to Rust:
//! provides index files replication capabilities.
//!
//! [`nrt`] is the near-real-time replication framework: one
//! [`PrimaryNode`](nrt::PrimaryNode) indexes, and after each refresh its
//! [`ReplicaNode`](nrt::ReplicaNode)s copy the new index files from it and
//! search the same point in time without indexing. The module holds the
//! algorithm only; the transport between the nodes is the subclass's.
//!
//! The module tree mirrors the Java package `org.apache.lucene.replicator`:
//! each Java source file of `org.apache.lucene.replicator.nrt` is one module
//! of [`nrt`], named in snake_case (`CopyJob.java` is [`nrt::copy_job`]).
//! [`jdk`] and [`nrt::monitor`] have no Java source file: they are the parts
//! of the JDK the module relies on.

#![deny(unsafe_code)]

pub mod jdk;
pub mod nrt;
