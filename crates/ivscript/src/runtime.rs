//! [`SCRIPT`](crate::SCRIPT) at runtime: an instance of the script's module
//! per run, whose `iv` imports answer its input and its calls to the
//! profile's tools (or, as `iv:middleware`'s `next`, to the intercepted
//! call), and take its result.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use indexmap::IndexMap;
use ivagent::tools::patch::Agents;
use ivagent::world::ToolImpl;
use ivagent::{Attachment, CallError, ERROR, LinkContext, SUCCESS, Scope, ScriptArgs, middleware};
use ivcore::{ActionContext, Behavior, Emission, Intrinsic, Schema, Signature};
use serde_json::{Value, json};
use wasmtime::{
    Caller, InstancePre, Linker, Memory, Module, Store, StoreLimits, StoreLimitsBuilder,
};
use wasmtime_wasi::p1::WasiP1Ctx;
use wasmtime_wasi::p2::pipe::{MemoryInputPipe, MemoryOutputPipe};
use wasmtime_wasi::{I32Exit, WasiCtxBuilder, p1};

use crate::compile::ascii_json;
use crate::toolchain::{EPOCH, Toolchain};

/// The host call answering `iv:middleware`'s `call()`.
const INTERCEPTED: &str = "iv:intercepted";

/// How long a run may take.
const TIME_LIMIT: Duration = Duration::from_secs(60);
/// The most memory a run may have.
const MEMORY_LIMIT: usize = 1 << 30;
/// The most a run may print, which is logged, not emitted.
const LOG_CAPACITY: usize = 1 << 20;

/// A tool a script may call: what it takes and returns, and what runs it.
struct Tool {
    parameters: Schema,
    returns: Schema,
    implementation: Arc<dyn ToolImpl>,
}

/// A linked script.
struct Script {
    pre: InstancePre<Guest>,
    input: Schema,
    returns: Schema,
    attachment: Option<Arc<Attachment>>,
    tools: Arc<IndexMap<String, Tool>>,
    agents: Arc<Agents>,
}

/// A run's state.
struct Guest {
    wasi: WasiP1Ctx,
    limits: StoreLimits,
    ctx: ActionContext,
    tools: Arc<IndexMap<String, Tool>>,
    agents: Arc<Agents>,
    input: Vec<u8>,
    /// The answer to the script's last call, until it reads it.
    answer: Vec<u8>,
    /// What the script finished with: whether it returned, and the JSON of
    /// its result or of its error's message.
    outcome: Option<(bool, Vec<u8>)>,
}

impl Script {
    fn error_schema() -> Schema {
        Schema::object([("error", Schema::string())])
    }

    fn error(message: impl Into<String>) -> Emission {
        Emission::new(ERROR, json!({"error": message.into()}))
    }
}

#[async_trait]
impl Intrinsic for Script {
    fn signature(&self) -> Signature {
        Signature {
            input: self.input.clone(),
            outputs: IndexMap::from([
                (SUCCESS.into(), self.returns.clone()),
                (ERROR.into(), Self::error_schema()),
            ]),
            behavior: Behavior::Router,
        }
    }

