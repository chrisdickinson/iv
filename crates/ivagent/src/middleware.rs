//! Middleware: patches the runner puts between a definition's declared tools
//! and their implementations.
//!
//! An `intercept` names a patch, of the runner or one the image exports, and
//! the tools it covers. Each covered invocation calls the patch instead of
//! the tool, through the hook `invoke=` names (`patch:<name>[/<hook>]` or
//! `./<profile>[/<hook>]`, the patch's only hook by default), which receives `{tool, world, instance, instance_id, profile,
//! interface, arguments}`: `tool` is the tool's address, and `instance_id`
//! the instance the call resolves to, as minted for the caller. A factory's
//! own call also has `factory`, its name in runner.kdl; continuing `request`
//! with another `factory` has that one make the instance. Whatever
//! reaches its `success` terminal is the tool's result; reaching `error`
//! (`{error}`) fails the invocation. Inside, the patch continues to the
//! intercepted destination (the next intercept, and finally the tool) with
//! an [`NEXT`] node, or, from an agent, the `Middleware` interface's `call`
//! tool. So it may pass the call through, change its arguments, decline it,
//! or change or replace its result: that's opaque to the caller.
//!
//! Intercepts wrap in the order the runner lists them, outermost first.
//! Whatever the stack returns must satisfy the tool's declared `returns`, so
//! an intercept can't break a typed edge. An intercept doesn't apply to
//! calls made from inside a call it started, so an approver's own tools
//! aren't sent to the approver.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use indexmap::IndexMap;
use ivcore::schema::{Kind, Object};
use ivcore::{
    ActionContext, Behavior, CallOptions, CallOutcome, Emission, InstanceId, Intrinsic, RecordId,
    Schema, Signature,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::address::{Address, PatchAddress, Pattern, RUNNER_PREFIX};
use crate::call::{ERROR, SUCCESS};
use crate::interface::{Provided, Request};
use crate::link::LinkContext;
use crate::mint::{FACTORY, FACTORY_INTERFACE, REQUEST};
use crate::tools::patch::{Agents, CancelOnDrop, Frame};
use crate::world::{Inherited, ToolImpl};

/// The intrinsic that continues an intercepted call.
pub const NEXT: &str = "iv:next";
/// The interface whose `call` tool continues an intercepted call, for agents.
pub const MIDDLEWARE_INTERFACE: &str = "Middleware";

/// Where an invocation is going.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Site {
    /// The world the profile belongs to. One of the runner's own starts with
    /// [`RUNNER_PREFIX`], as its instances do.
    pub world: String,
    /// The instance of that world the call goes to.
    pub instance: String,
    pub profile: String,
    pub interface: String,
    /// The tool's name in its interface, before any renaming.
    pub tool: String,
    /// The instance the call goes to, when the site is pinned to one: an
    /// importer's instance, called from inside a module it was passed to.
    pub minted: Option<InstanceId>,
    /// For a factory's own call: the factory, as the runner names it.
    pub factory: Option<String>,
}

impl Site {
    /// The tool's address, `<instance>/<profile>/<tool>`.
    pub fn address(&self) -> Address {
        Address::tool(&self.instance, &self.profile, &self.tool)
    }

    /// Whether it's a factory's `request`, continuing which may name the
    /// factory.
    fn is_request(&self) -> bool {
        self.factory.is_some() && self.tool == REQUEST
    }
}

/// Who invokes a tool: an agent's model, a patch's Call Action or script,
/// the harness minting or disposing of an instance with its factory, or a
/// harness that an instance of this one's is lent to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Caller {
    Agent,
    Patch,
    Factory,
    Loan,
}

/// A layer between declared tools and their implementations, in Rust. The
/// runner's intercepts are [`LayerKind::Patch`]; this is for embedders.
#[async_trait]
pub trait Middleware: Send + Sync {
    /// Handles an invocation of the tool at `site`; `next` continues to the
    /// next layer, and finally the implementation.
    async fn invoke(
        &self,
        ctx: &ActionContext,
        site: &Site,
        arguments: Value,
        next: &Arc<dyn ToolImpl>,
    ) -> anyhow::Result<Value>;
}

