//! Attach: resolving profiles whose tools depend on a credential, such as an
//! MCP server's after authorization, once per credential scope.
//!
//! A [`Remote`] implements an interface's tools elsewhere. Linking a profile
//! of that interface yields an [`Attachment`], which connects, lists the
//! remote's tools, and checks them against the interface the first time an
//! agent using the profile runs in a scope, then caches the result for that
//! scope. When the remote's tools may have changed (it said so, or the
//! connection dropped) the attachment checks again; a tool that no longer
//! satisfies its spec fails its calls with an error the model can read.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use ivcore::{ActionContext, InstanceId, Principal, Schema};
use serde_json::{Map, Value, json};
use tokio::sync::Mutex;

use crate::interface::{Implemented, Mismatch, ToolSpec, satisfies};
use crate::world::ToolImpl;

/// A credential scope: who a remote's tools are attached for.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Scope {
    /// The runner itself: its factories' connections, which the instances
    /// they make share.
    Runner,
    /// Whoever owns the export instance a call was made into.
    Owner(Principal),
}

impl Scope {
    /// Returns the scope a call within `ctx` attaches in.
    pub fn of(ctx: &ActionContext) -> Self {
        Self::Owner(ctx.authority.owner.clone())
    }
}

impl fmt::Display for Scope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Runner => f.write_str("runner"),
            Self::Owner(owner) => write!(f, "owner {owner}"),
        }
    }
}

// MARK: Remotes

/// Implements an interface's tools remotely. What the tools are depends on
/// the credential, so they're listed and checked when attached rather than
/// when linked.
#[async_trait]
pub trait Remote: Send + Sync {
    /// Says where the tools come from, e.g. `mcp https://…`, for messages.
    fn describe(&self) -> String;

    /// Connects and authorizes in `scope`.
    async fn connect(&self, scope: &Scope) -> anyhow::Result<Arc<dyn Connection>>;
}

/// A remote's tools as served to one scope.
#[async_trait]
pub trait Connection: Send + Sync {
    /// Lists the tools the remote provides, each with the schema it accepts,
    /// or why that schema can't be checked.
    async fn tools(&self) -> anyhow::Result<Vec<Offer>>;

    async fn call(&self, tool: &str, arguments: Value) -> anyhow::Result<Value>;

    /// Returns whether the tool list may have changed since [`tools`] was
    /// last called.
    ///
    /// [`tools`]: Connection::tools
    fn stale(&self) -> bool;

    /// Returns whether the connection is gone, so the next use reconnects.
    fn closed(&self) -> bool;

    /// Returns this connection as one to the profile `route` names: its
    /// tools are that profile's, on that instance.
    fn routed(&self, route: Route) -> Arc<dyn Connection>;
}

/// A profile of an instance reached through its factory's connection, which
/// the instances of one factory share.
///
/// It goes with each request as metadata, beside the tool's arguments, so
/// neither models nor middleware see or change it. The server makes the call
/// on the instance it names; it never tells the harness how to reach one.
#[derive(Clone, Debug)]
pub struct Route {
    pub instance: InstanceId,
    /// What the factory's `request` returned for the instance.
    pub handle: Value,
    pub profile: String,
    pub interface: String,
    /// The profile's binding.
    pub binding: Value,
    /// How the runner configures the profile.
    pub config: Value,
}

impl Route {
    pub const INSTANCE: &str = "iv/instance";
    pub const HANDLE: &str = "iv/handle";
    pub const PROFILE: &str = "iv/profile";
    pub const INTERFACE: &str = "iv/interface";
    pub const BINDING: &str = "iv/binding";
    pub const CONFIG: &str = "iv/config";

