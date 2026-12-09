# Voice

Alt+V (or `/voice`) in the TUI listens on the microphone until you pause,
then puts what you said into the prompt at the cursor. Speech is transcribed
on the Mac by Apple's SpeechAnalyzer; nothing leaves it.

## Set up (macOS 26 or later)

```sh
just voice
```

That builds `utils/iv-voice`, a small Swift MCP server, into
`target/iv-voice`, where runner.kdl's `implement voice` finds it. The first
time it listens, macOS asks to let your terminal use the microphone; allow it
in System Settings → Privacy & Security → Microphone if you missed the prompt.
The first transcription in a language may download its speech model.

## How it fits together

- `iv-voice` offers one tool, `transcribe` (`max_seconds`, `silence_seconds`,
  `locale`, all optional), and returns `{text}`. It stops after a 1.5 s pause
  that follows speech, after 8 s with no speech, or at 30 s.
- iv.kdl's `voice` interface (from `ivcli import voice`) and world expose it,
  and the `voice` patch calls it.
- runner.kdl's `trigger voice` binds the patch to Alt+V and `/voice`, `into
  "input"`. A failure (`failed`) shows in the transcript.

`iv-voice listen` records and prints once; `iv-voice file <path>` transcribes
an audio file. With `IV_VOICE_FILE` set, `transcribe` reads that file instead
of the microphone, for testing:

```sh
say -o /tmp/hello.aiff "hello from iv"
```

```kdl
implement voice {
    command "target/iv-voice"
    env IV_VOICE_FILE="/tmp/hello.aiff"
}
```
