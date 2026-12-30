# Voice

Alt+V (or `/voice`) in the TUI listens on the microphone until you pause,
then puts what you said into the prompt at the cursor. Press Alt+V again to
stop listening and transcribe now; press Esc to stop and throw it away. The
status line shows when it's listening. It uses this machine's microphone, even
with `--server`. Speech is transcribed on the Mac by
Apple's SpeechAnalyzer; nothing leaves it.

## Set up (macOS 26 or later)

```sh
just voice
```

That builds `utils/iv-voice`, a small Swift MCP server, into
`target/iv-voice`, where tui.kdl's `implement Voice` finds it. The first
time it listens, macOS asks to let your terminal use the microphone; allow it
in System Settings → Privacy & Security → Microphone if you missed the prompt.
The first transcription in a language may download its speech model.

## How it fits together

- `iv-voice` offers `transcribe` (`max_seconds`, `silence_seconds`,
  `locale`, all optional), which returns `{text}`. It stops after a 1.5 s
  pause that follows speech, after 8 s with no speech, at 30 s, or when its
  other tool, `stop`, is called. A `transcribe` that's cancelled
  (`notifications/cancelled`, which iv sends when a call is cancelled) stops
  recording and answers nothing.
- The TUI defines the `Voice` interface they implement, in
  `crates/ivtui/src/tui.kdl`. Dictation is the TUI's, so
  [tui.kdl](server.md#the-tuis-own-harness), which the TUI runs beside itself,
  declares the rest: a world and instance of it, and two
  [patches](runner-kdl.md#patch). `voice` calls `transcribe`; `voice-stop`
  calls `stop`.
- Its `trigger voice` binds `voice` to Alt+V and `/voice`, `into
  "input"`, with `finish "patch:voice-stop"`: firing the trigger while its call
  runs calls `voice-stop` instead. Esc cancels the call. A failure
  (`failed`) shows in the transcript.

`iv-voice listen` records and prints once; `iv-voice file <path>` transcribes
an audio file. With `IV_VOICE_FILE` set, `transcribe` reads that file instead
of the microphone, for testing; it "records" until `stop` or 8 s pass:

```sh
say -o /tmp/hello.aiff "hello from iv"
```

```kdl
implement Voice {
    command "target/iv-voice"
    env IV_VOICE_FILE="/tmp/hello.aiff"
}
```
