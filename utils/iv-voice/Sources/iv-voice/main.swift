// iv-voice: dictation on this Mac, as an MCP server.
//
// `iv-voice` speaks MCP over stdio. Its tool `transcribe` listens on the
// default microphone until you stop talking, then returns what you said,
// transcribed on-device by SpeechAnalyzer. `stop` ends a recording now, and
// it's transcribed; a cancelled `transcribe` (`notifications/cancelled`)
// stops recording and returns nothing.
//
// `iv-voice listen` does the same once and prints the text; `iv-voice file
// <path>` transcribes an audio file. Logs go to stderr; stdout carries only
// the protocol or the text.

@preconcurrency import AVFoundation
import Foundation
import Speech

// MARK: Transcription

enum VoiceError: Error, CustomStringConvertible {
    case microphoneDenied
    case noMicrophone
    case unsupportedLocale(String)
    case noFormat

    var description: String {
        switch self {
        case .microphoneDenied:
            "microphone access is denied: allow it for your terminal in System Settings → "
                + "Privacy & Security → Microphone"
        case .noMicrophone: "there's no microphone to listen on"
        case .unsupportedLocale(let id): "on-device transcription doesn't support `\(id)`"
        case .noFormat: "no audio format suits the transcriber"
        }
    }
}

struct Listening: Sendable {
    /// The most to record, in seconds.
    var maxSeconds: Double = 30
    /// How long a pause, after speech, ends the recording.
    var silenceSeconds: Double = 1.5
    /// How long to wait for speech to start before giving up.
    var waitSeconds: Double = 8
    var locale: Locale = .current
}

/// A transcriber for `locale`, with its model installed.
func transcriber(for locale: Locale) async throws -> SpeechTranscriber {
    guard let supported = await SpeechTranscriber.supportedLocale(equivalentTo: locale) else {
        throw VoiceError.unsupportedLocale(locale.identifier)
    }
    let transcriber = SpeechTranscriber(locale: supported, preset: .transcription)
    if let request = try await AssetInventory.assetInstallationRequest(supporting: [transcriber]) {
        log("downloading the speech model for \(supported.identifier)")
        try await request.downloadAndInstall()
    }
    return transcriber
}

/// Runs `transcriber` over `input` and returns the final text.
func transcribe(
    _ transcriber: SpeechTranscriber,
    _ input: AsyncStream<AnalyzerInput>
) async throws -> String {
    let analyzer = SpeechAnalyzer(modules: [transcriber])
    let collect = Task {
        var text = ""
        for try await result in transcriber.results where result.isFinal {
            text += String(result.text.characters)
        }
        return text
    }
    try await analyzer.start(inputSequence: input)
    try await analyzer.finalizeAndFinishThroughEndOfInput()
    return try await collect.value.trimmingCharacters(in: .whitespacesAndNewlines)
}

func transcribeFile(_ path: String, locale: Locale) async throws -> String {
    let transcriber = try await transcriber(for: locale)
    let analyzer = SpeechAnalyzer(modules: [transcriber])
    let collect = Task {
        var text = ""
        for try await result in transcriber.results where result.isFinal {
            text += String(result.text.characters)
        }
        return text
    }
    let file = try AVAudioFile(forReading: URL(fileURLWithPath: path))
    if let end = try await analyzer.analyzeSequence(from: file) {
        try await analyzer.finalizeAndFinish(through: end)
    } else {
        await analyzer.cancelAndFinishNow()
    }
    return try await collect.value.trimmingCharacters(in: .whitespacesAndNewlines)
}

func microphoneAccess() async -> Bool {
    switch AVCaptureDevice.authorizationStatus(for: .audio) {
    case .authorized: return true
    case .notDetermined: return await AVCaptureDevice.requestAccess(for: .audio)
    default: return false
    }
}

/// Records from the default microphone until a pause after speech, a limit,
/// or `gate` is finished, and returns the transcript.
func listen(_ options: Listening, gate: Gate = Gate()) async throws -> String {
    guard await microphoneAccess() else { throw VoiceError.microphoneDenied }
    let transcriber = try await transcriber(for: options.locale)
    let engine = AVAudioEngine()
    let input = engine.inputNode
    let natural = input.outputFormat(forBus: 0)
    guard natural.sampleRate > 0 else { throw VoiceError.noMicrophone }
    guard
        let format = await SpeechAnalyzer.bestAvailableAudioFormat(
            compatibleWith: [transcriber], considering: natural),
        let converter = AVAudioConverter(from: natural, to: format)
    else { throw VoiceError.noFormat }

    let (stream, feed) = AsyncStream<AnalyzerInput>.makeStream()
    gate.start(options: options, rate: natural.sampleRate, feed: feed)
    input.installTap(onBus: 0, bufferSize: 4096, format: natural) { buffer, _ in
        if let converted = convert(buffer, with: converter, to: format) {
            feed.yield(AnalyzerInput(buffer: converted))
        }
        gate.hear(buffer)
    }
    engine.prepare()
    try engine.start()
    log("listening")
    defer {
        input.removeTap(onBus: 0)
        engine.stop()
    }
    return try await transcribe(transcriber, stream)
}

