import SwiftUI

/// Under a turn: what it changed, which opens the diff.
struct ChangesRow: View {
    let changes: ChangesView
    let loadDiff: () async -> [FileDiffView]?
    @State private var showing = false
    @State private var files: [FileDiffView]?

    var body: some View {
        Button {
            files = nil
            showing = true
        } label: {
            HStack(spacing: 6) {
                Image(systemName: "doc.on.doc")
                Text(changes.summary)
                if changes.added > 0 { Text("+\(changes.added)").foregroundStyle(.green) }
                if changes.removed > 0 { Text("−\(changes.removed)").foregroundStyle(.red) }
            }
            .font(.callout)
            .padding(.horizontal, 10).padding(.vertical, 5)
            .background(.quaternary, in: RoundedRectangle(cornerRadius: 8))
        }
        .buttonStyle(.plain)
        .help("Show what this turn changed")
        .accessibilityIdentifier("turn.changes")
        .sheet(isPresented: $showing) {
            TurnDiffSheet(files: files)
                .task { files = await loadDiff() ?? [] }
        }
    }
}

/// Pure presentation view for a turn's file diffs (used by `TurnDiffView`, `ChangesRow`, and `#Preview`).
struct TurnDiffSheet: View {
    @Environment(\.dismiss) private var dismiss
    let files: [FileDiffView]?

    var body: some View {
        NavigationStack {
            Group {
                if let files {
                    ScrollView([.vertical]) {
                        LazyVStack(alignment: .leading, spacing: 16) {
                            ForEach(files, id: \.path) { FileDiffSection(file: $0) }
                        }
                        .padding(16)
                    }
                } else {
                    ProgressView().frame(maxWidth: .infinity, maxHeight: .infinity)
                }
            }
            .navigationTitle("Changes")
            .inlineTitle()
            .toolbar {
                ToolbarItem(placement: .confirmationAction) { Button("Done") { dismiss() } }
            }
        }
        .panelSize(width: 820, height: 640)
    }
}

/// Thin `AppModel` wrapper used by `Snapshot.swift` to render the diff panel alone.
struct TurnDiffView: View {
    @Environment(AppModel.self) private var model
    let threadId: String
    let turnId: String
    @State private var files: [FileDiffView]?

    var body: some View {
        TurnDiffSheet(files: files)
            .task { files = await model.turnDiff(thread: threadId, turn: turnId) ?? [] }
    }
}

struct FileDiffSection: View {
    let file: FileDiffView
    /// The section's width, so a short line's color still spans it.
    @State private var width: CGFloat = 0

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack(spacing: 8) {
                Text(kind).font(.caption).fontWeight(.semibold)
                    .padding(.horizontal, 6).padding(.vertical, 2)
                    .background(kindColor.opacity(0.18), in: Capsule())
                    .foregroundStyle(kindColor)
                Text(file.oldPath.map { "\($0) → \(file.path)" } ?? file.path)
                    .font(.callout.monospaced()).lineLimit(1).truncationMode(.middle)
                Spacer()
                if let added = file.added, added > 0 { Text("+\(added)").foregroundStyle(.green) }
                if let removed = file.removed, removed > 0 { Text("−\(removed)").foregroundStyle(.red) }
            }
            .font(.caption)
            .padding(8)
            .background(.quaternary.opacity(0.6))
            if file.tooLarge {
                Text("Too large to show.").font(.callout).foregroundStyle(.secondary).padding(8)
            } else {
                // Long lines scroll sideways rather than wrap, as code does.
                ScrollView(.horizontal) {
                    VStack(alignment: .leading, spacing: 0) {
                        ForEach(Array(file.lines.enumerated()), id: \.offset) { DiffLine(line: $0.element) }
                    }
                    .frame(minWidth: width, alignment: .leading)
                }
                .onGeometryChange(for: CGFloat.self) { $0.size.width } action: { width = $0 }
            }
        }
        .clipShape(RoundedRectangle(cornerRadius: 8))
        .overlay(RoundedRectangle(cornerRadius: 8).stroke(.quaternary))
    }

    private var kind: String {
        switch file.change {
        case .added: "Added"
        case .modified: "Modified"
        case .deleted: "Deleted"
        case .renamed: "Renamed"
        }
    }

    private var kindColor: Color {
        switch file.change {
        case .added: .green
        case .modified: .blue
        case .deleted: .red
        case .renamed: .orange
        }
    }
}

struct DiffLine: View {
    let line: DiffLineView

    var body: some View {
        HStack(spacing: 0) {
            number(line.old)
            number(line.new)
            Text(marker + line.text)
                .foregroundStyle(line.kind == .hunk || line.kind == .note ? .secondary : .primary)
                .padding(.leading, 6)
                .fixedSize()
        }
        .font(.system(.caption, design: .monospaced))
        .padding(.vertical, 1)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(background)
    }

    private func number(_ n: UInt32?) -> some View {
        Text(n.map(String.init) ?? "")
            .foregroundStyle(.tertiary)
            .frame(width: 40, alignment: .trailing)
    }

    private var marker: String {
        switch line.kind {
        case .added: "+"
        case .removed: "-"
        case .context: " "
        case .hunk, .note: ""
        }
    }

    private var background: Color {
        switch line.kind {
        case .added: .green.opacity(0.12)
        case .removed: .red.opacity(0.12)
        case .hunk: .blue.opacity(0.08)
        case .context, .note: .clear
        }
    }
}