    /// Returns the route as an MCP request's `_meta`.
    pub fn meta(&self) -> Map<String, Value> {
        [
            (Self::INSTANCE, json!(self.instance)),
            (Self::HANDLE, self.handle.clone()),
            (Self::PROFILE, json!(self.profile)),
            (Self::INTERFACE, json!(self.interface)),
            (Self::BINDING, self.binding.clone()),
            (Self::CONFIG, self.config.clone()),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect()
    }
}

/// A tool a remote provides.
#[derive(Clone, Debug)]
pub struct Offer {
    pub name: String,
    /// The tool's description, if it gives one.
    pub description: Option<String>,
    /// The schema the tool accepts, or why it can't be read as one.
    pub parameters: Result<Schema, String>,
    /// The schema of what the tool returns, or why it can't be read as one.
    pub returns: Result<Schema, String>,
}

// MARK: Attachments

/// A profile's remote tools, attached per scope.
pub struct Attachment {
    profile: String,
    interface: String,
    /// The profile's tools, under their interface names.
    tools: Vec<ToolSpec>,
    remote: Arc<dyn Remote>,
    scopes: Mutex<HashMap<Scope, Attached>>,
}

impl fmt::Debug for Attachment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Attachment")
            .field("profile", &self.profile)
            .field("remote", &self.remote.describe())
            .finish_non_exhaustive()
    }
}

/// An attachment in one scope.
struct Attached {
    connection: Arc<dyn Connection>,
    /// Tools that no longer satisfy their spec, by name.
    unsatisfied: HashMap<String, Vec<Mismatch>>,
}

/// Why a profile's tools couldn't be attached.
#[derive(Debug, thiserror::Error)]
pub enum AttachProblem {
    #[error("profile `{profile}` (interface `{interface}`, {remote}): connecting: {source:#}")]
    Connect {
        profile: String,
        interface: String,
        remote: String,
        source: anyhow::Error,
    },
    #[error("profile `{profile}` (interface `{interface}`, {remote}): listing tools: {source:#}")]
    List {
        profile: String,
        interface: String,
        remote: String,
        source: anyhow::Error,
    },
    #[error(
        "profile `{profile}` (interface `{interface}`, {remote}):{}",
        mismatches.iter().map(|mismatch| format!("\n  {mismatch}")).collect::<String>()
    )]
    Unsatisfied {
        profile: String,
        interface: String,
        remote: String,
        mismatches: Vec<Mismatch>,
    },
}

/// Why an agent's world couldn't be attached.
#[derive(Debug)]
pub struct AttachFailure {
    pub agent: String,
    pub scope: Scope,
    pub problems: Vec<AttachProblem>,
}

impl std::error::Error for AttachFailure {}

impl fmt::Display for AttachFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.problems.len();
        let plural = if count == 1 { "" } else { "s" };
        write!(
            f,
            "world of agent `{}` failed to attach in scope `{}` ({count} problem{plural})",
            self.agent, self.scope
        )?;
        for problem in &self.problems {
            write!(f, "\n  {}", problem.to_string().replace('\n', "\n  "))?;
        }
        Ok(())
    }
}

impl Attachment {
    pub(crate) fn new(
        profile: String,
        interface: String,
        tools: Vec<ToolSpec>,
        remote: Arc<dyn Remote>,
    ) -> Self {
        Self {
            profile,
            interface,
            tools,
            remote,
            scopes: Mutex::new(HashMap::new()),
        }
    }

    /// Attaches in `scope` unless already attached. A first attach fails if
    /// any of the profile's tools doesn't satisfy its spec. Once attached, changes are
    /// checked again but fail only the affected tools' calls.
    pub async fn attach(&self, scope: &Scope) -> Result<(), AttachProblem> {
        let mut scopes = self.scopes.lock().await;
        self.refresh(&mut scopes, scope).await.map(drop)
    }

