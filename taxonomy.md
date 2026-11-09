# taxonomy

<!-- keep this document alphabetized. -->

## Action

A node in the patch representing potential execution. Each node has zero-to-one
input schemata and zero-to-many output schemata.

An action may be activated. Activation writes an **Activation Record** to the
harness's **Activation Tree**. The record is removed once the action's work
completes; see **Activation** for how records are replaced as activations
travel along edges.

Actions may be defined in terms of internal patches. Such an action names the
**Hook** it enters through; its input schema is that hook's schema, and its
output edges correspond by name to the internal patch's **Terminal Actions**.
Activating such an action pushes a frame: the outer record remains in the tree
as the parent of the records created by the internal patch.

---

## Action Behavior

The behavior of an action with respect to its input and output edges. An action
behavior may be one or more of several types:

- Conditional Action
- Fanout Action
- Router Action
- Direct Action
- Cached Action
- Select Action
- Wait Action
- Terminal Action

---

## Activation

An activation is an event which travels from a source action to a destination
action. The recipient action _activates_, using the activation data as input.

Activation data adheres to the schema of the output schemata of the emitter.
Patches with invalid/incompatible output/input schemata along an edge are
rejected at construction time: they cannot be executed, and thus are not
type-checked at runtime. Input to the overall system is parsed at runtime
applying type-checks, to cover LLM exit condition calls or system invocation
of hooks.

Traversing an edge is a tail call. When an action completes and emits an
activation along an output edge, the downstream record _replaces_ the emitter's
record, inheriting its parent. Edge traversal therefore never deepens the tree,
and cycles in a patch run in constant depth.

When an action emits more than one activation (e.g. a Fanout Action), the first
replaces the emitter's record and each additional activation starts a sibling
branch under the same parent.

The records sharing a parent are the _threads_ of that parent's internal patch.
Threads run concurrently and are joined explicitly: a **Wait Action** joins
them, a **Select Action** races them. A **Terminal Action** is a Select at the
patch boundary: the first thread to reach one cancels its siblings and invokes
the parent record's continuation. The outer action then emits along the
corresponding output edge, which is itself a tail call at the outer level. A
continuation is therefore invoked at most once per activation.

Cancelling a record removes it and all of its descendants. Work in flight is
abandoned.

An action which completes without emitting removes its record. If an interior
record's last child is removed without reaching a Terminal Action, the interior
action completes without emitting and its record is removed in turn. When the
tree is empty, the patch is inactive.

---

## Activation Record

A frame in the **Activation Tree**. Holds:

- A stable id
- A reference to the action definition
- The input (activation data)
- A reference to its parent record: the continuation to invoke when an
  internal patch terminates
- The ids of the records whose emissions produced it (several, for a Wait
  Action), preserving the causal chain for tracing

The Activation Tree is the state a durable task persists in order to resume.

---

## Activation Tree

The set of live **Activation Records** held by the harness, organized as a
tree (a "cactus stack"): sibling branches share parent records. Leaves are
executing actions or threads parked at a **Wait Action**; interior records are
suspended actions awaiting the termination of an internal patch.

A program that calls a patch (a hook, a tool implementation, or any other
caller outside the patch) creates a root frame, which may record the caller's
identity (e.g. a tool invocation id) for tracing. Root frames are independent:
cancelling the caller does not cancel the frame, so a caller that wants this
must propagate cancellation itself.

---

## Agent

A type of action.

An agent combines a World Spec with a World Binding, a provider, prompt cache
configuration, optional exit requirement, and an internal, implicit facilitator
node. The agent is implemented as a task run by a scheduler in a harness.

From a certain point of view, an agent is a sort of virtual machine (in the
tradition of an OS process), a set of instructions which execute towards an
outcome with an interface to the outside world, with the ability (through that
interface) to invoke sub-processes.

The agent may hold exit requirements, sent as a final message with "must use"
tools after the conversation has quiesced. These may determine the message
content it returns to the patch along with which exiting edge to follow.

An agent contributes exit requirement tool definitions and implementations to
its world spec and world binding.

Input to an agent comes in the form of JSON; it is templated into the agent's
prompt. The input schema of the action is inferred from the variable use in the
template. If invoked repeatedly the prompt is re-rendered and the conversation
started again. Contents of prior conversations may be retained and reused if
invoked multiple times in quick succession (if the inputs match.)

---

## Argument

The specific value provided to a tool invocation, fulfilling a single
**parameter**.

---

## Context

Information sent along with the initial turn in the conversation. Usually
includes "system prompt" along with prompts from every tool profile installed
in the agent's world.

---

## Conversation

A system prompt, initial context, and series of messages. Can be resumed or
replayed across providers. Providers may have their own schema for messages
in a conversation.

Conversations may quiesce: after an initial prompt, tool use invocations, &
responses from the provider there may be no further messages until another
**Prompt** is sent. Providers _may_ allow conversations to specify "must use"
tools to provide **Exit Requirements**. Invoking a tool as an **Exit
Requirement** concludes the conversation, & the result of that tool invocation
should not be sent to the provider to continue the conversation.

Conversations may be "in progress", "inactive", or "concluded". A quiesced
conversation is "inactive".

---

## Exit Requirement