// MARK: Configuration

/// Which invocations a layer covers. Unset fields match anything, except
/// that only a layer naming [`Caller::Factory`] covers a factory's calls.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Selector {
    /// The tools' addresses.
    pub tools: Pattern,
    /// A world, matching every instance of it.
    pub world: Option<String>,
    pub interface: Option<String>,
    pub caller: Option<Caller>,
}

impl Selector {
    /// Whether it covers only factories' own calls, which name the factory;
    /// [`Caller::Factory`] alone covers lifecycles' calls too.
    pub(crate) fn is_factorys(&self) -> bool {
        self.caller == Some(Caller::Factory)
            && (self.tools.profile.as_deref() == Some(FACTORY)
                || self.interface.as_deref() == Some(FACTORY_INTERFACE))
    }

    /// Whether it covers only factories' `request`s.
    pub(crate) fn is_requests(&self) -> bool {
        self.is_factorys() && self.tools.tool.as_deref() == Some(REQUEST)
    }

    pub fn matches(&self, site: &Site, caller: Caller) -> bool {
        let is = |want: &Option<String>, have: &str| want.as_deref().is_none_or(|w| w == have);
        self.tools
            .matches(&site.instance, &site.profile, &site.tool)
            && is(&self.world, &site.world)
            && is(&self.interface, &site.interface)
            && match self.caller {
                Some(want) => want == caller,
                None => caller != Caller::Factory,
            }
    }
}

/// A layer as the runner configures it.
#[derive(Clone)]
pub struct Layer {
    pub only: Selector,
    pub kind: LayerKind,
}

#[derive(Clone)]
pub enum LayerKind {
    /// Calls a patch of the runner's, or one the image exports; without a
    /// hook, its only one, which [`Image::link`](crate::Image::link) fills in.
    Patch(PatchAddress),
    Custom(Arc<dyn Middleware>),
    /// Lets an agent's Facilitator stop waiting on a covered invocation
    /// after `yield_after`, leaving it running as a job (see
    /// [`crate::jobs`]). It applies only to agents' calls: a patch already
    /// runs work concurrently with Fanout and Select.
    Background {
        yield_after: Duration,
    },
}

impl std::fmt::Debug for Layer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut debug = f.debug_struct("Layer");
        match &self.kind {
            LayerKind::Patch(address) => {
                debug.field("invoke", &address.to_string());
            }
            LayerKind::Background { yield_after } => {
                debug.field("background", yield_after);
            }
            LayerKind::Custom(_) => {}
        }
        debug.field("only", &self.only).finish()
    }
}

impl Layer {
    /// An intercept calling exported profile `profile`'s only hook for
    /// every tool.
    pub fn patch(profile: impl Into<String>) -> Self {
        Self {
            only: Selector::default(),
            kind: LayerKind::Patch(PatchAddress::export(profile)),
        }
    }

    pub fn custom(middleware: Arc<dyn Middleware>) -> Self {
        Self {
            only: Selector::default(),
            kind: LayerKind::Custom(middleware),
        }
    }
}

/// Keeps what a closed object `schema` declares of `input`: a hook takes
/// the fields of an intercepted call it names, and no others.
pub fn fit(schema: &Schema, input: Value) -> Value {
    match (&schema.kind, input) {
        (
            Kind::Object(Object {
                properties,
                closed: true,
                ..
            }),
            Value::Object(fields),
        ) => Value::Object(
            fields
                .into_iter()
                .filter(|(key, _)| properties.contains_key(key))
                .collect(),
        ),
        (_, input) => input,
    }
}

