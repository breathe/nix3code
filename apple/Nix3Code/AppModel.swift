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
    private(set) var hosts: [HostView] = []
    private(set) var declaredHosts = DeclaredHostsView(managed: false, hosts: [], error: nil)
    private(set) var shell: ShellView?
    private(set) var thread: ThreadView?
    /// Active interactive PTY terminals keyed by terminal id.
    private(set) var terminals: [String: TerminalView] = [:]
    /// Another host is being added while the app is in use.
    var addingHost = false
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
            // NIX3CODE_APP_DATA points a dev or test run at a scratch directory.
            let dir = try env["NIX3CODE_APP_DATA"].map { URL(fileURLWithPath: $0) }
                ?? FileManager.default
                .url(for: .applicationSupportDirectory, in: .userDomainMask, appropriateFor: nil, create: true)
                .appendingPathComponent("nix3code", isDirectory: true)
            try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
            let signer = try EnclaveSigner(blob: dir.appendingPathComponent("device-key.blob"))
            let core = Core(stateDir: dir.appendingPathComponent("core").path, signer: signer)
            self.core = core
            start()
            declaredHosts = core.declaredHosts()
            hosts = core.hosts()
            if !hosts.isEmpty {
                phase = .ready
            }
            // Test runs enroll with fixture servers that approve by themselves.
            let known = Set(hosts.map(\.address))
            for server in (env["NIX3CODE_AUTO_ENROLL"] ?? "").split(separator: ",").map(String.init) where !known.contains(server) {
                if let label = env["NIX3CODE_FIXTURE_LABEL"] { enroll(server: server, label: label) }
            }
        } catch {
            core = nil
            self.error = "This Mac's Secure Enclave key is unavailable: \(error.localizedDescription)"
        }
    }

    /// Declared hosts from `~/.config/nix3code/client.json` that are not enrolled on this device yet.
    var unpairedDeclaredHosts: [DeclaredHost] {
        let enrolled = Set(hosts.map(\.address))
        return declaredHosts.hosts.filter { !enrolled.contains($0.address) }
    }

    var pendingLogins: [AccountView] {
        guard let shell else { return [] }
        return shell.accounts.filter { account in
            guard !account.signedIn, let host = host(account.hostId) else { return false }
            return host.connection.state == .online && host.catalog != nil
        }
    }

    func host(_ id: String) -> HostView? { hosts.first { $0.id == id } }

    private func start() {
        guard let core, let changes = core.changes() else { return }
        Task { [weak self] in
            while let change = await changes.next() {
                guard let self else { return }
                switch change {
                case .hosts:
                    self.hosts = core.hosts()
                    // NIX3CODE_FORGET: a test run forgets this host once it is online.
                    if let name = self.env["NIX3CODE_FORGET"], let host = self.hosts.first(where: { $0.name == name && $0.connection.state == .online }) {
                        self.forget(host: host.id)
                    }
                case .shell:
                    self.shell = core.shell()
                    if let id = self.selection { self.thread = core.thread(id: id) }
                    self.openRequested()
                case .thread(let id) where id == self.selection: self.thread = core.thread(id: id)
                case .thread: break
                case .terminal(let id):
                    if let view = core.terminal(terminalId: id) {
                        self.terminals[id] = view
                    } else {
                        self.terminals.removeValue(forKey: id)
                    }
                }
            }
        }
    }

    /// NIX3CODE_OPEN picks what a test run shows: a thread by title, or `+` for a new thread.
    private var opened = false
    private func openRequested() {
        guard !opened, let want = env["NIX3CODE_OPEN"], !want.isEmpty, let shell else { return }
        if want == "+" {
            opened = true
            composing = true
        } else if let row = shell.threads.first(where: { $0.title.hasPrefix(want) }) {
            opened = true
            selection = row.id
        }
    }

    /// The code to approve on the server, while an enrollment waits.
    struct Pairing {
        let server: String
        let device: String
        let code: String
    }
    private(set) var pairing: Pairing?

    func enroll(server: String, label: String) {
        guard let core else { return }
        Task {
            do {
                let pending = try await core.enroll(server: server, label: label)
                pairing = Pairing(server: server, device: label, code: pending.code())
                if phase != .ready { phase = .enrolling(code: pending.code()) }
                try await pending.wait()
                hosts = core.hosts()
                phase = .ready
                addingHost = false
            } catch {
                self.error = "\(error)"
                if phase != .ready { phase = .setup }
            }
            if pairing?.server == server { pairing = nil }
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

    func send(_ text: String, attachments: [AttachmentInput] = []) {
        guard let core, let id = selection else { return }
        Task {
            await run {
                if attachments.isEmpty {
                    _ = try await core.send(threadId: id, text: text)
                } else {
                    _ = try await core.sendWithAttachments(threadId: id, text: text, attachments: attachments)
                }
            }
        }
    }

    func steer(_ text: String, attachments: [AttachmentInput] = []) {
        guard let core, let id = selection else { return }
        Task {
            await run {
                if attachments.isEmpty {
                    _ = try await core.steer(threadId: id, text: text)
                } else {
                    _ = try await core.steerWithAttachments(threadId: id, text: text, attachments: attachments)
                }
            }
        }
    }

    func overrideGuardianDenial(_ itemId: String) {
        guard let core, let id = selection else { return }
        Task {
            await run { try await core.overrideGuardianDenial(threadId: id, itemId: itemId) }
            if selection == id { thread = core.thread(id: id) }
        }
    }

    func editQueued(_ messageId: String, text: String) {
        guard let core, let id = selection else { return }
        Task {
            await run { try await core.editQueued(threadId: id, messageId: messageId, text: text) }
            if selection == id { thread = core.thread(id: id) }
        }
    }

    func moveQueued(_ messageId: String, to index: UInt32) {
        guard let core, let id = selection else { return }
        Task {
            await run { try await core.moveQueued(threadId: id, messageId: messageId, index: index) }
            if selection == id { thread = core.thread(id: id) }
        }
    }

    func unqueue(_ messageId: String) {
        guard let core, let id = selection else { return }
        Task { await run { try await core.unqueue(threadId: id, messageId: messageId) } }
    }

    func setThreadMode(_ mode: String) {
        guard let core, let id = selection else { return }
        Task {
            await run { try await core.setThreadMode(threadId: id, permissionMode: mode) }
            if selection == id { thread = core.thread(id: id) }
        }
    }

    func interrupt() {
        guard let core, let id = selection else { return }
        Task { await run { try await core.interrupt(threadId: id) } }
    }

    func respond(_ requestId: String, allow: Bool) {
        guard let core, let id = selection else { return }
        Task { await run { try await core.respond(threadId: id, requestId: requestId, allow: allow) } }
    }

    func respondQuestions(_ requestId: String, answers: [String: String]) {
        guard let core, let id = selection else { return }
        Task { await run { try await core.respondQuestions(threadId: id, requestId: requestId, answers: answers) } }
    }

    func respondSecret(_ requestId: String, secret: String?) {
        guard let core, let id = selection else { return }
        Task { await run { try await core.respondSecret(threadId: id, requestId: requestId, secret: secret) } }
    }

    func searchFiles(host: String, path: String, query: String) async -> [String] {
        guard let core else { return [] }
        return (try? await core.searchFiles(hostId: host, path: path, query: query, limit: 15)) ?? []
    }

    func eligibleAccounts(host: String, path: String, extra: [String]) -> [AccountView] {
        guard shell != nil else { return [] }
        return core?.eligibleAccounts(host: host, path: path, extra: extra) ?? []
    }

    func startThread(_ new: NewThread) {
        guard let core else { return }
        Task {
            await run {
                let id = try await core.startThread(new: new)
                // The thread's row arrives with the shell; show it as soon as it is known.
                shell = core.shell()
                selection = id
            }
        }
    }

    func forget(host: String) {
        guard let core else { return }
        if thread?.info.hostId == host { selection = nil }
        core.forgetHost(hostId: host)
    }

    /// What a turn changed, file by file; `nil` when it could not be read (the error is shown).
    func turnDiff(thread: String, turn: String) async -> [FileDiffView]? {
        guard let core else { return nil }
        var files: [FileDiffView]?
        await run { files = try await core.turnDiff(threadId: thread, turnId: turn) }
        return files
    }

    func rollbackTurn(thread: String, turn: String, toBefore: Bool = true) {
        guard let core else { return }
        Task {
            await run { try await core.rollbackTurn(threadId: thread, turnId: turn, toBefore: toBefore) }
            if selection == thread { self.thread = core.thread(id: thread) }
        }
    }

    func renameThread(_ id: String, title: String) {
        guard let core else { return }
        Task {
            await run { try await core.renameThread(threadId: id, title: title) }
            shell = core.shell()
            if selection == id { thread = core.thread(id: id) }
        }
    }

    func pinThread(_ id: String, pinned: Bool) {
        guard let core else { return }
        Task {
            await run { try await core.pinThread(threadId: id, pinned: pinned) }
            shell = core.shell()
            if selection == id { thread = core.thread(id: id) }
        }
    }

    func archiveThread(_ id: String, archived: Bool) {
        guard let core else { return }
        Task {
            await run { try await core.archiveThread(threadId: id, archived: archived) }
            shell = core.shell()
            if selection == id { thread = core.thread(id: id) }
        }
    }

    func deleteThread(_ id: String) {
        guard let core else { return }
        Task {
            await run { try await core.deleteThread(threadId: id) }
            if selection == id { selection = nil }
            shell = core.shell()
        }
    }

    func listDir(host: String, _ path: String?) async -> DirListingView? {
        guard let core else { return nil }
        var listing: DirListingView?
        await run { listing = try await core.listDir(hostId: host, path: path) }
        return listing
    }

    func addAccount(host: String, provider: String, label: String) async -> String? {
        guard let core else { return nil }
        var id: String?
        await run { id = try await core.addAccount(hostId: host, provider: provider, label: label) }
        // The new login, and whether it is signed in, arrive with the shell.
        shell = core.shell()
        return id
    }

    func assign(host: String, account: String, domain: String?) {
        guard let core else { return }
        Task {
            await run { try await core.assignAccount(hostId: host, accountId: account, domainId: domain) }
            shell = core.shell()
        }
    }

    /// Add a domain (`domain: nil`) or replace one. False when the host refused; the alert says why.
    func setDomain(host: String, domain: String?, name: String, roots: [String], authorities: [AuthorityView]) async -> Bool {
        guard let core else { return false }
        var saved = false
        await run {
            _ = try await core.setDomain(hostId: host, domainId: domain, name: name, roots: roots, authorities: authorities)
            saved = true
        }
        shell = core.shell()
        return saved
    }

    /// Whether the host has each credential the domain's agents are given. Nil when it can't be asked.
    func checkDomain(host: String, domain: String) async -> DomainCheckView? {
        guard let core else { return nil }
        return try? await core.checkDomain(hostId: host, domainId: domain)
    }

    /// What went wrong, for a view that says so itself rather than through the app's alert.
    struct Failure: Error { let message: String }

    func startSignIn(host: String, account: String) async -> Result<LoginChallenge, Failure> {
        guard let core else { return .failure(Failure(message: "The app has no device key.")) }
        do { return .success(try await core.startSignIn(hostId: host, accountId: account)) } catch { return .failure(Failure(message: "\(error)")) }
    }

    func finishSignIn(host: String, account: String, code: String) async -> Result<Bool, Failure> {
        guard let core else { return .failure(Failure(message: "The app has no device key.")) }
        do {
            let signedIn = try await core.finishSignIn(hostId: host, accountId: account, code: code)
            shell = core.shell()
            return .success(signedIn)
        } catch { return .failure(Failure(message: "\(error)")) }
    }

    func listTerminals(host: String, threadId: String?) async -> [TerminalInfoView] {
        guard let core else { return [] }
        return (try? await core.listTerminals(hostId: host, threadId: threadId)) ?? []
    }

    func openTerminal(forThread threadId: String, cols: UInt16 = 80, rows: UInt16 = 24) async -> TerminalView? {
        guard let core else { return nil }
        var opened: TerminalView?
        await run {
            let view = try await core.openTerminalForThread(threadId: threadId, cols: cols, rows: rows)
            self.terminals[view.info.id] = view
            opened = view
        }
        return opened
    }

    func subscribeTerminal(host: String, terminalId: String) async -> TerminalView? {
        guard let core else { return nil }
        var view: TerminalView?
        await run {
            let v = try await core.subscribeTerminal(hostId: host, terminalId: terminalId)
            self.terminals[v.info.id] = v
            view = v
        }
        return view
    }

    func sendTerminalInput(_ terminalId: String, text: String) {
        guard let core, let data = text.data(using: .utf8) else { return }
        Task { await run { try await core.terminalInput(terminalId: terminalId, data: data) } }
    }

    func sendTerminalBytes(_ terminalId: String, bytes: [UInt8]) {
        guard let core else { return }
        Task { await run { try await core.terminalInput(terminalId: terminalId, data: Data(bytes)) } }
    }

    func resizeTerminal(_ terminalId: String, cols: UInt16, rows: UInt16) {
        guard let core else { return }
        Task { await run { try await core.terminalResize(terminalId: terminalId, cols: cols, rows: rows) } }
    }

    func closeTerminal(_ terminalId: String) {
        guard let core else { return }
        Task {
            await run { try await core.closeTerminal(terminalId: terminalId) }
            self.terminals.removeValue(forKey: terminalId)
        }
    }

    func evidenceOverview(host: String) async -> Result<EvidenceOverviewPanel, Failure> {
        guard let core else { return .failure(Failure(message: "The app has no device key.")) }
        do { return .success(try await core.evidenceOverview(hostId: host)) } catch { return .failure(Failure(message: "\(error)")) }
    }

    func evidenceChange(host: String, folder: String, target: String?) async -> Result<EvidenceSectionPanel, Failure> {
        guard let core else { return .failure(Failure(message: "The app has no device key.")) }
        do { return .success(try await core.evidenceChange(hostId: host, folder: folder, target: target)) } catch { return .failure(Failure(message: "\(error)")) }
    }

    func evidenceDetail(host: String, folder: String, target: String) async -> Result<EvidenceSectionPanel, Failure> {
        guard let core else { return .failure(Failure(message: "The app has no device key.")) }
        do { return .success(try await core.evidenceDetail(hostId: host, folder: folder, target: target)) } catch { return .failure(Failure(message: "\(error)")) }
    }

    private func run(_ action: () async throws -> Void) async {
        do { try await action() } catch { self.error = "\(error)" }
    }
}
