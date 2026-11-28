import SwiftUI

struct RootView: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        Group {
            switch model.phase {
            case .setup, .enrolling: EnrolView()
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
    @State private var creating = false

    var body: some View {
        @Bindable var model = model
        NavigationSplitView {
            List(selection: $model.selection) {
                ForEach(model.shell?.threads ?? [], id: \.id) { row in
                    ThreadRowView(row: row).tag(row.id)
                }
            }
            .navigationSplitViewColumnWidth(min: 220, ideal: 260)
            .safeAreaInset(edge: .bottom) { ConnectionBadge(connection: model.connection) }
            .toolbar {
                Button { creating = true } label: { Label("New Thread", systemImage: "square.and.pencil") }
                    .disabled(model.shell == nil)
            }
        } detail: {
            if let thread = model.thread {
                ThreadDetailView(thread: thread)
            } else {
                ContentUnavailableView("No thread selected", systemImage: "text.bubble",
                                       description: Text("Pick a thread, or start one with ⌘N."))
            }
        }
        .sheet(isPresented: $creating) { NewThreadSheet() }
        .background { Button("") { creating = true }.keyboardShortcut("n").hidden() }
    }
}

struct ThreadRowView: View {
    let row: ThreadRow

    var body: some View {
        HStack(spacing: 8) {
            Group {
                switch row.state {
                case .idle: Image(systemName: "circle").foregroundStyle(.tertiary)
                case .running: ProgressView().controlSize(.small)
                case .waiting: Image(systemName: "hand.raised.fill").foregroundStyle(.orange)
                }
            }
            .frame(width: 16)
            VStack(alignment: .leading, spacing: 2) {
                Text(row.title).lineLimit(1)
                Text(row.projectName).font(.caption).foregroundStyle(.secondary).lineLimit(1)
            }
        }
        .padding(.vertical, 2)
    }
}

struct ConnectionBadge: View {
    let connection: ConnectionView

    var body: some View {
        HStack(spacing: 6) {
            Circle().fill(color).frame(width: 8, height: 8)
            Text(label).font(.caption).foregroundStyle(.secondary).lineLimit(2)
            Spacer()
        }
        .padding(10)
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
