import SwiftUI

/// Settings: for each host, its authorization domains and its logins.
///
/// A domain is the logins, folders and credentials that go together (your own work, an
/// employer's). A login runs only in its own domain's folders, and its agents are given the
/// credentials the domain names and none of the host's others.
struct SettingsView: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    @State private var editing: DomainDraft?
    @State private var addingLogin: HostView?
    @State private var signingInAccount: AccountView?

    var body: some View {
        NavigationStack {
            List {
                Text("A domain ties logins, folders and credentials together: your own work, an employer's. A login runs only in its own domain's folders.")
                    .font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
                ForEach(model.hosts, id: \.id) { host in
                    let managed = host.catalog?.managed ?? false
                    Section {
                        if managed {
                            Label("Managed declaratively by Nix (read-only)", systemImage: "lock.doc")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                        ForEach(domains(host), id: \.id) { domain in
                            if managed {
                                DomainRow(domain: domain, logins: logins(host, in: domain.id))
                                    .accessibilityIdentifier("domain.\(domain.name)")
                            } else {
                                Button { editing = DomainDraft(domain) } label: { DomainRow(domain: domain, logins: logins(host, in: domain.id)) }
                                    .buttonStyle(.plain)
                                    .accessibilityIdentifier("domain.\(domain.name)")
                            }
                        }
                        if !managed {
                            Button { editing = DomainDraft(host: host.id) } label: { Label("Add a domain…", systemImage: "plus") }
                                .accessibilityIdentifier("domain.add.\(host.name)")
                        }
                    } header: {
                        Text("\(host.name): domains")
                    }
                    Section("\(host.name): logins") {
                        ForEach(accounts(host), id: \.id) { account in
                            LoginRow(account: account, domains: domains(host), readOnly: managed) {
                                signingInAccount = account
                            }
                        }
                        if !managed {
                            Button { addingLogin = host } label: { Label("Add a login…", systemImage: "plus") }
                        }
                    }
                }
            }
            .navigationTitle("Settings")
            .inlineTitle()
            .toolbar { ToolbarItem(placement: .confirmationAction) { Button("Done") { dismiss() } } }
            .sheet(item: $editing) { draft in
                DomainEditor(draft: draft, hostName: model.host(draft.host)?.name ?? "the host")
            }
            .sheet(item: $addingLogin) { host in
                AddLoginSheet(host: host.id, hostName: host.name) { _ in }
            }
            .sheet(item: $signingInAccount) { account in
                let provName = model.host(account.hostId)?.catalog?.providers.first { $0.kind == account.provider }?.name ?? account.provider
                SignInView(host: account.hostId, account: account.id, name: account.name, providerName: provName)
            }
        }
        .panelSize(width: 560, height: 560)
    }

    private func domains(_ host: HostView) -> [DomainView] {
        (model.shell?.domains ?? []).filter { $0.hostId == host.id }
    }

    private func accounts(_ host: HostView) -> [AccountView] {
        (model.shell?.accounts ?? []).filter { $0.hostId == host.id }
    }

    private func logins(_ host: HostView, in domain: String) -> [AccountView] {
        accounts(host).filter { $0.domainId == domain }
    }
}

extension HostView: Identifiable {}
extension AccountView: Identifiable {}

private struct DomainRow: View {
    let domain: DomainView
    let logins: [AccountView]

    var body: some View {
        VStack(alignment: .leading, spacing: 3) {
            HStack {
                Text(domain.name).font(.body.weight(.medium))
                Spacer()
                Text(domain.authorities.isEmpty ? "no credentials" : domain.authorities.map(\.name).joined(separator: ", "))
                    .font(.caption).foregroundStyle(.secondary).lineLimit(1)
            }
            Text(summary).font(.caption).foregroundStyle(.secondary).lineLimit(2)
        }
        .contentShape(Rectangle())
    }

    private var summary: String {
        let folders = domain.roots.isEmpty ? "no folders" : domain.roots.map(tilde).joined(separator: ", ")
        let names = logins.isEmpty ? "no logins" : logins.map(\.name).joined(separator: ", ")
        return "\(folders) · \(names)"
    }
}

