# taxonomy

The definition languages have references of their own:
[iv.kdl](docs/iv-kdl.md) (what the harness is) and
[runner.kdl](docs/runner-kdl.md) (where it runs).

<!-- keep this document alphabetized. -->

## Action

A node in the patch representing potential execution. Each node has zero-to-one
input schema and zero-to-many output schemata.

An action may have any number of incoming edges, and each must be compatible
with its input schema. Only **Wait** and **Select** Actions declare no input
schema: they accept every incoming edge and derive their output schema from
them.

An action may be activated. Activation writes an **Activation Record** to the
harness's **Activation Tree**. The record is removed once the action's work
completes; see **Activation** for how records are replaced as activations
travel along edges.

Actions may be defined in terms of internal patches. Such an action names the
**Hook** it enters through; its input schema is that hook's schema, and it has
one **Output** per **Terminal Action** of the internal patch, with the same
name and schema. Because the outputs are derived from the Terminal Actions,
there is nothing to match. Activating such an action pushes a frame: the outer
record remains in the tree as the parent of the records created by the
internal patch. It behaves as a **Router Action**, except that it emits
nothing when its internal patch is exhausted; see **Activation**.

Every other action is an **Intrinsic**.

---

## Action Behavior

The behavior of an action with respect to its input and output edges. Behaviors
fall along separate axes:

- Emission: how an action emits on its outputs. Every action other than a join
  or a Terminal Action has exactly one of these.
  - Conditional Action
  - Direct Action
  - Fanout Action
  - Router Action
- Join: how an action combines the threads arriving on its N incoming edges
  into one output.
  - Select Action: continues with the first thread to arrive.
  - Wait Action: continues once every thread has arrived.
- Boundary: where a thread leaves its patch.
  - Terminal Action
- Modifier: may apply to any action.
  - Cached Action

---

## Activation

An activation is an event which travels from a source action to a destination
action. The recipient action _activates_, using the activation data as input.

Activation data adheres to the schema of the **Output** it was emitted on.
Patches with incompatible output/input schemata along an edge are rejected
when the patch is built: they cannot be executed, so activations within a
patch are not type-checked at runtime. Untrusted data is type-checked at
runtime instead. Untrusted data is input from external hook calls, and
arguments an LLM supplies to tools and exits.

Traversing an edge is a tail call. When an action completes and emits an
activation along an output edge, the downstream record _replaces_ the emitter's
record, inheriting its parent. Edge traversal therefore never deepens the tree,
and cycles in a patch run in constant depth.

When an action emits more than one activation (e.g. a Fanout Action), the first
replaces the emitter's record and each additional activation starts a sibling
branch under the same parent.

The records sharing a parent are the **Threads** of that parent's internal
patch. Threads run concurrently and are joined explicitly: a **Wait Action**
joins them, a **Select Action** races them. A **Terminal Action** is a Select
at the patch boundary; see its entry.

Cancelling a record removes it and all of its descendants. Work in flight is
abandoned.

An action which completes without emitting removes its record. If an interior
record's last child is removed without reaching a Terminal Action, the interior
action completes without emitting, whatever its behavior, and its record is
removed in turn. Exhaustion propagates outward until it reaches a record with
other live threads, or the **Root Frame**, whose caller receives an
_exhausted_ result. The tree is a forest of Root Frames; when a root frame is
removed, that call is complete.

An action fails when its work returns an error or panics, or when its
emissions break its behavior (e.g. a Direct Action emitting twice). A failure
fails the whole call: the root frame and every record under it are removed,
and the caller receives a _failed_ result naming the action. Errors a
**Facilitator** reports back to its provider, such as a failed **Tool
Invocation**, are not failures.

---

## Activation Log

An append-only record of changes to the **Activation Tree**: each record's
insertion, each change of its state, and each removal with its reason
(replaced, exhausted, cancelled, returned, or failed). Records name the records
whose emissions produced them, which are usually gone by the time anyone looks;
the log keeps them, so a call can be traced after the fact.

---

## Activation Record

A frame in the **Activation Tree**. Holds:

- A stable id
- A reference to the action definition (or, for a **Root Frame**, the patch
  and hook)
- The input (activation data)
- A reference to its parent record: the **Continuation** to invoke when an
  internal patch terminates
- The ids of the records whose emissions produced it (several, for a Wait
  Action), preserving the causal chain for tracing (see **Activation Log**)

