import SwiftUI

struct RootView: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        Group {
            switch model.phase {
            case .setup, .enrolling: EnrollView()
            case .ready: MainView()
            }
        }
        .alert("Something went wrong", isPresented: Binding(get: { model.error != nil }, set: { if !$0 { model.error = nil } })) {
            Button("OK") { model.error = nil }
        } message: {
            Text(model.error ?? "")
        }
    }
}

struct MainView: View {
    @Environment(AppModel.self) private var model
    @Environment(\.horizontalSizeClass) private var width

    @State private var showingHosts = false
    @State private var showingSettings = false
    @State private var showingEvidence = false

    var body: some View {
        @Bindable var model = model
        Group {
            if width == .compact { stack } else { split }
        }
        .sheet(isPresented: $model.addingHost) {
            EnrollView(adding: true).panelSize(width: 520, height: 420)
        }
        .sheet(isPresented: $showingSettings) { SettingsView() }
        .sheet(isPresented: $showingEvidence) { EvidenceView() }
    }

    private var evidenceButton: some View {
        Button { showingEvidence = true } label: { Label("Evidence", systemImage: "checkmark.shield") }
            .help("Provable Evidence")
            .disabled(model.hosts.isEmpty)
            .accessibilityIdentifier("evidence")
    }

    private var settings: some View {
        Button { showingSettings = true } label: { Label("Settings", systemImage: "gearshape") }
            .keyboardShortcut(",")
            .help("Settings (⌘,)")
            .disabled(model.shell == nil)
            .accessibilityIdentifier("settings")
    }

    /// The Mac and iPad: the thread list beside the open thread.
    private var split: some View {
        NavigationSplitView {
            Sidebar()
                .navigationSplitViewColumnWidth(min: 240, ideal: 280)
                .toolbar {
                    evidenceButton
                    settings
                    newThread
                }
        } detail: {
            if model.composing || model.thread != nil {
                detail
            } else {
                ContentUnavailableView("No thread selected", systemImage: "text.bubble",
                                       description: Text("Pick a thread, or start a new one."))
            }
        }
    }

    /// The phone: the thread list, which pushes the open thread.
    private var stack: some View {
        NavigationStack {
            Sidebar(showsHosts: false)
                .navigationTitle("Threads")
                .toolbar {
                    ToolbarItem(placement: .navigation) {
                        Button { showingHosts = true } label: { Label("Hosts", systemImage: "server.rack") }
                    }
                    ToolbarItem(placement: .navigation) { evidenceButton }
                    ToolbarItem(placement: .navigation) { settings }
                    ToolbarItem(placement: .primaryAction) { newThread }
                }
                .sheet(isPresented: $showingHosts) { HostsSheet() }
                .navigationDestination(isPresented: Binding(
                    get: { model.composing || model.selection != nil },
                    set: { if !$0 { model.composing = false; model.selection = nil } }
                )) { detail }
        }
    }

    @ViewBuilder private var detail: some View {
        if model.composing {
            DraftView()
        } else if let thread = model.thread {
            ThreadDetailView(thread: thread)
        } else {
            ProgressView()
        }
    }

    private var newThread: some View {
        Button { model.composing = true } label: { Label("New Thread", systemImage: "square.and.pencil") }
            .keyboardShortcut("n")
            .help("New thread (⌘N)")
            .disabled(model.shell == nil)
    }
}

/// Threads that need attention first, then the rest under their projects.
struct Sidebar: View {
    @Environment(AppModel.self) private var model
    /// The phone keeps its hosts behind a button, to leave the list its full height.
    var showsHosts = true

    var body: some View {
        let threads = model.shell?.threads ?? []
        return ScrollView { SidebarRows() }
        .overlay {
            if threads.isEmpty, model.shell != nil {
                ContentUnavailableView("No threads yet", systemImage: "square.and.pencil", description: Text("Start one with ⌘N."))
            }
        }
        .safeAreaInset(edge: .bottom, spacing: 0) {
            VStack(spacing: 0) {
                LoginGuideButton().buttonStyle(.borderedProminent).padding(.vertical, 6)
                if showsHosts { HostList() }
            }
        }
    }

}

