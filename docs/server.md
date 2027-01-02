# Running the harness as a server

`ivsrv serve` runs a harness that clients connect to, so its work can outlast
any one of them.

```sh
ivsrv serve -c iv.kdl -r runner.kdl     # serves on http://127.0.0.1:4100
ivcli tui --server http://127.0.0.1:4100  # or set IV_SERVER
```

It takes the harness, runner and database options `ivcli` does, but its database
has to be Postgres, which servers can share, unless it's given `--memory`. Plain `ivcli`
still runs a harness of its own, as a server with one client and no port.

By default it listens on loopback addresses only, and has no login: anything
running on the machine can connect, and use the harness as you. To reach it from
elsewhere, have people [log in](#logging-in). Either way it refuses web pages.

Other programs can use it too, as an [MCP server](#from-other-mcp-clients).

## How long work lasts

A client makes an instance of the image's exported world and calls into it. What
happens when it disconnects is its choice:

| | When the client quits | Otherwise |
| --- | --- | --- |
| `ivcli tui` | what's running is cancelled, and its instances are disposed | |
| `ivcli tui --detach <hours>` | it keeps running | it closes after that many hours, or the server's `--limit` (24 by default) if that's less |

The limit counts from when the instance is made, whether or not a client is
connected. Quitting a detached TUI prints how to return to it:

```sh
ivcli tui --server <url> --attach <instance>
ivcli instances --server <url>                     # lists what's left
ivcli instances --server <url> --close <instance>  # ends it now
```

If the connection drops instead, what `ivcli tui` was running is kept for a
minute. The TUI keeps trying to connect again, takes it back if it's in time,
and shows what it missed. After that, the TUI gets a new instance, says that
what was running has stopped, and carries on with the same session. A `--detach`
instance has no such minute: it's there until its limit, and through a restart
of the server. A TUI that's killed looks like a dropped connection, so its work
also lasts the minute.

Several clients can be attached to an instance at once.

## When the server restarts

Instances are kept in the database, so the next server at the same address goes
on with them, whether the last one was stopped or crashed. Each has the id, the
owner and the time limit it had, and its calls have theirs: attach to it as
before. The limit goes on counting while no server runs. For an instance that
lasts as long as its client, the client has a minute to come back, as when its
connection drops. Under `--memory`, everything closes with the server.

What was running goes on from what's stored:

- An agent goes on from the last whole message of its conversation. A reply that
  was half written is asked for again. Turns already taken still count towards
  `max_turns`.
- A tool call that hadn't returned isn't made again, since it may have done some
  or all of its work. The model gets an error saying so, and decides. That
  includes the subagents it was waiting for, which end with the server.
- Background jobs end with the server, and the model is told which.
- A `call` or `script` node that was running takes its `error` output.

Some calls can't go on. They fail, saying why, and the instance remains, so you
can start another in the same session:

- The harness's image has changed since the call started.
- The call used an instance that ended with the server: one its factory returned
  a [handle](runner-kdl.md#what-lasts-through-a-restart) for, such as a VM or a
  copy of a directory, or one whose world has lifecycle hooks.

What you'd sent an agent that it hadn't read yet is kept, and it reads that
next.

`ivsrv serve --fresh` closes the instances no server is running instead, for
when resuming one is what makes the server crash.

## Several servers

Servers that share a database and a `--pool` share their instances:

```sh
ivsrv serve --pool iv --listen 127.0.0.1:4100
ivsrv serve --pool iv --listen 127.0.0.1:4101
```

- A client can use any of them, for any of the pool's instances. The one that
  made an instance runs it, and the others pass on what clients ask for, and
  what happens in it, through the database. That adds up to about half a second.
- When a server stops, the others go on with its instances
  [as after a restart](#when-the-server-restarts), each taking those whose id
  hashes to it. They take about ten seconds to notice one that crashed, unless
  it's started again at its address first. Instances that a running server has
  don't move.
- A server that was silent for that long, say because its machine slept, can
  store nothing more once the others have given up on it. It exits with an
  error, so run servers under something that restarts them.
- If no server can reach the database, nothing moves, then or once it's back: a
  server only gives up on another while its own heartbeat gets through.
- Nothing limits how many instances one server takes. Leave each enough room for
  the others' share, or a crash under load may overload the next.
- They should run the same image. A server with another can take over an
  instance, but not go on with the calls running in it. The pool prefers one
  with the same image if there is any.

By default a server's pool is the address it listens at, so servers that only
happen to share a database keep to their own instances. In one pool, each server
needs an address of its own: one that starts at an address takes it that the
last one there is gone. Machines that each listen on `127.0.0.1:4100` need
different ports.

Closing an instance at its deadline and giving up on a silent server are
[Graphile Worker](https://docs.rs/graphile_worker) jobs, in the
`graphile_worker` schema, which any server on the database may do. Servers poll
for those, and for what clients ask and are told, rather than `LISTEN`.

## Whose it is

Each connection has an *owner*, whose authority its work carries, and an
*actor*, who is connected. The server decides both: they're you, `local`, unless
people [log in](#logging-in), and then they're whoever did. Patches can't set or
change them.

- An instance keeps the owner of the connection that made it, and so does
  everything it runs. Sessions, and connections and grants for the image's MCP
  servers, belong to an owner too. An owner's clients can't see another's.
- Each call has the actor that made it, and what it starts has the same one.
  `activation_records` and `activation_events` record both.

Factories connect as the runner, for every owner.

## Logging in

A [`serve`](runner-kdl.md#serve) in runner.kdl turns login on, for the whole
server:

```kdl
serve "https://iv.example.com" {
    login issuer="https://login.example.com/pool" client_id="ivcli"
}
```

Then, from any machine:

```sh
ivcli login --server https://iv.example.com   # opens your browser
ivcli tui --server https://iv.example.com
```

It's an OAuth *resource server*, as MCP's are: it issues no tokens, and takes
those the issuer does. Every request has to have one, including those from this
machine, and it may then `--listen` at any address. It serves plain HTTP, so put
something that speaks HTTPS for that URL in front of it. Being allowed is a
second step. Someone who logs in and isn't is told their ID, to give you:

```sh
ivsrv users allow <id>               # someone new
ivsrv users allow <id> --as local    # gives them the sessions of plain ivcli
ivsrv users list
ivsrv users remove <id>
```

- **Who they are.** Each person has an owner ID of iv's own, which their
  sessions are kept under. With `--as`, a second login, or one from another
  provider, is the same person.
- **Removing** someone refuses them from then on, and closes the instances of
  their owner. Their sessions are kept, and it prints how to give them back.
  Disabling someone only at the provider lets them in until their token expires.
- **One person, for now.** `allow` refuses a second. Login keeps people's
  sessions and instances apart, but not what their agents do to the machine: a
  shell command could read another person's files, or the server's keys.
- **What a token is for.** One for `/mcp` can only call the exports, so that's
  all an MCP client gets. One for `/control`, which the TUI uses, is good for
  both. Each address says where to log in, at
  `/.well-known/oauth-protected-resource` and its path (RFC 9728).
- **When a token expires**, the server stops telling its client what happens in
  an instance. `ivcli` renews it, and the TUI carries on. If the provider won't
  renew it, the TUI says to run `ivcli login` again, and goes on once you have.
  Meanwhile, as with any dropped connection, what was running is kept for a
  minute, and a `--detach` instance until its limit.
- **Where logins are kept.** `ivcli` keeps one for each server, readable only by
  you, in `$IV_STATE_DIR/oauth` (`~/.local/state/iv/oauth` by default).
- **The URL has to match.** Log in with the one in `serve`, since tokens are for
  that. `http://127.0.0.1:4100` won't do for `http://localhost:4100`.

It needs a database, which has who's allowed.

## Where tools act

The harness runs on the server, and so do its tools. The `Neovim`, `Rex` and
`Voice` interfaces reach the editor, terminal and microphone the server runs
beside, not the client's, unless the client [lends](#lending-it-your-tools) it
them.

What works on the prompt, such as dictation, belongs beside the TUI instead.
The TUI runs a harness of its own for that, whichever server it's connected to.

## The TUI's own harness

`tui.kdl` describes it. It's written as [`runner.kdl`](runner-kdl.md) is:
providers, MCP servers, [patches](runner-kdl.md#patch), and the
[triggers](runner-kdl.md#trigger) that call them. The TUI reads the one beside
`--runner` (in this directory, by default), or the one `--tui` or `IV_TUI`
names.

- It has no iv.kdl, so a trigger's `call` is always `patch:<name>`. To send what
  a patch returns to the harness you're talking to, use `into "send"`: the TUI
  sends it as your message.
- What it's running ends when the TUI quits, detached or not.
- [What it did](#what-it-keeps) is kept, unless ivcli has `--memory`.
- Where a trigger of the server's has the same command or keys as one here, this
  one wins, for just that command or those keys. F1 lists whose each is.
- With no `tui.kdl`, the TUI has only the server's triggers. If there's one that
  won't start (a mistake in it, or a missing API key), the TUI says why and
  goes on without it, and the server's triggers have their bindings back.
- A call that fails, for example because its model isn't running, shows as an
  error. It isn't tried again on the server, which would send your prompt
  there without asking.

### What it keeps

Its agents' conversations and its
[**Activation Log**](../taxonomy.md#activation-log) go where ivcli keeps its own
by default, [a SQLite file](runner-kdl.md#database_url), whichever server the
TUI is connected to. `database_url "sqlite:<path>"` in `tui.kdl` names another,
and `--memory` keeps nothing. The TUI doesn't show any of it yet, but `sqlite3`
does:

```sh
sqlite3 ~/.local/state/iv/iv.db "select at, detail ->> 'patch', detail ->> 'input'
  from activation_events where detail ->> 'input' is not null"
```

The log has what each call was given and returned, so **what you dictate is in
it**.

## Lending it your tools

An agent on a server can use the files and the editor where your TUI is. In
iv.kdl, it takes them as an [`input`](iv-kdl.md#input):

```kdl
world Desk {
    profile files "ReadFs"
    profile nvim "Neovim" optional=#true
}
input desk "Desk" optional=#true
```

In `tui.kdl`, an instance of the TUI's own, with that name, is
[lent](runner-kdl.md#lend):

```kdl
world Desk {
    profile files "ReadFs"
    profile nvim "Neovim"
}
instance desk "Desk"
factory here { command "ivsrv" "tools"; makes "*" }
lend desk to="https://iv.example.com"
```

The agent's calls to `desk` then run in the TUI's own harness. The TUI
connects to the server, never the other way around, so it can be anywhere.

- It's lent to the instance the TUI makes, for as long as that lasts. Nobody
  else's agents can use it, and nobody else can lend to it.
- An agent that was lent nothing for an optional input has neither its tools nor
  their instructions. Lending a `Neovim`, ivcli opens the TUI in one if it isn't
  already, as it does without a server. With `--no-nvim`, the TUI leaves out an
  optional `Neovim`, and says so.
- Each profile has a `root` of its own. If you set one for `files`, set the same
  for `nvim`, or a path the agent reads is another file in the editor.
- What's lent has to fit the input: the server refuses to make an instance
  otherwise, and says what's missing.
- The server is sent the names and schemas of the tools it takes, and what they
  return. It isn't sent the instance's [configuration](runner-kdl.md#instance-profile),
  such as its `root`, and can call nothing else of yours.
- Middleware in `tui.kdl` with
  [`caller="loan"`](runner-kdl.md#middleware-intercept) sees each call first, and
  can refuse it.
- What the calls read and write passes through the server's database, and the
  TUI's own harness [keeps](#what-it-keeps) it too.

**If the TUI is away**, because its connection dropped or the laptop sleeps, a
call waits a minute for it, or the input's `wait_secs`, then fails, and the
model is told it didn't run. A call the TUI had already begun goes on, and is
answered once it's connected again. It fails if the TUI isn't heard from for a
minute, and the model is told it may have partly run.

**If the TUI quits**, what it was doing for the agent is cancelled. With
`--detach`, the agent goes on without it. `ivcli tui --attach`, in the same
directory on the same machine, lends it again. From anywhere else, you can
attach but lend nothing. What proves it's the same TUI is kept in
`~/.local/state/iv/loans`.

**If the server restarts**, a call that was waiting for the TUI fails, as any
[tool call does](#when-the-server-restarts), and the TUI lends to the next
server.

## From other MCP clients

What the image exports is served over MCP as well, on the same port at `/mcp`,
to another harness or any client that speaks streamable HTTP. It's as open as
the rest of the server: loopback only, unless people [log in](#logging-in), and
not to web pages.

```sh
claude mcp add --transport http iv http://127.0.0.1:4100/mcp
```

In another harness, with `implement Iv { mcp "http://127.0.0.1:4100/mcp" }` in
its runner.kdl, `ivcli import Iv` writes the interface.

- **Tools.** Each exported profile is a tool named after it, such as `chat`,
  or one per hook, `<profile>_<hook>`, if its patch has several. The patch's
  [`description`](iv-kdl.md#patch) is the tool's. The runner's own patches
  aren't among them.
- **Results.** A call returns `{terminal, output}`, as a patch's tool does in
  iv.kdl. One that fails is a tool error.
- **Sessions.** A call that runs an agent also returns a `session_id`, and
  passing that to another call of the same profile continues the conversation.
  Without one, each call starts a new session, which ivtui lists too. A session
  answers one call at a time. An agent that concludes with an exit can't be
  continued, so a patch with only those has no `session_id`, and neither does
  one whose hook has a `session_id` param of its own. The ids are signed for
  their owner with a key kept in the database, so one that's made up or altered
  is refused, and one that was given still works after the server restarts.
- **Lifetime.** Each call gets an instance of its own, which closes once the
  call is answered. Hanging up cancels the call, unless the client takes calls
  as [tasks](#the-protocol). Only what was said carries over to a call that
  continues its session, not what the instance held.

A call with a `progressToken` is sent `notifications/progress` as models write.
Each `message` is for showing: the last 1,000 bytes of the reasoning or reply
being written, with the agent's name first if it's a subagent's. `progress`
counts the bytes written so far, and there's no `total`. The notification's
`_meta` has what's new, for a client that wants all of it:

```json
{"iv/delta": {"agent": "assistant/assistant", "conversation": "…",
              "part": "content", "at": 12, "text": "and then"}}
```

`part` is `reasoning` or `content`, and `text` goes `at` bytes into that part of
the message that conversation is writing. With a provider that doesn't stream,
each message comes whole.

The server speaks MCP 2025-06-18, which begins with `initialize`, and
2026-07-28, which doesn't.

## The protocol

Everything is MCP 2026-07-28, which ivtui uses as any client does. What the
image exports is at `/mcp`. What else ivtui does is an MCP server of its own, at
`/control`, so a model that's given the exports can't see or use it.

**Calls are tasks.** To a client that declares the
[Tasks](https://github.com/modelcontextprotocol/ext-tasks) extension, every call
at `/mcp` returns a task at once, and goes on when the client disconnects or the
server restarts. `tasks/get` says how it went, on any server of the pool, and
`tasks/cancel` stops it. A task isn't sent progress. Its instance lasts five
minutes after the call ends, or until the server's `--limit` if that's sooner,
and the task can't be read after that.

The `_meta` of a call made as a task may have:

| | |
| --- | --- |
| `iv/instance` | An instance to call into, in place of one made for the call |
| `iv/session` | The `session_id` of a session to make the call in, whichever profile it's with, or `null` for none |
| `iv/caller` | What in the client made the call, for its record |

**Instances are events.** At `/control`, `events/stream` subscribes to the
`instance` event, of the Events extension, whose arguments name the instance.
The first event has its calls so far. The rest are what happens in it: each
message of a conversation, calls ending, and the tree changing. With `hold`, an
instance made to last as long as its client lasts as long as the subscription,
and for a minute after it, however it ended. A client that's done says so with
`instances.close`.

While a model writes a message, `iv/delta` carries what it has written of its
reasoning and its reply, at most every 50ms. That's only for showing meanwhile.
The whole message always follows in an `iv/message`, unless writing it fails, so
a client can ignore deltas or miss some. `openai`, `anthropic` and `bedrock`
providers stream. With `mistral` and `apple`, a message shows when it's whole.

**Loans are events too.** `instances.create` takes what the client `lends`, by
input: the tools of each profile, as `tools/list` has them. It returns a secret
for each, which the `loan` event's subscription takes, along with a UUID for the
process that lends. Of several, the last to subscribe lends, and the others are
told so. An `iv/call` event has a call to make. The client takes it with
`loans.take`, makes it only if that returns its id, says so again at least every
minute (ivtui does every 15 seconds), and answers with `loans.answer`, over any connection.
`iv/cancel` says nobody's waiting for a call any longer.

**The rest are tools** at `/control`: `instances.create`, `sessions.list` and so
on. The runner's own patches are there too, as `runner.<name>`, for its
triggers. [`protocol.rs`](../crates/ivagent/src/server/protocol.rs) has what
each takes and returns, which changes along with ivtui.
