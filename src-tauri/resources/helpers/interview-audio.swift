import AppKit
import AVFoundation
import CoreMedia
import ScreenCaptureKit
import Speech

private struct Configuration: Decodable {
    let sessionId: String
    let runId: String
    let source: String
    let locale: String
    let localOnly: Bool
    let microphoneRole: String
    let pauseMs: UInt32
    let diagnostic: Bool

    private enum CodingKeys: String, CodingKey {
        case sessionId, runId, source, locale, localOnly, microphoneRole, pauseMs, diagnostic
    }

    init(from decoder: Decoder) throws {
        let values = try decoder.container(keyedBy: CodingKeys.self)
        sessionId = try values.decode(String.self, forKey: .sessionId)
        runId = try values.decode(String.self, forKey: .runId)
        source = try values.decode(String.self, forKey: .source)
        locale = try values.decode(String.self, forKey: .locale)
        localOnly = try values.decode(Bool.self, forKey: .localOnly)
        microphoneRole = try values.decode(String.self, forKey: .microphoneRole)
        pauseMs = try values.decodeIfPresent(UInt32.self, forKey: .pauseMs) ?? 1_000
        diagnostic = try values.decodeIfPresent(Bool.self, forKey: .diagnostic) ?? false
    }

    func validate() throws {
        guard !sessionId.isEmpty, sessionId.count <= 256,
              !runId.isEmpty, runId.count <= 128,
              ["microphone", "system", "both"].contains(source),
              ["interviewer", "candidate"].contains(microphoneRole),
              !locale.isEmpty, locale.count <= 32,
              (300...15_000).contains(pauseMs) else {
            throw CaptureError.message("Invalid interview audio configuration.")
        }
    }
}

private enum CaptureError: Error, LocalizedError {
    case message(String)
    var errorDescription: String? {
        switch self { case .message(let value): return value }
    }
}

private struct AudioEvent: Encodable {
    let sessionId: String
    let runId: String
    let kind: String
    let source: String
    let role: String
    let segmentId: String?
    let text: String
    let message: String?
    let level: Double?
}

// stdout is a protocol, never a diagnostic or an audio recording.
private final class EventWriter {
    let configuration: Configuration
    private let lock = NSLock()
    init(_ configuration: Configuration) { self.configuration = configuration }

    func send(_ kind: String, source: String, text: String = "", segmentId: String? = nil, message: String? = nil, level: Double? = nil) {
        let event = AudioEvent(sessionId: configuration.sessionId, runId: configuration.runId,
            kind: kind, source: source,
            role: source == "microphone" ? configuration.microphoneRole : "interviewer",
            segmentId: segmentId, text: String(text.prefix(16384)), message: message,
            level: level.map { $0.isFinite ? min(1, max(0, $0)) : 0 })
        guard let data = try? JSONEncoder().encode(event) else { return }
        lock.lock()
        defer { lock.unlock() }
        FileHandle.standardOutput.write(data)
        FileHandle.standardOutput.write(Data([10]))
    }
}

// A recognition task emits cumulative hypotheses. Only one final is published for
// each task, including silence/time-limit rotation and cancellation.
private struct TranscriptSegment {
    private(set) var latest = ""
    private var finalized = false
    mutating func partial(_ text: String) -> String? {
        let value = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !finalized, !value.isEmpty, value != latest else { return nil }
        latest = value
        return value
    }
    mutating func finish(_ text: String) -> String? {
        guard !finalized else { return nil }
        finalized = true
        // A final result may be empty even if a provisional hypothesis existed.
        latest = text.trimmingCharacters(in: .whitespacesAndNewlines)
        return latest.isEmpty ? nil : latest
    }
}

private func copyPCM(_ input: AVAudioPCMBuffer) -> AVAudioPCMBuffer? {
    copyPCMRange(input, offset: 0, count: input.frameLength)
}

