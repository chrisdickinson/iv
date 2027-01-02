//! Agents and the machinery they run on: facilitators, worlds, tools, and
//! conversation storage.

use std::sync::Arc;

use tokio::sync::broadcast;

pub mod address;
pub mod agent;
pub mod attach;
pub mod call;
pub mod export;
pub mod facilitator;
pub mod history;
pub mod image;
pub mod inbox;
pub mod interface;
pub mod jobs;
pub mod lend;
pub mod link;
pub mod mcp;
pub mod middleware;
pub mod mint;
pub mod object;
pub mod script;
pub mod serve;
pub mod server;
pub mod store;
pub mod template;
pub mod text;
pub mod tools;
pub mod trigger;
pub mod world;

pub use address::{Address, AddressError, Depth, PatchAddress, Pattern, RUNNER_PREFIX, Side};
pub use agent::{
    Agent, AgentError, AgentSpec, Embedded, ExitSpec, FACILITATOR, PATCH_INTERFACE, RENDER, START,
};
pub use attach::{
    AttachFailure, AttachProblem, Attachment, Connection, Offer, Remote, Route, Scope,
};
pub use call::{CALL, CallArgs, CallError, ERROR, SUCCESS};
pub use export::{ExportCall, ExportError, ExportInstance, ExportWorld};
pub use facilitator::{Facilitator, FacilitatorParts, IMAGES, REPLY, image_schema};
pub use image::{
    Capability, Deployment, Image, ImageAttachment, ImageError, ImageInput, ImageInstance,
    ImageProfile, ImageWorld, Implementer, InstanceConfig, InstanceOwner, LinkFailure, LinkProblem,
    PatchBinding, Reason, Requirement, RunnerImage, Runtime, Slot,
};
pub use interface::{
    Factory, Interface, Linked, Mismatch, ProfileError, ProfileSpec, Provided, Rename, ToolSpec,
};
pub use lend::{LEND, LEND_PATCH, LendArgs, LendError, Lent, LentCall, LentTool};
pub use link::{
    IntrinsicFactory, LinkContext, LinkedWorld, ProviderBinding, Registry, WorldContext,
    WorldFactory,
};
pub use middleware::{
    Caller, Layer, LayerKind, MIDDLEWARE_INTERFACE, Middleware, NEXT, NextArgs, Selector, Site,
    Stack,
};
pub use mint::{FactoryBinding, InstanceFactory, LIFECYCLE, Makes, Mint, Reach, RemoteFactory};
pub use object::{OBJECT, ObjectArgs};
pub use script::{SCRIPT, ScriptArgs};
pub use store::{AgentEvent, ConversationStore, Entry, MemoryStore, NewConversation, Session};
pub use template::{Template, TemplateError};
pub use text::{Parameters, ProviderPath, Text};
pub use trigger::{Delivery, Key, Keys, Trigger, TriggerError, TriggerSpec};
pub use world::{Tool, ToolImpl, ToolProfile, World};

/// What facilitators need from their surroundings.
#[derive(Clone)]
pub struct Services {
    pub store: Arc<dyn ConversationStore>,
    pub events: broadcast::Sender<AgentEvent>,
    /// The runner's middleware, in the order it lists them; linking wraps
    /// each profile's tools in the layers covering them.
    pub middleware: Arc<[Layer]>,
}
