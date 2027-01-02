# iv.kdl

<!-- keep this document alphabetized. -->

`iv.kdl` says what the harness is. `ivcli build` turns it into an
[**Image**](../taxonomy.md#image); [runner.kdl](runner-kdl.md) says where the
image runs. Each entry below is one node, named by its path: `patch agent
exit` is an `exit` inside a patch's `agent`. Nodes that appear in several places (`param`,
`returns`, text) have entries of their own.

Anything about the deployment (provider kinds and keys, profile
[**Configuration**](../taxonomy.md#configuration), the database, MCP
servers) is the runner's, and iv.kdl refuses it with a pointer to
runner.kdl.

---

## Addresses

References name tools by one path, `<instance>[/<profile>[/<tool>]]`. Each
place takes one depth and refuses the others: `using` an instance
(`"code"`), `call` a tool (`"code/workspace/read_file"`), and `ivcli
import`/`login` a profile (`code/workspace`). Scripts import a profile as
`iv:code/workspace`. The tool segment is the interface's name for it, never
a profile's rename. runner.kdl's middleware selects with patterns, which
may write `*` for a segment and leave later ones off.

In a patch, `<instance>` is one the patch is passed (its
[`input`](#patch-input)s) or [its own](#patch-instance). No other is visible
to it. A name declared at the top level is used only where something is
handed over, by `passing` in a [profile](#world-profile), a
[`call`](#patch-call) or another [instance](#instance), and in runner.kdl's
addresses, which name instances as they're declared.

A consumer that instantiates the image's [`export`](#export) without naming
it, as runner.kdl's triggers and middleware may, addresses that incoming
world with `./` in place of an instance: `./<profile>[/<tool>]`, e.g.
`"./outline/start"`. A script imports it as `iv:./<profile>`.

---

## export

The module's own world, unnamed: what its consumers instantiate. Each
consumer mints its own instance: the TUI one for its run, `ivcli call` one
per call. Everything a call into it starts, nested patches and jobs
included, runs under that instance, and ends when the consumer disposes
of it. Its profiles are patches, `profile <name> "patch:<patch>"`, each
passing the instances its patch takes, as any [profile](#world-profile)
does. `ivsrv serve` also offers them to [other MCP
clients](server.md#from-other-mcp-clients), each call in an instance of its
own. The TUI, `ivcli call` and `patches`, and runner.kdl's triggers
and middleware name these profiles, and reach no other patch of the image's; the rest are
the module's own, reached through its worlds. One `export` per file, with
at least one profile.

The TUI is an application that integrates the world, so it picks profiles
by name: it talks to `chat` (or `ivcli tui --profile <name>`), sending each
message to that patch's only hook as `{message}`, plus `images`
(`[{media_type, data}]`) when it has attachments, so that hook should take
both.

```kdl
export {
    profile chat "patch:assistant" { passing code "code" }
    profile outline "patch:outline"
}
```

---

## import

Imports another file as a module: `import <world> "<path>"`, the path
relative to this file. The module's [`export`](#export) becomes world
`<world>` here, and an [`instance`](#instance) of it is an instance of the
module. It mints the module's top-level instances, and is passed what the
module takes as [`input`](#input)s. Where the instance is declared says when
it's minted, as for any instance. The image embeds the module, so it still
has one hash.

Its profiles' tools are named, for agents, by the profile alone when its
patch has one hook (`tinker`), and `<profile>_<hook>` otherwise; addresses
name the hook, `helper/tinker/start`. The module's provider slots are filled
by name, as this file's are. The runner configures its instances and gives
says what makes them by qualified name: `instance "Tinkerer/box"`,
`makes world="Tinkerer/Sandbox"`. Middleware sees calls into the module, and the
module's calls to instances it was passed (an intercept on `box` covers what
`Tinkerer` does with `box`), but not its calls to its own instances.

```kdl
import Tinkerer "./tinkerer.kdl"

instance box "Sandbox"

patch chat {
    instance helper "Tinkerer" {
        passing box "box"
    }
    …
    agent assistant {
        using "helper"
        …
    }
}
```

A module with an [`input`](#input) may instead be
[attached](#world-attachment) to a world, each of whose instances fills it:
`world Sandbox { instance { with Git sh } }`.

---

## input

An instance of a world the image takes from whoever instantiates it:
`input <name> "<world>"`. It's named like any [`instance`](#instance). The
TUI and `ivcli` pass the runner's own, shared by every call; a consumer of
the image may pass its own.

A client may [lend](server.md#lending-it-your-tools) one instead, whose tools run
where the client is.

- `optional=#true`: the image goes without it unless a client lends it. The
  runner never makes one, so it needs no factory or implementation for it. Only a
  patch whose own [`input`](#patch-input) is optional can be passed it.
- `wait_secs=`: how long a call waits for a client that lent it and isn't
  connected; 60 by default

```kdl
input code "Code"
input desk "Desk" optional=#true wait_secs=600
```

---

## instance

An [**Instance**](../taxonomy.md#instance) of a world:
`instance <name> "<world>"`. Agents and scripts (`using`), calls and
middleware name instances, never worlds; whatever names the same instance
shares its substrate. Declaring one at the top level only names it: a patch
uses it where a profile [passes it](#world-profile). Instance names are their
own namespace, so an instance may share its world's name, and every instance
in the file has its own name.

Where it's declared says when it's minted, on first use, and how long it
lives. At the top level, one per instance of the image's
[`export`](#export), disposed with it. In a patch
([`patch instance`](#patch-instance)), one per entry into the patch. As an
[`input`](#input), whichever one the instantiator passes. runner.kdl's
[`factory`](runner-kdl.md#factory) says what makes it, if it needs a machine.

```kdl
instance scratch "Sandbox"
```

An instance of an [`import`](#import)ed module's world passes the module its
[`input`](#input)s, `passing <input> "<instance>"` for each: an instance that
[fits](#world) the input's world. An instance a patch owns, or is
passed, may be passed only by an instance that patch owns.

---

## interface

An [**Interface**](../taxonomy.md#interface): named tool definitions, the
instructions for using them, and the schemas of its profiles'
[`binding`](#interface-binding) and [`config`](#interface-config). The
prelude (`crates/ivconfig/src/std.kdl`) defines the built-in ones
(`ReadFs`, `WriteFs`, `Command`, `Shell`, `Time`, `JavaScript`, `History`,
`Middleware`, `Factory`, `Lifecycle`), and the TUI
([`crates/ivtui/src/tui.kdl`](../crates/ivtui/src/tui.kdl)) those for what's
around it: `Neovim`, `Rex`, `RexCommand`, `Voice` and `Refine`. An image that
uses the TUI's links only where something implements them. iv.kdl may define
more, usually written by `ivcli import` from an MCP server. Each patch gets one, `patch:<name>`, generated by the build.

```kdl
interface Issues {
    tool find {
        description "Finds the issues that mention some text."
        param text "string"
        param limit "number" optional=#true
        returns "object" {
            param titles "array" items="string"
        }
    }
}
```

---

## interface binding

The schema of a profile's [**Binding**](../taxonomy.md#binding): build-time
values given in iv.kdl and baked into the image. Its children are
[`param`](#param)s. Model-facing text may substitute them as
`{{binding.<key>}}`. A bare `binding` takes no keys.

```kdl
binding {
    param allow "array" items="string" description="The prefixes a command must start with."
}
```

---

## interface config

The schema of a profile's [**Configuration**](../taxonomy.md#configuration):
link-time values the runner gives per instance. Its children are
[`param`](#param)s; text can't substitute them. A bare `config` takes no
keys; an interface without `config` takes any. A key is either binding or
config, never both.

```kdl
config {
    param root "string" optional=#true description="The directory the tools are confined to."
}
```

---

## interface instructions

[Text](#text) telling the model how to use the interface's tools, added to
the [**Context**](../taxonomy.md#context) of every agent holding one of its
profiles. It may substitute `{{tool.<name>}}` (a tool's name, after
renaming) and `{{binding.<key>}}`.

```kdl
instructions "`{{tool.run}}` runs a command. Allowed: {{binding.allow | code | join}}."
```

---

## interface tool

A [**Tool Definition**](../taxonomy.md#tool-definition): `description`
([text](#text)), its own `instructions` (which follow the
interface's), [`param`](#param)s, and what it [`returns`](#returns)
(any value when undeclared). An implementation must accept every argument
the definition allows, and return only what it declares.

```kdl
tool read_file {
    description "Reads a file."
    param path "string" description="A path relative to the root."
    returns "string"
}
```

---

## param

A [**Parameter**](../taxonomy.md#parameter): a name, a type, and optionally
`description=` (or a `description` child, with variants), `optional=#true`,
and `items=` for an array. Types are `"string"`, `"integer"`, `"number"`,
`"boolean"`, `"array"`, `"object"` (with `param` children; closed unless
`open=#true`), `"enum"` (with `value` children), and `"any"`. Used by tools,
exits, hooks, terminals, scripts, bindings and configs.

```kdl
param mode "enum" {
    value "fast"
    value "slow"
}
param sources "array" items="string" optional=#true
param entries "array" items="object" {
    param path "string"
}
```

---

## names

By convention, a type's name is PascalCase: a [`world`](#world)'s, an
[`import`](#import)ed module's and an [`interface`](#interface)'s. An
[`instance`](#instance)'s, [`input`](#input)'s,
[`profile`](#world-profile)'s and [`patch`](#patch)'s is kebab-case. So in
`instance scratch "Sandbox"`, `Sandbox` is the type. iv doesn't check this.

Tools are snake_case (`read_file`), since a script imports them as JavaScript
identifiers.

---

## patch

A [**Patch**](../taxonomy.md#patch) the harness writes: nodes wired together
without a model choosing the order. Each node lists its
[**Outputs**](../taxonomy.md#output) as children, each naming the nodes it
goes to (`success "ask"`; several names start a thread for each). A patch's
hooks are its inputs and its terminals its outputs. Agents are its nodes
([`agent`](#patch-agent)). Run one with `ivcli call <patch> '<input>'`, in
the TUI, from a runner `trigger`, through a [`profile`](#world-profile) of
its interface, `patch:<name>`, or as an intercept. A runner may declare
[patches of its own](runner-kdl.md#patch), written the same way.

An optional `description` ([text](#text)) tells callers what it does: models,
through a profile, and [other MCP clients](server.md#from-other-mcp-clients).

```kdl
patch outline {
    hook start {
        param path "string"
        out "read"
    }
    call read "code/workspace/read_file" {
        success "done"
        error "failed"
    }
    terminal done {
        returns "string"
    }
    terminal failed {
        param error "string"
    }
}
```

---

## patch agent

An [**Agent**](../taxonomy.md#agent), inline: a model, a prompt, the instance
whose tools it holds, and optionally exits. Its outputs are its exits, or
`reply`, and its other children route them. The agent's conversations are
keyed by `<patch>/<id>`, so a session resumes each agent node's own.

```kdl
patch outline {
    hook start {
        param question "string"
        out "research"
    }
    agent research {
        provider "main"
        system "You are a research subagent. Be thorough but brief."
        prompt "{{question}}"
        using "research"
        exit report {
            param answer "string"
        }
        report "done"
    }
    terminal done {
        param answer "string"
    }
}
```

Patches call each other through profiles of their interfaces, `profile
<name> "patch:<name>"`, so they may call each other in cycles; calls nest at
most eight deep.

An agent's tools come from the [`instance`](#instance) it names with
[`using`](#patch-agent-using); the instance's [`world`](#world) is defined at
the top level.

---

## patch agent exit

An [**Exit Requirement**](../taxonomy.md#exit-requirement): one way the agent
concludes. Once the conversation quiesces, the model must name one exit with
its arguments; the exit becomes a
[**Terminal Action**](../taxonomy.md#terminal-action) of the agent's patch,
and so one of its outputs. Children: `description` ([text](#text)) and
[`param`](#param)s. An agent without exits has one output, `reply`
(`{text}`).

```kdl
exit report {
    description "Reports findings to the caller."
    param answer "string" description="The answer, in a few sentences."
    param sources "array" items="string"
}
```

---

## patch agent max_turns

How many model turns the conversation may take: a positive integer, or
`unlimited`, the default. Past the limit, a model still calling tools is
told to wrap up by the [**Facilitator**](../taxonomy.md#facilitator): an
agent with exits concludes, and one without replies without tools. Open
[**Jobs**](../taxonomy.md#job) are cancelled first.

```kdl
max_turns 80
max_turns unlimited
```

---

## patch agent prompt

The [**Prompt**](../taxonomy.md#prompt) template, rendered on every call:
`{{path}}` substitutes a value of the agent's input, `{{.}}` the whole input.
The agent's input schema is inferred from it, and every variant must infer
the same one. `{{message}}` by default.

A substituted value must be a string, unless a filter takes something else:

- `{{x | join}}` takes an array, and joins its items with `, `.
- `{{x | json}}` takes any value, and writes it as JSON.
- `{{x | code}}` wraps a string in backticks; `{{x | code | join}}`, each item
  of an array.

```kdl
prompt "Fix {{issue}} in {{repo}}."
```

---

## patch agent provider

The [**Provider**](../taxonomy.md#provider) slot the agent runs on: a
top-level [`provider`](#provider), never a provider itself.

```kdl
provider "main"
```

---

## patch agent system

The system prompt. [Text](#text); empty by default.

```kdl
system """
    You are iv, a terse, capable assistant.
    """
```

---

## patch agent using

The [`instance`](#instance) whose tools the agent holds: one its patch
[is passed](#patch-input) or [owns](#patch-instance). Agents holding the
same instance share its profiles and its
[**Substrate**](../taxonomy.md#substrate). Of an instance it's passed, an
agent holds only the profiles and tools the input's world has, named as they
are there. Without `using`, the agent has no tools but its exits.

```kdl
using "code"
```

---

## patch call

A [**Call Action**](../taxonomy.md#call-action): calls the tool at an
[address](#addresses), with no model in the loop. Its
input is the tool's parameters. Outputs: `success` (the tool's result) and
`error` (`{error}`).

```kdl
call read "code/workspace/read_file" {
    success "ask"
    error "error"
}
```

A [profile](#world-profile) may leave its patch's inputs open. A call of one
fills each, `passing <input> "<instance>"`, with an instance of this patch's
or a top-level one. Such a call may name an instance the patch isn't passed,
as the profile reaches only what it and the call pass.

```kdl
call status "tools/vcs/status" {
    passing sh "box"
    success "done"
    error "error"
}
```

---

## patch description

What the patch does, for callers: it's the description of each tool in the
patch's generated interface, `patch:<name>`. [Text](#text).

```kdl
description "Answers a question by reading files in the workspace."
```

---

## patch hook

A [**Hook**](../taxonomy.md#hook): an entry point, with [`param`](#param)s
for its input. Output: `out`. An intercept's hook takes those of
`{tool, world, instance, instance_id, profile, interface, arguments}` it
declares, `tool` being the tool's [address](#addresses).

```kdl
hook start {
    param path "string"
    out "read"
}
```

---

## patch input

What the patch takes: `input <name> "<world>"`, an instance that
[fits](#world) the world, which its nodes call `<name>`. The world is only a
type, and needs no instance. A patch may use only what the world has,
whatever else it's passed has, which is checked when the patch is built,
against the world alone.

The [profile](#world-profile) naming the patch passes the instances, so one
patch can run in several places.

With `optional=#true`, it can be passed one that may not be there. Without it,
an agent using it has none of its tools, a `call` to it takes its `error`
output, and a script's import of it throws when called.

```kdl
patch status {
    input box "Shelled"
    hook start {
        out "status"
    }
    …
}
patch dictate {
    input ws "Code"
    input mic "Voice"
    …
}
```

---

## patch instance

An [`instance`](#instance) the patch owns: minted per entry into the patch,
on first use, and disposed when the entry ends. Only the patch's own nodes
use it, unless a [`call`](#patch-call) passes it on.

```kdl
patch tinker {
    instance box "Sandbox"
    hook start {
        param task "string"
        out "worker"
    }
    agent worker {
        provider "main"
        prompt "{{task}}"
        using "box"
        reply "reply"
    }
    terminal reply {
        param text "string"
    }
}
```

---

## patch next

Inside an intercept's patch: continues the intercepted call, to the next
intercept and finally the tool, with its input's `arguments` or the original
ones. Outputs: `success` and `error`. See
[**Middleware**](../taxonomy.md#middleware). In a runner's patch it may also
choose the [factory](runner-kdl.md#next-factory) that makes an instance.

```kdl
next next {
    success "success"
    error "error"
}
```

---

## patch render

Renders a template per `field` into an object of strings, with the same
filters as a [`prompt`](#patch-agent-prompt). Output: `out`.

```kdl
render ask {
    field question "Outline this file:\n\n{{.}}"
    out "research"
}
```

---

## patch script

Runs JavaScript, compiled to Wasm when the image links. `source` is an ES
module whose default export takes the input ([`param`](#param)s) and
returns the result ([`returns`](#returns)). With `using "<instance>"`, it
imports that instance's tools from `iv:<instance>/<profile>`; inside an intercept,
`next` and `invocation` from `iv:middleware`. A script in one of the runner's
own patches may import its [factories](runner-kdl.md#next-factory) from
`iv:factories`. Any script imports the
[`export`](#export) instance it runs under from `iv:./<profile>`, a
function per hook of the profile's patch, returning `{terminal, output}`;
outside one, e.g. a patch called by another, such a call fails. Outputs:
`success` and `error`.

```kdl
script count {
    using "code"
    param path "string"
    returns "object" {
        param lines "integer"
    }
    source #"""
        import { read_file } from "iv:code/workspace";
        export default async ({ path }) => ({ lines: (await read_file({ path })).split("\n").length });
        """#
    success "done"
    error "failed"
}
```

---

## patch select

A [**Select Action**](../taxonomy.md#select-action): continues with the
first thread to arrive, cancelling the rest. Output: `out`.

```kdl
select first {
    out "done"
}
```

---

## patch terminal

A [**Terminal Action**](../taxonomy.md#terminal-action): an exit of the
patch, with [`param`](#param)s, or [`returns`](#returns) for any one type.
The first thread to reach a terminal ends the call.

```kdl
terminal success {
    param answer "string"
}
```

---

## patch wait

A [**Wait Action**](../taxonomy.md#wait-action): continues once every
thread has arrived, with `{results}`: a list of `{edge, data}` in order of
arrival, where `edge` is the output each came from, as `node.output`. Output:
`out`.

```kdl
wait all {
    out "summarize"
}
agent summarize {
    provider "main"
    prompt "Summarize these reports:\n\n{{results | json}}"
    reply "done"
}
```

---

## provider

A provider slot: what an agent runs on, filled by a runner's
[`provider`](runner-kdl.md#provider). The build adds what its agents imply
(`tools`, and `structured_output` for agents with exits);
`capabilities` may require more: `image`, or `context_size_request <tokens>`.

```kdl
provider main
provider vision {
    capabilities "image" context_size_request=32768
}
```

---

## returns

What a tool, script or terminal returns: a [`param`](#param)'s type and
children without a name.

```kdl
returns "object" {
    param text "string"
}
```

---

## text

Any model-facing string (`system`, `prompt`, descriptions, instructions) is
[**Text**](../taxonomy.md#text): plain, or with children keyed by provider
path. The longest key that's a prefix of the slot's provider path wins; the
argument is the fallback.

```kdl
system "Be brief." {
    anthropic "Be brief, and think before calling tools."
}
```

---

## world

A [**World**](../taxonomy.md#world): a type, made of
[`profile`](#world-profile)s, a patch's among them, and the worlds
[attached](#world-attachment) to it. Agents and patches use its
[`instance`](#instance)s, never the world itself. A world with no instance,
which nothing takes one of either, fails the build.

```kdl
world Sandbox {
    profile workspace "ReadFs"
    profile shell
    profile researcher "patch:researcher"
}
```

An instance fits a world, where something takes one (the `input` of a
[patch](#patch-input), an attached world or a [module](#input)), if its own
world has each of that world's profiles: by the same name, with the
same interface, and with the same binding if one is given. It may have more,
and its names for tools (`as`) don't
matter. The world it's an instance of needn't be the same one.

A world with `input <name> "<world>"`s is only
[attached](#world-attachment) to other worlds, which say what fills each. All
its profiles are patches, as it makes no substrate, and they pass its inputs
by name, which no top-level instance may share.

```kdl
world Git {
    input sh "Shelled"
    profile vcs "patch:vcs" { passing sh "sh" }
}
```

---

## world attachment

A world lists what's made with each instance of it in `instance`. `with
<world> <input>` attaches a world, and the instance fills that input of it.
Any others are passed top-level instances, `{ passing <input> "<instance>" }`.

Its profiles become this world's: `box/vcs/status`. Agents see their tools as
`<profile>`, for a patch with one hook, or `<profile>_<hook>`, unless the
profile says `as`. Two profiles of one name fail the build; `as="git_*"`
renames those it adds. An [`import`](#import)ed module attaches the same way, by its top-level
[`input`](#input)s, with its own instances minted for each.

`with "<world>/<profile>" <input>` attaches a profile that fills a role,
and offers it to no one. The one role is the prelude's `Lifecycle`: a patch
with the hooks `ready` and `dispose`, which may take the `instance`'s id. Once
an instance is made, each lifecycle's `ready` runs, in the order listed,
before whatever asked for the instance gets it; when the instance ends, each
`dispose` runs, in reverse, before the instance is disposed. A `ready` that
ends in `error` fails the use of the instance, and disposes it. A `dispose`
that does is logged.

```kdl
world Sandbox {
    profile shell
    instance {
        with Git sh
        with "Setup/hooks" sh
    }
}
world Setup {
    input sh "Shelled"
    profile hooks "patch:prep" { passing sh "sh" }
}
```

Middleware with [`caller="factory"`](runner-kdl.md#middleware) sees a
lifecycle's calls.

---

## world profile

A [**Tool Profile**](../taxonomy.md#tool-profile): `profile <name>
"<interface>"`, the interface defaulting to the profile's name in PascalCase
(`profile shell` is a `Shell`), its binding, and how it renames its tools.
The runner configures it per instance.

A profile has every tool of its interface. Tools that are granted apart are
interfaces apart: `ReadFs` lists, reads and searches files, and `WriteFs`
writes, edits and deletes them, so an agent that does both holds a profile of
each, with its own `root`. An interface iv.kdl defines may list only some of
its server's tools.

A profile of a patch's generated interface, `patch:<name>`, makes it a
[**Subagent**](../taxonomy.md#subagent): it has a tool per hook, named after
the hook, which calls the patch and returns `{terminal, output}`. Name hooks
for what they do (`hook research`), and the model sees that name.

- `optional=#true`: an instance may be [lent](server.md#lending-it-your-tools)
  without it. Agents then get neither its tools nor its instructions, so a prompt
  can't name them.
- `as "deps_*"` (a pattern with one `*`), or `as "<name>"` for a single tool
- `binding { … }`: values for the interface's [`binding`](#interface-binding)
- `passing <input> "<instance>"`: what one of the patch's
  [`input`](#patch-input)s is, a top-level instance or the world's own
  [`input`](#world). It may be left out if each [`call`](#patch-call) of the
  profile passes one.

```kdl
profile deps "ReadFs" {
    as "deps_*"
}
profile cargo "Command" {
    binding {
        allow "cargo check"
        allow "cargo test"
    }
}
profile researcher "patch:researcher"
profile status "patch:status" { passing box "box" }
```
