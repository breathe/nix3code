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
    @State private var picking: Picking?
    @State private var addingLogin = false

    private enum Picking: Identifiable {
        case directory, extra
        var id: Self { self }
    }

    var body: some View {
        VStack(spacing: 18) {
            Spacer()
            Text("What should Claude work on?").font(.title2).fontWeight(.medium)
            VStack(alignment: .leading, spacing: 10) {
                wherePart
                ComposerBox(text: $text, prompt: "Describe the task…", running: false, canSend: ready, send: send, stop: {}) {
                    loginMenu
                    modelMenu
                }
                if let missing { Text(missing).font(.caption).foregroundStyle(.secondary) }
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
        .onAppear(perform: defaults)
        .onChange(of: model.shell) { defaults() }
        .onChange(of: model.hosts) { defaults() }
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
    private var accounts: [AccountView] { (model.shell?.accounts ?? []).filter { $0.hostId == hostId } }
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
                }
            }
            if !accounts.isEmpty { Divider() }
            Button("Add a login…") { addingLogin = true }
        } label: {
            Label(chosenAccount?.name ?? "Add a login", systemImage: "person.crop.circle")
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
        if chosenAccount == nil { return "Add a login to run the thread with." }
        if chosenModel == nil { return "Waiting for \(hostName) to say which models it has…" }
        return nil
    }

    private var ready: Bool { missing == nil }

    private func send() {
        model.startThread(host: hostId, path: directory, addDirs: addDirs, account: account, model: modelId,
                          text: text.trimmingCharacters(in: .whitespacesAndNewlines))
    }

    /// Fill in what was used last, or the first choice there is.
    private func defaults() {
        if host == nil, let first = model.hosts.first { hostId = first.id }
        if chosenAccount == nil, let first = accounts.first { account = first.id }
        if chosenModel == nil, let provider { modelId = provider.defaultModel }
        if directory.isEmpty, let recent = model.shell?.threads.first(where: { $0.info.hostId == hostId })?.info.projectPath,
           !recent.isEmpty { directory = recent }
    }
}

/// Add a login: a provider account under a name of your choosing.
struct AddLoginSheet: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    let host: String
    let hostName: String
    let added: (String) -> Void
    @State private var label = ""
    @State private var existing = ""

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text("Add a Claude login").font(.headline)
            Text("A login is a Claude account under a name you choose, such as “work” or “home”. Threads show it as Claude (\(label.isEmpty ? "name" : label)).")
                .font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
            // Not a Form: on the phone that hides the field names and fills the sheet with grey.
            Grid(alignment: .leadingFirstTextBaseline, horizontalSpacing: 10, verticalSpacing: 10) {
                GridRow {
                    Text("Name").gridColumnAlignment(.trailing)
                    TextField("Name", text: $label, prompt: Text("work"))
                        .accessibilityIdentifier("login.name")
                }
                GridRow {
                    Text("Signed-in folder")
                    TextField("Signed-in folder", text: $existing, prompt: Text("optional, on \(hostName)"))
                        .accessibilityIdentifier("login.folder")
                }
            }
            .textFieldStyle(.roundedBorder)
            .noAutocapitalization()
            Text("Leave the folder empty to create a new one, then sign in on \(hostName) with\nCLAUDE_CONFIG_DIR=<folder> claude auth login")
                .font(.caption).foregroundStyle(.secondary).textSelection(.enabled)
            HStack {
                Spacer()
                Button("Cancel") { dismiss() }.keyboardShortcut(.cancelAction)
                Button("Add") {
                    Task {
                        let dir = existing.trimmingCharacters(in: .whitespaces)
                        if let id = await model.addAccount(host: host, label: label, configDir: dir.isEmpty ? nil : dir) {
                            added(id)
                            dismiss()
                        }
                    }
                }
                .keyboardShortcut(.defaultAction)
                .disabled(label.trimmingCharacters(in: .whitespaces).isEmpty)
                .accessibilityIdentifier("login.add")
            }
        }
        .padding(20)
        .panelSize(width: 460, height: nil)
        .presentationDetents([.medium])
    }
}
