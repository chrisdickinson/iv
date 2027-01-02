# runner.kdl

<!-- keep this document alphabetized. -->

`runner.kdl` says where the harness runs: the providers that fill
[iv.kdl](iv-kdl.md)'s slots, each instance's profile
[**Configuration**](../taxonomy.md#configuration), MCP servers, middleware,
triggers, who can log in, and the database. A [**Runner**](../taxonomy.md#runner) reads it
and [**Link**](../taxonomy.md#link)s an [**Image**](../taxonomy.md#image)
against it: `ivcli`, or `ivsrv serve` for [several clients](server.md). The
TUI has a file like it, [`tui.kdl`](server.md#the-tuis-own-harness), for
patches that work on the prompt. Each entry below is one node, named by its path: `instance
profile` is a `profile` inside an `instance`.

What the harness *is* (its exports, inputs and provider slots) is iv.kdl's, and
runner.kdl refuses it with a pointer there. The runner may declare
[patches](#patch) of its own, with the interfaces, worlds and instances they
use, for its triggers and middleware to call.

---

## database_url

Where conversations and the
[**Activation Log**](../taxonomy.md#activation-log) are kept. `DATABASE_URL` or
`--database-url` overrides it, and `--memory` keeps them only while ivcli runs.

```kdl
database_url "postgres://iv:iv@localhost:54329/iv"
database_url "sqlite:iv.db"    // or this, relative to the runner's root
```

Without one, `ivcli` uses a SQLite file of its own, `$IV_STATE_DIR/iv.db`
(`~/.local/state/iv/iv.db` by default). There's nothing to install or run.
`ivsrv` needs Postgres.

- **The SQLite file has everything said**, and each call's input and output. Only
  you can read it, but it isn't encrypted, and nothing is removed from it.
- **Several ivclis can share it**, on one machine, and do by default: sessions
  from every directory are listed together. The first to open it after the
  others have quit logs what they left running, in a crash, as `abandoned`. It
  tells by a lock on `iv.db-lock`, beside it.

The TUI's [`tui.kdl`](server.md#what-it-keeps) has one too, which can only be
SQLite.

---

## factory

Names a [**Factory**](../taxonomy.md#factory), which mints
[**Instances**](../taxonomy.md#instance) when they're first used and disposes
of them when their owner ends. An instance needs one if any of its profiles
acts on a machine: `ReadFs`, `WriteFs`, `Command` or `Shell`, unless
an MCP server [implements](#implement) it. Without one the image doesn't link.
Profiles that need no machine, such as `Time`, stay in the harness, as do
`Neovim`, `Rex` and `RexCommand`, which act on the terminal the TUI is in.

- `makes "<instance>"`, `makes world="<World>"` or `makes "*"`, as many as it
  needs: what it makes. A name beats a world, and `"*"` is everything no other
  factory makes, an imported module's and the runner's own included. No two
  factories may select the same one. An imported module's are
  `<import>/<instance>` and `<import>/<World>`, and the runner's own are
  `runner/<instance>` and `runner/<World>`. An instance's name doesn't select
  what its world [attaches](iv-kdl.md#world-attachment), only that one's world
  does. A world that needs no machine takes no factory. A factory that `makes`
  nothing is allowed if an intercept selects `caller="factory"`, which may
  [choose](#next-factory) it.
- `max`: how many of its instances may be alive at once, whichever worlds
  they're of. Past it, a use waits for one to be disposed, however long that
  takes: iv doesn't notice if the one waiting is what holds the last place.

A factory is an MCP server implementing the prelude's `Factory` interface,
written as an [`implement`](#implement)'s children. ivcli connects to each
when it starts, and doesn't start if that fails: a server that can't make
instances should refuse to initialize, saying why.

`ivsrv tools`, which comes with ivcli, is one for the machine it runs on, as the
user it runs as:

- `command "ivsrv" "tools"`: every instance is this machine. Paths, such as a
  profile's `root`, are relative to the runner's root, or to `--root <dir>`.
- `command "ivsrv" "tools" "--copy" "<seed>"`: each instance gets its own copy
  of `seed` under `$IV_STATE_DIR/instances`, cloned on APFS and deleted with
  the instance. Relative paths are within it. A copy isn't isolation:
  commands still run as you.
- `--listen <addr>` serves HTTP rather than stdio, for a VM or container. It
  authenticates no one, so the way in has to.

iv holds one connection to a factory's server, and calls the instances' tools
through it. Such a `tools/list` or `tools/call` has the instance in its
`_meta`, as `iv/instance`, with the `iv/handle` that `request` returned and the
profile's `iv/profile`, `iv/interface`, `iv/binding` (the image's) and
`iv/config` (this file's); the server passes it on to the instance. The server
never tells iv a command to run or an address to connect to. Over stdio, iv
also asks for `notifications/progress`, whose `message`s a background job
shows as its output.

<a id="what-lasts-through-a-restart"></a>The handle also says whether an instance
holds anything. If it's null, as it is for `ivsrv tools` without `--copy`,
nothing was made, and a call that uses the instance can go on after
[the server restarts](server.md#when-the-server-restarts). With any other
handle, what was made ends with the server, and the call fails.

`iv-microvm` is such a server, for AWS Lambda MicroVMs; see
[`examples/microvm`](../examples/README.md#microvm).

```kdl
factory here {
    command "ivsrv" "tools"
    makes "*"
}

factory copies {
    command "ivsrv" "tools" "--copy" "./sandbox-seed"
    makes world="Sandbox"
}

factory vms {
    command "my-vm-factory"
    max 4
    makes "remote"
    makes world="Builds"
}
```

---

## implement

Implements an [**Interface**](../taxonomy.md#interface) with an
[**MCP Server**](../taxonomy.md#mcp-server), in every instance, in place of
any built-in implementation. Spawned over stdio in the runner's root:

- `command "<program>" "<arg>" …`, with optional `env KEY="…"`

or reached over streamable HTTP:

- `mcp "https://…"`, with optional `auth`: `"bearer" env="TOKEN_VAR"`, or
  `"oauth"` (with optional `client_id=`, `client_secret_env=`, `scope=` and
  `redirect_port=`)

Its tools are checked against the interface when they
[**Attach**](../taxonomy.md#attach). `ivcli import <interface>` writes an
interface for the server's tools into iv.kdl. Run again, it updates the tools
the interface lists and names the others the server offers, so a tool deleted
from the interface stays out; `--tool <name>` adds one. `ivcli login`
authorizes ahead of a run.

```kdl
implement Voice {
    command "target/iv-voice"
}
implement Issues {
    mcp "https://mcp.example.com/issues"
    auth "oauth"
}
```

---

## instance

`instance <name> "<World>"` declares one of the runner's own, for its
[patches](#patch), and its children configure it. Factories and middleware
select it as `runner/<name>`, and its world as `runner/<World>`.

`instance <name>` configures one of the image's [**Instances**](../taxonomy.md#instance), by
name. Each instance is configured apart, so two instances of one world can
have different roots. Children: [`profile`](#instance-profile) and
[`implement`](#instance-implement). Unconfigured profiles get their
defaults, e.g. `root` is the runner's root.

An imported module's instances are named `<import>/<instance>`.

```kdl
instance code {
    profile deps {
        root "~/.cargo/registry/src"
    }
}
instance rules "Rules" {
    profile files {
        root "rules"
    }
}
```

---

## instance implement

Implements one profile of the instance with an MCP server, as a top-level
[`implement`](#implement) does an interface. `ivcli import` and `ivcli
login` name it by its address, `<instance>/<profile>`.

```kdl
instance code {
    implement tracker {
        mcp "https://mcp.example.com/issues"
        auth "bearer" env="ISSUES_TOKEN"
    }
}
```

---

## instance profile

The profile's [**Configuration**](../taxonomy.md#configuration): keys from
its interface's `config`, checked when the image links. A key the interface
binds in iv.kdl is refused here. Relative paths resolve against the
runner's [`root`](#root).

```kdl
instance research {
    profile reader {
        root "docs"
    }
}
```

---

## interface

Defines an interface for the runner's own [patches](#patch), as [iv.kdl's
does](iv-kdl.md#interface). They, like iv.kdl, may use the prelude's without
that, and the TUI's, in
[`crates/ivtui/src/tui.kdl`](../crates/ivtui/src/tui.kdl): `Voice`, which
listens to you, `Refine`, which rewrites your prompt, `Neovim`, the editor
you're in, and `Rex` and `RexCommand`, which see and run commands in the panes
of the [Rex](https://www.superlogical.com/rex) session you're in. The TUI
implements the last three itself, unless an [`implement`](#implement) names a
server for them. `RexCommand` runs nothing until its `allow` config lists it.

---

## lend

Only in [`tui.kdl`](server.md#the-tuis-own-harness): lends one of its own
[instances](#instance) to the harness the TUI talks to, for the image's
[`input`](iv-kdl.md#input) of the same name. See
[Lending it your tools](server.md#lending-it-your-tools).

- `to="<url>"`: the `--server` it's for. Without it, it's the harness ivcli
  runs itself.

List one for each harness it's lent to. Any other harness is lent nothing.

```kdl
lend desk to="https://iv.example.com"
```

---

## middleware

[**Middleware**](../taxonomy.md#middleware): layers between the image's
declared tools and their implementations, wrapped in the order listed,
outermost first. Children: [`intercept`](#middleware-intercept) and
[`background`](#middleware-background). Both select calls by an address
pattern, `<instance>/<profile>/<tool>` (the tool by its interface name),
where `*` matches any segment and left-off segments match anything, so
`"code"` is every tool of instance `code`; and by `world=` (every instance
of a world) and `interface=`, unset matching anything.

They cover what the runner's own [patches](#patch) call too. Its instances are
`runner/<instance>`, as in `"runner/box/shell"`, and its worlds
`world="runner/<World>"`; `"runner"` selects every tool of them all.

```kdl
middleware {
    intercept "code/cargo" invoke="./approve"
    intercept caller="agent" interface="ReadFs" invoke="./truncate"
    background interface="Shell" yield_secs=10
}
```

---

## middleware background

Lets an agent stop waiting on a covered call after `yield_secs=`: it gets a
placeholder naming a [**Job**](../taxonomy.md#job) while the call runs on,
hears through its [**Inbox**](../taxonomy.md#inbox) when it ends, and gets
`job_wait`, `job_output`, `job_cancel` and `job_list`. Agents' calls only;
the first `background` covering a tool wins.

```kdl
background interface="Shell" yield_secs=10
```

---

## middleware intercept

Calls a patch's hook, `invoke=` (its only one by default), in place of each
tool it selects: `"patch:<name>[/<hook>]"` for one of the runner's
[patches](#patch), or `"./<profile>[/<hook>]"` for one the image exports. `caller=` narrows it to `"agent"` (a model's calls)
`"patch"` (Call Actions and scripts) or `"loan"` (a harness's calls to what it's
[lent](#lend)), or selects a [factory](#factory)'s calls with `"factory"`. The hook gets those of
`{tool, world, instance, instance_id, profile, interface, arguments}` it
declares: `tool` is the tool's address, `instance` the instance as declared,
and `instance_id` the one the call goes to, as minted for the caller (named
before it's minted, so a refused call mints nothing). The patch's terminals
are `success` (the tool's result) and `error`, and a `next` node continues
the call.

```kdl
intercept world="Sandbox" caller="agent" invoke="./approve"
intercept "runner/desk" caller="loan" invoke="patch:guard"
```

Only `caller="factory"` sees a factory's calls, which reach it as tools of
profile `factory` and interface `Factory`, `<instance>/factory/<tool>`: `request`
(`arguments` `{instance, name, world, factory}`, result `{handle}`), `ready`
(`{instance, handle}`) and `dispose`
(`{instance, handle}`). They run in the frame whose call minted the
instance, so an approval or a budget can refuse `request` or `ready`, and
nothing is minted. A `dispose` the intercept doesn't continue is made
anyway: it can watch a disposal, not stop it. A hook taking these may declare
`factory` too, the name of the factory called. A factory is called with its
own arguments, whatever the intercept continues it with, but for a `request`'s
[`factory`](#next-factory); continuing it with
another `instance` fails the call. Ids are signed, so one the harness didn't
mint fails too. It sees a
[lifecycle](iv-kdl.md#world-attachment)'s calls too, as
`<instance>/<profile>/ready` and `/dispose`, of interface `Lifecycle`:
refusing `ready` fails the use of the instance. An imported module's
instances are selected by their world's qualified name, `world="lib/Builds"`.

```kdl
intercept "*/factory/request" world="Builds" caller="factory" invoke="./approve-vm"
```

---

## next factory

Chooses the [factory](#factory) that makes an instance, in one of the runner's
patches that intercepts factories' `request`s. The `factory` that `makes` the
instance is the default, which the hook is told; continuing the `request` with
another has that one make it. In a `next` node it's a child, checked when the
image links:

```kdl
patch place {
    hook start {
        out "vms"
    }
    next vms {
        factory "vms"
        success "success"
        error "here"
    }
    next here {
        factory "here"
        success "success"
        error "error"
    }
    terminal success { returns "any" }
    terminal error { param error "string" }
}
middleware {
    intercept "*/factory/request" caller="factory" invoke="patch:place"
}
```

In a script it's an argument, and iv fills in the `request`'s other ones.
`iv:factories` exports each factory by its name:

```js
import { here, vms } from "iv:factories";
import { next } from "iv:middleware";
export default async ({ world, factory }) => {
    if (world !== "Builds") return await next();
    try {
        return await next({ factory: vms });
    } catch {
        return await next({ factory: here });
    }
};
```

Importing a factory the runner doesn't have is an error when runner.kdl loads.
A string works too, and a name that isn't a JavaScript identifier, like
`my-vms`, needs one: `next({ factory: "my-vms" })`. It's checked at the call.

An agent chooses by its exits, each leading to a `next` of its own.

The first to succeed makes the instance, and gets its `ready`, `dispose` and
tool calls. If the patch fails after that, what it made is disposed of. A
factory's `max` is waited for when it's asked, so another can't be tried
because one is full. No `request` is made for an instance that needs no
machine.

A patch that uses an instance can't choose what makes that same instance: if
the instance is first used elsewhere, the patch waits for itself. Select only
what it doesn't use, by `world=` say.

---

## patch

Declares one of the runner's own patches, as [iv.kdl's `patch`](iv-kdl.md#patch)
does, for [triggers](#trigger) and [middleware](#middleware-intercept) to call
by address, `patch:<name>[/<hook>]`. They build into an
[**Image**](../taxonomy.md#image) of their own, so changing one doesn't change
the harness's; a frame one runs in records that image's hash. `ivcli call
patch:<name>` calls one, and `ivcli patches` lists them.

- They reach the runner's instances, worlds and interfaces, never the image's.
  The one thing of the harness's they reach is the call they intercept.
- An `input` gets the runner's top-level instance of the same name, so patches
  taking one share it.
- An agent's `provider` is one of this file's [`provider`](#provider)s.
- [Middleware](#middleware) covers what they call, and [factories](#factory)
  may make their instances, both as `runner/<name>`. An intercept skips calls
  made from inside a call it started, so one can't catch itself.

```kdl
patch voice-stop {
    input voice "Voice"
    hook start {
        param text "string"
        out "options"
    }
    render options { out "stop" }
    call stop "voice/mic/stop" {
        success "success"
        error "error"
    }
    terminal success { param stopped "boolean" }
    terminal error { param error "string" }
}
```

---

## provider

Fills iv.kdl's provider slot of the same name with a
[**Provider**](../taxonomy.md#provider). Every provider takes:

- `kind`: `"openai"` (chat completions, e.g. LM Studio), `"anthropic"`,
  `"bedrock"`, `"mistral"`, or `"apple"` (the on-device model)
- `path`: the provider path that selects [text](iv-kdl.md#text) variants
- `capabilities`: what the model handles, checked against the slot's
  requirements: `tools`, `structured_output`, `image`, and
  `context_size <tokens>`, as arguments, properties or children

Each kind takes its own keys:

| kind | keys |
| --- | --- |
| `openai` | `base_url`, `model`, `api_key_env`, `max_tokens`, `temperature`, `reasoning_effort`, `send_reasoning` |
| `anthropic` | `base_url`, `model`, `api_key_env`, `max_tokens`, `effort`, `fallbacks` |
| `bedrock` | `model`, `region`, `profile`, `max_tokens`, `effort`, `additional_model_request_fields`, `cache` |
| `mistral` | `base_url`, `model`, `api_key_env`, `max_tokens`, `temperature`, `reasoning_effort` |
| `apple` | `command`, `socket`, `max_tokens`, `temperature` |

API keys come from the environment (`api_key_env`), never from this file.

`bedrock` streams replies where it can, which takes the
`bedrock:InvokeModelWithResponseStream` permission. Without it, or with a model
that can't stream what's asked, replies come whole.

```kdl
provider main {
    kind "openai"
    capabilities "tools" "structured_output"
    base_url "http://localhost:1234/v1"
    model "thinkingmachines/inkling-2-mini"
    path "thinkingmachines:inkling:2-mini"
    reasoning_effort "low"
}
```

---

## root

The directory relative profile paths, and spawned MCP servers, resolve
against: relative to this file. This file's directory by default.

```kdl
root ".."
```

---

## serve

Where clients reach a hosted harness, and who they
[log in](server.md#logging-in) with. Without it there's no login, and `ivsrv
serve` listens only to its own machine. `ivcli`, running a harness of its own,
ignores it.

```kdl
serve "https://iv.example.com" {
    login issuer="https://login.example.com/pool" client_id="ivcli"
}
```

- The URL is the one clients use, whatever address the server listens at: a
  scheme, a host and maybe a port. Tokens are issued for it, so it has to be
  exactly what the login provider knows it by, with `/mcp` or `/control` after
  it.
- `issuer` is the OAuth or OpenID Connect provider's issuer, as it writes it.
- `client_id`, if given, is what the provider calls `ivcli`, which the server
  tells it. Otherwise `ivcli` registers itself, if the provider allows that, or
  takes `ivcli login --client-id`.
- Both URLs are `https`, unless it's on this machine: `http://localhost:4100` will do
  for trying it out.

---

## trigger

Calls a patch from the TUI, as a command (`/refine some text`) or with keys,
passing the prompt's contents to a hook taking `{text}` or an object with one
string property.

In runner.kdl, its patch runs where the harness does. One that works on the
prompt, or uses the microphone, belongs in
[`tui.kdl`](server.md#the-tuis-own-harness), which wins where they share a
command or keys.

- `call`: what to call: `"patch:<name>[/<hook>]"` for one of the runner's
  [patches](#patch), or `"./<profile>[/<hook>]"` for one the image exports.
  The patch's only hook by default
- `command`: one word, e.g. `"/tidy"`
- `keys`: with `ctrl-` or `alt-`, or `f3` to `f24`
- `into`: where the result goes: `"input"`, `"replace"`, `"send"`, or
  `"note"` (the default). With `"replace"` the patch stands in for the TUI's
  `Refine`: its first terminal carries `{text}`
- `finish`: what to call instead when it fires again while its call runs,
  an address like `call`'s

```kdl
trigger refine {
    call "patch:refine"
    command "/refine"
    keys "ctrl-alt-t"
    into "replace"
}
```

---

## world

Defines a world for the runner's own [patches](#patch), as [iv.kdl's
does](iv-kdl.md#world).

```kdl
world Voice {
    profile mic "Voice"
}
instance voice "Voice"
```