private func copyPCMRange(_ input: AVAudioPCMBuffer, offset: AVAudioFrameCount, count: AVAudioFrameCount) -> AVAudioPCMBuffer? {
    guard count > 0, offset <= input.frameLength, count <= input.frameLength - offset,
          let copy = AVAudioPCMBuffer(pcmFormat: input.format, frameCapacity: count) else { return nil }
    copy.frameLength = count
    let source = UnsafeMutableAudioBufferListPointer(input.mutableAudioBufferList)
    let destination = UnsafeMutableAudioBufferListPointer(copy.mutableAudioBufferList)
    guard source.count == destination.count else { return nil }
    let bytesPerFrame = Int(input.format.streamDescription.pointee.mBytesPerFrame)
    let byteOffset = Int(offset) * bytesPerFrame
    let byteCount = Int(count) * bytesPerFrame
    for index in 0..<source.count {
        guard let from = source[index].mData, let to = destination[index].mData,
              byteOffset + byteCount <= Int(source[index].mDataByteSize),
              byteCount <= Int(destination[index].mDataByteSize) else { return nil }
        memcpy(to, from.advanced(by: byteOffset), byteCount)
        destination[index].mDataByteSize = UInt32(byteCount)
    }
    return copy
}

private func convertPCM(_ input: AVAudioPCMBuffer, using converter: AVAudioConverter, to format: AVAudioFormat) throws -> AVAudioPCMBuffer {
    let capacity = AVAudioFrameCount(ceil(Double(input.frameLength) * format.sampleRate / input.format.sampleRate)) + 32
    guard let output = AVAudioPCMBuffer(pcmFormat: format, frameCapacity: capacity) else {
        throw CaptureError.message("Unable to allocate a speech audio buffer.")
    }
    var offset: AVAudioFrameCount = 0
    var slices: [AVAudioPCMBuffer] = []
    var copyFailed = false
    var error: NSError?
    let status = converter.convert(to: output, error: &error) { requested, status in
        guard offset < input.frameLength else { status.pointee = .noDataNow; return nil }
        // AVAudioConverter can request fewer frames than a capture buffer holds
        // (for example 4096 of 4800). Returning the whole buffer loses its tail.
        let count = min(AVAudioFrameCount(requested), input.frameLength - offset)
        guard let slice = copyPCMRange(input, offset: offset, count: count) else {
            copyFailed = true
            status.pointee = .noDataNow
            return nil
        }
        offset += count
        slices.append(slice)
        status.pointee = .haveData
        return slice
    }
    guard status != .error, error == nil, !copyFailed, offset == input.frameLength else {
        throw CaptureError.message("Audio conversion failed: \(error?.localizedDescription ?? "incomplete PCM input")")
    }
    return output
}

// Keep task identity alive while endAudio/finish delivers the final revision.
// This state also bounds every retry, including Apple's no-speech error 1110.
private struct RecognitionLifecycle {
    enum Phase { case idle, listening, finishing }
    private(set) var phase = Phase.idle
    private(set) var generation = 0
    private(set) var taskStarted: TimeInterval = 0
    private(set) var finishDeadline: TimeInterval = 0
    private(set) var nextStart: TimeInterval = 0
    private(set) var failures = 0

    func canBegin(at now: TimeInterval, hasVoice: Bool) -> Bool {
        phase == .idle && now >= nextStart && hasVoice && failures < 3
    }

    mutating func begin(at now: TimeInterval) -> Int {
        generation += 1
        phase = .listening
        taskStarted = now
        return generation
    }

    func accepts(_ candidate: Int) -> Bool { phase != .idle && generation == candidate }

    mutating func requestFinish(at now: TimeInterval) -> Bool {
        guard phase == .listening else { return false }
        phase = .finishing
        finishDeadline = now + 2.5
        return true
    }

    mutating func complete(at now: TimeInterval, recognized: Bool) {
        phase = .idle
        nextStart = now + 0.1
        if recognized { failures = 0 }
    }

    mutating func fail(at now: TimeInterval) -> Bool {
        phase = .idle
        failures += 1
        nextStart = now + min(2.0, 0.25 * pow(2.0, Double(failures - 1)))
        return failures >= 3
    }
}

private func displayLevel(_ rms: Double) -> Double {
    guard rms.isFinite, rms > 0 else { return 0 }
    // Display only: -60...0 dBFS -> 0...1. The PCM fed to Speech is unchanged.
    return min(1, max(0, (20 * log10(max(rms, 0.000001)) + 60) / 60))
}

