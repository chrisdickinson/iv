//! Activation semantics, exercised with intrinsics.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use ivagent::server::MemoryWork;
use ivcore::{
    ActionContext, Authority, Behavior, BuildError, CallError, CallOptions, CallOutcome, Emission,
    HARNESS, INTERRUPTED, Intrinsic, OUT, Patch, RecordState, ResumeError, Schema, Signature,
    TreeChange, TreeStore, intrinsic,
};
use serde_json::{Value, json};

// MARK: Calls

#[tokio::test]
async fn test_returns_terminal_input_through_direct_chain() {
    let increment = intrinsic(
        Signature::direct(Schema::integer(), Schema::integer()),
        |_ctx, input| async move {
            Ok(vec![Emission::new(
                OUT,
                json!(input.as_i64().unwrap_or_default() + 1),
            )])
        },
    );
    let patch = Patch::builder("chain")
        .hook("start", Schema::integer())
        .intrinsic("increment", increment)
        .terminal("done", Schema::integer())
        .edge("start", OUT, "increment")
        .edge("increment", OUT, "done")
        .build()
        .unwrap();
    let harness = ivcore::spawn(None);
    let outcome = harness
        .call(&patch, "start", json!(41), CallOptions::default())
        .unwrap()
        .outcome()
        .await;
    assert_eq!(
        outcome,
        CallOutcome::Returned {
            terminal: "done".into(),
            data: json!(42),
        }
    );
}

#[tokio::test]
async fn test_rejects_invalid_external_input() {
    let patch = Patch::builder("typed")
        .hook("start", Schema::integer())
        .terminal("done", Schema::integer())
        .edge("start", OUT, "done")
        .build()
        .unwrap();
    let harness = ivcore::spawn(None);
    let error = harness
        .call(&patch, "start", json!("nope"), CallOptions::default())
        .unwrap_err();
    assert!(matches!(error, CallError::InvalidInput { .. }));
}

#[tokio::test]
async fn test_exhausts_when_conditional_gate_closes() {
    let gate = intrinsic(
        Signature {
            behavior: Behavior::Conditional,
            ..Signature::direct(Schema::any(), Schema::any())
        },
        |_ctx, _input| async move { Ok(Vec::new()) },
    );
    let patch = Patch::builder("gated")
        .hook("start", Schema::any())
        .intrinsic("gate", gate)
        .terminal("done", Schema::any())
        .edge("start", OUT, "gate")
        .edge("gate", OUT, "done")
        .build()
        .unwrap();
    let harness = ivcore::spawn(None);
    let outcome = harness
        .call(&patch, "start", json!(null), CallOptions::default())
        .unwrap()
        .outcome()
        .await;
    assert_eq!(outcome, CallOutcome::Exhausted);
}

#[tokio::test]
async fn test_fails_call_when_action_errors() {
    let boom = intrinsic(
        Signature::direct(Schema::any(), Schema::any()),
        |_ctx, _input| async move { anyhow::bail!("boom") },
    );
    let patch = Patch::builder("failing")
        .hook("start", Schema::any())
        .intrinsic("boom", boom)
        .terminal("done", Schema::any())
        .edge("start", OUT, "boom")
        .edge("boom", OUT, "done")
        .build()
        .unwrap();
    let harness = ivcore::spawn(None);
    let outcome = harness
        .call(&patch, "start", json!(null), CallOptions::default())
        .unwrap()
        .outcome()
        .await;
    assert_eq!(
        outcome,
        CallOutcome::Failed {
            action: "failing/boom".to_owned(),
            error: "boom".to_owned(),
        }
    );
}

#[tokio::test]
async fn test_fails_call_when_behavior_is_violated() {
    let twice = intrinsic(
        Signature::direct(Schema::any(), Schema::any()),
        |_ctx, input| async move {
            Ok(vec![
                Emission::new(OUT, input.clone()),
                Emission::new(OUT, input),
            ])
        },
    );
    let patch = Patch::builder("twice")
        .hook("start", Schema::any())
        .intrinsic("twice", twice)
        .terminal("done", Schema::any())
        .edge("start", OUT, "twice")
        .edge("twice", OUT, "done")
        .build()
        .unwrap();
    let harness = ivcore::spawn(None);
    let outcome = harness
        .call(&patch, "start", json!(null), CallOptions::default())
        .unwrap()
        .outcome()
        .await;
    assert!(matches!(outcome, CallOutcome::Failed { .. }), "{outcome:?}");
}

