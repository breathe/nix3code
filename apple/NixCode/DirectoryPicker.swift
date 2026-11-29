import SwiftUI

/// Browse the server's folders and choose one. Recent projects are one click away.
struct DirectoryPicker: View {
    @Environment(AppModel.self) private var model
    let host: String
    let hostName: String
    let start: String?
    let recent: [ProjectView]
    let choose: (String) -> Void
    @State private var listing: DirListingView?
    @State private var typed = ""
    @State private var filter = ""

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack(spacing: 6) {
                Button { go(listing?.parent) } label: { Image(systemName: "chevron.up") }
                    .disabled(listing?.parent == nil)
                    .help("Up one folder")
                    .accessibilityLabel("Up one folder")
                Button { go(nil) } label: { Image(systemName: "house") }
                    .help("Home folder")
                    .accessibilityLabel("Home folder")
                TextField("Path on \(hostName)", text: $typed)
                    .textFieldStyle(.roundedBorder)
                    .font(.system(.callout, design: .monospaced))
                    .onSubmit { go(typed) }
                    .noAutocapitalization()
            }
            .padding(10)

            if !recent.isEmpty {
                ScrollView(.horizontal, showsIndicators: false) {
                    HStack(spacing: 6) {
                        Text("Recent").font(.caption).foregroundStyle(.secondary)
                        ForEach(recent, id: \.id) { project in
                            Button(project.name) { choose(project.path) }
                                .controlSize(.small)
                                .help(project.path)
                        }
                    }
                    .padding(.horizontal, 10)
                }
                .padding(.bottom, 8)
            }
            Divider()

            List {
                ForEach(shown, id: \.self) { name in
                    Button { go(child(name)) } label: {
                        HStack {
                            Image(systemName: "folder").foregroundStyle(.tint)
                            Text(name)
                            Spacer()
                            Image(systemName: "chevron.right").font(.caption2).foregroundStyle(.tertiary)
                        }
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .accessibilityIdentifier("folder.\(name)")
                }
            }
            .listStyle(.plain)
            .overlay {
                if listing == nil {
                    ProgressView()
                } else if shown.isEmpty {
                    Text(filter.isEmpty ? "No folders inside" : "No folder matches").foregroundStyle(.secondary)
                }
            }

            Divider()
            HStack {
                TextField("Filter", text: $filter).textFieldStyle(.roundedBorder).frame(width: 140)
                Spacer()
                Button("Choose \(listing.map { last($0.display) } ?? "")") { if let listing { choose(listing.path) } }
                    .keyboardShortcut(.defaultAction)
                    .disabled(listing == nil)
            }
            .padding(10)
        }
        .panelSize(width: 440, height: 420)
        .task { go(start) }
    }

    private var shown: [String] {
        let dirs = listing?.dirs ?? []
        return filter.isEmpty ? dirs : dirs.filter { $0.localizedCaseInsensitiveContains(filter) }
    }

    private func child(_ name: String) -> String {
        guard let path = listing?.path else { return name }
        return path.hasSuffix("/") ? path + name : path + "/" + name
    }

    private func last(_ display: String) -> String {
        display.split(separator: "/").last.map(String.init) ?? display
    }

    private func go(_ path: String?) {
        Task {
            guard let next = await model.listDir(host: host, path) else { return }
            listing = next
            typed = next.display
            filter = ""
        }
    }
}