    /// Calls `tool`, by its interface name, in `scope`.
    pub async fn call(&self, scope: &Scope, tool: &str, arguments: Value) -> anyhow::Result<Value> {
        let connection = {
            let mut scopes = self.scopes.lock().await;
            let attached = self.refresh(&mut scopes, scope).await?;
            if let Some(mismatches) = attached.unsatisfied.get(tool) {
                let reasons = mismatches
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("; ");
                anyhow::bail!(
                    "`{tool}` is unavailable: {} changed it, and it no longer matches its \
                     definition ({reasons})",
                    self.remote.describe()
                );
            }
            attached.connection.clone()
        };
        connection.call(tool, arguments).await
    }

    /// Returns the scope's attachment, attaching or checking again as needed.
    async fn refresh<'s>(
        &self,
        scopes: &'s mut HashMap<Scope, Attached>,
        scope: &Scope,
    ) -> Result<&'s Attached, AttachProblem> {
        let previous = scopes.get(scope);
        let fresh = previous
            .is_some_and(|attached| !attached.connection.closed() && !attached.connection.stale());
        if !fresh {
            let first = previous.is_none();
            let connection =
                match previous {
                    Some(attached) if !attached.connection.closed() => attached.connection.clone(),
                    _ => self.remote.connect(scope).await.map_err(|source| {
                        AttachProblem::Connect {
                            profile: self.profile.clone(),
                            interface: self.interface.clone(),
                            remote: self.remote.describe(),
                            source,
                        }
                    })?,
                };
            let offers = connection
                .tools()
                .await
                .map_err(|source| AttachProblem::List {
                    profile: self.profile.clone(),
                    interface: self.interface.clone(),
                    remote: self.remote.describe(),
                    source,
                })?;
            let mismatches = self.check(&offers);
            if first && !mismatches.is_empty() {
                return Err(AttachProblem::Unsatisfied {
                    profile: self.profile.clone(),
                    interface: self.interface.clone(),
                    remote: self.remote.describe(),
                    mismatches,
                });
            }
            let mut unsatisfied: HashMap<String, Vec<Mismatch>> = HashMap::new();
            for mismatch in mismatches {
                unsatisfied
                    .entry(mismatch.tool().to_owned())
                    .or_default()
                    .push(mismatch);
            }
            if !unsatisfied.is_empty() {
                tracing::warn!(
                    profile = %self.profile,
                    tools = ?unsatisfied.keys().collect::<Vec<_>>(),
                    "remote tools no longer satisfy their spec"
                );
            }
            scopes.insert(
                scope.clone(),
                Attached {
                    connection,
                    unsatisfied,
                },
            );
        }
        Ok(&scopes[scope])
    }

    /// Checks the profile's tools against what the remote offers.
    fn check(&self, offers: &[Offer]) -> Vec<Mismatch> {
        let mut mismatches = Vec::new();
        let mut readable = Vec::new();
        let mut accepted = Vec::new();
        for tool in &self.tools {
            match offers.iter().find(|offer| offer.name == tool.name) {
                Some(Offer {
                    parameters: Err(error),
                    ..
                })
                | Some(Offer {
                    returns: Err(error),
                    ..
                }) => mismatches.push(Mismatch::Unreadable {
                    tool: tool.name.clone(),
                    error: error.clone(),
                }),
                Some(Offer {
                    name,
                    parameters: Ok(parameters),
                    returns: Ok(returns),
                    ..
                }) => {
                    readable.push(tool);
                    accepted.push(Implemented {
                        name,
                        parameters,
                        returns,
                    });
                }
                None => readable.push(tool),
            }
        }
        if let Err(found) = satisfies(readable, &accepted) {
            mismatches.extend(found);
        }
        mismatches
    }
}

/// A remote tool: calls go through its profile's attachment.
pub(crate) struct RemoteTool {
    pub(crate) attachment: Arc<Attachment>,
    /// The tool's interface name, before any renaming.
    pub(crate) tool: String,
}

#[async_trait]
impl ToolImpl for RemoteTool {
    async fn invoke(&self, ctx: &ActionContext, arguments: Value) -> anyhow::Result<Value> {
        self.attachment
            .call(&Scope::of(ctx), &self.tool, arguments)
            .await
    }
}
