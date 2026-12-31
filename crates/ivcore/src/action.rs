//! Executable actions and their contracts.

use std::fmt;
use std::future::Future;
use std::sync::Arc;

use async_trait::async_trait;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::harness::{Authority, HarnessHandle};
use crate::name::{OutputName, RecordId, SessionId};
use crate::schema::Schema;

/// The behavior of an action with respect to its output edges.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Behavior {
    /// Emits exactly once on its single output.
    #[default]
    Direct,
    /// Emits on its single output, or not at all.
    Conditional,
    /// Emits on exactly one of several named outputs.
    Router,
    /// Emits on every output.
    Fanout,
}

impl Behavior {
    /// Returns a description of how `emissions` violate this behavior, if
    /// they do.
    pub fn violation(&self, emissions: &[Emission], outputs: usize) -> Option<String> {
        let count = emissions.len();
        let ok = match self {
            Behavior::Direct | Behavior::Router => count == 1,
            Behavior::Conditional => count <= 1,
            Behavior::Fanout => {
                let mut names: Vec<_> = emissions.iter().map(|emission| &emission.output).collect();
                names.sort();
                names.dedup();
                count == outputs && names.len() == outputs
            }
        };
        (!ok).then(|| format!("{self:?} action emitted {count} time(s) over {outputs} output(s)"))
    }
}

/// The contract an executable action declares to the patch builder.
#[derive(Clone, Debug, Default)]
pub struct Signature {
    pub input: Schema,
    pub outputs: IndexMap<OutputName, Schema>,
    pub behavior: Behavior,
}

impl Signature {
    /// Returns the signature of a Direct Action with a single `out` output.
    pub fn direct(input: Schema, output: Schema) -> Self {
        Self {
            input,
            outputs: IndexMap::from([(crate::OUT.into(), output)]),
            behavior: Behavior::Direct,
        }
    }
}

/// Activation data leaving an action along one of its named outputs.
#[derive(Clone, Debug, PartialEq)]
pub struct Emission {
    pub output: OutputName,
    pub data: Value,
}

impl Emission {
    pub fn new(output: impl Into<OutputName>, data: Value) -> Self {
        Self {
            output: output.into(),
            data,
        }
    }
}

/// What an executing action knows about where it runs.
#[derive(Clone, Debug)]
pub struct ActionContext {
    /// The record this execution belongs to.
    pub record: RecordId,
    /// The Root Frame of the call this execution belongs to.
    pub root: RecordId,
    /// The session the Root Frame was called with, if any.
    pub session: Option<SessionId>,
    /// Who the Root Frame was called for and by.
    pub authority: Authority,
    /// A handle for making further calls, e.g. from tool implementations.
    pub harness: HarnessHandle,
}

/// An action implemented natively, executed by the harness as a task.
#[async_trait]
pub trait Intrinsic: Send + Sync {
    fn signature(&self) -> Signature;

    /// Executes the action against `input`, returning the activations to emit.
    async fn run(&self, ctx: ActionContext, input: Value) -> anyhow::Result<Vec<Emission>>;

    /// Goes on with an execution that a harness was running when it stopped,
    /// under the same record. Nothing says how far it got, and what it did may
    /// not bear repeating, so an action fails unless it knows better.
    async fn resume(&self, _ctx: ActionContext, _input: Value) -> anyhow::Result<Vec<Emission>> {
        anyhow::bail!(INTERRUPTED)
    }
}

/// Why an action that a harness was running when it stopped has no result.
pub const INTERRUPTED: &str = "the harness restarted before this returned; it may have finished, \
                               or done part of its work";

/// An intrinsic backed by a closure.
pub struct FnIntrinsic<F> {
    signature: Signature,
    run: F,
}

impl<F> fmt::Debug for FnIntrinsic<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FnIntrinsic")
            .field("signature", &self.signature)
            .finish_non_exhaustive()
    }
}

/// Returns an intrinsic that runs `run` and declares `signature`.
pub fn intrinsic<F, Fut>(signature: Signature, run: F) -> Arc<dyn Intrinsic>
where
    F: Fn(ActionContext, Value) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = anyhow::Result<Vec<Emission>>> + Send + 'static,
{
    Arc::new(FnIntrinsic { signature, run })
}

#[async_trait]
impl<F, Fut> Intrinsic for FnIntrinsic<F>
where
    F: Fn(ActionContext, Value) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = anyhow::Result<Vec<Emission>>> + Send + 'static,
{
    fn signature(&self) -> Signature {
        self.signature.clone()
    }

    async fn run(&self, ctx: ActionContext, input: Value) -> anyhow::Result<Vec<Emission>> {
        (self.run)(ctx, input).await
    }
}