func convert(
    _ buffer: AVAudioPCMBuffer,
    with converter: AVAudioConverter,
    to format: AVAudioFormat
) -> AVAudioPCMBuffer? {
    let ratio = format.sampleRate / buffer.format.sampleRate
    let capacity = AVAudioFrameCount((Double(buffer.frameLength) * ratio).rounded(.up)) + 1
    guard let out = AVAudioPCMBuffer(pcmFormat: format, frameCapacity: capacity) else {
        return nil
    }
    var consumed = false
    var error: NSError?
    let status = converter.convert(to: out, error: &error) { _, inputStatus in
        if consumed {
            inputStatus.pointee = .noDataNow
            return nil
        }
        consumed = true
        inputStatus.pointee = .haveData
        return buffer
    }
    return status == .error || out.frameLength == 0 ? nil : out
}

/// Decides when to stop listening, and ends the audio: after a pause that
/// follows speech, at the limits, or when told to finish.
final class Gate: @unchecked Sendable {
    /// Louder than this, in dBFS, is speech.
    static let threshold: Float = -45

    private let lock = NSLock()
    private var options = Listening()
    private var rate = 1.0
    private var feed: AsyncStream<AnalyzerInput>.Continuation?
    private var heard = 0.0
    private var quiet = 0.0
    private var spoke = false
    private var done = false

    /// Begins listening to audio at `rate` that `feed` carries.
    func start(
        options: Listening, rate: Double, feed: AsyncStream<AnalyzerInput>.Continuation
    ) {
        lock.lock()
        defer { lock.unlock() }
        self.options = options
        self.rate = rate
        self.feed = feed
        if done { feed.finish() }
    }

    /// Ends listening now, e.g. when the speaker says they're done.
    func finish() {
        lock.lock()
        defer { lock.unlock() }
        if done { return }
        done = true
        feed?.finish()
        log(String(format: "finished after %.1fs", heard))
    }

    var finished: Bool {
        lock.lock()
        defer { lock.unlock() }
        return done
    }

    /// Takes the next buffer, and ends listening if it's time.
    func hear(_ buffer: AVAudioPCMBuffer) {
        let loud = level(buffer) > Gate.threshold
        lock.lock()
        defer { lock.unlock() }
        if done { return }
        let seconds = Double(buffer.frameLength) / rate
        heard += seconds
        if loud {
            spoke = true
            quiet = 0
        } else {
            quiet += seconds
        }
        if heard >= options.maxSeconds
            || (spoke && quiet >= options.silenceSeconds)
            || (!spoke && heard >= options.waitSeconds)
        {
            done = true
            feed?.finish()
            log(String(format: "stopped after %.1fs (speech: %@)", heard, spoke ? "yes" : "no"))
        }
    }

    /// The buffer's RMS level in dBFS.
    private func level(_ buffer: AVAudioPCMBuffer) -> Float {
        guard let channel = buffer.floatChannelData?[0], buffer.frameLength > 0 else {
            return -160
        }
        var sum: Float = 0
        for i in 0..<Int(buffer.frameLength) {
            sum += channel[i] * channel[i]
        }
        let rms = (sum / Float(buffer.frameLength)).squareRoot()
        return 20 * log10(max(rms, 1e-8))
    }
}

// MARK: MCP

let protocolVersion = "2025-06-18"

nonisolated(unsafe) let transcribeTool: [String: Any] = [
    "name": "transcribe",
    "description":
        "Listens on the microphone until the speaker pauses, then returns what they said, "
        + "transcribed on this Mac.",
    "inputSchema": [
        "type": "object",
        "properties": [
            "max_seconds": [
                "type": "number", "description": "The most to record; 30 by default.",
            ],
            "silence_seconds": [
                "type": "number",
                "description": "How long a pause after speech ends the recording; 1.5 by default.",
            ],
            "locale": [
                "type": "string",
                "description": "The language spoken, e.g. en-US; the system's by default.",
            ],
        ],
    ],
    "outputSchema": [
        "type": "object",
        "properties": ["text": ["type": "string", "description": "What was said."]],
        "required": ["text"],
        "additionalProperties": false,
    ],
]

nonisolated(unsafe) let stopTool: [String: Any] = [
    "name": "stop",
    "description":
        "Ends the recording `transcribe` is making now; that call returns what was said.",
    "inputSchema": ["type": "object", "properties": [:]],
    "outputSchema": [
        "type": "object",
        "properties": [
            "stopped": [
                "type": "boolean", "description": "Whether a recording was being made.",
            ]
        ],
        "required": ["stopped"],
        "additionalProperties": false,
    ],
]

/// The recordings `transcribe` calls are making, by request id.
final class Recordings: @unchecked Sendable {
    private let lock = NSLock()
    private var gates: [String: Gate] = [:]
    private var cancelled: Set<String> = []

    func begin(_ id: String) -> Gate {
        let gate = Gate()
        lock.lock()
        defer { lock.unlock() }
        gates[id] = gate
        return gate
    }

