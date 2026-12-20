import SwiftUI

/// Add a login: a provider account under a name of your choosing. A new login then signs in.
struct AddLoginSheet: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    let host: String
    let hostName: String
    let added: (String) -> Void
    @State private var providerKind = ""
    @State private var label = ""
    @State private var existing = ""
    @State private var adopting = false
    /// The login just added, while it still has to sign in.
    @State private var signingIn: String?

    private var providers: [ProviderView] {
        model.host(host)?.catalog?.providers ?? []
    }

    private var selectedProvider: ProviderView? {
        providers.first { $0.kind == providerKind } ?? providers.first
    }

    private var activeProviderKind: String {
        selectedProvider?.kind ?? (providerKind.isEmpty ? "claude" : providerKind)
    }

    private var providerName: String {
        selectedProvider?.name ?? "Claude"
    }

    var body: some View {
        if let signingIn {
            SignInView(
                host: host,
                account: signingIn,
                name: "\(providerName) (\(label.trimmingCharacters(in: .whitespaces)))",
                providerName: providerName
            )
        } else {
            form
        }
    }

    private var form: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text(providers.count > 1 ? "Add a login" : "Add a \(providerName) login").font(.headline)
            Text("A login is a \(providerName) account under a name you choose, such as “work” or “home”. Threads show it as \(providerName) (\(label.isEmpty ? "name" : label)).")
                .font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
            // Not a Form: on the phone that hides the field names and fills the sheet with grey.
            Grid(alignment: .leadingFirstTextBaseline, horizontalSpacing: 10, verticalSpacing: 10) {
                if providers.count > 1 {
                    GridRow {
                        Text("Provider").gridColumnAlignment(.trailing)
                        Picker("Provider", selection: $providerKind) {
                            ForEach(providers, id: \.kind) { p in
                                Text(p.name).tag(p.kind)
                            }
                        }
                        .labelsHidden()
                        .accessibilityIdentifier("login.provider")
                    }
                }
                GridRow {
                    Text("Name").gridColumnAlignment(.trailing)
                    TextField("Name", text: $label, prompt: Text("work"))
                        .accessibilityIdentifier("login.name")
                }
                if adopting {
                    GridRow {
                        Text("Folder")
                        TextField("Folder", text: $existing, prompt: Text("a \(providerName) config folder on \(hostName)"))
                            .accessibilityIdentifier("login.folder")
                    }
                }
            }
            .textFieldStyle(.roundedBorder)
            .noAutocapitalization()
            if !adopting {
                Button("Use a folder on \(hostName) that is already signed in…") { adopting = true }
                    .buttonStyle(.plain).font(.caption).foregroundStyle(.secondary)
            }
            HStack {
                Spacer()
                Button("Cancel") { dismiss() }.keyboardShortcut(.cancelAction)
                Button("Add", action: add)
                    .keyboardShortcut(.defaultAction)
                    .disabled(label.trimmingCharacters(in: .whitespaces).isEmpty)
                    .accessibilityIdentifier("login.add")
            }
        }
        .padding(20)
        .panelSize(width: 460, height: nil)
        .presentationDetents([.medium])
        .onAppear {
            if providerKind.isEmpty, let first = providers.first {
                providerKind = first.kind
            }
        }
    }

    private func add() {
        Task {
            let dir = existing.trimmingCharacters(in: .whitespaces)
            guard let id = await model.addAccount(host: host, provider: activeProviderKind, label: label, configDir: dir.isEmpty ? nil : dir) else { return }
            added(id)
            // The server checks a login as it adds it, and the answer follows the reply by a
            // moment. An adopted folder may need nothing more.
            var known: AccountView?
            for _ in 0..<20 where known == nil {
                known = model.shell?.accounts.first { $0.id == id }
                if known == nil { try? await Task.sleep(for: .milliseconds(100)) }
            }
            if known?.signedIn == false {
                signingIn = id
            } else {
                dismiss()
            }
        }
    }
}

/// Sign a login in to its provider. The host runs the provider's own sign-in; its page opens
/// here, on whatever device this is, and ends with a code to paste back.
struct SignInView: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    let host: String
    let account: String
    let name: String
    var providerName = "Claude"
    @State private var url: URL?
    @State private var code = ""
    @State private var working = false
    @State private var problem: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text("Sign in to \(name)").font(.headline)
            Text("1. Open \(providerName)'s sign-in page and approve.\n2. It shows a code. Paste it here.")
                .font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
            if let url {
                HStack(spacing: 12) {
                    Link(destination: url) { Label("Open the sign-in page", systemImage: "safari") }
                        .buttonStyle(.borderedProminent)
                        .accessibilityIdentifier("signin.open")
                    ShareLink(item: url) { Label("Share link", systemImage: "square.and.arrow.up") }
                        .labelStyle(.iconOnly)
                        .help("Open it on another device")
                }
                HStack(spacing: 8) {
                    TextField("Code", text: $code, prompt: Text("Code from the page"))
                        .textFieldStyle(.roundedBorder)
                        .noAutocapitalization()
                        .accessibilityIdentifier("signin.code")
                        .onSubmit(finish)
                    Button("Finish", action: finish)
                        .keyboardShortcut(.defaultAction)
                        .disabled(code.trimmingCharacters(in: .whitespaces).isEmpty || working)
                        .accessibilityIdentifier("signin.finish")
                }
            } else if problem == nil {
                HStack { ProgressView().controlSize(.small); Text("Asking the host to start…").foregroundStyle(.secondary) }
            }
            if working {
                HStack { ProgressView().controlSize(.small); Text("Finishing…").foregroundStyle(.secondary) }
            }
            if let problem {
                Text(problem).font(.callout).foregroundStyle(.red).fixedSize(horizontal: false, vertical: true)
                Button("Start again", action: start)
            }
            HStack {
                Spacer()
                Button("Later") { dismiss() }.keyboardShortcut(.cancelAction)
            }
        }
        .padding(20)
        .panelSize(width: 460, height: nil)
        .presentationDetents([.medium])
        .task { if url == nil { start() } }
    }

    private func start() {
        problem = nil
        url = nil
        code = ""
        Task {
            switch await model.startSignIn(host: host, account: account) {
            case .success(let link): url = URL(string: link)
            case .failure(let error): problem = error.message
            }
        }
    }

    private func finish() {
        working = true
        Task {
            let result = await model.finishSignIn(host: host, account: account, code: code)
            working = false
            switch result {
            case .success(true): dismiss()
            // The host's sign-in ends when it gets a code, right or wrong.
            case .success(false):
                url = nil
                problem = "\(providerName) didn't accept that code."
            case .failure(let error):
                url = nil
                problem = error.message
            }
        }
    }
}