The Activation Tree is the state the harness persists in order to resume
durable execution.

---

## Activation Tree

The set of live **Activation Records** held by the harness, organized as a
tree (a "cactus stack"): sibling branches share parent records. Leaves are
executing actions or threads parked at a **Wait Action**; interior records are
suspended actions awaiting the termination of an internal patch.

Each call from outside a patch creates a **Root Frame**.

---

## Actor

Who made a call: whoever is connected to the **Harness** when it's served. What
the call starts has the same actor. An instance of the exported world can
outlive the connection that made it, so the actor belongs to each call; the
**Owner** belongs to the instance.

---

## Address

How a reference names an **Instance**, one of its profiles, or a tool of
that profile: one path, `<instance>[/<profile>[/<tool>]]`. Each place that
takes one takes a single depth: `using` an instance, a **Call Action** a
tool, `ivcli import` a profile. The tool segment is the **Interface**'s name
for the tool, never a profile's rename, so renaming for the model changes no
address. Middleware selects with patterns, which may write `*` for a segment
and leave later ones off. Definitions (worlds, runner.kdl's `instance`
blocks) nest rather than use addresses.

---

## Agent

A type of action, and a kind of **Patch** node: an agent is written inline in
a patch (`agent <id> { … }`), and exists only there.

An agent combines a World Spec with a World Binding, a provider, prompt cache
configuration, and optional exit requirement.

An agent is an action defined by an internal patch: **Hook → Render →
Facilitator → Terminal Actions**. The hook's input schema is inferred from the
prompt template. Render is an **Intrinsic** that renders the template with the
hook's input, producing the `{prompt}` the Facilitator takes. The patch has one
Terminal Action per exit, named after that exit, whose input schema is the
exit's parameter schema. The agent's outputs are therefore named after its
exits. An agent without an exit requirement has a single
Terminal Action, `reply`, carrying the final assistant message as `{text}`.
Terminal schemas carry the exits' fallback descriptions; the
Facilitator, linked for its provider, carries the resolved **Text**.

From a certain point of view, an agent is a sort of virtual machine (in the
tradition of an OS process), a set of instructions which execute towards an
outcome with an interface to the outside world, with the ability (through that
interface) to invoke sub-processes.

The agent may hold exit requirements. Once the conversation has quiesced, a
final message asks the model to conclude, and its reply is constrained by
structured output to name one exit with that exit's arguments. The exit named
determines which Terminal Action is reached, and thus which output the agent
emits on. Exits are offered only then, so the model cannot exit early. The
world's tools stay declared but can't be called. An invalid reply is answered
with what's wrong and the model tries again, for up to three attempts in all;
then the agent fails.

Exits belong to the agent, not to its World. They are absent from the World
Spec, and they have no implementation, since naming one concludes the
conversation. Their names must not collide with World Spec tools.

Input to an agent comes in the form of JSON; it is templated into the agent's
prompt, which is rendered again on every call. A call without a **Session**
starts a new conversation. A call within a Session resumes that session's
latest inactive conversation with the agent, sending the prompt as its next
message. An agent is named by its patch and node, `<patch>/<node>`, and that
name keys its conversations. A concluded conversation is never resumed.

---

## Argument

The specific value provided to a tool invocation, fulfilling a single
**parameter**.

---

## Attach

Resolving the profiles whose tools depend on a credential, such as an **MCP
Server**'s, once per credential scope, which is the call's **Owner**: connecting and authorizing, listing
the tools, and checking that they satisfy the **Interface**. An agent's remote
profiles attach before it first runs in a scope, and the result is cached for
the scope. A failure fails the root call that needed it, listing every
problem; the runner keeps going.

Once attached, a remote that announces a change, or whose connection drops,
is listed and checked again. A tool that no longer satisfies its spec fails
its calls with an error the model can read.

---

## Binding

The build-time half of a **Tool Profile**'s parameters: values the harness
gives in `iv.kdl` (`binding { }`), checked against the **Interface**'s binding
schema when the **Image** is built, and baked into it. Model-facing text may
substitute them (`{{binding.<key>}}`), so an image presents the same text
wherever it runs. Compare **Configuration**.

---

## Cached Action

A type of action behavior. Returns a stored output for an input it has seen
before, without executing.

---

## Call Action