/// Actions a pure sidebar view can invoke, decoupled from `AppModel` for offline `#Preview`s.
struct SidebarActions {
    var select: (String) -> Void = { _ in }
    var pin: (String, Bool) -> Void = { _, _ in }
    var rename: (String, String) -> Void = { _, _ in }
    var archive: (String, Bool) -> Void = { _, _ in }
    var delete: (String) -> Void = { _ in }
}

/// Thin `AppModel` binding for the sidebar rows (also used by `Snapshot.swift`).
struct SidebarRows: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        SidebarContentView(
            threads: model.shell?.threads ?? [],
            severalHosts: model.hosts.count > 1,
            selection: model.selection,
            actions: SidebarActions(
                select: { model.selection = $0 },
                pin: { model.pinThread($0, pinned: $1) },
                rename: { model.renameThread($0, title: $1) },
                archive: { model.archiveThread($0, archived: $1) },
                delete: { model.deleteThread($0) }
            )
        )
    }
}

/// Pure, value-driven sidebar rows: waiting and working first, then pinned, then by project,
/// with archived threads tucked into a disclosure group.
struct SidebarContentView: View {
    let threads: [ThreadRow]
    let severalHosts: Bool
    let selection: String?
    var actions = SidebarActions()

    @State private var renaming: ThreadRow?
    @State private var renameText = ""
    @State private var deleting: ThreadRow?
    @State private var showArchived = false

    var body: some View {
        let active = threads.filter { !$0.archived }
        let archived = threads.filter { $0.archived }
        let waiting = active.filter { $0.state == .waiting }
        let running = active.filter { $0.state == .running }
        let pinned = active.filter { $0.state == .idle && $0.pinned }
        let idle = active.filter { $0.state == .idle && !$0.pinned }
        // Projects (each on its host) in the order of their most recent thread.
        var projects: [[String]] = []
        for row in idle where !projects.contains(key(row)) { projects.append(key(row)) }

        return VStack(alignment: .leading, spacing: 2) {
            if !waiting.isEmpty { section("Waiting on you", waiting, showProject: true) }
            if !running.isEmpty { section("Working", running, showProject: true) }
            if !pinned.isEmpty { section("Pinned", pinned, showProject: true) }
            ForEach(projects, id: \.self) { project in
                let rows = idle.filter { key($0) == project }
                section(severalHosts ? "\(project[1]) · \(rows[0].info.hostName)" : project[1], rows, showProject: false)
            }
            if !archived.isEmpty {
                DisclosureGroup(isExpanded: $showArchived) {
                    ForEach(archived, id: \.id) { row in
                        threadButton(row, showProject: true)
                    }
                } label: {
                    Text("Archived (\(archived.count))")
                        .font(.caption).fontWeight(.semibold).foregroundStyle(.secondary)
                }
                .padding(.horizontal, 8).padding(.top, 10)
            }
        }
        .padding(.horizontal, 8)
        .padding(.vertical, 6)
        .alert(
            "Rename thread",
            isPresented: Binding(get: { renaming != nil }, set: { if !$0 { renaming = nil } }),
            presenting: renaming
        ) { row in
            TextField("Title", text: $renameText)
            Button("Cancel", role: .cancel) { renaming = nil }
            Button("Rename") {
                let title = renameText.trimmingCharacters(in: .whitespacesAndNewlines)
                if !title.isEmpty { actions.rename(row.id, title) }
                renaming = nil
            }
        }
        .confirmationDialog(
            "Delete “\(deleting?.title ?? "this thread")”?",
            isPresented: Binding(get: { deleting != nil }, set: { if !$0 { deleting = nil } }),
            presenting: deleting
        ) { row in
            Button("Delete", role: .destructive) { actions.delete(row.id) }
        } message: { row in
            Text(row.info.branch != nil
                 ? "This removes the thread, its worktree branch (\(row.info.branch!)), and its checkpoint refs."
                 : "This removes the thread and its checkpoint refs.")
        }
    }

    private func key(_ row: ThreadRow) -> [String] { [row.info.hostId, row.info.projectName] }

    @ViewBuilder private func section(_ title: String, _ threads: [ThreadRow], showProject: Bool) -> some View {
        Text(title)
            .font(.caption).fontWeight(.semibold).foregroundStyle(.secondary)
            .padding(.horizontal, 8).padding(.top, 10).padding(.bottom, 2)
        ForEach(threads, id: \.id) { row in
            threadButton(row, showProject: showProject)
        }
    }