    /// Forgets `id`'s recording; returns whether it was cancelled.
    func end(_ id: String) -> Bool {
        lock.lock()
        defer { lock.unlock() }
        gates[id] = nil
        return cancelled.remove(id) != nil
    }

    /// Finishes every recording; returns whether there were any.
    func finishAll() -> Bool {
        lock.lock()
        let all = Array(gates.values)
        lock.unlock()
        all.forEach { $0.finish() }
        return !all.isEmpty
    }

    /// Stops `id`'s recording, and marks it so it isn't answered.
    func cancel(_ id: String) {
        lock.lock()
        let gate = gates[id]
        if gate != nil { cancelled.insert(id) }
        lock.unlock()
        gate?.finish()
    }
}

let recordings = Recordings()
let output = NSLock()

func send(_ message: [String: Any]) {
    guard var data = try? JSONSerialization.data(withJSONObject: message) else { return }
    data.append(0x0A)
    output.lock()
    defer { output.unlock() }
    FileHandle.standardOutput.write(data)
}

func log(_ text: String) {
    FileHandle.standardError.write(Data("iv-voice: \(text)\n".utf8))
}

func listening(from arguments: [String: Any]) -> Listening {
    var options = Listening()
    if let max = arguments["max_seconds"] as? Double { options.maxSeconds = max }
    if let silence = arguments["silence_seconds"] as? Double { options.silenceSeconds = silence }
    if let locale = arguments["locale"] as? String { options.locale = Locale(identifier: locale) }
    return options
}

/// The string form of a JSON-RPC id, a number or a string.
func key(_ id: Any?) -> String? {
    switch id {
    case let id as String: "s:\(id)"
    case let id as NSNumber: "n:\(id.int64Value)"
    default: nil
    }
}

/// Answers one request, or nothing for a notification (or a cancelled call).
func handle(_ message: [String: Any]) async -> [String: Any]? {
    let method = message["method"] as? String ?? ""
    guard let id = message["id"] else {
        if method == "notifications/cancelled",
            let params = message["params"] as? [String: Any],
            let request = key(params["requestId"])
        {
            recordings.cancel(request)
        }
        return nil
    }
    let params = message["params"] as? [String: Any] ?? [:]
    func result(_ value: [String: Any]) -> [String: Any] {
        ["jsonrpc": "2.0", "id": id, "result": value]
    }
    switch method {
    case "initialize":
        return result([
            "protocolVersion": params["protocolVersion"] as? String ?? protocolVersion,
            "capabilities": ["tools": [:]],
            "serverInfo": ["name": "iv-voice", "version": "0.1.0"],
        ])
    case "ping":
        return result([:])
    case "tools/list":
        return result(["tools": [transcribeTool, stopTool]])
    case "tools/call" where params["name"] as? String == "stop":
        let stopped = recordings.finishAll()
        return result([
            "content": [["type": "text", "text": stopped ? "stopped" : "not recording"]],
            "structuredContent": ["stopped": stopped],
        ])
    case "tools/call" where params["name"] as? String == "transcribe":
        let arguments = params["arguments"] as? [String: Any] ?? [:]
        let request = key(id) ?? UUID().uuidString
        let gate = recordings.begin(request)
        do {
            let options = listening(from: arguments)
            let text: String
            if let file = ProcessInfo.processInfo.environment["IV_VOICE_FILE"] {
                // For testing without a microphone: "record" until finished or
                // `waitSeconds` pass, then transcribe a file instead.
                let until = Date().addingTimeInterval(options.waitSeconds)
                while !gate.finished && Date() < until {
                    try await Task.sleep(for: .milliseconds(50))
                }
                text = try await transcribeFile(file, locale: options.locale)
            } else {
                text = try await listen(options, gate: gate)
            }
            if recordings.end(request) {
                log("cancelled")
                return nil
            }
            return result([
                "content": [["type": "text", "text": text]],
                "structuredContent": ["text": text],
            ])
        } catch {
            if recordings.end(request) { return nil }
            return result([
                "content": [["type": "text", "text": "\(error)"]],
                "isError": true,
            ])
        }
    default:
        return [
            "jsonrpc": "2.0", "id": id,
            "error": ["code": -32601, "message": "`\(method)` isn't supported"],
        ]
    }
}

/// Reads requests until stdin closes, answering each as it finishes, so
/// `stop` and cancellations reach a recording in progress.
func serve() async {
    await Task.detached {
        while let line = readLine(strippingNewline: true) {
            guard
                !line.isEmpty,
                let data = line.data(using: .utf8),
                let message = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
            else { continue }
            nonisolated(unsafe) let request = message
            Task.detached {
                if let reply = await handle(request) {
                    send(reply)
                }
            }
        }
    }.value
}

// MARK: Main

let arguments = CommandLine.arguments.dropFirst()
do {
    switch arguments.first {
    case nil, "serve":
        await serve()
    case "listen":
        print(try await listen(Listening()))
    case "file" where arguments.count == 2:
        print(try await transcribeFile(arguments[arguments.startIndex + 1], locale: .current))
    default:
        log("usage: iv-voice [serve | listen | file <path>]")
        exit(2)
    }
} catch {
    log("\(error)")
    exit(1)
}