#[tokio::test]
async fn test_cancelling_root_frame_ends_call() {
    let slow = intrinsic(
        Signature::direct(Schema::any(), Schema::any()),
        |_ctx, input| async move {
            tokio::time::sleep(Duration::from_secs(3600)).await;
            Ok(vec![Emission::new(OUT, input)])
        },
    );
    let patch = Patch::builder("slow")
        .hook("start", Schema::any())
        .intrinsic("slow", slow)
        .terminal("done", Schema::any())
        .edge("start", OUT, "slow")
        .edge("slow", OUT, "done")
        .build()
        .unwrap();
    let harness = ivcore::spawn(None);
    let call = harness
        .call(&patch, "start", json!(null), CallOptions::default())
        .unwrap();
    harness.cancel(call.root);
    let outcome = tokio::time::timeout(Duration::from_secs(5), call.outcome())
        .await
        .unwrap();
    assert_eq!(outcome, CallOutcome::Cancelled);
    let mut tree = harness.tree();
    tokio::time::timeout(
        Duration::from_secs(5),
        tree.wait_for(|tree| tree.records.is_empty()),
    )
    .await
    .unwrap()
    .unwrap();
}

// MARK: Threads

#[tokio::test]
async fn test_wait_joins_every_fanout_thread() {
    let split = intrinsic(
        Signature {
            input: Schema::any(),
            outputs: [
                ("left".into(), Schema::integer()),
                ("right".into(), Schema::integer()),
            ]
            .into_iter()
            .collect(),
            behavior: Behavior::Fanout,
        },
        |_ctx, _input| async move {
            Ok(vec![
                Emission::new("left", json!(1)),
                Emission::new("right", json!(2)),
            ])
        },
    );
    let patch = Patch::builder("join")
        .hook("start", Schema::any())
        .intrinsic("split", split)
        .wait("wait")
        .terminal("done", Schema::any())
        .edge("start", OUT, "split")
        .edge("split", "left", "wait")
        .edge("split", "right", "wait")
        .edge("wait", OUT, "done")
        .build()
        .unwrap();
    let harness = ivcore::spawn(None);
    let outcome = harness
        .call(&patch, "start", json!(null), CallOptions::default())
        .unwrap()
        .outcome()
        .await;
    assert_eq!(
        outcome,
        CallOutcome::Returned {
            terminal: "done".into(),
            data: json!({"results": [
                {"edge": "split.left", "data": 1},
                {"edge": "split.right", "data": 2},
            ]}),
        }
    );
}

#[tokio::test]
async fn test_select_cancels_losing_thread() {
    let split = intrinsic(
        Signature {
            input: Schema::any(),
            outputs: [("a".into(), Schema::any()), ("b".into(), Schema::any())]
                .into_iter()
                .collect(),
            behavior: Behavior::Fanout,
        },
        |_ctx, input| async move {
            Ok(vec![
                Emission::new("a", input.clone()),
                Emission::new("b", input),
            ])
        },
    );
    let fast = intrinsic(
        Signature::direct(Schema::any(), Schema::string()),
        |_ctx, _input| async move { Ok(vec![Emission::new(OUT, json!("fast"))]) },
    );
    let slow = intrinsic(
        Signature::direct(Schema::any(), Schema::string()),
        |_ctx, _input| async move {
            tokio::time::sleep(Duration::from_secs(3600)).await;
            Ok(vec![Emission::new(OUT, json!("slow"))])
        },
    );
    let patch = Patch::builder("race")
        .hook("start", Schema::any())
        .intrinsic("split", split)
        .intrinsic("fast", fast)
        .intrinsic("slow", slow)
        .select("first")
        .terminal("done", Schema::string())
        .edge("start", OUT, "split")
        .edge("split", "a", "fast")
        .edge("split", "b", "slow")
        .edge("fast", OUT, "first")
        .edge("slow", OUT, "first")
        .edge("first", OUT, "done")
        .build()
        .unwrap();
    let harness = ivcore::spawn(None);
    let call = harness
        .call(&patch, "start", json!(null), CallOptions::default())
        .unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(5), call.outcome())
        .await
        .unwrap();
    assert_eq!(
        outcome,
        CallOutcome::Returned {
            terminal: "done".into(),
            data: json!("fast"),
        }
    );
    let mut tree = harness.tree();
    tokio::time::timeout(
        Duration::from_secs(5),
        tree.wait_for(|tree| tree.records.is_empty()),
    )
    .await
    .unwrap()
    .unwrap();
}