private final class ChannelTranscriber: @unchecked Sendable {
    private let source: String
    private let writer: EventWriter
    private let recognizer: SFSpeechRecognizer
    private let localOnly: Bool
    private let failure: () -> Void
    private let queue: DispatchQueue
    private let format = AVAudioFormat(commonFormat: .pcmFormatFloat32, sampleRate: 16000, channels: 1, interleaved: false)!
    private let silenceSeconds: TimeInterval
    private var converter: AVAudioConverter?
    private var inputFormat: AVAudioFormat?
    private var request: SFSpeechAudioBufferRecognitionRequest?
    private var task: SFSpeechRecognitionTask?
    private var timer: DispatchSourceTimer?
    private var lifecycle = RecognitionLifecycle()
    private var segment = TranscriptSegment()
    private var segmentId: String?
    private var acceptingAudio = false
    private var stopping = false
    private var stopped = false
    private var stopWaiters: [CheckedContinuation<Void, Never>] = []
    private var lastVoice: TimeInterval = 0
    private var lastText: TimeInterval = 0
    private var lastPCM: TimeInterval = 0
    private var lastRMS: Double = 0
    private var lastLevel: TimeInterval = 0
    private var voicedFrames = 0
    private var pending: [(pcm: AVAudioPCMBuffer, voiced: Bool)] = []
    private var pendingFrames = 0
    // Keep pre-roll and a bounded handoff while the prior request finalizes.
    private let maxPendingFrames = 3 * 16_000
    private let minVoicedFrames = 800
    private let voiceFloor = 0.001

    init(source: String, writer: EventWriter, failure: @escaping () -> Void) throws {
        self.source = source
        self.writer = writer
        self.localOnly = writer.configuration.localOnly
        self.failure = failure
        self.queue = DispatchQueue(label: "com.careeros.interview.speech.\(source)")
        self.silenceSeconds = Double(writer.configuration.pauseMs) / 1000.0
        guard let recognizer = SFSpeechRecognizer(locale: Locale(identifier: writer.configuration.locale)) else {
            throw CaptureError.message("Speech recognition does not support locale \(writer.configuration.locale).")
        }
        guard !localOnly || recognizer.supportsOnDeviceRecognition else {
            throw CaptureError.message("On-device speech recognition is unavailable for \(writer.configuration.locale). Install a supported speech language or explicitly turn off on-device-only mode.")
        }
        guard recognizer.isAvailable else {
            throw CaptureError.message("Apple speech recognition is currently unavailable for \(writer.configuration.locale).")
        }
        self.recognizer = recognizer
    }

    func start() {
        queue.sync {
            acceptingAudio = true
            let timer = DispatchSource.makeTimerSource(queue: queue)
            timer.schedule(deadline: .now() + 0.1, repeating: 0.1)
            timer.setEventHandler { [weak self] in self?.tick() }
            self.timer = timer
            timer.resume()
        }
    }

    func append(_ buffer: AVAudioPCMBuffer) {
        // AVAudioEngine reuses tap memory immediately after the callback.
        guard let owned = copyPCM(buffer) else { return }
        queue.async { [weak self] in self?.process(owned) }
    }

    private func process(_ buffer: AVAudioPCMBuffer) {
        guard acceptingAudio, !stopped else { return }
        if inputFormat != buffer.format {
            inputFormat = buffer.format
            converter = AVAudioConverter(from: buffer.format, to: format)
        }
        guard let converter else { failCapture("The audio input format cannot be converted for speech recognition."); return }
        let converted: AVAudioPCMBuffer
        do { converted = try convertPCM(buffer, using: converter, to: format) }
        catch {
            failCapture(error.localizedDescription)
            return
        }
        guard converted.frameLength > 0, let samples = converted.floatChannelData?[0] else { return }
        var energy: Double = 0
        for index in 0..<Int(converted.frameLength) {
            let sample = Double(samples[index])
            guard sample.isFinite else { failCapture("The audio source produced invalid PCM samples."); return }
            energy += sample * sample
        }
        let rms = sqrt(energy / Double(converted.frameLength))
        let now = ProcessInfo.processInfo.systemUptime
        lastPCM = now
        lastRMS = rms
        let voiced = rms >= voiceFloor
        if voiced { lastVoice = now }
        if lifecycle.phase == .listening, let request {
            if voiced { voicedFrames += Int(converted.frameLength) }
            request.append(converted)
        } else {
            pending.append((converted, voiced))
            pendingFrames += Int(converted.frameLength)
            let limit = lifecycle.phase == .finishing || now - lastVoice < 3 ? maxPendingFrames : 6_400
            while pendingFrames > limit, !pending.isEmpty {
                pendingFrames -= Int(pending.removeFirst().pcm.frameLength)
            }
            beginIfReady(at: now)
        }
        emitLevel(at: now)
    }

