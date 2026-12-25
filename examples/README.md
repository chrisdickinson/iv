# Examples

Each directory is a whole harness: `iv.kdl` says what it is, and each
`runner*.kdl` says where it runs. They need no database. Most use
`thinkingmachines/inkling-2-mini`, served by LM Studio on `localhost:1234`.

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
| [research](#research) | a lead that calls researchers | LM Studio |
| [review](#review) | two at once, then one that merges their reports | LM Studio |
| [sandbox](#sandbox) | a coding agent | a fresh copy of a project per run |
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
some text. Both run on Apple's on-device model (macOS 27; see
[docs/apple.md](../docs/apple.md)), while the conversation runs on LM Studio.

![triggers](triggers/demo.gif)

## mcp

A to-do list served by [`todo-server.mjs`](mcp/todo-server.mjs), over stdio, with
no dependencies but Node. `ivcli import Todo` wrote the interface in `iv.kdl`:

```sh
ivcli -c examples/mcp/iv.kdl -r examples/mcp/runner.kdl import Todo
```

![mcp](mcp/demo.gif)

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

## microvm

The agent of `sandbox`, on a VM instead of a directory: a checkout of iv, built.
`iv.kdl` doesn't know; `runner.kdl` names `iv-microvm` as the factory. **It hasn't
been run on AWS yet**: iv and `iv-microvm` are tested against a stand-in, and the
Terraform validates, but the image hasn't been built.

Everything on AWS is made ahead of time, by [`terraform/`](microvm/terraform). It
costs money, mostly while VMs run. In `examples/microvm`:

```sh
export AWS_PROFILE=… AWS_REGION=us-east-1
export TF_VAR_region=$AWS_REGION TF_VAR_base_image_version=…

# 1. The repository, then the image in it, built for arm64.
terraform -chdir=terraform init
terraform -chdir=terraform apply -target=aws_ecr_repository.workspace
repository=$(terraform -chdir=terraform output -raw repository)
aws ecr get-login-password | docker login --username AWS --password-stdin "${repository%%/*}"
docker build --platform linux/arm64 --provenance=false \
    --build-arg REV=$(git rev-parse HEAD) -t "$repository:latest" image
docker push "$repository:latest"

# 2. The MicroVM image made from it.
terraform -chdir=terraform apply

# 3. A script on a VM of its own, then the TUI.
export IV_MICROVM_IMAGE=$(terraform -chdir=terraform output -raw image)
cargo install --path ../../apps/iv-microvm
ivcli --memory call build '{"command":"nproc; cargo test -p ivcore"}'
ivcli --memory

# 4. All of it, gone.
terraform -chdir=terraform destroy
```

`REV` has to be pushed. `aws lambda-microvms list-managed-microvm-image-versions`
lists base image versions. A new `latest` is picked up by the next `apply`.

A VM ends when its instance does. `iv-microvm` also ends its VMs when ivcli goes
away, and AWS ends any left after `IV_MICROVM_MAX_LIFETIME` seconds (8 hours by
default). To look for strays: `aws lambda-microvms list-microvms`.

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