/// A login and the domain it belongs to.
private struct LoginRow: View {
    @Environment(AppModel.self) private var model
    let account: AccountView
    let domains: [DomainView]
    var readOnly = false
    var onSignIn: () -> Void = {}

    var body: some View {
        HStack {
            VStack(alignment: .leading, spacing: 2) {
                Text(account.name)
                Text(account.signedIn ? (account.email ?? "signed in") : "signed out")
                    .font(.caption).foregroundStyle(account.signedIn ? Color.secondary : Color.orange)
            }
            Spacer()
            if account.requiresImport {
                Text("Host import").font(.caption)
            } else if !account.signedIn {
                Button("Sign in", action: onSignIn)
                    .buttonStyle(.bordered)
                    .controlSize(.small)
            }
            if readOnly {
                Text(domains.first { $0.id == account.domainId }?.name ?? "No domain")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            } else {
                Picker("Domain", selection: Binding(
                    get: { account.domainId ?? "" },
                    set: { model.assign(host: account.hostId, account: account.id, domain: $0.isEmpty ? nil : $0) }
                )) {
                    Text("No domain").tag("")
                    ForEach(domains, id: \.id) { Text($0.name).tag($0.id) }
                }
                .labelsHidden()
                .fixedSize()
                .accessibilityIdentifier("login.domain.\(account.label)")
            }
        }
    }
}

/// A domain being added or changed.
struct DomainDraft: Identifiable {
    let id = UUID()
    let host: String
    var domain: String?
    var name = ""
    var roots: [String] = []
    var authorities: [AuthorityView] = []

    init(host: String) { self.host = host }

    init(_ d: DomainView) {
        host = d.hostId
        domain = d.id
        name = d.name
        roots = d.roots
        authorities = d.authorities
    }
}