A list of tool names that form an exit condition: in order for an agent to
terminate it must invoke one of the tools from the requirements list. The tool
names must be present in the owning agent's World Spec.

The schema of the tool interfaces referred to from the list of names define the
output schema of the agent.

---

## Facilitator

A type of action.

Takes an initial message as input to start a conversation via a provider, then
intercepts returned messages to handle tool use. Invokes tools from an attached
world binding, then sends tool result messages back to the provider.

May attach a Proxy, which intercepts tool use to evaluate it for safety
before tool invocation.

---

## Harness

A system for spawning and managing agents.

---

## Hook

A type of action that serves as a named entry point into a patch. Each hook has
a name and an input schema; a patch's hooks form its input interface (see
**Patch**). Calling a named hook starts the patch.

A hook may be called by an outer action, which names the hook it enters
through, or by an external program. The harness is responsible for activating
the hook when external data arrives; the hook is responsible for parsing &
type-checking that data on arrival. Each external call creates its own root
frame in the **Activation Tree**, so concurrent events never share threads.

---

## MCP Server

A server running a standard protocol for creating a tool profile & associating it
with tool implementations. The server may be connected over a number of
transports.

---

## Message

Provider APIs are implemented in terms of messages. Clients append messages to a
new or ongoing conversation, send the conversation to the provider, then receive
output tokens in the form of a new "assistant" message at the end of the
conversation.

---

## Parameter

A named variable defined in a tool definition. May contain type information via
a schema (usually JSONSchema.) Compare to **argument**.

---

## Patch

A directed graph of work. Nodes in the graph may represent a program or agent.
May contain cycles. The harness may or may not expose tools allowing for dynamic
definition of new patches.

A patch's interface is its named **Hooks** (inputs) and named **Terminal
Actions** (outputs). Callers depend only on these names and schemas, so the
patch's internals may change without breaking them.

---

## Prompt

Text sent to an agent to start (or continue) a conversation loop.

---

## Provider

An LLM provider: LM Studio, OpenAI, Anthropic, etc. Requires configuration: a
base URL, authentication credentials, token limits, model & effort.

---

## Proxy

An element of a Facilitator.

Invoked with a tool use call and its arguments. It may allow, disallow, or
return its own result.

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
is emitted; every other thread under the same parent is cancelled.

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

Typically, a tool profile will execute in a common substrate.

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

Each leaf of the Activation Tree is executed by a task.

---

## Terminal Action

A named **Select Action** at the boundary of a patch; a patch's Terminal
Actions form its output interface (see **Patch**). The first thread to reach
any Terminal Action cancels its siblings; the input of that Terminal Action
becomes the output of the patch, tagged with the Terminal Action's name so the
caller knows which was reached. Where the output goes depends on the caller:

- An outer action: the parent record's continuation is invoked, and the outer
  action emits the output along the output edge of the same name.
- A calling program (a root frame): the frame is removed and the tagged output
  is returned to the program. A tool implementation that calls a patch returns
  this as its tool result.

To wait for every thread before exiting, place a **Wait Action** upstream of
the Terminal Action.

---

## Tool Definition

The tool definition is some explanatory text about the purpose of the tool call
which will be made available to the provider, along with a name for the tool and
its parameters.

---

## Tool Implementation

An agent invokes one or more tool implementations as the result of "tool use"
messages. The tool implementation is the specification of what code to run to
fulfill the tool invocation: MCP specifies a specific implementation for MCP
Server-provided tool implementations.

---

## Tool Invocation

A tool invocation may succeed, returning a value, or fail for a number of
reasons, returning an error. The tool may not have been allowed by a Proxy
attached to the Facilitator, or the tool implementation may have failed.

---

## Tool Profile

A set of tools provided as a bundle, usually sharing a single **Substrate**.

---

## Tool Use

A message type returned as part of the LLM provider's turn. Different providers
represent this in different ways: Claude may return a message with a `tool_use`
property, OpenAI may return a dedicated `type: "function_call"`-tagged message.
Tool use will select a tool from those presented to the agent and call it with:

- Some id to link the tool use to a response from the tool implementation
- A series of arguments to each of the tool's specified parameters

The agent is expected to invoke the tool implementation for each of these calls
and send the results of tool use back to the provider. Some providers may allow
for partial results: if multiple tools are invoked some invocations may take
less time.

---

## Wait Action

A type of action behavior that joins threads. An arriving thread parks: its
record remains in the tree as a leaf without executing. The Wait fires once
every live thread under the same parent is parked at it. Threads removed
without emitting don't count. The Wait then emits a single activation whose
data is the list of arrived activations. The resulting record replaces all
parked records and inherits their shared parent.

A thread that never arrives (e.g. it loops forever) blocks the Wait
indefinitely. So does a thread parked at a _different_ Wait under the same
parent.

---

## World

A union of several tool profiles including their instructions for use, which
forms a contract held by an Agent. Agents present the World Spec as a list of
tools available to the provider when driving a conversation loop. The agent will
combine tool implementations for each item in the world -- the World Binding --
to handle tool use during a conversation.

---

## World Binding

The implementation of each named tool definition in a world, mapping each
definition to a tool implementation.

---

## World Spec

The union of all tool definitions defined by tool profiles contained in a world.

---