#[tokio::test]
async fn test_cycle_runs_in_constant_depth() {
    let deepest = Arc::new(AtomicUsize::new(0));
    let observed = deepest.clone();
    let step = intrinsic(
        Signature {
            input: Schema::integer(),
            outputs: [
                ("again".into(), Schema::integer()),
                ("done".into(), Schema::integer()),
            ]
            .into_iter()
            .collect(),
            behavior: Behavior::Router,
        },
        move |ctx, input| {
            let observed = observed.clone();
            async move {
                let live = ctx.harness.tree().borrow().records.len();
                observed.fetch_max(live, Ordering::Relaxed);
                let count = input.as_i64().unwrap_or_default();
                let output = if count < 500 { "again" } else { "done" };
                Ok(vec![Emission::new(output, json!(count + 1))])
            }
        },
    );
    let patch = Patch::builder("loop")
        .hook("start", Schema::integer())
        .intrinsic("step", step)
        .terminal("done", Schema::integer())
        .edge("start", OUT, "step")
        .edge("step", "again", "step")
        .edge("step", "done", "done")
        .build()
        .unwrap();
    let harness = ivcore::spawn(None);
    let outcome = harness
        .call(&patch, "start", json!(0), CallOptions::default())
        .unwrap()
        .outcome()
        .await;
    assert_eq!(
        outcome,
        CallOutcome::Returned {
            terminal: "done".into(),
            data: json!(501),
        }
    );
    // The root frame and the executing step.
    assert_eq!(deepest.load(Ordering::Relaxed), 2);
}

// MARK: Internal patches

#[tokio::test]
async fn test_nested_patch_emits_on_output_named_for_terminal() {
    let parity = intrinsic(
        Signature {
            input: Schema::integer(),
            outputs: [
                ("even".into(), Schema::integer()),
                ("odd".into(), Schema::integer()),
            ]
            .into_iter()
            .collect(),
            behavior: Behavior::Router,
        },
        |_ctx, input| async move {
            let output = if input.as_i64().unwrap_or_default() % 2 == 0 {
                "even"
            } else {
                "odd"
            };
            Ok(vec![Emission::new(output, input)])
        },
    );
    let inner = Patch::builder("parity")
        .hook("start", Schema::integer())
        .intrinsic("parity", parity)
        .terminal("even", Schema::integer())
        .terminal("odd", Schema::integer())
        .edge("start", OUT, "parity")
        .edge("parity", "even", "even")
        .edge("parity", "odd", "odd")
        .build()
        .unwrap();
    let outer = Patch::builder("outer")
        .hook("start", Schema::integer())
        .subpatch("check", inner, "start")
        .terminal("yes", Schema::integer())
        .terminal("no", Schema::integer())
        .edge("start", OUT, "check")
        .edge("check", "even", "yes")
        .edge("check", "odd", "no")
        .build()
        .unwrap();
    let harness = ivcore::spawn(None);
    let even = harness
        .call(&outer, "start", json!(4), CallOptions::default())
        .unwrap()
        .outcome()
        .await;
    let odd = harness
        .call(&outer, "start", json!(3), CallOptions::default())
        .unwrap()
        .outcome()
        .await;
    assert_eq!(
        even,
        CallOutcome::Returned {
            terminal: "yes".into(),
            data: json!(4),
        }
    );
    assert_eq!(
        odd,
        CallOutcome::Returned {
            terminal: "no".into(),
            data: json!(3),
        }
    );
}

// MARK: Construction

