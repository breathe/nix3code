import SwiftUI

/// A new thread: where it runs, who runs it, and the first message.
struct DraftView: View {
    @Environment(AppModel.self) private var model
    @State private var text = ""
    @AppStorage("draft.host") private var hostId = ""
    @AppStorage("draft.directory") private var directory = ""
    @AppStorage("draft.account") private var account = ""
    @AppStorage("draft.model") private var modelId = ""
    @State private var addDirs: [String] = []
    @AppStorage("draft.worktree") private var worktree = false
    @AppStorage("draft.mode") private var permissionMode = "default"
    @State private var picking: Picking?
    @State private var addingLogin = false
    @State private var signingIn = false

    private enum Picking: Identifiable {
        case directory, extra
        var id: Self { self }
    }

    var body: some View {
        VStack(spacing: 18) {
            Spacer()
            Text(provider.map { "What should \($0.name) work on?" } ?? "What should we work on?")
                .font(.title2).fontWeight(.medium)
            VStack(alignment: .leading, spacing: 10) {
                wherePart
                ComposerBox(text: $text, prompt: "Describe the task…", running: false, canSend: ready, send: send, stop: {}) {
                    loginMenu
                    modelMenu
                    PermissionModeMenu(mode: permissionMode, disabled: false) { permissionMode = $0 }
                }
                if let chosenAccount, !chosenAccount.signedIn {
                    Button("Sign in to \(chosenAccount.name) on \(hostName)") { signingIn = true }
                        .buttonStyle(.bordered)
                } else if let missing {
                    Text(missing).font(.caption).foregroundStyle(.secondary)
                }
            }
            .frame(maxWidth: 680)
            Spacer()
            Spacer()
        }
        .padding(16)
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .navigationTitle("New thread")
        .inlineTitle()
        .sheet(isPresented: $addingLogin) { AddLoginSheet(host: hostId, hostName: hostName) { account = $0 } }
        .sheet(isPresented: $signingIn) {
            if let chosenAccount {
                SignInView(
                    host: hostId,
                    account: chosenAccount.id,
                    name: chosenAccount.name,
                    providerName: provider?.name ?? "Claude"
                )
            }
        }
        .onAppear(perform: defaults)
        .onChange(of: model.shell) { defaults() }
        .onChange(of: model.hosts) { defaults() }
        .onChange(of: directory) { defaults(fillRecent: false) }
        .onChange(of: addDirs) { defaults() }
        .onChange(of: account) { defaults() }
        .onChange(of: hostId) { old, _ in
            // Folders and logins belong to a host.
            if !old.isEmpty { directory = ""; addDirs = []; account = "" }
            defaults()
        }
    }

    // MARK: Where

    private var wherePart: some View {
        HStack(spacing: 8) {
            Menu {
                ForEach(model.hosts, id: \.id) { h in
                    Button { hostId = h.id } label: {
                        Text(h.id == hostId ? "✓ \(h.name)" : h.name)
                        if h.connection.state != .online { Text("offline") }
                    }
                }
                Divider()
                Button("Add a host…") { model.addingHost = true }
            } label: {
                Label(hostName, systemImage: "server.rack")
            }
            .macMenu()
            .accessibilityIdentifier("draft.host")
            .help("The host this thread runs on")
            Image(systemName: "chevron.right").font(.caption2).foregroundStyle(.tertiary)
            Button { picking = .directory } label: {
                Label(directory.isEmpty ? "Choose a folder…" : short(directory), systemImage: "folder")
            }
            .help(directory.isEmpty ? "Where on the server the thread runs" : directory)
            .accessibilityIdentifier("draft.folder")
            .popover(item: $picking, arrowEdge: .bottom) { which in
                DirectoryPicker(host: hostId, hostName: hostName,
                                start: which == .directory && !directory.isEmpty ? directory : nil,
                                recent: (model.shell?.projects ?? []).filter { $0.hostId == hostId }) { chosen in
                    if which == .directory { directory = chosen } else if !addDirs.contains(chosen), chosen != directory { addDirs.append(chosen) }
                    picking = nil
                }
            }
            ForEach(addDirs, id: \.self) { dir in
                HStack(spacing: 3) {
                    Text(short(dir)).lineLimit(1)
                    Button { addDirs.removeAll { $0 == dir } } label: { Image(systemName: "xmark") }
                        .buttonStyle(.plain).font(.caption2).foregroundStyle(.secondary)
                        .help("Remove \(dir)")
                }
                .font(.callout)
                .padding(.horizontal, 8).padding(.vertical, 3)
                .background(.quaternary, in: Capsule())
                .help(dir)
            }
            Button { picking = .extra } label: { Image(systemName: "plus") }
                .buttonStyle(.borderless)
                .help("Add another folder the thread may work in")
                .accessibilityLabel("Add another folder")
                .disabled(directory.isEmpty)
            Toggle(isOn: $worktree) { Label("New worktree", systemImage: "arrow.triangle.branch") }
                .toggleStyle(.button)
                .compactLabel()
                .help(worktree ? "Runs in a git worktree of its own, on a new branch" : "Runs in the folder's own checkout")
                .accessibilityIdentifier("draft.worktree")
            Spacer()
        }
    }