    async fn run(&self, ctx: ActionContext, input: Value) -> anyhow::Result<Vec<Emission>> {
        if let Some(attachment) = &self.attachment {
            attachment.attach(&Scope::of(&ctx)).await?;
        }
        let engine = self.pre.module().engine();
        let log = MemoryOutputPipe::new(LOG_CAPACITY);
        let wasi = WasiCtxBuilder::new()
            .args(&["script"])
            .stdin(MemoryInputPipe::new(Vec::new()))
            .stdout(log.clone())
            .stderr(log.clone())
            .build_p1();
        let mut store = Store::new(
            engine,
            Guest {
                wasi,
                limits: StoreLimitsBuilder::new().memory_size(MEMORY_LIMIT).build(),
                ctx,
                tools: self.tools.clone(),
                agents: self.agents.clone(),
                input: ascii_json(&input).into_bytes(),
                answer: Vec::new(),
                outcome: None,
            },
        );
        store.limiter(|guest| &mut guest.limits);
        store.set_epoch_deadline((TIME_LIMIT.as_millis() / EPOCH.as_millis()) as u64);
        store.epoch_deadline_trap();
        let ran: wasmtime::Result<()> = async {
            let instance = self.pre.instantiate_async(&mut store).await?;
            let start = instance.get_typed_func::<(), ()>(&mut store, "_start")?;
            start.call_async(&mut store, ()).await
        }
        .await;
        let printed = String::from_utf8_lossy(&log.contents()).trim().to_owned();
        if !printed.is_empty() {
            tracing::debug!(target: "ivscript", "{printed}");
        }
        if let Err(error) = ran
            && !matches!(error.downcast_ref::<I32Exit>(), Some(I32Exit(0)))
        {
            let mut message = format!("the script failed: {error}");
            if !printed.is_empty() {
                message.push_str(&format!("\n{printed}"));
            }
            return Ok(vec![Self::error(message)]);
        }
        let emission = match store.into_data().outcome {
            None => {
                let mut message = "the script finished without a result".to_owned();
                if !printed.is_empty() {
                    message.push_str(&format!(": {printed}"));
                }
                Self::error(message)
            }
            Some((true, json)) => match serde_json::from_slice::<Value>(&json) {
                Ok(result) => match self.returns.validate(&result) {
                    Ok(()) => Emission::new(SUCCESS, result),
                    Err(error) => Self::error(format!(
                        "the script returned a result its type rejects ({error})"
                    )),
                },
                Err(error) => Self::error(format!("the script returned malformed JSON ({error})")),
            },
            Some((false, json)) => Self::error(
                serde_json::from_slice::<String>(&json)
                    .unwrap_or_else(|_| String::from_utf8_lossy(&json).into_owned()),
            ),
        };
        Ok(vec![emission])
    }
}

/// Constructs [`SCRIPT`](crate::SCRIPT): compiles the script, with the
/// linked world's profile's tools as `iv:world`.
pub fn script(args: &Value, ctx: &LinkContext<'_>) -> anyhow::Result<Arc<dyn Intrinsic>> {
    let args: ScriptArgs = serde_json::from_value(args.clone())?;
    let linked = match (&args.world, &args.profile) {
        (Some(world), Some(profile)) => Some(
            ctx.worlds
                .get(world)
                .ok_or_else(|| CallError::UnknownWorld(world.clone()))?
                .profiles
                .get(profile)
                .ok_or_else(|| CallError::UnknownProfile {
                    world: world.clone(),
                    profile: profile.clone(),
                })?,
        ),
        (None, None) => None,
        _ => anyhow::bail!("a script names a world and a profile, or neither"),
    };
    let mut tools = IndexMap::new();
    if let Some(linked) = linked {
        for name in linked.selected() {
            if let Some((spec, implementation)) = linked.tool(name) {
                tools.insert(
                    name.to_owned(),
                    Tool {
                        parameters: spec.parameters.schema.clone(),
                        returns: spec.returns.clone(),
                        implementation: implementation.clone(),
                    },
                );
            }
        }
    }
    let toolchain = Toolchain::shared()?;
    let names: Vec<&str> = tools.keys().map(String::as_str).collect();
    let wasm = toolchain.compile(&args.source, &names)?;
    let module = Module::new(toolchain.guests(), &wasm).map_err(anyhow::Error::from)?;
    Ok(Arc::new(Script {
        pre: linker(toolchain.guests())?.instantiate_pre(&module)?,
        input: args.input,
        returns: args.returns,
        attachment: linked.and_then(|linked| linked.attachment().cloned()),
        tools: Arc::new(tools),
        agents: ctx.agents.clone(),
    }))
}

