import Foundation
import Observation

@MainActor @Observable
final class CoreModel {
    var greeting = "…"
    var pushTicks: [UInt32] = []
    var pullTicks: [UInt32] = []

    func start() async {
        do {
            greeting = try await fetchGreeting(name: "SwiftUI")
        } catch {
            greeting = "error: \(error)"
        }
        log("greeting: \(greeting)")
        async let push: Void = runPush()
        async let pull: Void = runPull()
        _ = await (push, pull)
        log("done push=\(pushTicks) pull=\(pullTicks)")
    }

    private func runPush() async {
        for await n in tickEvents(count: 10, intervalMs: 100) {
            pushTicks.append(n)
            log("push tick \(n)")
        }
    }

    private func runPull() async {
        let stream = TickStream(count: 10, intervalMs: 100)
        while let n = await stream.next() {
            pullTicks.append(n)
            log("pull tick \(n)")
        }
    }
}

/// Adapts the Rust push callback into an `AsyncStream`; cancelling the consumer cancels the Rust future.
func tickEvents(count: UInt32, intervalMs: UInt64) -> AsyncStream<UInt32> {
    AsyncStream { continuation in
        let task = Task {
            await streamTicks(count: count, intervalMs: intervalMs, listener: Listener(continuation))
        }
        continuation.onTermination = { _ in task.cancel() }
    }
}

private final class Listener: TickListener {
    let continuation: AsyncStream<UInt32>.Continuation
    init(_ continuation: AsyncStream<UInt32>.Continuation) { self.continuation = continuation }
    func onTick(n: UInt32) { continuation.yield(n) }
    func onDone() { continuation.finish() }
}

func log(_ message: String) {
    FileHandle.standardError.write(Data("[spike] \(message)\n".utf8))
}