    private func beginIfReady(at now: TimeInterval) {
        let bufferedVoice = pending.reduce(0) { $0 + ($1.voiced ? Int($1.pcm.frameLength) : 0) }
        guard (acceptingAudio || stopping), !stopped,
              lifecycle.canBegin(at: now, hasVoice: bufferedVoice >= minVoicedFrames) else { return }
        let taskGeneration = lifecycle.begin(at: now)
        segmentId = UUID().uuidString
        segment = TranscriptSegment()
        voicedFrames = bufferedVoice
        lastText = now
        let request = SFSpeechAudioBufferRecognitionRequest()
        request.shouldReportPartialResults = true
        request.requiresOnDeviceRecognition = localOnly
        request.taskHint = .dictation
        if #available(macOS 13.0, *) { request.addsPunctuation = true }
        self.request = request
        task = recognizer.recognitionTask(with: request) { [weak self] result, error in
            guard let self else { return }
            self.queue.async {
                guard self.lifecycle.accepts(taskGeneration), !self.stopped else { return }
                let now = ProcessInfo.processInfo.systemUptime
                if let result {
                    let text = result.bestTranscription.formattedString
                    if let partial = self.segment.partial(text) {
                        self.lastText = now
                        self.writer.send("partial", source: self.source, text: partial, segmentId: self.segmentId)
                    }
                    if result.isFinal {
                        // Only the recognizer's final result is durable. A pause,
                        // stop, timeout or error must never promote a hypothesis.
                        let final = self.voicedFrames >= self.minVoicedFrames ? self.segment.finish(text) : nil
                        if let final { self.writer.send("final", source: self.source, text: final, segmentId: self.segmentId) }
                        self.request = nil
                        self.task = nil
                        self.lifecycle.complete(at: now, recognized: final != nil)
                        if self.stopping { self.drainOrStop(at: now) }
                        else { self.beginIfReady(at: now) }
                        return
                    }
                }
                if let error { self.recognitionFailed(error.localizedDescription, at: now) }
            }
        }
        for chunk in pending { request.append(chunk.pcm) }
        pending.removeAll(keepingCapacity: true)
        pendingFrames = 0
        if stopping { requestFinal(at: now) }
    }

    private func emitLevel(at now: TimeInterval) {
        guard writer.configuration.diagnostic, now - lastLevel >= 0.2 else { return }
        lastLevel = now
        writer.send("level", source: source, level: displayLevel(now - lastPCM <= 0.5 ? lastRMS : 0))
    }

    private func tick() {
        guard !stopped else { return }
        let now = ProcessInfo.processInfo.systemUptime
        switch lifecycle.phase {
        case .idle:
            if stopping { drainOrStop(at: now) } else { beginIfReady(at: now) }
        case .listening:
            if now - lifecycle.taskStarted >= 50 || (voicedFrames >= minVoicedFrames && now - lastVoice >= silenceSeconds && now - lastText >= min(0.7, silenceSeconds * 0.75)) {
                requestFinal(at: now)
            }
        case .finishing:
            if now >= lifecycle.finishDeadline {
                recognitionFailed("Speech recognition did not finalize before the timeout; the provisional text was not saved.", at: now)
            }
        }
    }

    private func requestFinal(at now: TimeInterval) {
        guard lifecycle.requestFinish(at: now) else { return }
        request?.endAudio()
        task?.finish()
    }

    private func recognitionFailed(_ message: String, at now: TimeInterval) {
        request?.endAudio()
        task?.cancel()
        request = nil
        task = nil
        let fatal = lifecycle.fail(at: now)
        if stopping { finishStop(); return }
        if fatal {
            failCapture("Speech recognition failed repeatedly: \(message)")
        } else {
            // Keep capture status truthful while the recognizer backs off.
            writer.send("status", source: source, text: "started", message: "Speech recognition is retrying after an interruption. \(message)")
        }
    }

    private func failCapture(_ message: String) {
        writer.send("error", source: source, message: message)
        acceptingAudio = false
        stopping = true
        request?.endAudio()
        task?.cancel()
        request = nil
        task = nil
        finishStop()
        failure()
    }