#[test]
fn test_rejects_incompatible_edge() {
    let error = Patch::builder("mistyped")
        .hook("start", Schema::string())
        .terminal("done", Schema::integer())
        .edge("start", OUT, "done")
        .build()
        .unwrap_err();
    assert!(matches!(error, BuildError::Incompatible { .. }), "{error}");
}

#[test]
fn test_rejects_edge_into_hook() {
    let error = Patch::builder("looping")
        .hook("start", Schema::any())
        .hook("again", Schema::any())
        .edge("start", OUT, "again")
        .build()
        .unwrap_err();
    assert!(matches!(error, BuildError::EdgeIntoHook(_)), "{error}");
}

#[test]
fn test_rejects_edge_from_unknown_output() {
    let error = Patch::builder("dangling")
        .hook("start", Schema::any())
        .terminal("done", Schema::any())
        .edge("start", "missing", "done")
        .build()
        .unwrap_err();
    assert!(matches!(error, BuildError::UnknownOutput { .. }), "{error}");
}

// MARK: Resuming

/// Returns its input, `runs` counting how often it ran from the start, but
/// never the first time; resumed, it does.
struct Slow {
    runs: Arc<AtomicUsize>,
}

#[async_trait]
impl Intrinsic for Slow {
    fn signature(&self) -> Signature {
        Signature::direct(Schema::any(), Schema::any())
    }

    async fn run(&self, _ctx: ActionContext, _input: Value) -> anyhow::Result<Vec<Emission>> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        std::future::pending().await
    }

    async fn resume(&self, _ctx: ActionContext, input: Value) -> anyhow::Result<Vec<Emission>> {
        Ok(vec![Emission::new(OUT, input)])
    }
}

#[tokio::test]
async fn test_a_suspended_call_goes_on_from_where_it_was() {
    let runs = Arc::<AtomicUsize>::default();
    let quick = Arc::<AtomicUsize>::default();
    let split = intrinsic(
        Signature {
            input: Schema::any(),
            outputs: [
                ("quick".into(), Schema::any()),
                ("slow".into(), Schema::any()),
            ]
            .into_iter()
            .collect(),
            behavior: Behavior::Fanout,
        },
        |_ctx, _input| async move {
            Ok(vec![
                Emission::new("quick", json!(1)),
                Emission::new("slow", json!(2)),
            ])
        },
    );
    let once = {
        let quick = quick.clone();
        intrinsic(
            Signature::direct(Schema::any(), Schema::any()),
            move |_ctx, input| {
                quick.fetch_add(1, Ordering::SeqCst);
                async move { Ok(vec![Emission::new(OUT, input)]) }
            },
        )
    };
    // The slow half runs a patch deeper.
    let inner = Patch::builder("inner")
        .hook("start", Schema::any())
        .intrinsic("slow", Arc::new(Slow { runs: runs.clone() }))
        .terminal("done", Schema::any())
        .edge("start", OUT, "slow")
        .edge("slow", OUT, "done")
        .build()
        .unwrap();
    let patch = Patch::builder("join")
        .hook("start", Schema::any())
        .intrinsic("split", split)
        .intrinsic("quick", once)
        .subpatch("inner", inner, "start")
        .wait("wait")
        .terminal("done", Schema::any())
        .edge("start", OUT, "split")
        .edge("split", "quick", "quick")
        .edge("split", "slow", "inner")
        .edge("quick", OUT, "wait")
        .edge("inner", "done", "wait")
        .edge("wait", OUT, "done")
        .build()
        .unwrap();

    let kept = Arc::new(MemoryWork::new(Duration::ZERO));
    let harness = ivcore::spawn(Some(kept.clone()));
    let call = harness
        .call(&patch, "start", json!(null), CallOptions::default())
        .unwrap();
    let root = call.root;
    let mut tree = harness.tree();
    tokio::time::timeout(
        Duration::from_secs(5),
        tree.wait_for(|tree| {
            tree.records
                .iter()
                .any(|record| record.state == RecordState::Parked)
        }),
    )
    .await
    .unwrap()
    .unwrap();
    harness.suspend(root);
    harness.flush().await;
    let stopped = call.outcome().await;
    assert!(
        matches!(&stopped, CallOutcome::Failed { action, .. } if action == HARNESS),
        "{stopped:?}"
    );
    assert!(harness.tree().borrow().records.is_empty());

    let harness = ivcore::spawn(Some(kept.clone()));
    let (call, ()) = harness
        .resume_with(&patch, kept.tree(root), Authority::default(), |_| ())
        .unwrap();
    assert_eq!(call.root, root);
    let outcome = tokio::time::timeout(Duration::from_secs(5), call.outcome())
        .await
        .unwrap();
    assert_eq!(
        outcome,
        CallOutcome::Returned {
            terminal: "done".into(),
            data: json!({"results": [
                {"edge": "quick.out", "data": 1},
                {"edge": "inner.done", "data": 2},
            ]}),
        }
    );
    assert_eq!(quick.load(Ordering::SeqCst), 1);
    assert!(runs.load(Ordering::SeqCst) <= 1);
    harness.flush().await;
    assert_eq!(kept.tree(root), []);
}

