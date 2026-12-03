import SwiftUI

/// Settings: for each host, its authorization domains and its logins.
///
/// A domain is the logins, folders and credentials that go together (your own work, an
/// employer's). A login runs only in its own domain's folders, and a domain with credentials
/// of its own keeps its agents away from the host's.
struct SettingsView: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    @State private var editing: DomainDraft?
    @State private var addingLogin: HostView?

    var body: some View {
        NavigationStack {
            List {
                Text("A domain ties logins, folders and credentials together: your own work, an employer's. A login runs only in its own domain's folders.")
                    .font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
                ForEach(model.hosts, id: \.id) { host in
                    Section {
                        ForEach(domains(host), id: \.id) { domain in
                            Button { editing = DomainDraft(domain) } label: { DomainRow(domain: domain, logins: logins(host, in: domain.id)) }
                                .buttonStyle(.plain)
                                .accessibilityIdentifier("domain.\(domain.name)")
                        }
                        Button { editing = DomainDraft(host: host.id) } label: { Label("Add a domain…", systemImage: "plus") }
                            .accessibilityIdentifier("domain.add.\(host.name)")
                    } header: {
                        Text("\(host.name): domains")
                    }
                    Section("\(host.name): logins") {
                        ForEach(accounts(host), id: \.id) { account in
                            LoginRow(account: account, domains: domains(host))
                        }
                        Button { addingLogin = host } label: { Label("Add a login…", systemImage: "plus") }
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

private struct DomainRow: View {
    let domain: DomainView
    let logins: [AccountView]

    var body: some View {
        VStack(alignment: .leading, spacing: 3) {
            HStack {
                Text(domain.name).font(.body.weight(.medium))
                Spacer()
                Text(domain.ambient ? "host's credentials" : "own credentials")
                    .font(.caption).foregroundStyle(.secondary)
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

    var body: some View {
        HStack {
            VStack(alignment: .leading, spacing: 2) {
                Text(account.name)
                Text(account.signedIn ? (account.email ?? "signed in") : "signed out")
                    .font(.caption).foregroundStyle(account.signedIn ? Color.secondary : Color.orange)
            }
            Spacer()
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

/// A domain being added or changed.
struct DomainDraft: Identifiable {
    let id = UUID()
    let host: String
    var domain: String?
    var name = ""
    var roots: [String] = []
    var ambient = true

    init(host: String) { self.host = host }

    init(_ d: DomainView) {
        host = d.hostId
        domain = d.id
        name = d.name
        roots = d.roots
        ambient = d.ambient
    }
}

struct DomainEditor: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    @State var draft: DomainDraft
    let hostName: String
    @State private var choosing = false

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

            VStack(alignment: .leading, spacing: 4) {
                Toggle("Use \(hostName)'s own credentials", isOn: $draft.ambient)
                    .accessibilityIdentifier("domain.ambient")
                Text(draft.ambient
                     ? "Agents run with the SSH keys, Git identity and cloud logins of your account on \(hostName)."
                     : "Agents get SSH, Git, GitHub and cloud credentials kept for this domain alone, and not your account's. They start empty: sign in with “nix-code domain run \(draft.name.isEmpty ? "name" : draft.name) -- gh auth login” on \(hostName).")
                    .font(.caption).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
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
        .sheet(isPresented: $choosing) {
            DirectoryPicker(host: draft.host, hostName: hostName, start: nil, recent: []) { path in
                if !draft.roots.contains(path) { draft.roots.append(path) }
                choosing = false
            }
        }
    }

    private func save() {
        Task {
            if await model.setDomain(host: draft.host, domain: draft.domain, name: draft.name, roots: draft.roots, ambient: draft.ambient) {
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