    func stop() async {
        await withCheckedContinuation { continuation in
            queue.async {
                guard !self.stopped else { continuation.resume(); return }
                self.stopWaiters.append(continuation)
                self.acceptingAudio = false
                self.stopping = true
                if self.lifecycle.phase == .idle { self.drainOrStop(at: ProcessInfo.processInfo.systemUptime) }
                else { self.requestFinal(at: ProcessInfo.processInfo.systemUptime) }
            }
        }
    }

    private func drainOrStop(at now: TimeInterval) {
        let bufferedVoice = pending.reduce(0) { $0 + ($1.voiced ? Int($1.pcm.frameLength) : 0) }
        if bufferedVoice >= minVoicedFrames && lifecycle.failures < 3 {
            beginIfReady(at: now)
        } else {
            finishStop()
        }
    }

    private func finishStop() {
        guard !stopped else { return }
        stopped = true
        acceptingAudio = false
        timer?.cancel()
        timer = nil
        converter = nil
        pending.removeAll()
        pendingFrames = 0
        for waiter in stopWaiters { waiter.resume() }
        stopWaiters.removeAll()
    }
}

@available(macOS 13.0, *)
private final class InterviewAudioController: NSObject, SCStreamOutput, SCStreamDelegate, @unchecked Sendable {
    private let writer: EventWriter
    private var microphone: ChannelTranscriber?
    private var system: ChannelTranscriber?
    private var engine: AVAudioEngine?
    private var stream: SCStream?
    private var stopped = false
    private var completion: CheckedContinuation<Void, Never>?
    private let systemQueue = DispatchQueue(label: "com.careeros.interview.system-audio")

    init(_ writer: EventWriter) { self.writer = writer }

    @MainActor func start() async throws {
        try checkNotStopped()
        let config = writer.configuration
        let authorization = await withCheckedContinuation { continuation in
            SFSpeechRecognizer.requestAuthorization { continuation.resume(returning: $0) }
        }
        guard authorization == .authorized else {
            throw CaptureError.message("Speech recognition permission was denied. Enable CareerOS in System Settings → Privacy & Security → Speech Recognition.")
        }
        try checkNotStopped()
        let failure: () -> Void = { [weak self] in Task { @MainActor in await self?.stop() } }
        if config.source != "system" {
            guard await AVCaptureDevice.requestAccess(for: .audio) else {
                throw CaptureError.message("Microphone permission was denied. Enable CareerOS in System Settings → Privacy & Security → Microphone.")
            }
            try checkNotStopped()
            microphone = try ChannelTranscriber(source: "microphone", writer: writer, failure: failure)
        }
        if config.source != "microphone" {
            guard CGPreflightScreenCaptureAccess() || CGRequestScreenCaptureAccess() else {
                throw CaptureError.message("System audio needs Screen & System Audio Recording permission. Enable CareerOS in System Settings, then restart assistance.")
            }
            try checkNotStopped()
            system = try ChannelTranscriber(source: "system", writer: writer, failure: failure)
        }
        microphone?.start()
        system?.start()
        do {
            if let microphone {
                let engine = AVAudioEngine()
                self.engine = engine
                let input = engine.inputNode
                let format = input.outputFormat(forBus: 0)
                guard format.sampleRate > 0, format.channelCount > 0 else {
                    throw CaptureError.message("No usable microphone input is available.")
                }
                input.installTap(onBus: 0, bufferSize: 2048, format: format) { buffer, _ in microphone.append(buffer) }
                engine.prepare()
                try engine.start()
            }
            if system != nil {
                let content = try await SCShareableContent.excludingDesktopWindows(false, onScreenWindowsOnly: true)
                try checkNotStopped()
                guard let display = content.displays.first else { throw CaptureError.message("No display is available for system audio capture.") }
                let excluded = content.applications.filter { $0.bundleIdentifier == "com.careeros.desktop" || $0.processID == getpid() }
                let filter = SCContentFilter(display: display, excludingApplications: excluded, exceptingWindows: [])
                let configuration = SCStreamConfiguration()
                configuration.width = 2
                configuration.height = 2
                configuration.minimumFrameInterval = CMTime(value: 1, timescale: 2)
                configuration.queueDepth = 3
                configuration.showsCursor = false
                configuration.capturesAudio = true
                configuration.excludesCurrentProcessAudio = true
                configuration.sampleRate = 16000
                configuration.channelCount = 1
                let stream = SCStream(filter: filter, configuration: configuration, delegate: self)
                self.stream = stream
                // Register only an audio output; no screen/video frames are retained.
                try stream.addStreamOutput(self, type: .audio, sampleHandlerQueue: systemQueue)
                try await stream.startCapture()
                if stopped {
                    try? await stream.stopCapture()
                    throw CaptureError.message("Interview audio startup cancelled.")
                }
            }
            writer.send("status", source: config.source == "system" ? "system" : "microphone", text: "started",
                message: config.localOnly ? "On-device interview transcription started." : "Interview transcription started. Apple may process speech online.")
        } catch {
            await stop()
            throw error
        }
    }