#[tokio::test]
async fn test_an_action_that_doesnt_say_how_to_resume_fails() {
    let wait = intrinsic(
        Signature::direct(Schema::any(), Schema::any()),
        |_ctx, _input| std::future::pending(),
    );
    let build = |name: &str| {
        Patch::builder(name)
            .hook("start", Schema::any())
            .intrinsic("wait", wait.clone())
            .terminal("done", Schema::any())
            .edge("start", OUT, "wait")
            .edge("wait", OUT, "done")
            .build()
            .unwrap()
    };
    let patch = build("waiting");
    let kept = Arc::new(MemoryWork::new(Duration::ZERO));
    let harness = ivcore::spawn(Some(kept.clone()));
    let call = harness
        .call(&patch, "start", json!(null), CallOptions::default())
        .unwrap();
    harness.suspend(call.root);
    harness.flush().await;

    let resume = |patch, stored| harness.resume_with(patch, stored, Authority::default(), |_| ());
    let stored = kept.tree(call.root);
    let refused = |patch, stored| resume(patch, stored).map(|_| ()).unwrap_err();
    assert_eq!(refused(&patch, Vec::new()), ResumeError::Missing);
    let other = build("other");
    let mismatched = ResumeError::Mismatched("other".into());
    assert_eq!(refused(&other, stored.clone()), mismatched);
    // Cut off from what it was waiting on.
    let mismatched = ResumeError::Mismatched("waiting".into());
    assert_eq!(refused(&patch, stored[..1].to_vec()), mismatched);

    let (call, ()) = resume(&patch, stored).unwrap();
    let expected = CallOutcome::Failed {
        action: "waiting/wait".to_owned(),
        error: INTERRUPTED.to_owned(),
    };
    assert_eq!(call.outcome().await, expected);
}

// MARK: Storage

/// A place to keep the tree that has no room.
#[derive(Debug)]
struct Full;

#[async_trait]
impl TreeStore for Full {
    async fn apply(&self, _changes: &[TreeChange]) -> anyhow::Result<()> {
        anyhow::bail!("the disk is full")
    }
}

#[tokio::test]
async fn test_an_action_that_cant_be_stored_first_doesnt_run() {
    let ran = Arc::new(AtomicUsize::new(0));
    let count = {
        let ran = ran.clone();
        intrinsic(
            Signature::direct(Schema::any(), Schema::any()),
            move |_ctx, input| {
                ran.fetch_add(1, Ordering::SeqCst);
                async move { Ok(vec![Emission::new(OUT, input)]) }
            },
        )
    };
    let patch = Patch::builder("count")
        .hook("start", Schema::any())
        .intrinsic("count", count)
        .terminal("done", Schema::any())
        .edge("start", OUT, "count")
        .edge("count", OUT, "done")
        .build()
        .unwrap();
    let harness = ivcore::spawn(Some(Arc::new(Full)));
    let call = harness
        .call(&patch, "start", json!(null), CallOptions::default())
        .unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(10), call.outcome())
        .await
        .unwrap();
    let CallOutcome::Failed { error, .. } = outcome else {
        panic!("{outcome:?}");
    };
    assert!(error.contains("couldn't be stored first"), "{error}");
    assert_eq!(ran.load(Ordering::SeqCst), 0);
}