/// The input an intercepting patch's `start` hook receives.
pub fn intercept_input(site: &Site, instance: Option<InstanceId>, arguments: Value) -> Value {
    let mut input = json!({
        "tool": site.address(),
        "world": site.world,
        "instance": site.instance,
        "instance_id": instance,
        "profile": site.profile,
        "interface": site.interface,
        "arguments": arguments,
    });
    if let Some(factory) = &site.factory {
        // One an outer intercept chose.
        let chosen = input["arguments"]
            .get("factory")
            .filter(|_| site.is_request());
        input["factory"] = chosen.cloned().unwrap_or_else(|| json!(factory));
    }
    input
}

// MARK: Stack

/// The runner's layers, built against a runtime's agents and patches.
#[derive(Clone)]
pub struct Stack {
    /// Each layer with its place in the runner's list.
    layers: Vec<(usize, Selector, Arc<dyn Middleware>)>,
    /// `background` layers, in order; the first covering a tool wins.
    background: Vec<(Selector, Duration)>,
    agents: Arc<Agents>,
}

impl Stack {
    pub fn new(layers: &[Layer], agents: &Arc<Agents>) -> Self {
        Self {
            layers: layers
                .iter()
                .enumerate()
                .filter_map(|(id, layer)| {
                    let middleware: Arc<dyn Middleware> = match &layer.kind {
                        LayerKind::Patch(address) => Arc::new(PatchIntercept {
                            id,
                            address: address.clone(),
                            agents: agents.clone(),
                        }),
                        LayerKind::Custom(middleware) => middleware.clone(),
                        LayerKind::Background { .. } => return None,
                    };
                    Some((id, layer.only.clone(), middleware))
                })
                .collect(),
            background: layers
                .iter()
                .filter_map(|layer| match layer.kind {
                    LayerKind::Background { yield_after } => {
                        Some((layer.only.clone(), yield_after))
                    }
                    _ => None,
                })
                .collect(),
            agents: agents.clone(),
        }
    }

    /// Wraps `implementation`, the tool at `site`, in the layers covering
    /// it for `caller`, or returns it as is if none do.
    pub fn wrap(
        &self,
        site: &Site,
        caller: Caller,
        implementation: Arc<dyn ToolImpl>,
        returns: &Schema,
    ) -> Arc<dyn ToolImpl> {
        let mut wrapped = implementation;
        let mut any = false;
        // Innermost first, so the first listed ends up outermost.
        for (id, selector, middleware) in self.layers.iter().rev() {
            if !selector.matches(site, caller) {
                continue;
            }
            any = true;
            wrapped = Arc::new(Layered {
                id: *id,
                site: site.clone(),
                middleware: middleware.clone(),
                next: wrapped,
                agents: self.agents.clone(),
            });
        }
        if any {
            wrapped = Arc::new(Checked {
                tool: site.tool.clone(),
                returns: returns.clone(),
                inner: wrapped,
            });
        }
        let background = self
            .background
            .iter()
            .find(|(selector, _)| caller == Caller::Agent && selector.matches(site, caller));
        match background {
            Some(&(_, yield_after)) => Arc::new(Yielding {
                yield_after,
                inner: wrapped,
                agents: self.agents.clone(),
            }),
            None => wrapped,
        }
    }
}

/// One layer around the rest of the stack.
struct Layered {
    id: usize,
    site: Site,
    middleware: Arc<dyn Middleware>,
    next: Arc<dyn ToolImpl>,
    agents: Arc<Agents>,
}

#[async_trait]
impl ToolImpl for Layered {
    async fn invoke(&self, ctx: &ActionContext, arguments: Value) -> anyhow::Result<Value> {
        if self.agents.frame(ctx.root).inside(self.id) {
            return self.next.invoke(ctx, arguments).await;
        }
        self.middleware
            .invoke(ctx, &self.site, arguments, &self.next)
            .await
    }
}

/// Holds the stack's result to the tool's declaration.
struct Checked {
    tool: String,
    returns: Schema,
    inner: Arc<dyn ToolImpl>,
}

