import SwiftUI

/// Add a fresh isolated provider login under `~/.nix3code/accounts/<id>` on the host, then sign in.
struct AddLoginSheet: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    let host: String
    let hostName: String
    let added: (String) -> Void
    @State private var providerKind = ""
    @State private var label = ""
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
            Text("Creates a fresh, isolated \(providerName) login on \(hostName) under a name you choose, such as “personal” or “work”. Threads show it as \(providerName) (\(label.isEmpty ? "name" : label)).")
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
                    TextField("Name", text: $label, prompt: Text("personal"))
                        .accessibilityIdentifier("login.name")
                }
            }
            .textFieldStyle(.roundedBorder)
            .noAutocapitalization()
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
            guard let id = await model.addAccount(host: host, provider: activeProviderKind, label: label) else { return }
            added(id)
            signingIn = id
        }
    }
}

/// Sign a login in to its provider. Supports both paste-code OAuth (`userCode == nil`, Claude &
/// Antigravity) and browser device-code auth (`userCode != nil`, Codex).
struct SignInView: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    let host: String
    let account: String
    let name: String
    var providerName = "Claude"
    @State private var challenge: LoginChallenge?
    @State private var code = ""
    @State private var copied = false
    @State private var working = false
    @State private var problem: String?

    private var url: URL? { challenge.flatMap { URL(string: $0.url) } }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text("Sign in to \(name)").font(.headline)
            if let userCode = challenge?.userCode {
                Text("1. Open \(providerName)'s sign-in page in your browser.\n2. Enter this one-time code and approve, then click “I've signed in”.")
                    .font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
                HStack(spacing: 10) {
                    Text(userCode)
                        .font(.title3.monospaced().bold())
                        .textSelection(.enabled)
                        .padding(.horizontal, 10)
                        .padding(.vertical, 6)
                        .background(Color.secondary.opacity(0.14), in: RoundedRectangle(cornerRadius: 6))
                        .accessibilityIdentifier("signin.deviceCode")
                    Button(copied ? "Copied" : "Copy code") {
                        Platform.copy(userCode)
                        copied = true
                    }
                    .buttonStyle(.bordered)
                }
            } else {
                Text("1. Open \(providerName)'s sign-in page and approve.\n2. It shows a code. Paste it here.")
                    .font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
            }
            if let url {
                HStack(spacing: 12) {
                    Link(destination: url) { Label("Open the sign-in page", systemImage: "safari") }
                        .buttonStyle(.borderedProminent)
                        .accessibilityIdentifier("signin.open")
                    ShareLink(item: url) { Label("Share link", systemImage: "square.and.arrow.up") }
                        .labelStyle(.iconOnly)
                        .help("Open it on another device")
                }
                if challenge?.userCode != nil {
                    Button("I've signed in", action: finish)
                        .buttonStyle(.borderedProminent)
                        .keyboardShortcut(.defaultAction)
                        .disabled(working)
                        .accessibilityIdentifier("signin.finish")
                } else {
                    HStack(spacing: 8) {
                        SecureField("Code", text: $code, prompt: Text("Code from the page"))
                            .textFieldStyle(.roundedBorder)
                            .noAutocapitalization()
                            .accessibilityIdentifier("signin.code")
                            .onSubmit(finish)
                        Button("Finish", action: finish)
                            .keyboardShortcut(.defaultAction)
                            .disabled(code.trimmingCharacters(in: .whitespaces).isEmpty || working)
                            .accessibilityIdentifier("signin.finish")
                    }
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
        .task { if challenge == nil { start() } }
    }

    private func start() {
        problem = nil
        challenge = nil
        code = ""
        copied = false
        Task {
            switch await model.startSignIn(host: host, account: account) {
            case .success(let ch): challenge = ch
            case .failure(let error): problem = error.message
            }
        }
    }

    private func finish() {
        guard !working, let current = challenge else { return }
        let submit = current.userCode != nil ? "" : code.trimmingCharacters(in: .whitespacesAndNewlines)
        guard current.userCode != nil || !submit.isEmpty else { return }
        code = ""
        working = true
        Task {
            let result = await model.finishSignIn(host: host, account: account, code: submit)
            working = false
            switch result {
            case .success(true): dismiss()
            case .success(false):
                challenge = nil
                problem = "\(providerName) didn't complete sign-in yet. Start again and confirm in your browser."
            case .failure(let error):
                challenge = nil
                problem = error.message
            }
        }
    }
}