    @MainActor private func checkNotStopped() throws {
        if stopped { throw CaptureError.message("Interview audio startup cancelled.") }
    }

    func stream(_ stream: SCStream, didOutputSampleBuffer sampleBuffer: CMSampleBuffer, of type: SCStreamOutputType) {
        guard type == .audio, sampleBuffer.isValid,
              let description = sampleBuffer.formatDescription,
              let streamDescription = CMAudioFormatDescriptionGetStreamBasicDescription(description),
              let format = AVAudioFormat(streamDescription: streamDescription) else { return }
        let frames = CMSampleBufferGetNumSamples(sampleBuffer)
        guard frames > 0, let buffer = AVAudioPCMBuffer(pcmFormat: format, frameCapacity: AVAudioFrameCount(frames)) else { return }
        buffer.frameLength = AVAudioFrameCount(frames)
        guard CMSampleBufferCopyPCMDataIntoAudioBufferList(sampleBuffer, at: 0, frameCount: Int32(frames), into: buffer.mutableAudioBufferList) == noErr else { return }
        system?.append(buffer)
    }

    func stream(_ stream: SCStream, didStopWithError error: Error) {
        writer.send("error", source: "system", message: "System audio capture stopped: \(error.localizedDescription)")
        Task { @MainActor in await stop() }
    }

    @MainActor func waitForStop() async {
        guard !stopped else { return }
        await withCheckedContinuation { completion = $0 }
    }

    @MainActor func stop() async {
        guard !stopped else { return }
        stopped = true
        if let engine {
            engine.inputNode.removeTap(onBus: 0)
            engine.stop()
            self.engine = nil
        }
        let activeStream = stream
        stream = nil
        if let activeStream { try? await activeStream.stopCapture() }
        systemQueue.sync { }
        let channels = [microphone, system].compactMap { $0 }
        await withTaskGroup(of: Void.self) { group in
            for channel in channels { group.addTask { await channel.stop() } }
        }
        microphone = nil
        system = nil
        writer.send("status", source: writer.configuration.source == "system" ? "system" : "microphone", text: "stopped", message: "Interview audio capture stopped.")
        completion?.resume()
        completion = nil
    }
}