#[async_trait]
impl ToolImpl for Checked {
    async fn invoke(&self, ctx: &ActionContext, arguments: Value) -> anyhow::Result<Value> {
        let value = self.inner.invoke(ctx, arguments).await?;
        self.returns.validate(&value).map_err(|error| {
            anyhow::anyhow!(
                "`{}` returned a result its interface doesn't declare ({error})",
                self.tool
            )
        })?;
        Ok(value)
    }
}

/// Marks a tool as one an agent's Facilitator may stop waiting on.
struct Yielding {
    yield_after: Duration,
    inner: Arc<dyn ToolImpl>,
    agents: Arc<Agents>,
}

#[async_trait]
impl ToolImpl for Yielding {
    async fn invoke(&self, ctx: &ActionContext, arguments: Value) -> anyhow::Result<Value> {
        self.inner.invoke(ctx, arguments).await
    }

    fn yield_after(&self) -> Option<Duration> {
        Some(self.yield_after)
    }

    /// A job's frame is the caller's, moved: the same agent depth, inside
    /// the same intercepts.
    fn enter_job(&self, parent: &ActionContext, root: RecordId) -> Option<Inherited> {
        let frame = self.agents.frame(parent.root);
        Some(Box::new(self.agents.hold(root, frame)))
    }
}

// MARK: Patch intercepts

/// A call an intercepting patch is handling: what continues it, and the
/// context of the call it intercepted, which the continuation runs in.
pub(crate) struct Pending {
    layer: usize,
    ctx: ActionContext,
    /// Where the intercepted call was going.
    site: Site,
    /// The instance it resolves to.
    instance: Option<InstanceId>,
    /// The intercepted call's arguments, used when a continuation gives none.
    arguments: Value,
    next: Arc<dyn ToolImpl>,
}

impl Pending {
    /// The root frame of the call it intercepted.
    pub(crate) fn root(&self) -> RecordId {
        self.ctx.root
    }
}

impl Frame {
    /// Whether this frame is inside a call layer `id` started.
    fn inside(&self, id: usize) -> bool {
        self.intercepts.iter().any(|pending| pending.layer == id)
    }
}

/// The name of `instance` where it's declared.
fn local(instance: &str) -> &str {
    instance.strip_prefix(RUNNER_PREFIX).unwrap_or(instance)
}

struct PatchIntercept {
    /// The layer's place in the stack.
    id: usize,
    /// The patch that handles the call.
    address: PatchAddress,
    /// Those the calls it covers come from.
    agents: Arc<Agents>,
}

#[async_trait]
impl Middleware for PatchIntercept {
    async fn invoke(
        &self,
        ctx: &ActionContext,
        site: &Site,
        arguments: Value,
        next: &Arc<dyn ToolImpl>,
    ) -> anyhow::Result<Value> {
        let PatchAddress { side, name, hook } = &self.address;
        // Whose patch it is.
        let agents = &self.agents.shared().calls.agents(*side)?;
        let patch = agents.exported(name)?;
        let frame = agents.frame(ctx.root);
        let home = frame.home(agents);
        let slots = agents.slots(home.as_ref(), name)?;
        let options = CallOptions {
            session: None,
            caller: Some(format!("intercept:{}", ctx.record)),
            authority: ctx.authority.clone(),
        };
        // The instance the call resolves to, as minted for this frame.
        let instance = site.minted.or_else(|| {
            self.agents
                .mint(ctx.root, local(&site.instance))
                .and_then(|handle| handle.core())
                .ok()
                .map(|core| core.id())
        });

        let hook = ivcore::NodeId::from(hook.as_deref().unwrap_or_default());
        let mut input = intercept_input(site, instance, arguments.clone());
        if let Some(schema) = patch.hook(&hook) {
            input = fit(schema, input);
        }
        let mut frame = frame.entering(agents, home, slots);
        frame.intercepts.push(Arc::new(Pending {
            layer: self.id,
            ctx: ctx.clone(),
            site: site.clone(),
            instance,
            arguments,
            next: next.clone(),
        }));
        let enter = |root| agents.enter(root, frame);
        let (call, _frame) = ctx.harness.call_with(&patch, hook, input, options, enter)?;
        let guard = CancelOnDrop::new(&ctx.harness, call.root);
        let outcome = call.outcome().await;
        guard.disarm();
        match outcome {
            CallOutcome::Returned { terminal, data } if terminal.as_str() == SUCCESS => Ok(data),
            CallOutcome::Returned { data, .. } => anyhow::bail!(
                "{}",
                data.get("error")
                    .and_then(Value::as_str)
                    .map_or_else(|| data.to_string(), str::to_owned)
            ),
            CallOutcome::Exhausted => {
                anyhow::bail!(
                    "intercept `{}` ended without reaching a terminal",
                    self.address
                )
            }
            CallOutcome::Cancelled => anyhow::bail!("intercept `{}` was cancelled", self.address),
            CallOutcome::Failed { action, error } => {
                anyhow::bail!("intercept `{}`: `{action}` failed: {error}", self.address)
            }
        }
    }
}