An **Intrinsic** that invokes one tool of a **Tool Profile** of a world
**Instance** directly, with no model in the loop. It names the instance, the
profile, and the
tool by its **Interface** name, before any renaming; the profile must select
it. Its input schema is the tool's parameters, so the edges into it are
checked when the patch is built.

It is a **Router Action** with two outputs: `success`, carrying the tool's
result, typed by what the interface declares the tool returns, and `error`,
carrying `{error}` when the invocation fails or returns something its
declaration doesn't allow. A failed invocation is therefore not a failure of
the call, and a patch may handle it.
The runner's **Middleware** applies to it as to a model's calls, unless an
intercept selects only agents (`caller="agent"`). A remote profile attaches
first, and an attach failure fails the call,
as it would for a **Facilitator**.

---

## Conditional Action

A type of action behavior. Emits on its single output edge, or not at all (a
gate). Compare to **Router Action**.

---

## Configuration

The link-time half of a **Tool Profile**'s parameters: values a **Runner**
supplies in `runner.kdl` (`instance <name> { profile <name> { } }`), per
**Instance**, checked against the
**Interface**'s config schema when it **Link**s the **Image**. They describe
where the harness runs, such as the directory a `ReadFs` profile is confined to.
Text can't substitute them. An interface declares each key as either
**Binding** or configuration, never both, and its implementation receives
the two as one object.

---

## Context

Information sent along with the initial turn in the conversation. Usually
includes "system prompt" along with prompts from every tool profile installed
in the agent's world.

---

## Continuation

What a parent record does when its internal patch terminates: for an outer
action, emit along the output edge matching the Terminal Action reached; for a
**Root Frame**, return the output to the caller.

---

## Conversation

A system prompt, initial context, and series of messages. Can be resumed or
replayed across providers. Providers may have their own schema for messages
in a conversation.

Conversations may quiesce: after an initial prompt, tool use invocations, &
responses from the provider there may be no further messages until another
**Prompt** is sent. Providers _may_ constrain a reply to a schema (structured
output), which provides **Exit Requirements**: a reply naming an exit
concludes the conversation.

Conversations may be "in progress", "inactive", or "concluded". A quiesced
conversation is "inactive".

---

## Direct Action

A type of action behavior. Emits exactly once on its single output edge.

---

## Edge

A typed connection from one action's named output to another action's input.
The output and input schemata must be compatible; see **Activation**.

---

## Exit Requirement

A list of tool names that form an exit condition: in order for an agent to
terminate it must invoke one of the tools from the requirements list. The
tools are defined by the owning agent and kept out of its World Spec; see
**Agent**.

Each tool named becomes a Terminal Action of the agent's internal patch; see
**Agent**.

---

## Facilitator

A type of action: an **Intrinsic**.

Takes a prompt (`{prompt}`) as input to start or resume a conversation via a
provider, then intercepts returned messages to handle tool use. Checks each
tool call's arguments against the tool's parameters, invokes tools from an
attached world binding, then sends tool result messages back to the provider.
Unknown tools, invalid arguments, denied calls, and failed invocations are all
sent back as error results; none of them fails the Facilitator. Turns are
unlimited unless the agent sets `max_turns`; past it, a model still calling
tools is told to wrap up: an agent with exits concludes, and one without
replies without tools.

Intercepts reach it as **Middleware** linked into its world binding.

---

## Factory

What makes and disposes of an **Instance**'s **Substrate**: a VM, a
container, a cloud machine, or a clone of a directory. A factory is a
**Tool Profile** of the prelude's `Factory` interface, so it may be
built in or an **MCP Server**, and **Middleware** sees its calls.
Its tools:

- `request {instance, name, world}` → `{handle}`: starts making the instance
  and returns quickly. `name` is the instance's as declared, so a factory may
  make some differently. The harness mints `instance` and records it first, so a
  crash between the two leaves something `dispose` can find.
- `ready {instance, handle}`: waits until the instance can be reached.
- `dispose {instance, handle}`: releases it. It accepts an instance it
  doesn't know, so the harness may retry it, and sweep after a crash.

The interface declares no **Configuration**: each implementation takes its
own. Optional abilities, such as forking an instance from another, would be
a second interface a factory may also implement.

A **Runner** names its factories and says which instances each makes, by
name, by world, or as whatever no other makes (`factory <name> { …; max N;
makes … }`). `max` counts them all. The runner's own machine is one like any
other: `ivsrv tools` serves its files and commands, or a copy of a
directory per instance. An instance with a profile that needs a machine and no
factory doesn't link.