@main private struct InterviewAudioMain {
    @MainActor static func main() async {
        if CommandLine.arguments.contains("--self-test") {
            var segment = TranscriptSegment()
            precondition(segment.partial(" hello ") == "hello")
            precondition(segment.partial("hello") == nil)
            precondition(segment.partial("hello there") == "hello there")
            precondition(segment.finish("hello there, corrected") == "hello there, corrected")
            precondition(segment.finish("duplicate") == nil)
            precondition(segment.partial("after final") == nil)
            var emptyFinal = TranscriptSegment()
            _ = emptyFinal.partial("unstable hypothesis")
            precondition(emptyFinal.finish("") == nil)
            var lifecycle = RecognitionLifecycle()
            precondition(!lifecycle.canBegin(at: 1, hasVoice: false))
            let generation = lifecycle.begin(at: 1)
            precondition(lifecycle.requestFinish(at: 2))
            precondition(lifecycle.accepts(generation))
            precondition(!lifecycle.canBegin(at: 3, hasVoice: true))
            precondition(!lifecycle.requestFinish(at: 3))
            precondition(lifecycle.finishDeadline == 4.5)
            lifecycle.complete(at: 3, recognized: true)
            precondition(!lifecycle.accepts(generation))
            precondition(lifecycle.canBegin(at: 3.2, hasVoice: true))
            _ = lifecycle.begin(at: 4)
            precondition(!lifecycle.fail(at: 4.01))
            precondition(!lifecycle.canBegin(at: 4.02, hasVoice: true))
            precondition(lifecycle.canBegin(at: 4.3, hasVoice: true))
            _ = lifecycle.begin(at: 4.3)
            precondition(!lifecycle.fail(at: 4.31))
            _ = lifecycle.begin(at: 5)
            precondition(lifecycle.fail(at: 5.01))
            precondition(!lifecycle.canBegin(at: 20, hasVoice: true))
            precondition(displayLevel(0) == 0 && displayLevel(.nan) == 0)
            precondition(abs(displayLevel(0.01) - 1.0 / 3.0) < 0.00001)
            precondition(displayLevel(1) == 1 && displayLevel(2) == 1)
            let inputFormat = AVAudioFormat(commonFormat: .pcmFormatFloat32, sampleRate: 48000, channels: 1, interleaved: false)!
            let outputFormat = AVAudioFormat(commonFormat: .pcmFormatFloat32, sampleRate: 16000, channels: 1, interleaved: false)!
            let input = AVAudioPCMBuffer(pcmFormat: inputFormat, frameCapacity: 4800)!
            input.frameLength = 4800
            for index in 0..<4800 { input.floatChannelData![0][index] = 0.25 * sin(2 * Float.pi * 440 * Float(index) / 48000) }
            let converter = AVAudioConverter(from: inputFormat, to: outputFormat)!
            let output = try! convertPCM(input, using: converter, to: outputFormat)
            precondition((1580...1600).contains(Int(output.frameLength)))
            let energy = (0..<Int(output.frameLength)).reduce(0.0) { $0 + pow(Double(output.floatChannelData![0][$1]), 2) }
            precondition((0.17...0.18).contains(sqrt(energy / Double(output.frameLength))))
            let defaults = "{\"sessionId\":\"self-test\",\"runId\":\"self-test\",\"source\":\"system\",\"locale\":\"en-US\",\"localOnly\":true,\"microphoneRole\":\"candidate\"}"
            let configuration = try! JSONDecoder().decode(Configuration.self, from: Data(defaults.utf8))
            precondition(!configuration.diagnostic && configuration.pauseMs == 1000)
            print("{\"selfTest\":\"passed\",\"audioCapture\":false,\"permissionsRequested\":false}")
            return
        }
        if CommandLine.arguments.contains("--status") {
            let status: [String: Any] = ["supported": ProcessInfo.processInfo.isOperatingSystemAtLeast(OperatingSystemVersion(majorVersion: 13, minorVersion: 0, patchVersion: 0)), "speechAuthorization": SFSpeechRecognizer.authorizationStatus().rawValue, "audioCapture": false, "permissionsRequested": false]
            if let data = try? JSONSerialization.data(withJSONObject: status), let text = String(data: data, encoding: .utf8) { print(text) }
            return
        }
        guard #available(macOS 13.0, *), let line = readLine(), line.utf8.count < 16384,
              let data = line.data(using: .utf8), let config = try? JSONDecoder().decode(Configuration.self, from: data) else {
            fputs("Interview audio requires macOS 13 or newer and a valid configuration.\n", stderr)
            exit(2)
        }
        let writer = EventWriter(config)
        let controller = InterviewAudioController(writer)
        // EOF is also stop: parent crashes cannot leave a capture helper running.
        DispatchQueue.global(qos: .utility).async {
            while let command = readLine() {
                if command.trimmingCharacters(in: .whitespacesAndNewlines) == "stop" { break }
            }
            Task { @MainActor in await controller.stop() }
        }
        signal(SIGTERM, SIG_IGN)
        signal(SIGINT, SIG_IGN)
        let signals = [SIGTERM, SIGINT].map { number -> DispatchSourceSignal in
            let source = DispatchSource.makeSignalSource(signal: number, queue: .main)
            source.setEventHandler { Task { @MainActor in await controller.stop() } }
            source.resume()
            return source
        }
        do {
            try config.validate()
            try await controller.start()
            await controller.waitForStop()
        } catch {
            writer.send("error", source: config.source == "system" ? "system" : "microphone", message: error.localizedDescription)
            await controller.stop()
            signals.forEach { $0.cancel() }
            exit(1)
        }
        signals.forEach { $0.cancel() }
    }
}
