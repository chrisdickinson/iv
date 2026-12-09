//! Middleware: layers the runner puts between a definition's declared tools
//! and their implementations.
//!
//! A layer is a catch-all over declared tools: it sees every invocation of
//! every tool its selector covers, whatever the interface, and is linked
//! into the profile's implementations, so Facilitators and Call Actions see
//! the same stack. Layers are type-preserving: whatever the stack returns
//! must satisfy the tool's declared `returns`, so a layer can't break a
//! typed edge. What only the model sees (the tool result message) is shaped
//! separately, by [`Middleware::present`].
//!
//! Layers run in phase order, then in the order the runner lists them:
//! tracing sees denials, and review sees arguments before any transform.

use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use ivcore::{ActionContext, Schema};
use serde_json::{Value, json};
use tracing::Instrument;

use crate::tools::patch::{self, Agents};
use crate::world::{Proxy, ToolImpl, Verdict};

/// Where an invocation is going.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Site {
    pub world: String,
    pub profile: String,
    pub interface: String,
    /// The tool's name in its interface, before any renaming.
    pub tool: String,
}

/// When a layer runs relative to the others. Earlier phases wrap later ones.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Phase {
    /// Observes everything inside it, denials included.
    Trace,
    /// Decides whether the call happens.
    Review,
    /// Everything else, nearest the implementation.
    Transform,
}

/// A layer between declared tools and their implementations.
#[async_trait]
pub trait Middleware: Send + Sync {
    fn phase(&self) -> Phase {
        Phase::Transform
    }

    /// Handles an invocation of the tool at `site`. Calling `next` continues
    /// to the next layer, and finally the implementation.
    async fn invoke(
        &self,
        ctx: &ActionContext,
        site: &Site,
        arguments: Value,
        next: Next<'_>,
    ) -> anyhow::Result<Value> {
        let _ = site;
        next.run(ctx, arguments).await
    }

    /// Shapes a successful result's text before the model sees it. Patches
    /// never see this, so it needn't preserve the tool's type.
    fn present(&self, site: &Site, content: String) -> String {
        let _ = site;
        content
    }
}

/// The rest of the stack.
pub struct Next<'a> {
    site: &'a Site,
    rest: &'a [Arc<dyn Middleware>],
    tool: &'a dyn ToolImpl,
}

impl Next<'_> {
    pub async fn run(self, ctx: &ActionContext, arguments: Value) -> anyhow::Result<Value> {
        match self.rest.split_first() {
            Some((layer, rest)) => {
                let next = Next {
                    site: self.site,
                    rest,
                    tool: self.tool,
                };
                layer.invoke(ctx, self.site, arguments, next).await
            }
            None => self.tool.invoke(ctx, arguments).await,
        }
    }
}

// MARK: Configuration

/// Which tools a layer covers. Unset fields match anything.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Selector {
    pub world: Option<String>,
    pub profile: Option<String>,
    /// A tool's name in its interface.
    pub tool: Option<String>,
}

impl Selector {
    pub fn matches(&self, site: &Site) -> bool {
        self.matches_profile(&site.world, &site.profile)
            && self.tool.as_ref().is_none_or(|tool| *tool == site.tool)
    }

    fn matches_profile(&self, world: &str, profile: &str) -> bool {
        self.world.as_ref().is_none_or(|w| w == world)
            && self.profile.as_ref().is_none_or(|p| p == profile)
    }
}

/// A layer as the runner configures it.
#[derive(Clone)]
pub struct Layer {
    /// The tools it covers: any selector matching. With none, every tool.
    pub only: Vec<Selector>,
    pub kind: LayerKind,
}

#[derive(Clone)]
pub enum LayerKind {
    /// A span per invocation.
    Trace,
    /// Asks an agent of the image, which exits `allow` or `deny {reason}`.
    Review {
        agent: String,
    },
    /// Asks a [`Proxy`].
    Proxy(Arc<dyn Proxy>),
    /// Clips long results before the model sees them.
    Truncate(Truncate),
    Custom(Arc<dyn Middleware>),
}

impl std::fmt::Debug for Layer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Layer")
            .field("kind", &self.name())
            .field("only", &self.only)
            .finish()
    }
}

impl Layer {
    pub fn new(kind: LayerKind) -> Self {
        Self {
            only: Vec::new(),
            kind,
        }
    }

    pub fn covers(&self, site: &Site) -> bool {
        self.only.is_empty() || self.only.iter().any(|selector| selector.matches(site))
    }

