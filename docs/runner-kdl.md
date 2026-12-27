# runner.kdl

<!-- keep this document alphabetized. -->

`runner.kdl` says where the harness runs: the providers that fill
[iv.kdl](iv-kdl.md)'s slots, each instance's profile
[**Configuration**](../taxonomy.md#configuration), MCP servers, middleware,
triggers, and the database. A [**Runner**](../taxonomy.md#runner) reads it
and [**Link**](../taxonomy.md#link)s an [**Image**](../taxonomy.md#image)
against it. Each entry below is one node, named by its path: `instance
profile` is a `profile` inside an `instance`.

What the harness *is* (agents, interfaces, worlds, instances, patches) is
iv.kdl's, and runner.kdl refuses it with a pointer there.

---

## database_url

The Postgres database that persists conversations and the
[**Activation Log**](../taxonomy.md#activation-log). `DATABASE_URL` or
`--database-url` overrides it; `--memory` runs without one.

```kdl
database_url "postgres://iv:iv@localhost:54329/iv"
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

Configures one of the image's [**Instances**](../taxonomy.md#instance), by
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

## middleware

[**Middleware**](../taxonomy.md#middleware): layers between the image's
declared tools and their implementations, wrapped in the order listed,
outermost first. Children: [`intercept`](#middleware-intercept) and
[`background`](#middleware-background). Both select calls by an address
pattern, `<instance>/<profile>/<tool>` (the tool by its interface name),
where `*` matches any segment and left-off segments match anything, so
`"code"` is every tool of instance `code`; and by `world=` (every instance
of a world) and `interface=`, unset matching anything.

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

Calls a hook of a profile of the image's `export`,
`invoke="./<profile>[/<hook>]"` (the patch's only hook by default), in place
of each tool it selects. `caller=` narrows it to `"agent"` (a model's calls)
or `"patch"` (Call Actions and scripts), or selects a
[factory](#world)'s calls with `"factory"`. The hook gets those of
`{tool, world, instance, instance_id, profile, interface, arguments}` it
declares: `tool` is the tool's address, `instance` the instance as declared,
and `instance_id` the one the call goes to, as minted for the caller (named
before it's minted, so a refused call mints nothing). The patch's terminals
are `success` (the tool's result) and `error`, and a `next` node continues
the call.

```kdl
intercept world="Sandbox" caller="agent" invoke="./approve"
```

Only `caller="factory"` sees a factory's calls, which reach it as tools of
profile `factory` and interface `Factory`, `<instance>/factory/<tool>`: `request`
(`arguments` `{instance, name, world}`, result `{handle}`), `ready`
(`{instance, handle}`) and `dispose`
(`{instance, handle}`). They run in the frame whose call minted the
instance, so an approval or a budget can refuse `request` or `ready`, and
nothing is minted. A `dispose` the intercept doesn't continue is made
anyway: it can watch a disposal, not stop it. A factory is called with its
own arguments, whatever the intercept continues it with; continuing it with
another `instance` fails the call. Ids are signed, so one the harness didn't
mint fails too. It sees a
[lifecycle](iv-kdl.md#world-attachment)'s calls too, as
`<instance>/<profile>/ready` and `/dispose`, of interface `Lifecycle`:
refusing `ready` fails the use of the instance.

```kdl
intercept "*/factory/request" world="Sandbox" caller="factory" invoke="./approve-vm"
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

## trigger

Calls a tool of the image's `export` from the TUI, as a command (`/tidy
some text`) or with keys, passing the prompt's contents to a hook taking
`{text}` or an object with one string property.

- `call`: what to call, by address in the incoming world (the image's
  `export`), `./<profile>[/<tool>]`: a tool is a hook of the profile's
  patch, its only hook by default
- `command`: one word, e.g. `"/tidy"`
- `keys`: with `ctrl-` or `alt-`, or `f3` to `f24`
- `into`: where the result goes: `"input"`, `"replace"`, `"send"`, or
  `"note"` (the default)
- `finish`: what to call instead when it fires again while its call runs,
  an address like `call`'s

```kdl
trigger tidy {
    call "./tidy"
    command "/tidy"
    keys "ctrl-alt-t"
    into "replace"
}
```

---

## world

Gives one of the image's worlds a [**Factory**](../taxonomy.md#factory),
which mints its [**Instances**](../taxonomy.md#instance) when they're first
used and disposes of them when their owner ends. A world without one is
minted on the runner's host. A world that's only
[attached](iv-kdl.md#world-attachment) makes nothing, and takes none. An imported module's worlds are named
`<import>/<world>`. `max` caps how many of its instances are alive
at once; past it, a use waits for one to be disposed.

`factory "local"` copies `seed` (relative to the root; an empty directory
without one) under `$IV_STATE_DIR/instances` per instance, cloning on APFS,
and runs the world's profiles on the host with `root` there. Otherwise the
factory is an MCP server implementing the prelude's `Factory` interface,
written as an [`implement`](#implement)'s children. ivcli connects to it when
it starts, and doesn't start if that fails: a server that can't make
instances should refuse to initialize, saying why.

iv holds one connection to a factory's server, and calls the instances' tools
through it. Such a `tools/list` or `tools/call` has the instance in its
`_meta`, as `iv/instance`, with the `iv/handle` that `request` returned and the
profile's `iv/profile`, `iv/interface` and `iv/binding`; the server passes it
on to the instance. The server never tells iv a command to run or an address
to connect to. In a VM or container, `ivcli serve --root <dir> --listen <addr>`
answers these for `ReadFs`, `WriteFs`, `Command`, `Shell` and `Time`; it
authenticates no one, so the way in has to.

`iv-microvm` is such a server, for AWS Lambda MicroVMs; see
[`examples/microvm`](../examples/README.md#microvm).

```kdl
world Sandbox {
    factory "local" {
        seed "./sandbox-seed"
    }
    max 4
}

world Vm {
    factory {
        command "my-vm-factory"
    }
}
```
