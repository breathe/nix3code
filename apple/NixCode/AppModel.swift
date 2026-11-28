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

    static let shared = AppModel()

    private(set) var phase: Phase = .setup
    private(set) var connection = ConnectionView(state: .offline, message: nil)
    private(set) var shell: ShellView?
    private(set) var thread: ThreadView?
    private(set) var catalog: CatalogView?
    var selection: String? {
        didSet {
            guard selection != oldValue else { return }
            if selection != nil { composing = false }
            open(selection, closing: oldValue)
        }
    }
    /// The detail pane shows a new thread being written.
    var composing = false {
        didSet { if composing { selection = nil } }
    }
    var error: String?

    private let core: Core?
    private let env = ProcessInfo.processInfo.environment

    init() {
        do {
            // NIX_CODE_APP_DATA points a dev or test run at a scratch directory.
            let dir = try env["NIX_CODE_APP_DATA"].map { URL(fileURLWithPath: $0) }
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
            } else if let server = env["NIX_CODE_AUTO_ENROLL"] {
                // Test runs enroll with a fixture server that approves by itself.
                enroll(server: server, label: "test")
            }
        } catch {
            core = nil
            self.error = "This Mac's Secure Enclave key is unavailable: \(error.localizedDescription)"
        }
    }

    var serverAddress: String? { core?.server() }

    /// The server's name: what it calls itself, or the address until it has said.
    var hostName: String {
        catalog?.host ?? serverAddress?.split(separator: ":").first.map(String.init) ?? "server"
    }

    private func start() {
        guard let core, let changes = core.changes() else { return }
        core.start()
        connection = core.connection()
        Task { [weak self] in
            while let change = await changes.next() {
                guard let self else { return }
                switch change {
                case .connection:
                    self.connection = core.connection()
                    if self.connection.state == .online { self.loadCatalog() }
                case .shell:
                    self.shell = core.shell()
                    self.openRequested()
                case .thread(let id) where id == self.selection: self.thread = core.thread(id: id)
                case .thread: break
                }
            }
        }
    }

    private func loadCatalog() {
        guard let core else { return }
        Task {
            await run { catalog = try await core.catalog() }
            // Names in the views come from the catalog.
            shell = core.shell()
            if let id = selection { thread = core.thread(id: id) }
        }
    }

    /// NIX_CODE_OPEN picks what a test run shows: a thread by title, or `+` for a new thread.
    private var opened = false
    private func openRequested() {
        guard !opened, let want = env["NIX_CODE_OPEN"], let shell else { return }
        if want == "+" {
            opened = true
            composing = true
        } else if let row = shell.threads.first(where: { $0.title.hasPrefix(want) }) {
            opened = true
            selection = row.id
        }
    }

    func enroll(server: String, label: String) {
        guard let core else { return }
        Task {
            do {
                let pending = try await core.enroll(server: server, label: label)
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

    func startThread(path: String, addDirs: [String], account: String, model: String, text: String) {
        guard let core else { return }
        Task {
            await run {
                selection = try await core.startThread(path: path, addDirs: addDirs, accountId: account, model: model, text: text)
            }
        }
    }

    func listDir(_ path: String?) async -> DirListingView? {
        guard let core else { return nil }
        var listing: DirListingView?
        await run { listing = try await core.listDir(path: path) }
        return listing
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