/// Returns WASI and the `iv` imports `iv:host` declares.
fn linker(engine: &wasmtime::Engine) -> anyhow::Result<Linker<Guest>> {
    let mut linker = Linker::new(engine);
    p1::add_to_linker_async(&mut linker, |guest: &mut Guest| &mut guest.wasi)?;
    linker.func_wrap("iv", "input_len", |caller: Caller<'_, Guest>| -> u32 {
        caller.data().input.len() as u32
    })?;
    linker.func_wrap(
        "iv",
        "input",
        |mut caller: Caller<'_, Guest>, out: u32| -> wasmtime::Result<()> {
            let input = std::mem::take(&mut caller.data_mut().input);
            memory(&mut caller)?.write(&mut caller, out as usize, &input)?;
            Ok(())
        },
    )?;
    linker.func_wrap_async(
        "iv",
        "call",
        |mut caller: Caller<'_, Guest>, (at, len): (u32, u32)| {
            Box::new(async move {
                let mut request = vec![0; len as usize];
                memory(&mut caller)?.read(&caller, at as usize, &mut request)?;
                let guest = caller.data();
                let (ctx, tools, agents) =
                    (guest.ctx.clone(), guest.tools.clone(), guest.agents.clone());
                let answer = match call(&ctx, &tools, &agents, &request).await {
                    Ok(result) => format!("1{}", ascii_json(&result)),
                    Err(message) => format!("0{}", ascii_json(&Value::String(message))),
                };
                let n = answer.len() as u32;
                caller.data_mut().answer = answer.into_bytes();
                wasmtime::Result::Ok(n)
            })
        },
    )?;
    linker.func_wrap(
        "iv",
        "result",
        |mut caller: Caller<'_, Guest>, out: u32| -> wasmtime::Result<()> {
            let answer = std::mem::take(&mut caller.data_mut().answer);
            memory(&mut caller)?.write(&mut caller, out as usize, &answer)?;
            Ok(())
        },
    )?;
    linker.func_wrap(
        "iv",
        "finish",
        |mut caller: Caller<'_, Guest>, ok: u32, at: u32, len: u32| -> wasmtime::Result<()> {
            let mut json = vec![0; len as usize];
            memory(&mut caller)?.read(&caller, at as usize, &mut json)?;
            caller.data_mut().outcome = Some((ok != 0, json));
            Ok(())
        },
    )?;
    Ok(linker)
}

fn memory(caller: &mut Caller<'_, Guest>) -> wasmtime::Result<Memory> {
    caller
        .get_export("memory")
        .and_then(|export| export.into_memory())
        .ok_or_else(|| wasmtime::format_err!("the script exports no memory"))
}

/// Answers a script's call: `{tool, args}` to the tool's result, checked
/// against what its interface declares, or to an error's message. Tool
/// [`NEXT`](ivagent::NEXT) continues the intercepted call, with `args`, or
/// the original arguments if they're `null`; the intercepted tool's stack
/// checks what it takes and returns.
async fn call(
    ctx: &ActionContext,
    tools: &IndexMap<String, Tool>,
    agents: &Agents,
    request: &[u8],
) -> Result<Value, String> {
    let request: Value =
        serde_json::from_slice(request).map_err(|error| format!("a malformed call ({error})"))?;
    let name = request["tool"].as_str().unwrap_or_default();
    if name == INTERCEPTED {
        return middleware::intercepted(agents, ctx).map_err(|error| format!("{error:#}"));
    }
    if name == ivagent::NEXT {
        let args = Some(request["args"].clone()).filter(|args| !args.is_null());
        return middleware::next_call(agents, ctx, args)
            .await
            .map_err(|error| format!("{error:#}"));
    }
    let tool = tools.get(name).ok_or_else(|| format!("no tool `{name}`"))?;
    let args = request["args"].clone();
    tool.parameters
        .validate(&args)
        .map_err(|error| format!("`{name}` doesn't accept its arguments ({error})"))?;
    let result = tool
        .implementation
        .invoke(ctx, args)
        .await
        .map_err(|error| format!("{error:#}"))?;
    tool.returns.validate(&result).map_err(|error| {
        format!("`{name}` returned a result its interface doesn't declare ({error})")
    })?;
    Ok(result)
}
