//! The vocabulary of the harness, and the executor that runs it.
//!
//! See `taxonomy.md` at the repository root for definitions. In brief: a
//! [`Patch`] is a graph of actions entered through named hooks and exited
//! through named Terminal Actions. Calling a hook creates a Root Frame in the
//! harness's Activation Tree; edge traversal replaces records (a tail call),
//! and actions defined by internal patches push frames.

pub mod action;
pub mod harness;
pub mod name;
pub mod patch;
pub mod schema;
pub mod tree;

pub use action::{ActionContext, Behavior, Emission, INTERRUPTED, Intrinsic, Signature, intrinsic};
pub use harness::{
    Authority, Call, CallError, CallOptions, CallOutcome, HARNESS, HarnessHandle, spawn,
};
pub use name::{
    ImageHash, ImageHashError, InstanceId, InstanceIdError, NodeId, OUT, OutputName, PatchName,
    Principal, RecordId, SessionId, SessionKey,
};
pub use patch::{
    BuildError, Edge, IntrinsicRef, LinkError, Node, NodeKind, NodeSpec, NotData, Patch,
    PatchBuilder, PatchSpec,
};
pub use schema::{Schema, SchemaError};
pub use tree::{
    RecordState, RecordView, ResumeError, StoredRecord, TreeChange, TreeSnapshot, TreeStore,
};