/// Returns the call intercepted by the innermost patch around `ctx`, as its
/// hook got it. A script's `invocation()`, from `iv:middleware`.
pub fn intercepted(agents: &Agents, ctx: &ActionContext) -> anyhow::Result<Value> {
    let pending = innermost(agents, ctx)?;
    Ok(intercept_input(
        &pending.site,
        pending.instance,
        pending.arguments.clone(),
    ))
}

/// Returns the context of the call intercepted by the innermost patch
/// around `ctx`, if it's inside one: what a classifier judges a call by.
pub fn intercepted_context(agents: &Agents, ctx: &ActionContext) -> Option<ActionContext> {
    innermost(agents, ctx)
        .ok()
        .map(|pending| pending.ctx.clone())
}

fn innermost(agents: &Agents, ctx: &ActionContext) -> anyhow::Result<Arc<Pending>> {
    agents
        .frame(ctx.root)
        .intercepts
        .last()
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("not inside an intercepted call"))
}

/// Continues the call intercepted by the innermost patch around `ctx`, in
/// the intercepted call's context, with `arguments`, or the original
/// arguments if `None`. A script's `next`, from `iv:middleware`.
///
/// A factory's `request` takes only its `factory` from `arguments`, so they
/// may be just that.
pub async fn next_call(
    agents: &Agents,
    ctx: &ActionContext,
    arguments: Option<Value>,
) -> anyhow::Result<Value> {
    let pending = innermost(agents, ctx)?;
    let arguments = match (arguments, &pending.arguments) {
        (None, original) => original.clone(),
        (Some(Value::Object(changed)), Value::Object(original)) if pending.site.is_request() => {
            let mut arguments = original.clone();
            arguments.extend(changed);
            Value::Object(arguments)
        }
        (Some(changed), _) => changed,
    };
    pending.next.invoke(&pending.ctx, arguments).await
}

/// Any object, with optional `arguments`: anything else (e.g. the rest of
/// an intercept's input, or an approver's exit) passes through.
fn continuation_input() -> Schema {
    Kind::Object(Object {
        properties: IndexMap::from([("arguments".to_owned(), Schema::any())]),
        required: Default::default(),
        closed: false,
    })
    .into()
}

/// [`NEXT`]: continues the intercepted call with its input's `arguments`,
/// or the original ones. Its result leaves on `success`; a failure leaves on
/// `error` as `{error}`.
struct Next {
    /// The factory to continue a `request` to.
    factory: Option<String>,
    agents: Arc<Agents>,
}

/// [`NEXT`]'s arguments.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NextArgs {
    /// Has this factory of the runner's make the instance whose `request` it
    /// continues.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub factory: Option<String>,
}

