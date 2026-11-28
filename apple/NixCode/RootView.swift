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

    var body: some View {
        @Bindable var model = model
        NavigationSplitView {
            Sidebar()
                .navigationSplitViewColumnWidth(min: 240, ideal: 280)
                .toolbar {
                    Button { model.composing = true } label: { Label("New Thread", systemImage: "square.and.pencil") }
                        .keyboardShortcut("n")
                        .help("New thread (⌘N)")
                        .disabled(model.shell == nil)
                }
        } detail: {
            if model.composing {
                DraftView()
            } else if let thread = model.thread {
                ThreadDetailView(thread: thread)
            } else {
                ContentUnavailableView("No thread selected", systemImage: "text.bubble",
                                       description: Text("Pick a thread, or start one with ⌘N."))
            }
        }
    }
}

/// Threads that need attention first, then the rest under their projects.
struct Sidebar: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        let threads = model.shell?.threads ?? []
        return ScrollView { SidebarRows() }
        .overlay {
            if threads.isEmpty, model.shell != nil {
                ContentUnavailableView("No threads yet", systemImage: "square.and.pencil", description: Text("Start one with ⌘N."))
            }
        }
        .safeAreaInset(edge: .bottom) { HostBadge(name: model.hostName, connection: model.connection) }
    }

}

/// The sidebar's rows: threads that need attention first, then the rest under their projects.
/// Drawn by hand rather than as a List, so rows can carry what they need and
/// `scripts/render-app` can draw them.
struct SidebarRows: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        let threads = model.shell?.threads ?? []
        let waiting = threads.filter { $0.state == .waiting }
        let running = threads.filter { $0.state == .running }
        let idle = threads.filter { $0.state == .idle }
        // Projects in the order of their most recent thread.
        var projects: [String] = []
        for row in idle where !projects.contains(row.info.projectName) { projects.append(row.info.projectName) }

        return VStack(alignment: .leading, spacing: 2) {
            if !waiting.isEmpty { section("Waiting on you", waiting, showProject: true) }
            if !running.isEmpty { section("Working", running, showProject: true) }
            ForEach(projects, id: \.self) { project in
                section(project, idle.filter { $0.info.projectName == project }, showProject: false)
            }
        }
        .padding(.horizontal, 8)
        .padding(.vertical, 6)
    }

    @ViewBuilder private func section(_ title: String, _ threads: [ThreadRow], showProject: Bool) -> some View {
        Text(title)
            .font(.caption).fontWeight(.semibold).foregroundStyle(.secondary)
            .padding(.horizontal, 8).padding(.top, 10).padding(.bottom, 2)
        ForEach(threads, id: \.id) { row in
            let selected = model.selection == row.id
            Button { model.selection = row.id } label: {
                ThreadRowView(row: row, showProject: showProject)
                    .padding(.horizontal, 8)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(selected ? AnyShapeStyle(.selection.opacity(0.9)) : AnyShapeStyle(.clear), in: RoundedRectangle(cornerRadius: 7))
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityAddTraits(selected ? .isSelected : [])
        }
    }
}

struct ThreadRowView: View {
    let row: ThreadRow
    let showProject: Bool

    var body: some View {
        VStack(alignment: .leading, spacing: 3) {
            HStack(alignment: .firstTextBaseline, spacing: 6) {
                Text(row.title).lineLimit(1)
                Spacer(minLength: 4)
                switch row.state {
                case .idle:
                    Text(shortAge(row.updatedAt)).font(.caption).foregroundStyle(.tertiary).monospacedDigit()
                case .running:
                    ProgressView().controlSize(.mini)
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
        return showProject ? "\(row.info.projectName) · \(who)" : who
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

/// The server this window talks to, and whether it is reachable.
struct HostBadge: View {
    let name: String
    let connection: ConnectionView

    var body: some View {
        HStack(spacing: 8) {
            Image(systemName: "server.rack").foregroundStyle(.secondary)
            VStack(alignment: .leading, spacing: 1) {
                Text(name).font(.callout).lineLimit(1)
                HStack(spacing: 5) {
                    Circle().fill(color).frame(width: 7, height: 7)
                    Text(label).font(.caption).foregroundStyle(.secondary).lineLimit(2)
                }
            }
            Spacer()
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 8)
        .background(.bar)
        .overlay(alignment: .top) { Divider() }
    }

    private var color: Color {
        switch connection.state {
        case .online: .green
        case .connecting: .yellow
        case .offline: .gray
        case .refused: .red
        }
    }

    private var label: String {
        switch connection.state {
        case .online: "Connected"
        case .connecting: "Connecting…"
        case .offline: "Offline, retrying"
        case .refused: connection.message ?? "Refused by the server"
        }
    }
}