struct DomainEditor: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    @State var draft: DomainDraft
    let hostName: String
    @State private var choosing = false
    @State private var newName = ""
    @State private var newFamily = "ssh"
    /// What the host says of the saved domain's credentials.
    @State private var checked: DomainCheckView?

    /// The families of tools a credential can be for; each takes one.
    private var families: [String] {
        ["ssh", "git", "aws", "kubernetes", "github", "gcloud", "docker"].filter { f in !draft.authorities.contains { $0.family == f } }
    }

    private var canAdd: Bool {
        let name = newName.trimmingCharacters(in: .whitespaces)
        return !name.isEmpty && families.contains(newFamily) && !draft.authorities.contains { $0.name == name }
    }

    private func state(_ authority: AuthorityView) -> AuthorityStateView? {
        checked?.authorities.first { $0.name == authority.name && $0.family == authority.family }
    }

    /// What the host has for this domain that the domain does not name.
    private var unused: [String]? {
        checked?.available.filter { name in !draft.authorities.contains { $0.name == name } }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text(draft.domain == nil ? "Add a domain" : "Domain").font(.headline)
            TextField("Name", text: $draft.name, prompt: Text("oss, or an employer's name"))
                .textFieldStyle(.roundedBorder)
                .noAutocapitalization()
                .accessibilityIdentifier("domain.name")

            VStack(alignment: .leading, spacing: 6) {
                Text("Folders").font(.subheadline.weight(.medium))
                if draft.roots.isEmpty {
                    Text("None yet. Threads in a folder here, or anywhere inside it, belong to this domain.")
                        .font(.caption).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
                }
                ForEach(draft.roots, id: \.self) { root in
                    HStack {
                        Image(systemName: "folder").foregroundStyle(.secondary)
                        Text(tilde(root)).lineLimit(1).truncationMode(.middle)
                        Spacer()
                        Button { draft.roots.removeAll { $0 == root } } label: { Image(systemName: "minus.circle") }
                            .buttonStyle(.plain).foregroundStyle(.secondary)
                            .accessibilityLabel("Remove \(root)")
                    }
                }
                Button { choosing = true } label: { Label("Add a folder on \(hostName)…", systemImage: "plus") }
                    .buttonStyle(.plain).font(.callout).foregroundStyle(.tint)
                    .accessibilityIdentifier("domain.folder.add")
            }

            VStack(alignment: .leading, spacing: 6) {
                Text("Credentials").font(.subheadline.weight(.medium))
                Text("Agents here are given these and none of your account's others on \(hostName). Each is an authority \(hostName) has by that name.")
                    .font(.caption).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
                ForEach(draft.authorities, id: \.name) { authority in
                    HStack(alignment: .firstTextBaseline) {
                        Image(systemName: state(authority)?.had == true ? "checkmark.seal" : "key")
                            .foregroundStyle(state(authority)?.had == true ? Color.green : Color.secondary)
                        VStack(alignment: .leading, spacing: 1) {
                            Text("\(authority.name) · \(authority.family)").lineLimit(1)
                            if let state = state(authority) {
                                Text(state.had ? "\(hostName) has it: \(state.detail)" : "Not had: \(state.detail)")
                                    .font(.caption).foregroundStyle(state.had ? Color.secondary : Color.orange)
                                    .fixedSize(horizontal: false, vertical: true)
                            }
                        }
                        Spacer()
                        Button { draft.authorities.removeAll { $0.name == authority.name } } label: { Image(systemName: "minus.circle") }
                            .buttonStyle(.plain).foregroundStyle(.secondary)
                            .accessibilityLabel("Remove \(authority.name)")
                    }
                }
                HStack {
                    TextField("Authority", text: $newName, prompt: Text(checked?.available.first ?? "its name on \(hostName)"))
                        .textFieldStyle(.roundedBorder).noAutocapitalization()
                        .accessibilityIdentifier("domain.authority.name")
                    Picker("For", selection: $newFamily) {
                        ForEach(families, id: \.self) { Text($0).tag($0) }
                    }
                    .labelsHidden().fixedSize()
                    .accessibilityIdentifier("domain.authority.family")
                    Button("Add") {
                        draft.authorities.append(AuthorityView(name: newName.trimmingCharacters(in: .whitespaces), family: newFamily))
                        newName = ""
                    }
                    .disabled(!canAdd)
                    .accessibilityIdentifier("domain.authority.add")
                }
                if let unused, !unused.isEmpty {
                    Text("\(hostName) also has, for this domain: \(unused.joined(separator: ", "))")
                        .font(.caption).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
                }
            }

            HStack {
                Spacer()
                Button("Cancel") { dismiss() }.keyboardShortcut(.cancelAction)
                Button("Save", action: save)
                    .keyboardShortcut(.defaultAction)
                    .disabled(draft.name.trimmingCharacters(in: .whitespaces).isEmpty)
                    .accessibilityIdentifier("domain.save")
            }
        }
        .padding(20)
        .panelSize(width: 480, height: nil)
        .task {
            if let first = families.first { newFamily = first }
            if let domain = draft.domain { checked = await model.checkDomain(host: draft.host, domain: domain) }
        }
        .onChange(of: draft.authorities) { if !families.contains(newFamily), let first = families.first { newFamily = first } }
        .sheet(isPresented: $choosing) {
            DirectoryPicker(host: draft.host, hostName: hostName, start: nil, recent: []) { path in
                if !draft.roots.contains(path) { draft.roots.append(path) }
                choosing = false
            }
        }
    }

    private func save() {
        Task {
            if await model.setDomain(host: draft.host, domain: draft.domain, name: draft.name, roots: draft.roots, authorities: draft.authorities) {
                dismiss()
            }
        }
    }
}

/// A path with the home folder shortened, as shells write it.
private func tilde(_ path: String) -> String {
    for prefix in ["/Users/", "/home/"] where path.hasPrefix(prefix) {
        let rest = path.dropFirst(prefix.count)
        guard let slash = rest.firstIndex(of: "/") else { return "~" }
        return "~" + rest[slash...]
    }
    return path
}
