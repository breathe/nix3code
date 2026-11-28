import SwiftUI

/// One thread: its turns and their items, approval cards, and the composer.
struct ThreadDetailView: View {
    @Environment(AppModel.self) private var model
    let thread: ThreadView

    var body: some View {
        VStack(spacing: 0) {
            ScrollViewReader { scroll in
                ScrollView {
                    LazyVStack(alignment: .leading, spacing: 14) {
                        ForEach(thread.turns, id: \.id) { turn in
                            TurnSection(turn: turn, items: thread.items.filter { $0.turnId == turn.id },
                                        requests: thread.requests)
                        }
                        Color.clear.frame(height: 1).id("end")
                    }
                    .padding(20)
                    .textSelection(.enabled)
                }
                .onChange(of: thread) { scroll.scrollTo("end", anchor: .bottom) }
                .onAppear { scroll.scrollTo("end", anchor: .bottom) }
            }
            Divider()
            Composer(running: thread.state != .idle)
        }
        .navigationTitle(thread.title)
    }
}

struct TurnSection: View {
    let turn: TurnView
    let items: [ItemView]
    let requests: [RequestView]

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            if turn.isContinuation {
                Label("Continued after the server restarted", systemImage: "arrow.clockwise")
                    .font(.caption).foregroundStyle(.secondary)
            }
            ForEach(items, id: \.id) { item in
                ItemRow(item: item, request: requests.first { $0.itemId == item.id && $0.state == .pending })
            }
            // Approvals not tied to a shown tool call.
            ForEach(requests.filter { r in r.state == .pending && !items.contains { $0.id == r.itemId } && r.itemId == nil }, id: \.id) {
                ApprovalCard(request: $0)
            }
            if let note = turn.note {
                Label(note, systemImage: turn.state == .failed ? "exclamationmark.triangle" : "stop.circle")
                    .font(.callout).foregroundStyle(turn.state == .failed ? .red : .secondary)
            }
        }
    }
}

struct ItemRow: View {
    let item: ItemView
    let request: RequestView?

    var body: some View {
        switch item.kind {
        case .user:
            Text(item.text)
                .padding(10)
                .background(.tint.opacity(0.12), in: RoundedRectangle(cornerRadius: 10))
                .frame(maxWidth: .infinity, alignment: .trailing)
        case .assistant:
            VStack(alignment: .leading, spacing: 4) {
                MarkdownView(blocks: item.blocks)
                if item.state == .aborted { Text("(cut short)").font(.caption).foregroundStyle(.secondary) }
            }
        case .thinking:
            DisclosureGroup {
                Text(item.text).font(.callout).foregroundStyle(.secondary)
            } label: {
                Label("Thinking", systemImage: "brain").font(.callout).foregroundStyle(.secondary)
            }
        case .tool:
            VStack(alignment: .leading, spacing: 6) {
                ToolRow(item: item)
                if let request { ApprovalCard(request: request) }
            }
        }
    }
}

struct ToolRow: View {
    let item: ItemView

    var body: some View {
        DisclosureGroup {
            VStack(alignment: .leading, spacing: 6) {
                if let input = item.toolInput { Code(text: input) }
                if let result = item.result { Code(text: result, error: item.isError) }
            }
        } label: {
            HStack(spacing: 6) {
                icon
                Text(item.toolName ?? "Tool").fontWeight(.medium)
                Text(item.toolSummary ?? "").foregroundStyle(.secondary).lineLimit(1)
            }
            .font(.callout)
        }
    }

    @ViewBuilder private var icon: some View {
        if item.isError {
            Image(systemName: "xmark.circle.fill").foregroundStyle(.red)
        } else if item.result != nil {
            Image(systemName: "checkmark.circle.fill").foregroundStyle(.green)
        } else if item.state == .aborted {
            Image(systemName: "stop.circle").foregroundStyle(.secondary)
        } else {
            Image(systemName: "wrench.and.screwdriver").foregroundStyle(.secondary)
        }
    }
}

struct ApprovalCard: View {
    @Environment(AppModel.self) private var model
    let request: RequestView

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Label("Claude wants to use \(request.toolName)", systemImage: "hand.raised.fill")
                .font(.headline).foregroundStyle(.orange)
            if !request.summary.isEmpty { Text(request.summary).font(.callout) }
            Code(text: request.input)
            HStack {
                Button("Deny") { model.respond(request.id, allow: false) }
                Button("Allow") { model.respond(request.id, allow: true) }.keyboardShortcut(.defaultAction)
            }
        }
        .padding(12)
        .background(.orange.opacity(0.08), in: RoundedRectangle(cornerRadius: 10))
        .overlay(RoundedRectangle(cornerRadius: 10).strokeBorder(.orange.opacity(0.4)))
    }
}

struct Code: View {
    let text: String
    var error = false

    var body: some View {
        ScrollView(.horizontal) {
            Text(text).font(.system(.callout, design: .monospaced))
                .foregroundStyle(error ? .red : .primary)
                .padding(8)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(.quaternary.opacity(0.5), in: RoundedRectangle(cornerRadius: 6))
    }
}

struct Composer: View {
    @Environment(AppModel.self) private var model
    let running: Bool
    @State private var text = ""

    var body: some View {
        HStack(alignment: .bottom, spacing: 8) {
            TextField("Message Claude", text: $text, axis: .vertical)
                .lineLimit(1...8)
                .textFieldStyle(.plain)
                .padding(8)
                .background(.quaternary.opacity(0.5), in: RoundedRectangle(cornerRadius: 8))
                .onSubmit(send)
            if running {
                Button { model.interrupt() } label: { Image(systemName: "stop.fill") }
                    .help("Stop")
                    .keyboardShortcut(".", modifiers: .command)
            } else {
                Button(action: send) { Image(systemName: "arrow.up") }
                    .keyboardShortcut(.return, modifiers: .command)
                    .disabled(text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
            }
        }
        .padding(12)
    }

    private func send() {
        let t = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !t.isEmpty, !running else { return }
        model.send(t)
        text = ""
    }
}
