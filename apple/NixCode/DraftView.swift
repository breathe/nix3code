import SwiftUI

/// A new thread: where it runs, who runs it, and the first message.
struct DraftView: View {
    @Environment(AppModel.self) private var model
    @State private var text = ""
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
        .padding(24)
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .navigationTitle("New thread")
        .sheet(isPresented: $addingLogin) { AddLoginSheet { account = $0 } }
        .onAppear(perform: defaults)
        .onChange(of: model.shell) { defaults() }
        .onChange(of: model.catalog) { defaults() }
    }

    // MARK: Where

    private var wherePart: some View {
        HStack(spacing: 8) {
            Label(model.hostName, systemImage: "server.rack")
                .font(.callout).foregroundStyle(.secondary)
                .help("The server this thread runs on")
            Image(systemName: "chevron.right").font(.caption2).foregroundStyle(.tertiary)
            Button { picking = .directory } label: {
                Label(directory.isEmpty ? "Choose a folder…" : short(directory), systemImage: "folder")
            }
            .help(directory.isEmpty ? "Where on the server the thread runs" : directory)
            .popover(item: $picking, arrowEdge: .bottom) { which in
                DirectoryPicker(start: which == .directory && !directory.isEmpty ? directory : nil,
                                recent: model.shell?.projects ?? []) { chosen in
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

    private var accounts: [AccountView] { model.shell?.accounts ?? [] }
    private var chosenAccount: AccountView? { accounts.first { $0.id == account } }
    private var provider: ProviderView? {
        model.catalog?.providers.first { $0.kind == chosenAccount?.provider } ?? model.catalog?.providers.first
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
        .menuStyle(.borderlessButton).fixedSize()
        .help("Which login runs this thread")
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
        .menuStyle(.borderlessButton).fixedSize()
        .help(chosenModel?.description ?? "Which model")
        .disabled(provider == nil)
    }

    // MARK: Sending

    private var missing: String? {
        if directory.isEmpty { return "Choose the folder on \(model.hostName) to work in." }
        if chosenAccount == nil { return "Add a login to run the thread with." }
        if chosenModel == nil { return "Waiting for the server's list of models…" }
        return nil
    }

    private var ready: Bool { missing == nil }

    private func send() {
        model.startThread(path: directory, addDirs: addDirs, account: account, model: modelId,
                          text: text.trimmingCharacters(in: .whitespacesAndNewlines))
    }

    /// Fill in what was used last, or the first choice there is.
    private func defaults() {
        if chosenAccount == nil, let first = accounts.first { account = first.id }
        if chosenModel == nil, let provider { modelId = provider.defaultModel }
        if directory.isEmpty, let recent = model.shell?.threads.first?.info.projectPath, !recent.isEmpty { directory = recent }
    }
}

/// Add a login: a provider account under a name of your choosing.
struct AddLoginSheet: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    let added: (String) -> Void
    @State private var label = ""
    @State private var existing = ""

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text("Add a Claude login").font(.headline)
            Text("A login is a Claude account under a name you choose, such as “work” or “home”. Threads show it as Claude (\(label.isEmpty ? "name" : label)).")
                .font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
            Form {
                TextField("Name", text: $label, prompt: Text("work"))
                TextField("Signed-in folder", text: $existing, prompt: Text("optional: a folder on \(model.hostName) already signed in"))
            }
            Text("Leave the folder empty to create a new one, then sign in on \(model.hostName) with\nCLAUDE_CONFIG_DIR=<folder> claude auth login")
                .font(.caption).foregroundStyle(.secondary).textSelection(.enabled)
            HStack {
                Spacer()
                Button("Cancel") { dismiss() }.keyboardShortcut(.cancelAction)
                Button("Add") {
                    Task {
                        let dir = existing.trimmingCharacters(in: .whitespaces)
                        if let id = await model.addAccount(label: label, configDir: dir.isEmpty ? nil : dir) {
                            added(id)
                            dismiss()
                        }
                    }
                }
                .keyboardShortcut(.defaultAction)
                .disabled(label.trimmingCharacters(in: .whitespaces).isEmpty)
            }
        }
        .padding(20)
        .frame(width: 460)
    }
}
