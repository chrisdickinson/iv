# Apple's on-device model

`kind "apple"` runs Apple's Foundation Model on the Mac itself, through
`fm serve`, the Chat Completions server macOS 27 ships in `/usr/bin/fm`. There's
no key and no network traffic.

## Set up

1. Turn on Apple Intelligence in System Settings, and wait for its model to
   download.
2. Accept the CLI's terms once, for every user on the machine:

   ```sh
   sudo fm license
   ```

3. Check it:

   ```sh
   fm available
   ```

## Configure iv

```kdl
provider local {
    kind "apple"
    capabilities "tools" "structured_output" "image" context_size=4096
}
```

iv starts `fm serve` on a private socket the first time an agent uses the
provider, and stops it on exit. Optional: `command` (default `"fm"`),
`socket` (connect to an `fm serve --socket <path>` you run yourself, in place
of spawning), `max_tokens` and `temperature`.

## What to expect

- **Small context.** 4,096 tokens on most Macs (8,192 on M3 or later with
  12 GB or more), shared by input and output. A long system prompt plus many
  tool schemas won't fit. It suits narrow agents (classify, extract, rewrite)
  more than a main assistant.
- **Structured output is exact.** `fm serve` constrains decoding to the
  schema, so exits always parse.
- **Tools are emulated.** `fm serve` accepts `tools` but ignores them, so iv
  sends a schema instead: each step is either `{"tool", "arguments"}` for one
  tool or `{"reply"}`. The system message lists the tools, and earlier calls
  and results go back as text. One call per step.
- **Schemas are translated.** Apple's dialect needs a `title` on every object
  and `anyOf`, and has no nullable types: a nullable property becomes an
  optional one, and an `any` becomes a string.
- **Images.** User messages' images go as `image_url` data URLs, which
  `fm serve` takes; declare `image`.
- **Guardrails.** Apple's safety checks run on structured output and may
  refuse.

The live test exercises a tool round trip, structured output, and an image:

```sh
cargo test -p ivllm -- --ignored live_apple
```