    @ViewBuilder private func threadButton(_ row: ThreadRow, showProject: Bool) -> some View {
        let selected = selection == row.id
        Button { actions.select(row.id) } label: {
            ThreadRowView(row: row, showProject: showProject, showHost: showProject && severalHosts)
                .padding(.horizontal, 8)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(selected ? AnyShapeStyle(.selection.opacity(0.9)) : AnyShapeStyle(.clear), in: RoundedRectangle(cornerRadius: 7))
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityAddTraits(selected ? .isSelected : [])
        .contextMenu {
            Button(row.pinned ? "Unpin" : "Pin") { actions.pin(row.id, !row.pinned) }
            Button("Rename…") {
                renameText = row.title
                renaming = row
            }
            Button(row.archived ? "Unarchive" : "Archive") {
                actions.archive(row.id, !row.archived)
            }
            .disabled(row.state != .idle && !row.archived)
            Divider()
            Button("Delete…", role: .destructive) { deleting = row }
                .disabled(row.state != .idle)
        }
        ForEach(row.reviews, id: \.messageId) { review in
            Button { actions.select(review.threadId) } label: {
                Label(review.label, systemImage: "arrow.turn.down.right")
                    .font(.caption)
                    .lineLimit(2)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(.leading, 16)
                    .padding(.vertical, 4)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .foregroundStyle(Color.accentColor)
        }
    }
}

struct ThreadRowView: View {
    let row: ThreadRow
    let showProject: Bool
    let showHost: Bool

    var body: some View {
        VStack(alignment: .leading, spacing: 3) {
            HStack(alignment: .firstTextBaseline, spacing: 6) {
                if row.pinned {
                    Image(systemName: "pin.fill").font(.caption2).foregroundStyle(.secondary)
                }
                Text(row.title).lineLimit(1)
                Spacer(minLength: 4)
                switch row.state {
                case .idle:
                    Text(shortAge(row.updatedAt)).font(.caption).foregroundStyle(.tertiary).monospacedDigit()
                case .running:
                    ProgressView().controlSize(.mini)
                        .alignmentGuide(.firstTextBaseline) { $0[.bottom] - 2 }
                case .waiting:
                    Image(systemName: "hand.raised.fill").font(.caption).foregroundStyle(.orange)
                }
            }
            Text(detail).font(.caption).foregroundStyle(.secondary).lineLimit(1)
        }
        .padding(.vertical, 3)
    }

    private var detail: String {
        let who = "\(row.info.accountName) · \(row.info.modelName)"
        let place = showHost ? "\(row.info.projectName) on \(row.info.hostName)" : row.info.projectName
        return showProject ? "\(place) · \(who)" : who
    }
}

/// "now", "5m", "3h", "2d": how long ago, for a narrow column.
func shortAge(_ unixMs: Int64) -> String {
    let seconds = max(0, Int(Date().timeIntervalSince1970) - Int(unixMs / 1000))
    switch seconds {
    case ..<60: return "now"
    case ..<3600: return "\(seconds / 60)m"
    case ..<86400: return "\(seconds / 3600)h"
    default: return "\(seconds / 86400)d"
    }
}

/// The hosts this device is enrolled with, whether each is reachable, and a way to add one.
struct HostList: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        HostListContent(
            hosts: model.hosts,
            unpairedDeclaredHosts: model.unpairedDeclaredHosts,
            managed: model.declaredHosts.managed,
            onForget: { model.forget(host: $0) },
            onAddHost: { model.addingHost = true },
            onEnrollDeclared: { host in
                model.addingHost = true
                model.enroll(server: host.address, label: Platform.deviceName)
            }
        )
    }
}