    /// Whether the layer covers any tool of `profile` in `world`.
    pub fn covers_profile(&self, world: &str, profile: &str) -> bool {
        self.only.is_empty()
            || self
                .only
                .iter()
                .any(|selector| selector.matches_profile(world, profile))
    }

    pub fn name(&self) -> &'static str {
        match self.kind {
            LayerKind::Trace => "trace",
            LayerKind::Review { .. } => "review",
            LayerKind::Proxy(_) => "proxy",
            LayerKind::Truncate(_) => "truncate",
            LayerKind::Custom(_) => "custom",
        }
    }

    fn build(&self, agents: &Arc<Agents>) -> Arc<dyn Middleware> {
        match &self.kind {
            LayerKind::Trace => Arc::new(Trace),
            LayerKind::Review { agent } => Arc::new(AgentReview {
                agent: agent.clone(),
                reviewer: patch::agent_tool(agents.clone(), agent),
            }),
            LayerKind::Proxy(proxy) => Arc::new(Reviewed(proxy.clone())),
            LayerKind::Truncate(truncate) => Arc::new(*truncate),
            LayerKind::Custom(middleware) => middleware.clone(),
        }
    }
}

// MARK: Stack

/// The runner's layers, built against a runtime's agents.
#[derive(Clone, Default)]
pub struct Stack {
    layers: Vec<(Layer, Arc<dyn Middleware>)>,
}

impl Stack {
    pub fn new(layers: &[Layer], agents: &Arc<Agents>) -> Self {
        Self {
            layers: layers
                .iter()
                .map(|layer| (layer.clone(), layer.build(agents)))
                .collect(),
        }
    }

    /// Wraps `implementation`, the tool at `site`, in the layers covering
    /// it, or returns it as is if none do.
    pub fn wrap(
        &self,
        site: Site,
        implementation: Arc<dyn ToolImpl>,
        returns: Schema,
    ) -> Arc<dyn ToolImpl> {
        let mut chain: Vec<Arc<dyn Middleware>> = self
            .layers
            .iter()
            .filter(|(layer, _)| layer.covers(&site))
            .map(|(_, middleware)| middleware.clone())
            .collect();
        if chain.is_empty() {
            return implementation;
        }
        chain.sort_by_key(|middleware| middleware.phase());
        Arc::new(Wrapped {
            site,
            chain,
            implementation,
            returns,
        })
    }
}

struct Wrapped {
    site: Site,
    chain: Vec<Arc<dyn Middleware>>,
    implementation: Arc<dyn ToolImpl>,
    returns: Schema,
}

#[async_trait]
impl ToolImpl for Wrapped {
    async fn invoke(&self, ctx: &ActionContext, arguments: Value) -> anyhow::Result<Value> {
        let next = Next {
            site: &self.site,
            rest: &self.chain,
            tool: self.implementation.as_ref(),
        };
        let value = next.run(ctx, arguments).await?;
        self.returns.validate(&value).map_err(|error| {
            anyhow::anyhow!(
                "`{}` returned a result its interface doesn't declare ({error})",
                self.site.tool
            )
        })?;
        Ok(value)
    }

    fn present(&self, content: String) -> String {
        let content = self.implementation.present(content);
        // Innermost first, so an outer layer sees what inner ones made.
        self.chain
            .iter()
            .rev()
            .fold(content, |content, layer| layer.present(&self.site, content))
    }
}

// MARK: Built-ins

/// A `tool` span per invocation, with its outcome and duration.
struct Trace;

#[async_trait]
impl Middleware for Trace {
    fn phase(&self) -> Phase {
        Phase::Trace
    }

    async fn invoke(
        &self,
        ctx: &ActionContext,
        site: &Site,
        arguments: Value,
        next: Next<'_>,
    ) -> anyhow::Result<Value> {
        let span = tracing::info_span!(
            "tool",
            world = %site.world,
            profile = %site.profile,
            tool = %site.tool,
            record = %ctx.record,
            root = %ctx.root,
        );
        let started = Instant::now();
        let result = next.run(ctx, arguments).instrument(span.clone()).await;
        let elapsed = started.elapsed();
        span.in_scope(|| match &result {
            Ok(_) => tracing::info!(?elapsed, "tool returned"),
            Err(error) => tracing::info!(?elapsed, error = %format!("{error:#}"), "tool failed"),
        });
        result
    }
}

/// Reviews with a [`Proxy`].
struct Reviewed(Arc<dyn Proxy>);

