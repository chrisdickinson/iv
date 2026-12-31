//! The Activation Tree: live records organized as a cactus stack.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use indexmap::IndexSet;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::harness::{Authority, CallOptions, CallOutcome};
use crate::name::{ImageHash, InstanceId, NodeId, PatchName, Principal, RecordId, SessionId};
use crate::patch::{Edge, NodeKind, Patch};

/// What a record is a frame for.
#[derive(Clone, Debug)]
pub enum Frame {
    /// A call from outside any patch. Plays the role of the outer action.
    Root {
        patch: Arc<Patch>,
        hook: NodeId,
        options: CallOptions,
    },
    /// An activation of `node` within `patch`.
    Action { patch: Arc<Patch>, node: NodeId },
}

impl Frame {
    #[inline]
    pub fn patch(&self) -> &Arc<Patch> {
        match self {
            Frame::Root { patch, .. } | Frame::Action { patch, .. } => patch,
        }
    }

    pub fn label(&self) -> String {
        match self {
            Frame::Root { patch, hook, .. } => format!("{}:{hook}", patch.name()),
            Frame::Action { patch, node } => format!("{}/{node}", patch.name()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type))]
#[serde(rename_all = "snake_case")]
#[cfg_attr(
    feature = "sqlx",
    sqlx(type_name = "record_state", rename_all = "snake_case")
)]
pub enum RecordState {
    /// Dispatched, or executing as a task.
    Running,
    /// Arrived at a Wait Action; a leaf that does not execute.
    Parked,
    /// An interior record awaiting the termination of its internal patch.
    Suspended,
}

impl RecordState {
    pub fn as_str(&self) -> &'static str {
        match self {
            RecordState::Running => "running",
            RecordState::Parked => "parked",
            RecordState::Suspended => "suspended",
        }
    }
}

/// A frame in the Activation Tree.
#[derive(Clone, Debug)]
pub struct ActivationRecord {
    pub id: RecordId,
    /// Creation order, used to order a Wait Action's arrivals.
    pub seq: u64,
    pub frame: Frame,
    pub input: Value,
    /// The record to continue when this record's patch terminates.
    pub parent: Option<RecordId>,
    /// The records whose emissions produced this one.
    pub causes: Vec<RecordId>,
    /// The edge traversed to create this record.
    pub via: Option<Edge>,
    pub state: RecordState,
}

/// The set of live records, indexed by parent.
#[derive(Debug, Default)]
pub(crate) struct ActivationTree {
    records: HashMap<RecordId, ActivationRecord>,
    children: HashMap<RecordId, IndexSet<RecordId>>,
    seq: u64,
}

impl ActivationTree {
    pub(crate) fn next_seq(&mut self) -> u64 {
        self.seq += 1;
        self.seq
    }

    pub(crate) fn insert(&mut self, record: ActivationRecord) {
        if let Some(parent) = record.parent {
            self.children.entry(parent).or_default().insert(record.id);
        }
        self.records.insert(record.id, record);
    }

    #[inline]
    pub(crate) fn get(&self, id: RecordId) -> Option<&ActivationRecord> {
        self.records.get(&id)
    }

    #[inline]
    pub(crate) fn get_mut(&mut self, id: RecordId) -> Option<&mut ActivationRecord> {
        self.records.get_mut(&id)
    }

    pub(crate) fn has_children(&self, id: RecordId) -> bool {
        self.children.get(&id).is_some_and(|xs| !xs.is_empty())
    }

    pub(crate) fn children(&self, id: RecordId) -> impl Iterator<Item = &ActivationRecord> {
        self.children
            .get(&id)
            .into_iter()
            .flatten()
            .filter_map(|child| self.records.get(child))
    }

    pub(crate) fn child_ids(&self, id: RecordId) -> Vec<RecordId> {
        self.children
            .get(&id)
            .map(|xs| xs.iter().copied().collect())
            .unwrap_or_default()
    }

    /// Returns the Root Frame `id` descends from.
    pub(crate) fn root_of(&self, mut id: RecordId) -> RecordId {
        while let Some(parent) = self.records.get(&id).and_then(|record| record.parent) {
            id = parent;
        }
        id
    }

    /// Removes `id` and all of its descendants, returning them leaves first.
    pub(crate) fn remove_subtree(&mut self, id: RecordId) -> Vec<ActivationRecord> {
        let mut removed = Vec::new();
        let mut stack = vec![id];
        let mut order = Vec::new();
        while let Some(id) = stack.pop() {
            order.push(id);
            if let Some(children) = self.children.remove(&id) {
                stack.extend(children);
            }
        }
        for id in order.into_iter().rev() {
            if let Some(record) = self.records.remove(&id) {
                if let Some(siblings) = record
                    .parent
                    .and_then(|parent| self.children.get_mut(&parent))
                {
                    siblings.shift_remove(&id);
                }
                removed.push(record);
            }
        }
        removed
    }