/// Pure presentation view for the sidebar host footer.
struct HostListContent: View {
    let hosts: [HostView]
    var unpairedDeclaredHosts: [DeclaredHost] = []
    var managed = false
    var onForget: (String) -> Void = { _ in }
    var onAddHost: () -> Void = {}
    var onEnrollDeclared: (DeclaredHost) -> Void = { _ in }
    @State private var forgetting: HostView?

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            ForEach(hosts, id: \.id) { host in
                HStack(spacing: 8) {
                    Circle().fill(color(host.connection.state)).frame(width: 7, height: 7)
                    Text(host.name).font(.callout).lineLimit(1)
                    Spacer(minLength: 4)
                    if let conf = host.catalog?.confinement, !conf.isEmpty {
                        Text(conf == "unconfined" ? "UNCONFINED" : conf)
                            .font(.caption2)
                            .foregroundStyle(conf == "unconfined" ? .red : .secondary)
                            .lineLimit(1)
                    }
                    Text(label(host.connection)).font(.caption).foregroundStyle(.secondary).lineLimit(1)
                }
                .help(host.address)
                .contentShape(Rectangle())
                .contextMenu {
                    Button("Forget \(host.name)…") { forgetting = host }
                }
            }
            ForEach(unpairedDeclaredHosts, id: \.address) { host in
                HStack(spacing: 8) {
                    Circle().strokeBorder(.secondary, lineWidth: 1.5).frame(width: 7, height: 7)
                    Text(host.name).font(.callout).foregroundStyle(.secondary).lineLimit(1)
                    Spacer(minLength: 4)
                    Button("Enroll") { onEnrollDeclared(host) }
                        .buttonStyle(.bordered)
                        .controlSize(.mini)
                }
                .help(host.address)
            }
            if !managed {
                Button(action: onAddHost) { Label("Add a host…", systemImage: "plus") }
                    .buttonStyle(.plain).font(.caption).foregroundStyle(.secondary)
            }
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 9)
        .background(.bar)
        .overlay(alignment: .top) { Divider() }
        .confirmationDialog(
            "Forget \(forgetting?.name ?? "this host")?",
            isPresented: Binding(get: { forgetting != nil }, set: { if !$0 { forgetting = nil } }),
            presenting: forgetting
        ) { host in
            Button("Forget", role: .destructive) { onForget(host.id) }
        } message: { _ in
            Text("Its threads leave this \(Platform.deviceKind)'s list; nothing on the host is deleted. To use it again, enroll again.")
        }
    }
}

private func color(_ state: ConnectionState) -> Color {
    switch state {
    case .online: .green
    case .connecting: .yellow
    case .offline: .gray
    case .refused: .red
    }
}

private func label(_ connection: ConnectionView) -> String {
    switch connection.state {
    case .online: ""
    case .connecting: "connecting…"
    case .offline: "offline"
    case .refused: connection.message ?? "refused"
    }
}

/// The phone's hosts, as a sheet: each with its state and address, a way to forget one, and a
/// way to add one.
struct HostsSheet: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    @State private var forgetting: HostView?

    var body: some View {
        NavigationStack {
            List {
                ForEach(model.hosts, id: \.id) { host in
                    HStack(spacing: 10) {
                        Circle().fill(color(host.connection.state)).frame(width: 9, height: 9)
                        VStack(alignment: .leading, spacing: 2) {
                            Text(host.name)
                            Text(host.address).font(.caption).foregroundStyle(.secondary)
                        }
                        Spacer()
                        Text(label(host.connection)).font(.callout).foregroundStyle(.secondary)
                    }
                    .swipeActions {
                        Button("Forget", role: .destructive) { forgetting = host }
                    }
                    .accessibilityIdentifier("host.\(host.name)")
                }
                Button {
                    // One sheet at a time: this one goes before the enrollment screen comes.
                    dismiss()
                    model.addingHost = true
                } label: { Label("Add a host…", systemImage: "plus") }
            }
            .navigationTitle("Hosts")
            .inlineTitle()
            .toolbar { ToolbarItem(placement: .confirmationAction) { Button("Done") { dismiss() } } }
            .confirmationDialog(
                "Forget \(forgetting?.name ?? "this host")?",
                isPresented: Binding(get: { forgetting != nil }, set: { if !$0 { forgetting = nil } }),
                titleVisibility: .visible,
                presenting: forgetting
            ) { host in
                Button("Forget", role: .destructive) { model.forget(host: host.id) }
            } message: { _ in
                Text("Its threads leave this \(Platform.deviceKind)'s list; nothing on the host is deleted. To use it again, enroll again.")
            }
        }
        .presentationDetents([.medium, .large])
    }
}
