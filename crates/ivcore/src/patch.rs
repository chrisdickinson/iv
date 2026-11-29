//! Patches: directed graphs of actions.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::Arc;

use indexmap::IndexMap;
use serde_json::Value;

use crate::action::{Behavior, Intrinsic};
use crate::name::{NodeId, OUT, OutputName, PatchName};
use crate::schema::{Kind, Schema};

/// What a node in a patch does when activated.
#[derive(Clone)]
pub enum NodeKind {
    /// A named entry point. Passes its input along `out`.
    Hook,
    /// A named exit. Reaching one terminates the patch.
    Terminal,
    /// A natively implemented action, executed as a task.
    Intrinsic(Arc<dyn Intrinsic>),
    /// An action defined by an internal patch, entered through `hook`.
    Patch { patch: Arc<Patch>, hook: NodeId },
    /// Joins every thread under the same parent.
    Wait,
    /// Races every thread under the same parent.
    Select,
}

impl NodeKind {
    pub fn label(&self) -> &'static str {
        match self {
            NodeKind::Hook => "hook",
            NodeKind::Terminal => "terminal",
            NodeKind::Intrinsic(_) => "intrinsic",
            NodeKind::Patch { .. } => "patch",
            NodeKind::Wait => "wait",
            NodeKind::Select => "select",
        }
    }
}

impl fmt::Debug for NodeKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NodeKind::Patch { patch, hook } => write!(f, "Patch({}:{hook})", patch.name()),
            other => f.write_str(other.label()),
        }
    }
}

/// An action in a built patch, with its resolved interface.
#[derive(Clone, Debug)]
pub struct Node {
    pub id: NodeId,
    pub kind: NodeKind,
    /// The input schema. Joins have none: each incoming edge brings its own.
    pub input: Option<Schema>,
    pub outputs: IndexMap<OutputName, Schema>,
    pub behavior: Behavior,
}

/// A typed connection from one node's named output to another node's input.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Edge {
    pub from: NodeId,
    pub output: OutputName,
    pub to: NodeId,
}

impl Edge {
    /// Returns the `node.output` label identifying the edge's source.
    pub fn source(&self) -> String {
        format!("{}.{}", self.from, self.output)
    }
}

impl fmt::Display for Edge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{} -> {}", self.from, self.output, self.to)
    }
}

/// A directed graph of actions, interfaced by its Hooks and Terminal Actions.
#[derive(Debug)]
pub struct Patch {
    name: PatchName,
    nodes: IndexMap<NodeId, Node>,
    outgoing: HashMap<(NodeId, OutputName), Vec<Edge>>,
}

#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum BuildError {
    #[error("node `{0}` is defined more than once")]
    DuplicateNode(NodeId),
    #[error("edge `{edge}` refers to unknown node `{node}`")]
    UnknownNode { edge: String, node: NodeId },
    #[error("edge `{edge}` leaves from unknown output `{output}`")]
    UnknownOutput { edge: String, output: OutputName },
    #[error("edge `{0}` is defined more than once")]
    DuplicateEdge(String),
    #[error("edge `{0}` enters a hook; hooks have no incoming edges")]
    EdgeIntoHook(String),
    #[error("node `{node}` enters its patch through `{hook}`, which is not a hook")]
    UnknownHook { node: NodeId, hook: NodeId },
    #[error("edge `{edge}` carries {output}, which `{to}` does not accept as {input}")]
    Incompatible {
        edge: String,
        to: NodeId,
        /// The source output's schema, as JSON Schema.
        output: String,
        /// The destination's input schema, as JSON Schema.
        input: String,
    },
    #[error("patch `{0}` has no hooks")]
    NoHooks(PatchName),
}

impl Patch {
    pub fn builder(name: impl Into<PatchName>) -> PatchBuilder {
        PatchBuilder {
            name: name.into(),
            nodes: IndexMap::new(),
            edges: Vec::new(),
            duplicate: None,
        }
    }

    #[inline]
    pub fn name(&self) -> &PatchName {
        &self.name
    }

    pub fn node(&self, id: &NodeId) -> Option<&Node> {
        self.nodes.get(id)
    }

    pub fn nodes(&self) -> impl Iterator<Item = &Node> {
        self.nodes.values()
    }

    /// Returns the edges leaving `node` along `output`.
    pub fn edges_from(&self, node: &NodeId, output: &OutputName) -> &[Edge] {
        self.outgoing
            .get(&(node.clone(), output.clone()))
            .map_or(&[], Vec::as_slice)
    }