**Middleware** may choose another: a runner's patch that intercepts `request`
continues it with the name of the factory to ask. The factory chosen makes the
instance and serves every call to it.

The server implementing a factory also serves its instances' tools: the
harness makes every call on its one connection to the server, naming the
instance and profile beside the call, and the server passes it on. It
returns no addresses or commands, so what the harness connects to and runs
is only what the **Runner** names. `iv-microvm` is one, for AWS Lambda
MicroVMs.

**Middleware** selecting `caller="factory"` sees its calls as tools of
profile `factory` of the instance, in the frame that minted it: it may
refuse `request` or `ready`, but a `dispose` it doesn't continue is made
anyway.

A use that ends while `request` runs, cancelled say, doesn't cancel it: the
harness waits for it, then disposes what it made.

Not yet: persisting minted instances, so a crash's leftovers are swept
with `dispose`.

---

## Fanout Action

A type of action behavior. Emits once on every named output; each output then
activates each of its edges.

---

## Harness

The system that holds Activation Trees, activates hooks on external events,
and runs executing leaves as tasks on a scheduler. A client makes an instance of
its image's exported world and calls into that, in one process or
[over a connection](docs/server.md).

---

## Hook

A type of action that serves as a named entry point into a patch. Each hook has
a name and an input schema; a patch's hooks form its input interface (see
**Patch**). Calling a named hook starts the patch.

A hook may be called by an outer action, which names the hook it enters
through, or by an external program. The harness is responsible for activating
the hook when external data arrives; the hook is responsible for parsing &
type-checking that data on arrival. Each external call creates its own **Root
Frame**, so concurrent events never share threads.

A hook has no incoming edges from inside the patch: a loop that returns to the
start targets the hook's successor. Every hook activation is therefore a call.

---

## Image

A harness as data, built from `iv.kdl`: provider slots with their
requirements, the interfaces its profiles use, its profiles with their
**Binding**s, and its patches, which embed their agents' patches. Everything external is an **Import**. An image is JSON with a format
version and the SHA-256 of its content, which names it; a **Runner** checks
both before linking it. See the [iv.kdl reference](docs/iv-kdl.md).

---

## Import

Something an **Image** names but doesn't contain: a provider, by slot; a
**Tool Profile** implementation, by **Interface** name; or an **Intrinsic**,
by name. Patches a patch's tools call resolve within the image.

---

## Inbox

What arrives for a conversation's model while it works: how its detached
**Jobs** ended, and what the user says while it runs (a UI posts it). The
**Facilitator** drains the inbox at each turn boundary, before it asks the
provider for the next message, putting each thing the user said in order,
and the jobs that ended between them as one notice. A conversation doesn't
quiesce while its inbox holds anything or a job is open; it idles until
something arrives.

---

## Instance

A named instance of a **World**: `instance <name> "<world>"`. Agents and
scripts (`using`), Call Actions and middleware name instances by
**Address**, never worlds; scripts import an instance's tools from
`iv:<instance>/<profile>`. A patch sees only the instances it owns and those
it's passed: the **Tool Profile** that names the patch says which, so a
top-level instance is a name to pass, not something in scope. Whatever names
the same instance shares its **Substrate**, so a file one of its profiles
writes, another reads; two instances of one world don't share. The
**Runner** configures each instance's profiles apart, and may implement one
with an MCP server.

Where it's declared says who owns it, and so when it's minted and how
long it lives:

- In a **Patch**: minted per entry into the patch, on first use, and
  disposed when the entry ends. Only the patch's own nodes use it, and
  patches it passes it to.
- At the top level: minted once per instance of the image's exported world,
  and disposed with it.
- As an `input`: whoever instantiates the image passes it, and owns it. The
  TUI and `ivcli` pass the runner's own, shared by every call.
- Attached to a world, `instance { with <world> <input> }`: one for each instance of
  that world, minted and disposed with it.

Its id is a UUID signed by the harness, `<version>-<uuid>-<mac>`, and opaque
to everything else. It isn't a secret: signing it catches one that was
changed on its way through **Middleware** or a server.