    /// The last two components: enough to tell folders apart.
    private func short(_ path: String) -> String {
        let parts = path.split(separator: "/")
        return parts.count <= 2 ? path : parts.suffix(2).joined(separator: "/")
    }

    // MARK: Who

    private var host: HostView? { model.host(hostId) }
    private var hostName: String { host?.name ?? "Choose a host" }
    private var accounts: [AccountView] { model.eligibleAccounts(host: hostId, path: directory, extra: addDirs) }
    private var chosenAccount: AccountView? { accounts.first { $0.id == account } }
    private var provider: ProviderView? {
        host?.catalog?.providers.first { $0.kind == chosenAccount?.provider } ?? host?.catalog?.providers.first
    }
    private var chosenModel: ModelView? { provider?.models.first { $0.id == modelId } }

    private var loginMenu: some View {
        Menu {
            ForEach(accounts, id: \.id) { a in
                Button { account = a.id } label: {
                    if a.id == account { Label(a.name, systemImage: "checkmark") } else { Text(a.name) }
                    if !a.signedIn { Text("signed out") } else if let email = a.email { Text(email) }
                }
            }
            if !accounts.isEmpty { Divider() }
            if let chosenAccount, !chosenAccount.signedIn {
                Button("Sign in to \(chosenAccount.name)…") { signingIn = true }
            }
            if host?.catalog?.managed != true { Button("Add a login…") { addingLogin = true } }
        } label: {
            Label(chosenAccount?.name ?? "Choose a subscription", systemImage: "person.crop.circle")
        }
        .macMenu()
        .help("Which login runs this thread")
        .accessibilityIdentifier("draft.login")
    }

    private var modelMenu: some View {
        Menu {
            ForEach(provider?.models ?? [], id: \.id) { m in
                Button { modelId = m.id } label: {
                    Text(m.id == modelId ? "✓ \(m.name)" : m.name)
                    Text(m.description)
                }
            }
        } label: {
            Label(chosenModel?.name ?? "Model", systemImage: "cpu")
        }
        .macMenu()
        .help(chosenModel?.description ?? "Which model")
        .accessibilityIdentifier("draft.model")
        .disabled(provider == nil)
    }

    // MARK: Sending

    private var missing: String? {
        if host == nil { return "Choose the host to run on." }
        if directory.isEmpty { return "Choose the folder on \(hostName) to work in." }
        guard let chosenAccount else {
            return accounts.isEmpty ? "Choose folders in one domain with an available subscription." : "Choose a subscription."
        }
        if !chosenAccount.signedIn { return "\(chosenAccount.name) is signed out. Sign in from its menu." }
        if chosenModel == nil { return "Waiting for \(hostName) to say which models it has…" }
        return nil
    }

    private var ready: Bool { missing == nil }

    private func send() {
        guard ready else { return }
        model.startThread(NewThread(hostId: hostId, path: directory, addDirs: addDirs, accountId: account,
                                    model: modelId, text: text.trimmingCharacters(in: .whitespacesAndNewlines),
                                    worktree: worktree, permissionMode: permissionMode))
    }

    private func defaults() { defaults(fillRecent: true) }

    private func defaults(fillRecent: Bool) {
        if host == nil, let first = model.hosts.first { hostId = first.id }
        if chosenAccount == nil {
            let choices = accounts
            account = choices.count == 1 ? choices[0].id : ""
        }
        if chosenModel == nil, let provider { modelId = provider.defaultModel }
        if fillRecent, directory.isEmpty, let recent = model.shell?.threads.first(where: { $0.info.hostId == hostId })?.info.projectPath,
           !recent.isEmpty { directory = recent }
    }
}
