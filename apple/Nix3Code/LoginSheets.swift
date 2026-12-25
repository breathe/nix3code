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
    var onSuccess: (() -> Void)?
    @State private var challenge: LoginChallenge?
    @State private var code = ""
    @State private var copied = false
    @State private var working = false
    @State private var problem: String?

    private var url: URL? { challenge.flatMap { URL(string: $0.url) } }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            let target = model.host(host)?.name ?? host
            let domain = model.shell?.accounts.first { $0.hostId == host && $0.id == account }?.domainId
            let domainName = model.shell?.domains.first { $0.hostId == host && $0.id == domain }?.name
            Text("Sign in to \(name)").font(.title3.bold())
            Label(domainName.map { "\(target) · \($0)" } ?? target, systemImage: "desktopcomputer")
                .foregroundStyle(.secondary)
                .accessibilityIdentifier("signin.target")
            if let challenge {
                Label("1. On this \(Platform.deviceKind)", systemImage: "safari").font(.headline)
                Text("Open the \(providerName) page and check which account you're using. This signs in the subscription on \(target).")
                    .font(.callout).fixedSize(horizontal: false, vertical: true)
                if let userCode = challenge.userCode {
                    Text("Enter this code on the website and approve the request.")
                        .font(.callout)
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
                    Text("Approve the request in your browser. The page will show a code to bring back here.")
                        .font(.callout)
                }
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
                Divider()
                Label("2. Back in Nix3Code", systemImage: "checkmark.circle").font(.headline)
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
                HStack { ProgressView().controlSize(.small); Text("Waiting for \(target) to send a sign-in link…").foregroundStyle(.secondary) }
            }
            if working {
                HStack { ProgressView().controlSize(.small); Text("Checking the login on \(target)…").foregroundStyle(.secondary) }
            }
            if let problem {
                Text(problem).font(.callout).foregroundStyle(.red).fixedSize(horizontal: false, vertical: true)
                Button("Start again", action: start)
            }
            HStack {
                Spacer()
                Button(onSuccess == nil ? "Later" : "Back to logins") { dismiss() }.keyboardShortcut(.cancelAction).disabled(working)
            }
        }
        .padding(20)
        .panelSize(width: 480, height: nil)
        .presentationDetents([.large])
        .interactiveDismissDisabled(working)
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
            case .success(true):
                onSuccess?()
                dismiss()
            case .success(false):
                challenge = nil
                problem = "\(providerName) didn't confirm this login. Start again and approve the new request in your browser."
            case .failure(let error):
                challenge = nil
                problem = error.message
            }
        }
    }
}

/// The host's login state is the checklist. Opening the guide never starts OAuth.
struct LoginGuideButton: View {
    @Environment(AppModel.self) private var model
    @State private var showing = false

    var body: some View {
        let pending = model.pendingLogins
        if !pending.isEmpty || showing {
            Button { showing = true } label: {
                Label("Set up logins (\(pending.count))", systemImage: "person.badge.key")
            }
            .accessibilityIdentifier("login.guide")
            .sheet(isPresented: $showing) { LoginGuide() }
        }
    }
}

private struct LoginGuide: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    @State private var selected: AccountView?
    @State private var confirmation: String?

    var body: some View {
        let pending = model.pendingLogins
        NavigationStack {
            List {
                if let confirmation {
                    Label(confirmation, systemImage: "checkmark.circle.fill")
                        .foregroundStyle(.green)
                }
                if let next = pending.first, let host = model.host(next.hostId) {
                    Section("Next sign-in") {
                        Text("Use this \(Platform.deviceKind) to approve each login in your browser. Each device keeps its own session.")
                            .foregroundStyle(.secondary)
                        Button("Sign in to \(next.name) on \(host.name)") { selected = next }
                            .buttonStyle(.borderedProminent)
                            .accessibilityIdentifier("login.next")
                    }
                } else {
                    Text("No more sign-ins are waiting on connected devices.")
                }
                ForEach(model.hosts) { host in
                    Section(host.name) {
                        if host.connection.state != .online {
                            Label("Reconnect this device to check its logins.", systemImage: "wifi.slash")
                        } else if host.catalog == nil {
                            ProgressView("Loading services…")
                        } else {
                            ForEach((model.shell?.accounts ?? []).filter { $0.hostId == host.id }) { account in
                                HStack {
                                    VStack(alignment: .leading) {
                                        Text(account.name)
                                        if let domain = model.shell?.domains.first(where: { $0.hostId == host.id && $0.id == account.domainId }) {
                                            Text(domain.name).font(.caption).foregroundStyle(.secondary)
                                        }
                                    }
                                    Spacer()
                                    if account.signedIn {
                                        Label(account.email ?? "Signed in", systemImage: "checkmark.circle")
                                            .font(.callout).foregroundStyle(.secondary)
                                    } else {
                                        Button("Sign in") { selected = account }.buttonStyle(.bordered)
                                    }
                                }
                            }
                        }
                    }
                }
                ForEach(model.unpairedDeclaredHosts, id: \.address) { host in
                    Label("Enroll \(host.name) from the host list to set up its logins.", systemImage: "link")
                }
            }
            .navigationTitle("Set up logins")
            .inlineTitle()
            .toolbar { ToolbarItem(placement: .confirmationAction) { Button("Done") { dismiss() } } }
            .sheet(item: $selected) { account in
                if let host = model.host(account.hostId), host.connection.state == .online {
                    let provider = host.catalog?.providers.first { $0.kind == account.provider }?.name ?? account.provider
                    SignInView(host: host.id, account: account.id, name: account.name, providerName: provider) {
                        confirmation = "Signed in to \(account.name) on \(host.name)."
                    }
                } else {
                    VStack {
                        Text("The device disconnected. Reconnect it and try again.")
                        Button("Back to logins") { selected = nil }
                    }.padding()
                }
            }
        }
        .panelSize(width: 520, height: 520)
    }
}
