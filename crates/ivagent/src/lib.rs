//! Agents and the machinery they run on: facilitators, worlds, tools, and
//! conversation storage.

use std::sync::Arc;

use tokio::sync::broadcast;

pub mod agent;
pub mod facilitator;
pub mod interface;
pub mod store;
pub mod template;
pub mod text;
pub mod tools;
pub mod world;

pub use agent::{Agent, AgentError, START};
pub use facilitator::{Facilitator, REPLY};
pub use interface::{
    Factory, Interface, Linked, Mismatch, ProfileError, ProfileSpec, Provided, Registry, Rename,
    Selection, ToolSpec,
};
pub use store::{AgentEvent, ConversationStore, Entry, MemoryStore, NewConversation, Session};
pub use template::{Template, TemplateError};
pub use text::{Parameters, ProviderPath, Text};
pub use world::{AllowAll, Proxy, Tool, ToolImpl, ToolProfile, Verdict, World};

/// What facilitators need from their surroundings.
#[derive(Clone)]
pub struct Services {
    pub store: Arc<dyn ConversationStore>,
    pub events: broadcast::Sender<AgentEvent>,
    pub proxy: Arc<dyn Proxy>,
}