impl Next {
    async fn next(&self, ctx: &ActionContext, input: &Value) -> anyhow::Result<Value> {
        let mut arguments = input.get("arguments").cloned();
        if let Some(factory) = &self.factory {
            let site = &innermost(&self.agents, ctx)?.site;
            anyhow::ensure!(
                site.is_request(),
                "`next` chooses factory `{factory}`, but it continues `{}`, not a factory's \
                 `{REQUEST}`",
                site.address()
            );
            let arguments = arguments.get_or_insert_with(|| json!({}));
            anyhow::ensure!(arguments.is_object(), "`arguments` must be an object");
            arguments["factory"] = json!(factory);
        }
        next_call(&self.agents, ctx, arguments).await
    }
}

#[async_trait]
impl Intrinsic for Next {
    fn signature(&self) -> Signature {
        Signature {
            input: continuation_input(),
            outputs: IndexMap::from([
                (SUCCESS.into(), Schema::any()),
                (ERROR.into(), Schema::object([("error", Schema::string())])),
            ]),
            behavior: Behavior::Router,
        }
    }

    async fn run(&self, ctx: ActionContext, input: Value) -> anyhow::Result<Vec<Emission>> {
        let emission = match self.next(&ctx, &input).await {
            Ok(result) => Emission::new(SUCCESS, result),
            Err(error) => Emission::new(ERROR, json!({"error": format!("{error:#}")})),
        };
        Ok(vec![emission])
    }
}

/// Constructs [`NEXT`].
pub(crate) fn next(args: &Value, ctx: &LinkContext<'_>) -> anyhow::Result<Arc<dyn Intrinsic>> {
    let NextArgs { factory } = serde_json::from_value(args.clone())?;
    Ok(Arc::new(Next {
        factory,
        agents: ctx.agents.clone(),
    }))
}

/// Implements the `Middleware` interface: `call` continues the intercepted
/// call, so an agent inside an intercepting patch can.
pub(crate) fn provide(
    request: &Request<'_>,
    runtime: crate::link::WorldContext<'_>,
) -> anyhow::Result<Vec<Provided>> {
    Ok(request
        .tools
        .iter()
        .filter(|tool| **tool == "call")
        .map(|tool| Provided {
            name: (*tool).to_owned(),
            parameters: continuation_input(),
            returns: Schema::any(),
            implementation: Arc::new(CallTool {
                agents: runtime.agents.clone(),
            }),
        })
        .collect())
}

struct CallTool {
    agents: Arc<Agents>,
}

#[async_trait]
impl ToolImpl for CallTool {
    async fn invoke(&self, ctx: &ActionContext, arguments: Value) -> anyhow::Result<Value> {
        next_call(&self.agents, ctx, arguments.get("arguments").cloned()).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_selectors_match_a_world_or_one_instance() {
        let site = |instance: &str| Site {
            world: "sandbox".into(),
            instance: instance.into(),
            profile: "shell".into(),
            interface: "Shell".into(),
            tool: "bash".into(),
            minted: None,
            factory: None,
        };
        let world = Selector {
            world: Some("sandbox".into()),
            ..Selector::default()
        };
        let one = Selector {
            tools: "box".parse().unwrap(),
            ..Selector::default()
        };
        assert!(world.matches(&site("box"), Caller::Agent));
        assert!(world.matches(&site("scratch"), Caller::Agent));
        assert!(one.matches(&site("box"), Caller::Agent));
        assert!(!one.matches(&site("scratch"), Caller::Agent));
    }

    #[test]
    fn test_only_a_factory_selector_covers_a_factorys_calls() {
        let site = Site {
            world: "sandbox".into(),
            instance: "box".into(),
            profile: "factory".into(),
            interface: "Factory".into(),
            tool: "request".into(),
            minted: None,
            factory: None,
        };
        let factory = Selector {
            caller: Some(Caller::Factory),
            ..Selector::default()
        };
        assert!(!Selector::default().matches(&site, Caller::Factory));
        assert!(factory.matches(&site, Caller::Factory));
        assert!(!factory.matches(&site, Caller::Agent));
    }
}
