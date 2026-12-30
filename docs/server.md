# Running the harness as a server

`ivsrv serve` runs a harness that clients connect to, so its work can outlast
any one of them.

```sh
ivsrv serve -c iv.kdl -r runner.kdl     # serves on ws://127.0.0.1:4100
ivcli tui --server ws://127.0.0.1:4100  # or set IV_SERVER
```

It takes the harness, runner and database options `ivcli` does. Plain `ivcli`
still runs a harness of its own, as a server with one client and no port.

It listens on loopback addresses only, and has no login: anything running on the
machine can connect, and use the harness as you. It refuses web pages.

## How long work lasts

A client makes an instance of the image's exported world and calls into it. What
happens when it disconnects is its choice:

| | When the client disconnects | Otherwise |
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

Several clients can be attached to an instance at once. Stopping the server
closes every instance. Sessions are in the database, so they outlive it.

## Whose it is

Each connection has an *owner*, whose authority its work carries, and an
*actor*, who is connected. The server decides both, and for now they're always
you. Patches can't set or change them.

- An instance keeps the owner of the connection that made it, and so does
  everything it runs. Sessions, and connections and grants for the image's MCP
  servers, belong to an owner too. An owner's clients can't see another's.
- Each call has the actor that made it, and what it starts has the same one.
  `activation_records` and `activation_events` record both.

Factories connect as the runner, for every owner.

## Where tools act

The harness runs on the server, and so do its tools. The `Neovim`, `Rex` and
`Voice` interfaces reach the editor, terminal and microphone the server runs
beside, not the client's.

## The protocol

JSON-RPC 2.0 over a WebSocket at `/iv`, one message per text frame. The first
request is `iv/hello`. The rest are in
[`protocol.rs`](../crates/ivagent/src/server/protocol.rs).