A **Factory** makes it if any of its profiles needs a machine; its other
profiles' tools run in the harness. Tools resolve their instance
when they're called, through the calling frame. See
[`instance` in iv.kdl](docs/iv-kdl.md#instance) and
[in runner.kdl](docs/runner-kdl.md#instance).

---

## Interface

A named set of tool definitions plus instructions for their use, with
optional schemas for its profiles' **Binding** and **Configuration**. It is
the spec side of a **Tool Profile**: an implementation, registered under the
interface's name, must accept every argument each tool's definition allows,
and return only what the tool declares it returns (`returns`; any value when
undeclared). The model sees the interface's text, never the
implementation's.

Each patch also has an interface, `patch:<name>`, generated by the build: a
tool per hook, named after the hook, whose parameters are that hook's input
and whose description is the patch's `description`. Its
implementation calls the patch, returning `{terminal, output}`: the terminal
reached and what it carries.

---

## Intrinsic

An action implemented directly in code rather than by an internal patch. It
declares its input schema, outputs, and behavior, and runs as a task when
activated. The Facilitator and the **Call Action** are intrinsics.

A patch that is data names its intrinsics, e.g. `iv:render`,
`iv:facilitator`, and `iv:call`, with their arguments as JSON. Linking looks
each name up in a registry and constructs the intrinsic from its arguments
and what it links against: providers and linked **Instances**.

---

## Job

A tool invocation an agent's **Facilitator** stopped waiting on. Every
invocation of a tool a `background` **Middleware** covers runs as a job from
the start; the Facilitator waits until it ends or is detached. The tool's
yield deadline detaches it, as may anything holding the job, so a call can
be backgrounded after it began. Detaching changes only who waits: the work
and its output go on. The model gets a placeholder naming the job as the
tool's result, and is told how the job ended in a later message, or by the
`job_wait` tool.

A job is a **Root Frame** of its own, calling a one-node patch around the
tool, so the **Activation Tree** and **Activation Log** show it and
cancelling the frame stops it. The frame inherits what the calling frame
passes to tools: its call depth, and the intercepts it's inside.

A detached job posts how it ended to its conversation's **Inbox**, unless
the model already knows: it waited on the job with `job_wait`, or cancelled
it with `job_cancel`. Open jobs keep a conversation from quiescing. A
cancelled job has ended, whoever cancelled it. When the turn budget runs
out, open jobs are cancelled, and the model is told so before it replies or
concludes.

---

## Lifecycle

A role a patch fills: preparing each **Instance** of a world, and cleaning
up after it. It's an interface of the prelude, `Lifecycle`, whose tools the
patch has as hooks, `ready` and `dispose`. A world attaches one with
`with "<world>/<profile>" <input>`. It runs in the instance, after its
**Factory** makes it and before its owner gets it, and again before the
factory disposes of it. The factory is the runner's, and says where an
instance runs; the lifecycle is the image's, and says what's in it.

---

## Link

Resolving an **Image**'s imports when a **Runner** starts: binding each slot
to a provider and checking its capabilities, building each **Instance**'s
profiles, with the runner's **Configuration** for each, using the implementation
registered for its interface and checking that it satisfies the interface,
then constructing each patch's intrinsics. Patches call each other by name,
so they link in any order. Link collects every failure; any failure means the
image can't run on that runner.

---

## MCP Server

A server running a standard protocol for creating a tool profile & associating it
with tool implementations. The server may be connected over a number of
transports.

A **Runner** binds an **Interface** to a server (`implement`), spawned over
stdio or reached over streamable HTTP. What the server lists can depend on
who is authorized, so its tools are checked against the interface when they
**Attach**, not when they **Link**. A tool's `outputSchema` is what it
returns; a tool without one returns an open object (`{text}`, or
`{content}` when its content isn't all text), which only an interface tool
returning an open object, or any value, accepts.

---

## Message

Provider APIs are implemented in terms of messages. Clients append messages to a
new or ongoing conversation, send the conversation to the provider, then receive
output tokens in the form of a new "assistant" message at the end of the
conversation.

---

## Middleware

Patches the **Runner** puts between an image's declared tools and their
implementations. An `intercept` selects invocations (an **Address**
pattern, with `*` for any segment; `world=`, matching every instance of a
world; `interface=`; and `caller=`, "agent" or "patch"; unset matches
anything) and `invoke=`s a patch instead of the tool: one the runner
declares, or one the image exports. **Link**
wraps each profile's implementations in the intercepts covering them, so a
Facilitator and a **Call Action** see the same stack; intercepts wrap in the
order the runner lists them, outermost first.

The hook `invoke=` names (`patch:<name>[/<hook>]` or `./<profile>[/<hook>]`,
the patch's only hook by default) receives those of `{tool, world, instance, instance_id, profile,
interface, arguments}` it declares: `tool` is the tool's **Address**, and
`instance_id` the **Instance** the call goes to, as minted for the caller;
it's named before it's minted, so a refused call mints nothing. Its terminals are `success` and `error`, like a **Call Action**'s outputs: whatever reaches `success`
is the tool's result, and reaching `error` (`{error}`) fails the invocation,
as does exhaustion or a failed action. Inside, a `next` node continues the
intercepted call, to the next intercept and finally the tool, with its
input's `arguments`, or the original ones; an agent in the patch does the
same with the `Middleware` interface's `call` tool, and a `script` with
`next(args)` (or `next()`) from `iv:middleware`, whose `invocation()` returns
what the hook received. So the patch may pass
the call through, change its arguments, decline it, or change or replace
its result, and none of that is visible to the caller. The continuation
runs in the intercepted call's context.

Whatever reaches `success` must satisfy the tool's declared `returns`, or the
invocation fails, so an intercept can't break a typed edge. An intercept
doesn't apply to calls made from inside a call it started (Root Frames
inherit this from the tool calls that start them), so an approving agent's
own tools aren't sent back to it. Link fails if an intercept's patch is
missing, its hook can't take that input, or its terminals aren't
exactly `success` and `error`.

Middleware can't add tools to a World Spec: a tool the model can see is the
definition's to declare.

---

## Output

Actions may have zero or more named outputs. Outputs have associated schemas. An
output may be associated with zero or more outgoing edges. When the action is
implemented in terms of an internal patch, its outputs are derived from that
patch's Terminal Actions; see **Action**.

An output with no edges terminates the current thread on traversal. An output
with multiple edges produces N threads of execution.

---

## Owner

Whose authority work carries: whose **Session**s it may use, and whose
credentials it **Attach**es with. The server sets it from the connection that
makes an instance of the image's exported world, and everything under that
instance inherits it: nested calls, **Job**s, imported modules, and the
runner's patches. KDL can't name it, and a **Patch** can't change it. See
**Actor**.

---

## Parameter

A named variable defined in a tool definition. May contain type information via
a schema (usually JSONSchema.) Compare to **argument**.

---

## Patch

A directed graph of work. Nodes in the graph are **Actions**. May contain
cycles. The harness may or may not expose tools allowing for dynamic
definition of new patches.

A patch's interface is its named **Hooks** (inputs) and named **Terminal
Actions** (outputs). Callers depend only on these names and schemas, so the
patch's internals may change without breaking them. It also takes the
**Instances** it uses, each an `input <name> "<world>"`: whoever names it passes
any that fits, so one patch may run in several.

A patch spec is a patch as data: nodes, with intrinsics named rather than
held, and edges. Linking a spec builds the patch; a patch whose intrinsics
were all linked by name serializes back to its spec. A patch with an
intrinsic built in code isn't data.

The harness writes patches in `iv.kdl` (`patch <name> { }`), and the
**Image** holds them as specs. Each node lists its
**Outputs** as children, each naming the nodes it goes to (`success "ask"`;
several names start a thread for each). Node kinds: `hook` and `terminal`,
with `param` schemas; `call`, a **Call Action**; `render`, an **Intrinsic**
(`iv:object`) that renders a template per `field` into an object of strings;
`agent <id> { … }`, an **Agent** defined in place, whose internal patch the
node embeds and whose outputs are its exits; and the joins `wait` and `select`. Edges are type-checked when the
image is linked. Each node kind is described in the
[iv.kdl reference](docs/iv-kdl.md#patch).

---

## Prompt

Text sent to an agent to start (or continue) a conversation loop. It is a
template: `{{path}}` substitutes a value of the agent's input, and `{{.}}`
the whole input.

---

## Provider

An LLM provider: LM Studio, OpenAI, Anthropic, etc. Requires configuration: a
base URL, authentication credentials, token limits, model & effort.

An agent names a provider slot, not a provider. The **Image** records what
each slot requires: tools, for an agent with any, and structured output, for
an agent with exits. The **Runner** fills each slot with a provider, a
provider path, and the capabilities it declares.

---

## Root Frame

The record created when a program outside the patch (a hook's external caller,
a tool implementation, or any other caller) calls a hook. It plays the role of
the outer action. It references the patch and the hook it entered through, and
may record the caller's identity (e.g. a tool invocation id) for tracing and
the **Session** the call belongs to. It has the call's **Owner** and **Actor**.
Its **Continuation** returns the patch's
output to the caller. When the patch was linked from an **Image**, the frame
records the image's hash, so a run traces to the exact harness that produced
it.

Root frames are independent: cancelling the caller does not cancel the frame,
so a caller that wants this must propagate cancellation itself. A tool
implementation that calls a patch does: cancelling the invocation cancels the
frame it started, so cancelling an agent also cancels its subagents.

---

## Router Action

A type of action behavior. Emits on exactly one of several named output edges.
Unlike a **Conditional Action**, a Router always emits.

---

## Runner

The process that links an **Image** and runs root frames. It owns everything
tied to a deployment (`runner.kdl`): the provider filling each slot, each
profile's **Configuration**, its **Middleware**, the database, credentials,
and the directory relative profile paths resolve against. It may declare
**Patches** of its own, for its triggers and middleware to call: they build
into a second **Image**, linked beside the harness's and reaching nothing of
it but the call they intercept. Factories and middleware cover both, naming
the runner's own instances `runner/<name>`. A frontend may be a runner with
only patches of its own and no **Image** to link them beside, as the TUI is for
those that work on the prompt (`tui.kdl`). See the [runner.kdl
reference](docs/runner-kdl.md).

---

## Scheduler

A subsystem of a program responsible for executing tasks. `Tokio` has a
scheduler, `Temporal` has a scheduler, etc.

---

## Schema

Plural: "Schemata".

A schema is a declaration of typing and value constraints in an interface
definition language (IDL.) Providers may require _different_ IDLs, so this
repository must use a language that can project into a subset of any of those
IDLs. A small subset of JSONSchema is the most commonly supported target schema
across providers.

---

## Select Action

A type of action behavior that races threads. The first activation to arrive
is emitted unchanged; every other thread under the same parent is cancelled.
Unlike a Wait's, its data is not tagged with the edge it arrived on. Its
output schema is the union of its incoming edges' schemata.

To limit the race to a subset of threads, put them in an internal patch.

---

## Session

A series of calls that continue one exchange, such as a chat. A **Root Frame**
may name the session it belongs to. A session has an **Owner**, and only their
calls may name it. An agent called within a session resumes
the session's latest inactive conversation instead of starting a new one; see
**Agent**.

---

## Subagent

An observed relation, not a mechanism. When a tool implementation activates a
patch (see **Terminal Action**) and that patch contains an agent, the
invoked agent is a subagent of the invoking one. Nothing in the harness treats
subagents specially.

---

## Substrate

When invoking a tool, a substrate is where the tool implementation executes.
Substrate may be shared across many tool implementations: consider a "read"
and "write" tool. If both take path arguments and both implementations share
a substrate, a "read" invocation may be able to see the contents of a "write"
invocation. If they are on different substrates, they will not.

Typically, a tool profile will execute in a common substrate. The profiles
of one **Instance** share one; a **Factory** makes it.

---

## Task

An asynchronous process representing the execution of some work on a computer.
See `tokio::task` as an example. A task is not specifically constrained to the
implementation of a Tokio task; it could run as a Temporal.io task or on a
thread (green or hardware.) Task implementation depends on the scheduler running
the task.

The implementation of a task may be durable or ephemeral -- a durable task may
save state to a database and resume in the face of restarts or crashes. An
ephemeral task loses state if the process running the task exits.

Tasks may be traced, as in opentelemetry/observability.

Each executing leaf of the Activation Tree is run by a task. A leaf parked at
a **Wait Action** has no task.

---

## Terminal Action

A named **Select Action** at the boundary of a patch; a patch's Terminal
Actions form its output interface (see **Patch**). The first thread to reach
any Terminal Action cancels its siblings; the input of that Terminal Action
becomes the output of the patch, tagged with the Terminal Action's name so the
caller knows which was reached. Where the output goes depends on the caller:

- An outer action: the parent record's continuation is invoked, and the outer
  action emits the output along the output edge of the same name. This is
  itself a tail call at the outer level, so a continuation is invoked at most
  once per activation.
- A calling program (a root frame): the frame is removed and the tagged output
  is returned to the program. A tool implementation that calls a patch returns
  this as its tool result.

If every thread under a root frame is removed without reaching a Terminal
Action, the frame is removed and the caller receives an _exhausted_ result. A
tool implementation reports this, or a _failed_ or _cancelled_ result, as an
error.

To wait for every thread before exiting, place a **Wait Action** upstream of
the Terminal Action.

---

## Text

Any model-facing string: a system prompt, prompt, instructions, or a tool,
exit, or parameter description. Text is given as plain text, as variants
keyed by provider path (e.g. `anthropic:claude:opus:5.5`), or both, with the
plain text as the fallback. When an agent is bound to a provider, the variant
whose key is the longest segment-wise prefix of the provider's path wins.
Every variant of a prompt must infer the same hook schema.

---

## Thread

A record and its descendants, among the records sharing a parent. See
**Activation**.

---

## Tool Definition

The tool definition is some explanatory text about the purpose of the tool call
which will be made available to the provider, along with a name for the tool and
its parameters.

---

## Tool Implementation

The facilitator invokes one or more tool implementations as the result of "tool
use" messages. The tool implementation is the specification of what code to run
to fulfill the tool invocation: MCP specifies a specific implementation for MCP
Server-provided tool implementations.

---

## Tool Invocation

A tool invocation may succeed, returning a value, or fail for a number of
reasons, returning an error. An intercepting **Middleware** may have
declined it, or the tool implementation may have failed.

---

## Tool Profile

A set of tools provided as a bundle, usually sharing a single **Substrate**. A
profile belongs to a **World**. It names an **Interface** (by default, the
interface named like the profile), has all of its tools, gives its
**Binding**, and may rename them (`as "deps_*"`, or `as "ask"` for a
single tool); the **Runner** supplies its **Configuration** for each
**Instance** of its world. Tools to be granted apart belong in **Interface**s
of their own, as `ReadFs` and `WriteFs` do. A profile of a patch's
interface (`profile researcher "patch:researcher"`) makes the patch's
agents subagents.

---

## Tool Use

A message type returned as part of the LLM provider's turn. Different providers
represent this in different ways: Claude may return a message with a `tool_use`
property, OpenAI may return a dedicated `type: "function_call"`-tagged message.
Tool use will select a tool from those presented to the agent and call it with:

- Some id to link the tool use to a response from the tool implementation
- A series of arguments to each of the tool's specified parameters

The facilitator is expected to invoke the tool implementation for each of these
calls and send the results of tool use back to the provider. Some providers may
allow for partial results: if multiple tools are invoked some invocations may
take less time.

---

## Wait Action

A type of action behavior that joins threads. An arriving thread parks: its
record remains in the tree as a leaf without executing. The Wait fires once
every live thread under the same parent is parked at it. Threads removed
without emitting don't count. The Wait then emits a single activation whose
data is `{results}`: a list of `{edge, data}` entries, one per arrived
activation, in order of arrival. `edge` names the output the activation was emitted on, as
`node.output`. The list is typed as a union of the incoming edges' schemata,
tagged by `edge`. The resulting record replaces all parked records and
inherits their shared parent.

A thread that never arrives (e.g. it loops forever) blocks the Wait
indefinitely. So does a thread parked at a _different_ Wait under the same
parent. To limit the join to a subset of threads, put them in an internal
patch.

---

## World

A union of several tool profiles, including their instructions for use,
which forms a contract held by an Agent. A world is a type: agents and
patches use its **Instances**, never the world itself. It types what a patch
is passed, too, by shape: any instance with the world's profiles fits,
whatever its own world. One world may be attached to another
(`instance { with <world> <input> }`), adding patches that act on each of its
instances, or a **Lifecycle**. Agents that name the same instance share
it: its profiles are linked once, so they share implementations and
attachments. The **Runner** configures each instance's profiles, and may
implement one with an MCP server, so two instances of a world can have
different configuration, and an agent can be swapped for a remote service.

Agents present the World Spec as a list of tools available to the provider
when driving a conversation loop. The agent will combine tool implementations
for each item in the world -- the World Binding -- to handle tool use during a
conversation.

A patch's profile calls it by name when its tool runs, so patches may call
each other in cycles, themselves included: a researcher can spawn
sub-researchers. Calls nest at most eight patches deep.

---

## World Binding

The implementation of each named tool definition in a world, mapping each
definition to a tool implementation.

---

## World Spec

The union of all tool definitions defined by tool profiles contained in a world.