    pub(crate) fn snapshot(&self) -> TreeSnapshot {
        let mut records: Vec<RecordView> = self
            .records
            .values()
            .map(|record| RecordView {
                id: record.id,
                parent: record.parent,
                seq: record.seq,
                label: record.frame.label(),
                kind: match &record.frame {
                    Frame::Root { .. } => "root",
                    Frame::Action { patch, node } => {
                        patch.node(node).map_or("?", |node| node.kind.label())
                    }
                }
                .into(),
                state: record.state,
                caller: match &record.frame {
                    Frame::Root { options, .. } => options.caller.clone(),
                    Frame::Action { .. } => None,
                },
                actor: match &record.frame {
                    Frame::Root { options, .. } => Some(options.authority.actor.clone()),
                    Frame::Action { .. } => None,
                },
                instance: match &record.frame {
                    Frame::Root { options, .. } => options.authority.instance,
                    Frame::Action { .. } => None,
                },
            })
            .collect();
        records.sort_by_key(|record| record.seq);
        TreeSnapshot { records }
    }
}

/// A point-in-time view of the Activation Tree, ordered by creation.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TreeSnapshot {
    pub records: Vec<RecordView>,
}

impl TreeSnapshot {
    /// Returns the calls made into export instance `instance`, with
    /// everything they started.
    pub fn of(&self, instance: InstanceId) -> Self {
        // A record's parent precedes it.
        let mut within = HashSet::new();
        let records = self.records.iter().filter(|record| {
            let inside = match record.parent {
                Some(parent) => within.contains(&parent),
                None => record.instance == Some(instance),
            };
            inside && within.insert(record.id)
        });
        Self {
            records: records.cloned().collect(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RecordView {
    pub id: RecordId,
    pub parent: Option<RecordId>,
    pub seq: u64,
    pub label: String,
    pub kind: Cow<'static, str>,
    pub state: RecordState,
    /// Who made the call, for Root Frames: e.g. `tui`, or `tool:<record>`
    /// for a call a tool made from within another patch.
    pub caller: Option<String>,
    /// Who the call is made by, for Root Frames.
    pub actor: Option<Principal>,
    /// The export instance a Root Frame's call was made into. Only the
    /// harness that made its id can read it, so it isn't serialized.
    #[serde(skip)]
    pub instance: Option<InstanceId>,
}

// MARK: Persistence

/// The persisted form of an [`ActivationRecord`]. Patches are referenced by
/// name, so resuming requires rebuilding the same patches.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StoredRecord {
    pub id: RecordId,
    pub parent: Option<RecordId>,
    pub patch: PatchName,
    /// The node activated, for action records.
    pub node: Option<NodeId>,
    /// The hook entered, for Root Frames.
    pub hook: Option<NodeId>,
    /// The image the Root Frame's patch was linked from.
    pub image: Option<ImageHash>,
    pub session: Option<SessionId>,
    pub caller: Option<String>,
    /// Who a Root Frame's call is for.
    pub owner: Option<Principal>,
    /// Who made a Root Frame's call.
    pub actor: Option<Principal>,
    pub input: Value,
    pub causes: Vec<RecordId>,
    pub via: Option<String>,
    pub state: RecordState,
}

impl From<&ActivationRecord> for StoredRecord {
    fn from(record: &ActivationRecord) -> Self {
        let (node, hook, options) = match &record.frame {
            Frame::Root { hook, options, .. } => (None, Some(hook.clone()), Some(options)),
            Frame::Action { node, .. } => (Some(node.clone()), None, None),
        };
        let image = match &record.frame {
            Frame::Root { patch, .. } => patch.image(),
            Frame::Action { .. } => None,
        };
        Self {
            id: record.id,
            parent: record.parent,
            patch: record.frame.patch().name().clone(),
            node,
            hook,
            image,
            session: options.and_then(|options| options.session),
            caller: options.and_then(|options| options.caller.clone()),
            owner: options.map(|options| options.authority.owner.clone()),
            actor: options.map(|options| options.authority.actor.clone()),
            input: record.input.clone(),
            causes: record.causes.clone(),
            via: record.via.as_ref().map(Edge::source),
            state: record.state,
        }
    }
}

/// Why a call another harness was running can't go on.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ResumeError {
    #[error("none of its records were kept")]
    Missing,
    #[error("it was running patch `{0}`, as another image has it")]
    Image(PatchName),
    #[error("its records don't fit patch `{0}`")]
    Mismatched(PatchName),
    #[error("the harness has stopped")]
    Stopped,
}

/// Rebuilds the records of a call to `patch` from `stored`, its Root Frame
/// and everything under that, oldest first. The call is `authority`'s.
///
/// Changes are stored a transition at a time, so the records are those the
/// tree held between two of them.
pub(crate) fn rebuild(
    patch: &Arc<Patch>,
    stored: Vec<StoredRecord>,
    authority: Authority,
) -> Result<Vec<ActivationRecord>, ResumeError> {
    let root = stored
        .iter()
        .find(|record| record.parent.is_none())
        .ok_or(ResumeError::Missing)?;
    let mismatched = || ResumeError::Mismatched(patch.name().clone());
    if root.patch != *patch.name() {
        return Err(mismatched());
    }
    if root.image != patch.image() {
        return Err(ResumeError::Image(patch.name().clone()));
    }
    let by_id: HashMap<RecordId, &StoredRecord> =
        stored.iter().map(|record| (record.id, record)).collect();
    let parents: HashSet<RecordId> = stored.iter().filter_map(|record| record.parent).collect();

    /// Returns the patch `record` is a frame of.
    fn patch_of(
        record: &StoredRecord,
        patch: &Arc<Patch>,
        by_id: &HashMap<RecordId, &StoredRecord>,
    ) -> Option<Arc<Patch>> {
        let Some(parent) = record.parent else {
            return Some(patch.clone());
        };
        let parent = by_id.get(&parent)?;
        let outer = patch_of(parent, patch, by_id)?;
        match &parent.node {
            None => Some(outer),
            Some(node) => match &outer.node(node)?.kind {
                NodeKind::Patch { patch, .. } => Some(patch.clone()),
                _ => None,
            },
        }
    }

    let mut records = Vec::with_capacity(stored.len());
    for record in &stored {
        let within = patch_of(record, patch, &by_id).ok_or_else(mismatched)?;
        // A record leaves with what replaces it, and a suspended one waits on
        // something.
        let torn = record.causes.iter().any(|cause| by_id.contains_key(cause))
            || (record.state == RecordState::Suspended && !parents.contains(&record.id));
        if torn || *within.name() != record.patch {
            return Err(mismatched());
        }
        let (frame, via) = match (&record.node, &record.hook) {
            (Some(node), _) => {
                within.node(node).ok_or_else(mismatched)?;
                let via = match &record.via {
                    None => None,
                    Some(source) => Some(
                        within
                            .edges_into(node)
                            .find(|edge| edge.source() == *source)
                            .cloned()
                            .ok_or_else(mismatched)?,
                    ),
                };
                let frame = Frame::Action {
                    patch: within,
                    node: node.clone(),
                };
                (frame, via)
            }
            (None, Some(hook)) => {
                let options = CallOptions {
                    session: record.session,
                    caller: record.caller.clone(),
                    authority: authority.clone(),
                };
                let frame = Frame::Root {
                    patch: within,
                    hook: hook.clone(),
                    options,
                };
                (frame, None)
            }
            (None, None) => return Err(mismatched()),
        };
        records.push(ActivationRecord {
            id: record.id,
            // Set as it's inserted.
            seq: 0,
            frame,
            input: record.input.clone(),
            parent: record.parent,
            causes: record.causes.clone(),
            via,
            state: record.state,
        });
    }
    // Ids are ordered by time.
    records.sort_by_key(|record| record.id);
    Ok(records)
}

/// Why a record left the tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Removal {
    /// The record emitted, and downstream records replaced it.
    Replaced,
    /// The record completed without emitting.
    Exhausted,
    /// The record was cancelled, along with its descendants.
    Cancelled,
    /// A Root Frame returned its output to the caller.
    Returned,
    /// The record's call failed.
    Failed,
}

impl Removal {
    pub fn as_str(&self) -> &'static str {
        match self {
            Removal::Replaced => "replaced",
            Removal::Exhausted => "exhausted",
            Removal::Cancelled => "cancelled",
            Removal::Returned => "returned",
            Removal::Failed => "failed",
        }
    }
}

/// A transition of the Activation Tree, in the order it occurred.
// Changes are short-lived messages and inserts are the common case, so boxing
// the large variant would only add an allocation.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq)]
pub enum TreeChange {
    Insert(StoredRecord),
    State {
        id: RecordId,
        state: RecordState,
    },
    Remove {
        id: RecordId,
        reason: Removal,
        /// Why the record failed, when `reason` is [`Removal::Failed`].
        error: Option<String>,
        /// How the call ended, when the record is its Root Frame.
        outcome: Option<CallOutcome>,
    },
    /// Another harness went on with the call of a Root Frame it was left.
    Resume {
        id: RecordId,
    },
}

/// Durable storage for the Activation Tree.
#[async_trait::async_trait]
pub trait TreeStore: Send + Sync {
    /// Stores `changes`, all or none. They're one or more whole transitions,
    /// so what's stored is always a tree the harness held.
    async fn apply(&self, changes: &[TreeChange]) -> anyhow::Result<()>;
}