    /// Returns the patch's input interface: each hook's name and schema.
    pub fn hooks(&self) -> impl Iterator<Item = (&NodeId, &Schema)> {
        self.interface(|kind| matches!(kind, NodeKind::Hook))
    }

    /// Returns the patch's output interface: each Terminal Action's name and
    /// schema.
    pub fn terminals(&self) -> impl Iterator<Item = (&NodeId, &Schema)> {
        self.interface(|kind| matches!(kind, NodeKind::Terminal))
    }

    /// Returns the schema of the hook named `hook`, if the patch has one.
    pub fn hook(&self, hook: &NodeId) -> Option<&Schema> {
        self.hooks()
            .find(|(id, _)| *id == hook)
            .map(|(_, schema)| schema)
    }

    fn interface(
        &self,
        matches: impl Fn(&NodeKind) -> bool,
    ) -> impl Iterator<Item = (&NodeId, &Schema)> {
        self.nodes
            .values()
            .filter(move |node| matches(&node.kind))
            .filter_map(|node| Some((&node.id, node.input.as_ref()?)))
    }
}

/// Accumulates nodes and edges, then validates them into a [`Patch`].
pub struct PatchBuilder {
    name: PatchName,
    nodes: IndexMap<NodeId, (NodeKind, Option<Schema>)>,
    edges: Vec<Edge>,
    duplicate: Option<NodeId>,
}

impl PatchBuilder {
    pub fn hook(&mut self, id: impl Into<NodeId>, schema: Schema) -> &mut Self {
        self.add(id.into(), NodeKind::Hook, Some(schema))
    }

    pub fn terminal(&mut self, id: impl Into<NodeId>, schema: Schema) -> &mut Self {
        self.add(id.into(), NodeKind::Terminal, Some(schema))
    }

    pub fn intrinsic(&mut self, id: impl Into<NodeId>, action: Arc<dyn Intrinsic>) -> &mut Self {
        self.add(id.into(), NodeKind::Intrinsic(action), None)
    }

    pub fn subpatch(
        &mut self,
        id: impl Into<NodeId>,
        patch: Arc<Patch>,
        hook: impl Into<NodeId>,
    ) -> &mut Self {
        let hook = hook.into();
        self.add(id.into(), NodeKind::Patch { patch, hook }, None)
    }

    pub fn wait(&mut self, id: impl Into<NodeId>) -> &mut Self {
        self.add(id.into(), NodeKind::Wait, None)
    }

    pub fn select(&mut self, id: impl Into<NodeId>) -> &mut Self {
        self.add(id.into(), NodeKind::Select, None)
    }

    pub fn edge(
        &mut self,
        from: impl Into<NodeId>,
        output: impl Into<OutputName>,
        to: impl Into<NodeId>,
    ) -> &mut Self {
        self.edges.push(Edge {
            from: from.into(),
            output: output.into(),
            to: to.into(),
        });
        self
    }

    fn add(&mut self, id: NodeId, kind: NodeKind, schema: Option<Schema>) -> &mut Self {
        if self.nodes.insert(id.clone(), (kind, schema)).is_some() {
            self.duplicate.get_or_insert(id);
        }
        self
    }

