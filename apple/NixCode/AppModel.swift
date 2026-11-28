import Foundation
import Observation

/// The app's state, as the Rust core reports it. No logic lives here: it re-reads a view when
/// the core says it changed, and forwards the user's actions.
@MainActor
@Observable
final class AppModel {
    enum Phase: Equatable {
        case setup
        case enrolling(code: String)
        case ready
    }

    private(set) var phase: Phase = .setup
    private(set) var connection = ConnectionView(state: .offline, message: nil)
    private(set) var shell: ShellView?
    private(set) var thread: ThreadView?
    var selection: String? {
        didSet { if selection != oldValue { open(selection, closing: oldValue) } }
    }
    var error: String?

    private let core: Core?

    init() {
        do {
            // NIX_CODE_APP_DATA points a dev or test run at a scratch directory.
            let dir = try ProcessInfo.processInfo.environment["NIX_CODE_APP_DATA"].map { URL(fileURLWithPath: $0) }
                ?? FileManager.default
                .url(for: .applicationSupportDirectory, in: .userDomainMask, appropriateFor: nil, create: true)
                .appendingPathComponent("nix-code", isDirectory: true)
            try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
            let signer = try EnclaveSigner(blob: dir.appendingPathComponent("device-key.blob"))
            let core = Core(stateDir: dir.appendingPathComponent("core").path, signer: signer)
            self.core = core
            if core.enrolled() {
                phase = .ready
                start()
            }
        } catch {
            core = nil
            self.error = "This Mac's Secure Enclave key is unavailable: \(error.localizedDescription)"
        }
    }

    var serverAddress: String? { core?.server() }

    private func start() {
        guard let core, let changes = core.changes() else { return }
        core.start()
        connection = core.connection()
        Task { [weak self] in
            while let change = await changes.next() {
                guard let self else { return }
                switch change {
                case .connection: self.connection = core.connection()
                case .shell: self.shell = core.shell()
                case .thread(let id) where id == self.selection: self.thread = core.thread(id: id)
                case .thread: break
                }
            }
        }
    }

    func enrol(server: String, label: String) {
        guard let core else { return }
        Task {
            do {
                let pending = try await core.enrol(server: server, label: label)
                phase = .enrolling(code: pending.code())
                try await pending.wait()
                phase = .ready
                start()
            } catch {
                self.error = "\(error)"
                phase = .setup
            }
        }
    }

    private func open(_ id: String?, closing old: String?) {
        guard let core else { return }
        thread = id.flatMap { core.thread(id: $0) }
        Task {
            if let old { await core.closeThread(id: old) }
            guard let id else { return }
            await run { try await core.openThread(id: id) }
            if selection == id { thread = core.thread(id: id) }
        }
    }

    func send(_ text: String) {
        guard let core, let id = selection else { return }
        Task { await run { _ = try await core.send(threadId: id, text: text) } }
    }

    func interrupt() {
        guard let core, let id = selection else { return }
        Task { await run { try await core.interrupt(threadId: id) } }
    }

    func respond(_ requestId: String, allow: Bool) {
        guard let core, let id = selection else { return }
        Task { await run { try await core.respond(threadId: id, requestId: requestId, allow: allow) } }
    }

    func createThread(project: String, account: String, title: String, model: String) {
        guard let core else { return }
        Task {
            await run {
                let id = try await core.createThread(projectId: project, accountId: account, title: title, model: model)
                selection = id
            }
        }
    }

    func addProject(path: String, name: String) async -> String? {
        guard let core else { return nil }
        var id: String?
        await run { id = try await core.addProject(path: path, name: name) }
        return id
    }

    func addAccount(label: String, configDir: String?) async -> String? {
        guard let core else { return nil }
        var id: String?
        await run { id = try await core.addAccount(label: label, configDir: configDir) }
        return id
    }

    private func run(_ action: () async throws -> Void) async {
        do { try await action() } catch { self.error = "\(error)" }
    }
}
