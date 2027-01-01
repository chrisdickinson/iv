# TODO

Open issues in `taxonomy.md`. Checked items were settled by the v1 scaffold;
the answer follows the arrow.

## Contradictions

- [x] Exit tool ownership is circular → the agent owns exit tools; they're kept out of its World Spec
  - [x] Exit Requirement: tool names "must be present in the owning agent's World Spec"
  - [x] Agent: agent "contributes exit requirement tool definitions and implementations to its world spec"
  - [x] Decide whether exit tools are visible to the model before quiescence (early exit?) → no; offered alone after quiescence, 3 attempts
- [x] Parked leaves vs. tasks
  - [x] Task: "each leaf of the Activation Tree is executed by a task" → "each executing leaf"
  - [x] Harness: "runs leaves as tasks" → same fix
- [x] Patch: "Nodes in the graph may represent a program or agent" is stale; nodes are Actions
- [x] "When a patch is built" (Action) vs. "construction time" (Activation): pick one term → "built"
- [x] Runtime type-checking is described at the wrong boundary
  - [x] Exit tool calls are internal to the agent, not "input to the overall system"
  - [x] Restate as: untrusted data (external hook calls, LLM tool arguments) is type-checked at runtime

## Ports vs. edges

- [x] Add an **Output** entry
  - [x] Schemas belong to named outputs, not edges ("the emitting edge's output schema")
  - [x] Can one named output feed multiple edges? → yes, one thread per edge
  - [x] Fanout: every named output, or every edge? → once per named output
  - [x] Terminal matching: "every outer output edge" should mean named outputs → outer outputs are derived from Terminals; nothing to match
  - [x] Wait's `{edge, data}`: edges are unnamed; what identifier goes there? → the source output, `node.output`

## Multiple inputs

- [x] Action allows "zero-to-one input schema", but Wait/Select take several differently-typed edges → joins declare no input schema and derive their output
  - [x] Is Select's output a tagged union like Wait's? → no; an untagged union
  - [x] May an ordinary action have multiple incoming edges? Must each match its input schema? → yes; yes
  - [x] Does any action actually have zero inputs? → only Wait/Select, which accept any edge

## Action Behavior

- [x] Group behaviors by axis so "one or more" combinations are legible
  - [x] Emission: Direct, Conditional, Router, Fanout
  - [x] Join: Wait, Select
  - [x] Boundary: Terminal
  - [x] Modifier: Cached
- [ ] Add a behavior that emits N times on one output (map over a list)
- [ ] Cached Action
  - [ ] Store the emitted edge, not just data
  - [ ] Define cache key, scope, and lifetime

## Missing concepts

- [ ] Failure semantics
  - [x] Define errors for provider failures, failed tools, crashed Facilitator → errors, panics, and behavior violations fail the root call; tool errors go back to the model
  - [x] Outer actions silently empty on exhaustion; root frames get *exhausted*. Reconcile. → exhaustion propagates outward to the Root Frame
  - [ ] Recovery: retry transient provider errors? Let a patch handle a failure (e.g. an error output) instead of failing the whole call?
    - A **Call Action** routes a failed tool invocation to its `error` output; other actions still fail the call
- [ ] Resume semantics → a server's instances resume, on another server if there is one (docs/server.md); other live records left by a dead process are logged `abandoned` and dropped at startup
  - [x] Resumed leaves re-execute: state at-least-once → each action says how it resumes (`Intrinsic::resume`), and fails by default
  - [x] Tool side effects repeat; idempotency expectations? → an interrupted tool call isn't repeated; the model is told and decides
  - [x] Agents restart their conversation (record holds only input) → they go on from its last whole message
  - [ ] Resume subagents and jobs, whose Root Frames end with the server
  - [ ] Keep an instance a factory made (a VM, a copy) for the next server
  - [ ] Resume a call after its image changes
  - [ ] Keep what's said to a call until its agent has read it
- [x] Cancellation across root frames
  - [x] Select cancelling an agent orphans subagent root frames started by its tools (cost leak) → the patch tool cancels the frame it started
  - [x] Consider linked-by-default cancellation with opt-out → not adopted; Root Frames stay independent and callers propagate
- [x] Tracing → **Activation Log**
  - [x] Records reference ids of replaced (gone) records; tracing needs an event log, not just the tree