#[async_trait]
impl Middleware for Reviewed {
    fn phase(&self) -> Phase {
        Phase::Review
    }

    async fn invoke(
        &self,
        ctx: &ActionContext,
        site: &Site,
        arguments: Value,
        next: Next<'_>,
    ) -> anyhow::Result<Value> {
        match self.0.review(ctx, site, &arguments).await {
            Verdict::Allow => next.run(ctx, arguments).await,
            Verdict::Deny(reason) => anyhow::bail!("denied: {reason}"),
            // Checked against the tool's `returns` by the stack.
            Verdict::Respond(value) => Ok(value),
        }
    }
}

/// The input a reviewing agent receives. `arguments` is JSON text, so a
/// prompt can quote it.
pub fn review_input(site: &Site, arguments: &Value) -> Value {
    json!({
        "world": site.world,
        "profile": site.profile,
        "tool": site.tool,
        "arguments": arguments.to_string(),
    })
}

/// The exits a reviewing agent must have.
pub const ALLOW: &str = "allow";
pub const DENY: &str = "deny";

/// Reviews by calling an agent: each review is its own root frame, so it's
/// traced like any subagent.
struct AgentReview {
    agent: String,
    reviewer: Arc<dyn ToolImpl>,
}

#[async_trait]
impl Middleware for AgentReview {
    fn phase(&self) -> Phase {
        Phase::Review
    }

    async fn invoke(
        &self,
        ctx: &ActionContext,
        site: &Site,
        arguments: Value,
        next: Next<'_>,
    ) -> anyhow::Result<Value> {
        let verdict = self
            .reviewer
            .invoke(ctx, review_input(site, &arguments))
            .await
            .map_err(|error| anyhow::anyhow!("reviewer `{}` failed: {error:#}", self.agent))?;
        match verdict["terminal"].as_str() {
            Some(ALLOW) => next.run(ctx, arguments).await,
            Some(DENY) => anyhow::bail!(
                "denied: {}",
                verdict["output"]["reason"]
                    .as_str()
                    .unwrap_or("no reason given")
            ),
            other => anyhow::bail!(
                "reviewer `{}` ended at {other:?}, not `{ALLOW}` or `{DENY}`",
                self.agent
            ),
        }
    }
}

/// Keeps a result's first `head` and last `tail` bytes once it's over
/// `max_bytes`, saying how much it dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Truncate {
    pub max_bytes: usize,
    pub head: usize,
    pub tail: usize,
}

impl Default for Truncate {
    fn default() -> Self {
        Self {
            max_bytes: 16_000,
            head: 12_000,
            tail: 2_000,
        }
    }
}

#[async_trait]
impl Middleware for Truncate {
    fn present(&self, _site: &Site, content: String) -> String {
        if content.len() <= self.max_bytes {
            return content;
        }
        let head = floor(&content, self.head);
        let tail = floor(&content, content.len().saturating_sub(self.tail).max(head));
        format!(
            "{}\n[… {} bytes truncated …]\n{}",
            &content[..head],
            tail - head,
            &content[tail..]
        )
    }
}

fn floor(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

#[cfg(test)]
mod tests {
    use super::*;

    fn site() -> Site {
        Site {
            world: "w".into(),
            profile: "p".into(),
            interface: "fs".into(),
            tool: "read_file".into(),
        }
    }

    #[test]
    fn test_truncate_keeps_head_and_tail() {
        let truncate = Truncate {
            max_bytes: 10,
            head: 3,
            tail: 2,
        };
        assert_eq!(truncate.present(&site(), "short".into()), "short");
        assert_eq!(
            truncate.present(&site(), "abcdefghijklmnop".into()),
            "abc\n[… 11 bytes truncated …]\nop"
        );
    }

    #[test]
    fn test_truncate_respects_char_boundaries() {
        let truncate = Truncate {
            max_bytes: 4,
            head: 1,
            tail: 1,
        };
        let out = truncate.present(&site(), "ééééé".into());
        assert!(out.starts_with("\n[…"), "{out}");
        assert!(out.ends_with("é"), "{out}");
    }

    #[test]
    fn test_selector_matches_unset_fields() {
        let selector = Selector {
            world: Some("w".into()),
            ..Selector::default()
        };
        assert!(selector.matches(&site()));
        let selector = Selector {
            tool: Some("write_file".into()),
            ..Selector::default()
        };
        assert!(!selector.matches(&site()));
    }
}
