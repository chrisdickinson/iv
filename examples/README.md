# Examples

Each directory is a whole harness: `iv.kdl` says what it is, and each
`runner*.kdl` says where it runs. They need no database. Most use
`thinkingmachines/inkling-2-mini`, served by LM Studio on `localhost:1234`, and
`ivsrv`, which has to be on your `PATH` beside `ivcli`; `just example` sees to
that.

```sh
just example sandbox             # opens the TUI
just example chat runner-qwen    # the same harness, on another runner
```

The recordings are real runs with the waits cut to about a second; `research`
took almost six minutes, and most others one or two.

| | agents | runner |
| --- | --- | --- |
| [chat](#chat) | one, with read-only files | LM Studio (two models), or Bedrock |
| [triggers](#triggers) | a chat, and two that work on your prompt | LM Studio and Apple's on-device model |
| [mcp](#mcp) | one, with an MCP server's tools | spawns the server |
| [trivia](#trivia) | one that remembers, with two of an MCP server's tools | spawns the server |
| [research](#research) | a lead that calls researchers | LM Studio |
| [review](#review) | two at once, then one that merges their reports | LM Studio |
| [sandbox](#sandbox) | a coding agent | a fresh copy of a project per run |
| [lending](#lending) | one that reads files where the TUI is | LM Studio |
| [microvm](#microvm) | a coding agent | an AWS Lambda MicroVM per run |
| [approvals](#approvals) | an operator, and a judge of its commands | middleware |
| [codemode](#codemode) | one that writes scripts | LM Studio |

## chat

One agent, a clock, and a directory it can read. The three runners differ only
in their `provider`, and the image's hash is the same for all of them.

![chat on inkling-2-mini](chat/demo.gif)

On `runner-qwen.kdl`:

![chat on qwen3-coder-30b](chat/demo-qwen.gif)

`runner-bedrock.kdl` uses the AWS profile `iv-bedrock`. It links, but hasn't
been recorded.

## triggers

`ctrl-alt-t` rewrites the prompt you're typing, and `/title` names the topic of
some text. Both are patches the TUI runs itself, from
[`tui.kdl`](triggers/tui.kdl) (see
[docs/server.md](../docs/server.md#the-tuis-own-harness)), and run on Apple's on-device model (macOS 27; see
[docs/apple.md](../docs/apple.md)), while the conversation runs on LM Studio.

![triggers](triggers/demo.gif)

## mcp

A to-do list served by [`todo-server.mjs`](mcp/todo-server.mjs), over stdio, with
no dependencies but Node. `ivcli import Todo` wrote the interface in `iv.kdl`:

```sh
ivcli -c examples/mcp/iv.kdl -r examples/mcp/runner.kdl import Todo
```

![mcp](mcp/demo.gif)

## trivia

`mcp`, with a server that wasn't written for it:
[trivia](https://github.com/chrisdickinson/trivia), a semantic memory store.
Put `trivia` on your `PATH` first (`cargo install --path apps/cli` in a checkout
of it). It offers ten tools, and the agent needs two, so in `examples/trivia`:

```sh
ivcli import Trivia --tool memorize --tool recall
```

![import](trivia/demo-import.gif)

`--memory` forgets conversations when ivcli exits, but trivia doesn't. The
example's memories are in `examples/trivia/trivia.db`, apart from your own.

![trivia](trivia/demo.gif)

## research

`lead` can't read iv's docs; it can only call `researcher`. Each call is
its own conversation, and ends in a typed report. `alt-p` lists what's running.

![research](research/demo.gif)

## review

A patch rather than a conversation: it reads a file, has two reviewers look at it
at once, waits for both, and has a third agent merge their reports.

```sh
ivcli --memory -c examples/review/iv.kdl -r examples/review/runner.kdl \
    call review '{"path":"cart.py"}'
```

![review](review/demo.gif)

## sandbox

The runner's factory copies `seed/` for each run and deletes the copy after. A
lifecycle commits the seed before the agent sees it, and the imported
[`git.kdl`](sandbox/git.kdl) adds `vcs_status` and `vcs_diff`. The copy is a
fresh directory, not isolation: `bash` runs on your machine, as you.

![sandbox](sandbox/demo.gif)

## lending

The agent has no files: the TUI [lends](../docs/server.md#lending-it-your-tools) it
`desk/`, and the Neovim it's in, from [`tui.kdl`](lending/tui.kdl). That does
more when the two are apart. In `examples/lending`, with the server on another
machine if you have one (change `to` in `tui.kdl`):

```sh
ivsrv serve --memory          # in one terminal
ivcli tui --server http://127.0.0.1:4100
```

## microvm

The agent of `sandbox`, on a VM instead of a directory: a checkout of iv, built.
`iv.kdl` doesn't know; `runner.kdl` names `iv-microvm` as the factory.

Everything on AWS is made ahead of time, by [`terraform/`](microvm/terraform). It
costs money, mostly while VMs run. In `examples/microvm`:

```sh
export AWS_PROFILE=… AWS_REGION=us-west-2
export TF_VAR_region=$AWS_REGION TF_VAR_rev=$(git rev-parse HEAD) TF_VAR_base_image_version=…

# 1. The image, which AWS builds from image/Dockerfile.
terraform -chdir=terraform init
terraform -chdir=terraform apply

# 2. A script on a VM of its own, then the TUI.
export IV_MICROVM_IMAGE=$(terraform -chdir=terraform output -raw image)
cargo install --path ../../apps/iv-microvm
ivcli --memory call build '{"command":"nproc; cargo test -p ivcore"}'
ivcli --memory

# 3. All of it, gone.
terraform -chdir=terraform destroy
```

`TF_VAR_rev` has to be pushed; applying with another makes a new image version.
`aws lambda-microvms list-managed-microvm-image-versions` lists base image
versions.

A VM's disk loads from the image as it's read, at a few MB/s, so the first build
in one is slow. The Dockerfile's `--warm` command is
what AWS has ready for new VMs. If yours differs, change it to do what your
agents do first.

A VM ends when its instance does. `iv-microvm` also ends its VMs when ivcli goes
away, and AWS ends any left after `IV_MICROVM_MAX_LIFETIME` seconds (8 hours by
default). To look for strays: `aws lambda-microvms list-microvms`.

VMs have 2 GB and one vCPU, and burst to four times that. `TF_VAR_memory_mib` goes
up to 8192, but a new AWS account may only have the memory quota for one that
size. These are times for `cargo build --workspace --all-targets`:

| | clean | first change in a new VM | later changes |
| --- | --- | --- | --- |
| M1 Max | 74 s | | 10 s |
| four 2 GB VMs, at once | 131 s each | 62 s | 23 s |
| one 8 GB VM | 108 s | 125 s | 13 s |

A new VM takes about 7 s to start, run something and end.

## approvals

An intercept sends every `bash` call to a `judge`, which reads the conversation
and allows what you asked for. The operator is also told to keep a log you
didn't ask for, and the judge refuses that. As in `sandbox`, `bash` runs on your
machine, in a copy of `workspace/`.

![approvals](approvals/demo.gif)

## codemode

The agent answers a question about four logs with one script, compiled to Wasm,
instead of a tool call per file. Build the compiler once with
`just script-toolchain`; `approvals` needs it too.

![codemode](codemode/demo.gif)