    /// Validates the accumulated graph, rejecting dangling edges, edges into
    /// hooks, and edges whose output schema the destination does not accept.
    pub fn build(&mut self) -> Result<Arc<Patch>, BuildError> {
        if let Some(id) = self.duplicate.take() {
            return Err(BuildError::DuplicateNode(id));
        }

        let mut nodes = IndexMap::with_capacity(self.nodes.len());
        for (id, (kind, schema)) in &self.nodes {
            nodes.insert(id.clone(), resolve(id, kind, schema.as_ref())?);
        }
        if !nodes
            .values()
            .any(|node| matches!(node.kind, NodeKind::Hook))
        {
            return Err(BuildError::NoHooks(self.name.clone()));
        }

        let mut seen = HashSet::new();
        for edge in &self.edges {
            let label = edge.to_string();
            let unknown = |node: &NodeId| BuildError::UnknownNode {
                edge: label.clone(),
                node: node.clone(),
            };
            let from = nodes.get(&edge.from).ok_or_else(|| unknown(&edge.from))?;
            let to = nodes.get(&edge.to).ok_or_else(|| unknown(&edge.to))?;
            if !from.outputs.contains_key(&edge.output) {
                return Err(BuildError::UnknownOutput {
                    edge: label,
                    output: edge.output.clone(),
                });
            }
            if matches!(to.kind, NodeKind::Hook) {
                return Err(BuildError::EdgeIntoHook(label));
            }
            if !seen.insert(edge) {
                return Err(BuildError::DuplicateEdge(label));
            }
        }

        // Joins derive their output schema from their incoming edges, which
        // may themselves leave joins; resolve them before checking edges.
        let joins: Vec<NodeId> = nodes
            .values()
            .filter(|node| matches!(node.kind, NodeKind::Wait | NodeKind::Select))
            .map(|node| node.id.clone())
            .collect();
        let mut resolved = HashMap::new();
        for id in &joins {
            let schema = join_output(id, &nodes, &self.edges, &mut resolved, &mut HashSet::new());
            resolved.insert(id.clone(), schema);
        }
        for (id, schema) in resolved {
            if let Some(node) = nodes.get_mut(&id) {
                node.outputs.insert(OUT.into(), schema);
            }
        }

        let mut outgoing: HashMap<(NodeId, OutputName), Vec<Edge>> = HashMap::new();
        for edge in &self.edges {
            let output = &nodes[&edge.from].outputs[&edge.output];
            if let Some(input) = &nodes[&edge.to].input
                && !input.accepts(output)
            {
                return Err(BuildError::Incompatible {
                    edge: edge.to_string(),
                    to: edge.to.clone(),
                    output: output.to_string(),
                    input: input.to_string(),
                });
            }
            outgoing
                .entry((edge.from.clone(), edge.output.clone()))
                .or_default()
                .push(edge.clone());
        }

        Ok(Arc::new(Patch {
            name: self.name.clone(),
            nodes,
            outgoing,
        }))
    }
}

fn resolve(id: &NodeId, kind: &NodeKind, schema: Option<&Schema>) -> Result<Node, BuildError> {
    let node = |input: Option<Schema>, outputs: IndexMap<OutputName, Schema>, behavior| Node {
        id: id.clone(),
        kind: kind.clone(),
        input,
        outputs,
        behavior,
    };
    Ok(match kind {
        NodeKind::Hook => {
            let schema = schema.cloned().unwrap_or_default();
            node(
                Some(schema.clone()),
                IndexMap::from([(OUT.into(), schema)]),
                Behavior::Direct,
            )
        }
        NodeKind::Terminal => node(schema.cloned(), IndexMap::new(), Behavior::Direct),
        NodeKind::Intrinsic(action) => {
            let signature = action.signature();
            node(Some(signature.input), signature.outputs, signature.behavior)
        }
        NodeKind::Patch { patch, hook } => {
            let input = patch
                .hook(hook)
                .cloned()
                .ok_or_else(|| BuildError::UnknownHook {
                    node: id.clone(),
                    hook: hook.clone(),
                })?;
            let outputs = patch
                .terminals()
                .map(|(name, schema)| (name.into(), schema.clone()))
                .collect();
            node(Some(input), outputs, Behavior::Router)
        }
        NodeKind::Wait | NodeKind::Select => node(
            None,
            IndexMap::from([(OUT.into(), Schema::any())]),
            Behavior::Direct,
        ),
    })
}

/// Returns the output schema of the join `id`. A Select emits whichever
/// activation arrives first; a Wait emits a list of `{edge, data}` entries,
/// tagged by the source of each incoming edge. Joins reached again through a
/// cycle are typed as `Any`.
fn join_output(
    id: &NodeId,
    nodes: &IndexMap<NodeId, Node>,
    edges: &[Edge],
    resolved: &mut HashMap<NodeId, Schema>,
    visiting: &mut HashSet<NodeId>,
) -> Schema {
    if let Some(schema) = resolved.get(id) {
        return schema.clone();
    }
    if !visiting.insert(id.clone()) {
        return Schema::any();
    }
    let mut variants = Vec::new();
    for edge in edges.iter().filter(|edge| &edge.to == id) {
        let source = &nodes[&edge.from];
        let schema = if matches!(source.kind, NodeKind::Wait | NodeKind::Select) {
            join_output(&source.id, nodes, edges, resolved, visiting)
        } else {
            source.outputs[&edge.output].clone()
        };
        variants.push(match nodes[id].kind {
            NodeKind::Wait => {
                let tag = Kind::Enum(vec![Value::String(edge.source())]).into();
                Schema::object([("edge", tag), ("data", schema)])
            }
            _ => schema,
        });
    }
    visiting.remove(id);
    match nodes[id].kind {
        NodeKind::Wait => Schema::array(Schema::any_of(variants)),
        _ => Schema::any_of(variants),
    }
}