- [x] Wait: specify ordering of the emitted list → arrival order
- [ ] Credential management (v1: provider keys and MCP bearer tokens come from environment variables named in `runner.kdl`)
  - [ ] Where do Provider credentials live, and who can read them?
  - [ ] How do tool implementations / MCP Servers / Substrates receive credentials?
  - [ ] Scoping: per harness, patch, agent, world binding, or root frame? → per owner, `Scope::Owner`; a factory's connection is the runner's
    - [x] Record the attach scope on root frames → `owner`, with `actor`
  - [x] OAuth for MCP servers: discovery, client registration, the interactive flow, refresh → `auth "oauth"`: RFC 9728/8414 discovery (falling back to the server's origin as issuer), dynamic registration or a configured `client_id`, PKCE through a loopback redirect, refresh and step-up; grants saved per resource under `$IV_STATE_DIR/oauth`; `iv login` authorizes ahead of a run
    - [ ] Client ID metadata documents iv hosts itself (a configured `https` `client_id` works today)
    - [x] Grants follow the attach scope; the `local` owner's are the runner's
    - [ ] A TUI prompt for authorization (today a lazy attach opens the browser and logs the URL)
  - [ ] Keep secrets out of persisted Activation Records, conversations, and traces
  - [ ] Can a subagent inherit or narrow its caller's credentials?
  - [ ] Rotation and revocation for durable, long-running trees
  - [ ] Should a Proxy be able to gate credential use?
- [x] Intrinsics (agents are defined in terms of a patch, but facilitators are
  defined in terms of intrinsics) → **Intrinsic** entry
- [ ] Remote profiles
  - [ ] Drift policy: a drifted tool fails only its calls; should drift fail the whole world?
  - [ ] Constraint keywords (`minimum`, `pattern`, …) make a server's schema unreadable, so its tool can't satisfy a spec. Model them, or let a profile accept them unchecked?
  - [ ] Listen for server notifications over streamable HTTP's GET stream (v1 reads them only from POST responses)

## Middleware

- [x] Where it lives → the runner names intercepts; the patches they call are its own (`patch:<name>`) or the image's (`./<profile>`)
- [x] Ordering → listing order, outermost first
- [x] Disposition → none: the patch is the tool; `success` is the result, `error` a failure
- [x] Typing → `success` must satisfy the tool's `returns`; `caller=` keeps model-only shaping (e.g. truncation) away from patches
- [x] Recursion → an intercept skips calls from inside a call it started
- [x] Typing `next` → runtime only: `next.success` is `any`; the tool's `returns` is checked when the patch reaches `success`. Typed per-tool linking was rejected: only a patch pinned to very specific tools could use it
- [x] Let a `script` continue the call → `import { next } from "iv:middleware"`: `next(args)`, or `next()` for the original arguments; a script's `world=`/`profile=` are optional
- [x] Classify calls against the session → an intercept whose agent holds `History` (`read`/`search` the intercepted call's transcript); `Shell`'s `bash` and `JavaScript`'s `run_js` have no allowlist of their own
  - [ ] A rules pre-filter (a `script` node ahead of the agent) for calls that are plainly fine, so not every `ls` costs a model turn
  - [ ] `History` reads a whole transcript per call; page in the store if sessions get long
- [ ] Tracing: spans from the **Activation Log** (intercepts are root frames) and an OTLP exporter in ivcli, not a patch
  - [ ] Propagate `traceparent` to MCP servers in `_meta`
  - [ ] Provider spans (gen_ai conventions) around `complete`
- [x] `invoke="./<profile>[/<hook>]"`, like triggers' `call`; the hook gets the fields of the call it declares, `instance` and `instance_id` (the minted instance) among them
- [x] `caller="factory"`: middleware over a factory's `request`/`ready`/`dispose` (#40); `dispose` is watched, not refusable
- [ ] Let an image require an intercept, as it requires a provider slot, so an unattended image won't link without review
- [ ] Record a fingerprint of the runner's middleware on Root Frames, beside the image hash
  - [x] A frame running one of the runner's own patches records the hash of the image they build into
- [ ] Cache approvals (tool + arguments); record them in the log so resumed leaves don't re-ask
- [ ] Fold in other policy: Cached Action, budgets (turns, depth, tokens), retries, credential injection
- [ ] Undeclared tools (a model's invented names): a dispatch step in the Facilitator that repairs names before middleware

## Jobs

- [x] Who decides to background → a `background` middleware's yield deadline, or anyone holding the job; the model only waits, polls or cancels
- [x] Telling the model → an **Inbox** per conversation, drained at each turn boundary; jobs post their ends, the TUI posts what the user types while a call runs
- [x] Quiescence → open jobs and a nonempty inbox prevent it; the model can `job_cancel` jobs
- [x] Count each frame's jobs → the TUI's patches menu (` · 2 jobs`), with jobs nested under the frame that started them
- [ ] Persist the inbox per session, so an arrival at an idle session starts a turn (with session-lifetime jobs, below)
- [x] A job as a Root Frame → a one-node patch around the tool, called with the caller's session; it inherits the caller's `Frame` (depth, intercepts) via `ToolImpl::enter_job`
- [x] Running out of turns → cancels open jobs, which counts as their end; the model hears so before its last reply or conclusion
- [ ] A subagent's progress in its job's output: the sink is task-local, and a patch tool's frame runs in other tasks
- [ ] Hand the TUI each job (an `AgentEvent`), with a key to detach the selected call
- [ ] Output rules, e.g. `yield-on match="Listening on"` for servers that never exit
- [ ] Spill output past a threshold to `$IV_STATE_DIR/jobs/<id>.log`
- [ ] Session lifetime: a job that outlives its call, whose end starts a turn in the session
- [ ] Persist jobs (Postgres) for history
  - [x] After a restart, tell the model a job was lost, as with unanswered calls
- [ ] Cap jobs per Root Frame
- [ ] Code mode: async, interruptible Wasm (epoch interruption) so a script can be detached and cancelled

## Instances

- [x] Separate a world (a type) from its instances → `instance <name> "<world>" scope=…`; agents and patches name instances
- [x] Drop agents' inline `world { }` and implicit instances: a world no instance names fails the build
- [x] The runner configures instances (`instance <name> { profile … }`), not worlds
- [x] Middleware selects a world (`world=`, every instance of it) or one instance (`instance=`); `start` gets both
- [x] Factory interface in the prelude: `request`, `ready`, `dispose`
- [x] Where an instance is declared says who owns it, replacing `scope=` (#32): in a patch, minted per entry into it; at the top level, per instance of the exported world; `input`, passed by the instantiator (the TUI and `ivcli` pass the runner's own)
- [x] Bind instances on `Frame`: tools resolve their instance when called, through the calling frame (`Resolve`); jobs inherit the frame, so they share its patch entry's instances
- [x] Runner `factory <name> { …; max N; makes … }` (#55): an MCP server implementing `Factory`, for the instances it selects by name or world; `max` makes a use wait
  - [x] Middleware chooses among them: a runner's patch continues `request` with another (`next vms { factory "vms"; … }`, or `next({ factory: vms })` in a script, from `iv:factories`)
  - [ ] When a factory is full: a use waits forever, even if what it waits for is waiting on it
  - [ ] Link refuses a factory that's itself instanced by a factory, and a non-deterministic `dispose` (an agent)
- [x] Route a minted instance's calls through its factory's connection, by signed instance id (#49), replacing the servers `ready` returned; built-in profiles run in the box under `ivsrv tools`
  - [ ] Attach with `Scope::Instance(id)`, and OAuth grants per instance
  - [x] Stream a routed call's output over stdio, so a background job's progress shows before it ends
  - [ ] Stream it over HTTP too, e.g. from `iv-microvm`
- [x] Make instances explicit (#60): the runner's machine is a factory (`ivsrv tools`), inputs are passed, and export instances share nothing else

## Server

- [x] Run the harness as a server (#63): `ivsrv serve` on loopback, with ivtui as its client; see `docs/server.md`
- [x] An owner on each export instance and session, and an actor on each call, set from the connection
- [x] Connection-scoped and detached instances, the latter with a time limit
- [ ] Logging in, and who may act for an owner; until then the server refuses addresses beyond loopback
- [ ] Clients lend instances, e.g. a laptop's `Neovim`, called back over their connection
- [x] ivtui runs a harness of its own (#65): `tui.kdl`, with `voice` and `refine`; see `docs/server.md`
  - [x] It keeps conversations and the Activation Log in a SQLite file, as ivcli does by default
  - [ ] Show them in the TUI
- [ ] The server's exports reach the TUI's harness, or another, over MCP
- [ ] Harnesses inside harnesses: an inner one asks the outer for completions, so no provider key enters a VM
- [ ] Budgets per owner
- [x] ivtui reconnects when its connection drops, within a minute to what it was running; see `docs/server.md`
- [x] Postgres is the record of instances, so servers of a `--pool` share them and take over from each other; see `docs/server.md`
- [ ] Move instances to a server that joins, rather than only from one that leaves

## MicroVMs

- [ ] Back instances with AWS Lambda MicroVMs (#49): `apps/iv-microvm`, `examples/microvm`
  - [ ] Run it on AWS, and compare a clean and an incremental build with the laptop's
  - [ ] Getting work out of a VM: it returns a diff, and the host pushes, so no VM holds git credentials
  - [ ] Authenticate `iv-microvm`'s HTTP clients, so it can run somewhere but loopback
  - [ ] Release binaries of it
  - [ ] Interface text rendered from config (e.g. a root) still shows the host's
- [x] Pass an instance to a patch, explicitly (#42): `input <name> "<world>"` declares it, and `passing <name> "<instance>"` fills it where a profile names the patch, or at a `call`. Nothing is ambient: a top-level instance is only a name to pass
- [x] Prepare an instance from the file (#42): `instance { with "<world>/<profile>" <input> }` attaches a `Lifecycle`, run after the factory's `ready` and before its `dispose`; `with <world> <input>` attaches an extension, whose profiles are merged
  - [ ] What fits is strict: the same interface, and an equal binding if the type gives one. Consider an interface whose tools are a superset
  - [ ] Split `with` into `extend` and `prepare`? (#45)
  - [ ] Configure an attachment, by a `binding` on its `with` node
  - [ ] Nested minting: an attachment's own containers inside its instance aren't tracked
- [ ] Persist instances (Postgres): minted id, world, handle, owner, state; sweep with `dispose` at startup, as abandoned records are
- [x] `caller="factory"` for middleware, so an approval can gate `request` and never `dispose`
- [ ] An instance's end (out of memory, a wall-clock limit) posts to its conversation's **Inbox**
- [ ] Capability requests: an image says what an instance must guarantee (`isolated`, no network), the runner what its factory provides; link checks
- [ ] Forking an instance from another (`factory_fork`), for N copies of one state
- [ ] Instances that outlive a TUI run: an instantiator that mints per **Session** needs persisted sessions and a TTL

## Agents as patch nodes

- [x] An agent is a patch node, written inline with an id; top-level `agent` is gone, and there's no short form
- [x] `patch:<name>` interfaces (a tool per hook) replace `agent:<name>`; `description` moves to the patch; worlds name `profile <name> "patch:<name>"`
- [x] `default_patch`, triggers, `ivcli call`/`patches` and the TUI name patches; conversations are keyed by `<patch>/<node>`
- [x] Replace `default_patch` with a module's exports (#30)
- [ ] Sessions stored before this keep agent names, so their conversations don't resume

## Modules (#30)

- [x] `export { profile <name> "patch:<patch>" }`: the module's unnamed world, which consumers instantiate; replaces `default_patch`. The TUI talks to `chat`
- [ ] Consumers instantiate the exported world, which mints the file's instances beneath it (#37)
  - [x] `Runtime::instantiate` → `ExportInstance`; the TUI (one per run), `ivcli call` (one per call) and triggers call through it; `dispose` cancels everything running under it
  - [x] Calls into it run under a frame bound to it, inherited by patch tools, jobs and intercepts; scripts import `iv:./<profile>` against that binding
  - [x] It mints the file's top-level instances, and takes its `input`s from the instantiator
  - [ ] `list_modules` lists `iv:./<profile>`
- [x] Another file imports a module's world and instantiates it, `<instance>/<profile>/<hook>`: `import <world> "<path>"`; an instance of it is an `ExportInstance` of the module, minted where it's declared, passed its `input`s
  - [x] a module attached to each instance of a world (#42)
  - [ ] Map a module's provider slots (today they're filled by name)
  - [x] The importer's intercepts cover a module's calls to instances it was passed: those calls go through the importer's stack, pinned to the passed instance
  - [ ] Middleware over a module's own instances: today they're opaque to the importer
  - [ ] Import by URL or from a built image, pinned by hash
  - [ ] Agents' tool names for a module's profiles (`<profile>` or `<profile>_<hook>`): settle against `rename`
- [ ] Export profiles of other interfaces than patches'
- [ ] Inputs: an image-level `binding` the importer passes (#32), or slots the instantiator fills
- [ ] Serve an image's exported world over MCP, so another harness consumes it

## Nits

- [ ] Select vs. Terminal: Select races at one node; Terminals race as a group. Say so.
- [ ] Root Frame: "a hook's external caller, a tool implementation, or any other caller" is redundant
- [x] Agent: "reused if invoked multiple times in quick succession (if the inputs match)" is vague → replaced by **Session**
  - [x] Is this Cached Action or provider prompt caching? → neither
- [x] Agent: Hook → Facilitator doesn't say where the template is rendered → a Render intrinsic
  - [x] Facilitator "takes an initial message", but the hook receives JSON → it takes `{prompt}`
- [ ] Hook: "Calling a named hook starts the patch" → starts *a call* of the patch
