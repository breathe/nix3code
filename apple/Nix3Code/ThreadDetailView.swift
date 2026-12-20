import SwiftUI

/// Actions a pure thread view can invoke, decoupled from `AppModel` for offline `#Preview`s.
struct ThreadActions {
    var send: (String) -> Void = { _ in }
    var interrupt: () -> Void = {}
    var unqueue: (String) -> Void = { _ in }
    var respond: (String, Bool) -> Void = { _, _ in }
    var rollback: (String) -> Void = { _ in }
    var loadDiff: (String) async -> [FileDiffView]? = { _ in [] }
}

/// Thin `AppModel` binding for a thread.
struct ThreadDetailView: View {
    @Environment(AppModel.self) private var model
    let thread: ThreadView

    var body: some View {
        ThreadContentView(
            thread: thread,
            actions: ThreadActions(
                send: { model.send($0) },
                interrupt: { model.interrupt() },
                unqueue: { model.unqueue($0) },
                respond: { model.respond($0, allow: $1) },
                rollback: { model.rollbackTurn(thread: thread.id, turn: $0, toBefore: true) },
                loadDiff: { await model.turnDiff(thread: thread.id, turn: $0) }
            )
        )
    }
}

/// Pure, value-driven thread view: its turns and items, approval cards, diffs, and composer.
struct ThreadContentView: View {
    let thread: ThreadView
    var actions = ThreadActions()
    /// Only auto-scroll as text streams while the user is already near the bottom.
    @State private var atBottom = true

    var body: some View {
        VStack(spacing: 0) {
            ThreadHeader(info: thread.info, host: thread.info.hostName)
            Divider()
            ScrollViewReader { scroll in
                ScrollView {
                    LazyVStack(alignment: .leading, spacing: 14) {
                        ForEach(thread.turns, id: \.id) { turn in
                            TurnSection(
                                threadIdle: thread.state == .idle,
                                turn: turn,
                                items: thread.items.filter { $0.turnId == turn.id },
                                requests: thread.requests,
                                onRespond: actions.respond,
                                onRollback: { actions.rollback(turn.id) },
                                onLoadDiff: { await actions.loadDiff(turn.id) }
                            )
                        }
                        ForEach(thread.queued, id: \.id) { message in
                            QueuedRow(message: message, onUnqueue: { actions.unqueue(message.id) })
                        }
                        Color.clear.frame(height: 1).id("end")
                    }
                    .padding(20)
                    .frame(maxWidth: 860, alignment: .leading)
                    .frame(maxWidth: .infinity)
                    .textSelection(.enabled)
                }
                .scrollDismissesKeyboard(.interactively)
                .onScrollGeometryChange(for: Bool.self) { geo in
                    let maxOffset = max(0, geo.contentSize.height - geo.containerSize.height)
                    return geo.contentOffset.y >= maxOffset - 48
                } action: { _, nearBottom in
                    atBottom = nearBottom
                }
                .onChange(of: thread.id) {
                    atBottom = true
                    scroll.scrollTo("end", anchor: .bottom)
                }
                .onChange(of: thread.turns.count) {
                    atBottom = true
                    scroll.scrollTo("end", anchor: .bottom)
                }
                .onChange(of: thread) {
                    if atBottom { scroll.scrollTo("end", anchor: .bottom) }
                }
                .onAppear { scroll.scrollTo("end", anchor: .bottom) }
            }
            ThreadComposer(
                running: thread.state != .idle,
                info: thread.info,
                onSend: actions.send,
                onInterrupt: actions.interrupt
            )
        }
        .navigationTitle(thread.title)
        .inlineTitle()
    }
}

/// Where the thread runs and with what.
struct ThreadHeader: View {
    let info: ThreadInfo
    let host: String

    var body: some View {
        // Scrolls sideways when the window or the phone is too narrow for all of it.
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 14) {
                Label(host, systemImage: "server.rack")
                Label(info.addDirs.isEmpty ? info.projectName : "\(info.projectName) +\(info.addDirs.count)", systemImage: "folder")
                    .help(([info.projectPath] + info.addDirs).joined(separator: "\n"))
                if let branch = info.branch {
                    Label(branch, systemImage: "arrow.triangle.branch").help("This thread's own worktree")
                }
                Label(info.accountName, systemImage: "person.crop.circle")
                Label(info.modelName, systemImage: "cpu")
            }
            .fixedSize()
            .padding(.horizontal, 20)
            .padding(.vertical, 7)
        }
        .labelStyle(.titleAndIcon)
        .font(.callout)
        .foregroundStyle(.secondary)
        .lineLimit(1)
    }
}

struct TurnSection: View {
    let threadIdle: Bool
    let turn: TurnView
    let items: [ItemView]
    let requests: [RequestView]
    var onRespond: (String, Bool) -> Void = { _, _ in }
    var onRollback: () -> Void = {}
    var onLoadDiff: () async -> [FileDiffView]? = { [] }
    @State private var confirmingRollback = false

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            if let heading = turn.heading {
                Label(heading, systemImage: "arrow.clockwise")
                    .font(.caption).foregroundStyle(.secondary)
            }
            ForEach(items, id: \.id) { item in
                ItemRow(
                    item: item,
                    request: requests.first { $0.itemId == item.id && $0.state == .pending },
                    onRespond: onRespond
                )
            }
            // Approvals not tied to a shown tool call.
            ForEach(requests.filter { r in r.state == .pending && !items.contains { $0.id == r.itemId } && r.itemId == nil }, id: \.id) { request in
                ApprovalCard(request: request, onRespond: { onRespond(request.id, $0) })
            }
            if let note = turn.note {
                Label(note, systemImage: turn.state == .failed ? "exclamationmark.triangle" : "stop.circle")
                    .font(.callout).foregroundStyle(turn.state == .failed ? .red : .secondary)
            }
            if turn.changes != nil || turn.rolledBack || (turn.canRollback && threadIdle) {
                HStack(spacing: 10) {
                    if let changes = turn.changes {
                        ChangesRow(changes: changes, loadDiff: onLoadDiff)
                    }
                    if turn.rolledBack {
                        Label("Rolled back", systemImage: "arrow.uturn.backward")
                            .font(.caption).foregroundStyle(.secondary)
                    } else if turn.canRollback && threadIdle && turn.changes != nil {
                        Button { confirmingRollback = true } label: {
                            Label("Restore", systemImage: "arrow.uturn.backward")
                                .font(.callout)
                        }
                        .buttonStyle(.plain)
                        .foregroundStyle(.secondary)
                        .help("Restore files to before this turn")
                        .accessibilityIdentifier("turn.rollback")
                    }
                }
            }
            footer
        }
        .confirmationDialog(
            "Restore files to before this turn?",
            isPresented: $confirmingRollback
        ) {
            Button("Restore", role: .destructive, action: onRollback)
        } message: {
            Text("The working directory will be restored to its pre-turn checkpoint snapshot (HEAD and ignored files are untouched).")
        }
    }

    /// How long the turn has run or ran, and what it cost.
    @ViewBuilder private var footer: some View {
        if turn.state == .running {
            TimelineView(.periodic(from: .now, by: 1)) { context in
                HStack(spacing: 6) {
                    ProgressView().controlSize(.mini)
                    Text("Working · \(duration(from: turn.startedAt, to: Int64(context.date.timeIntervalSince1970 * 1000)))")
                }
            }
            .font(.caption).foregroundStyle(.secondary)
        } else if let ended = turn.endedAt {
            let cost = turn.costUsd.map { " · $" + String(format: $0 < 0.01 ? "%.4f" : "%.2f", $0) } ?? ""
            Text("\(duration(from: turn.startedAt, to: ended))\(cost)")
                .font(.caption).foregroundStyle(.tertiary)
        }
    }
}

/// "8s", "2m 05s".
func duration(from start: Int64, to end: Int64) -> String {
    let seconds = max(0, Int((end - start) / 1000))
    return seconds < 60 ? "\(seconds)s" : "\(seconds / 60)m \(String(format: "%02d", seconds % 60))s"
}

/// A message sent while an agent is working: it becomes the next turn. It can be withdrawn.
struct QueuedRow: View {
    let message: QueuedView
    var onUnqueue: () -> Void = {}

    var body: some View {
        VStack(alignment: .trailing, spacing: 3) {
            Text(message.text)
                .padding(.horizontal, 12).padding(.vertical, 8)
                .background(.quaternary.opacity(0.3), in: RoundedRectangle(cornerRadius: 12))
                .overlay(RoundedRectangle(cornerRadius: 12).strokeBorder(.quaternary, style: StrokeStyle(lineWidth: 1, dash: [4, 3])))
                .foregroundStyle(.secondary)
            HStack(spacing: 6) {
                Label("Queued", systemImage: "clock").font(.caption).foregroundStyle(.secondary)
                Button(action: onUnqueue) { Image(systemName: "xmark.circle.fill") }
                    .buttonStyle(.plain).foregroundStyle(.secondary)
                    .help("Don't send this")
                    .accessibilityLabel("Remove queued message")
            }
        }
        .frame(maxWidth: 620, alignment: .trailing)
        .frame(maxWidth: .infinity, alignment: .trailing)
    }
}

struct ItemRow: View {
    let item: ItemView
    let request: RequestView?
    var onRespond: (String, Bool) -> Void = { _, _ in }

    var body: some View {
        switch item.kind {
        case .user:
            Text(item.text)
                .padding(.horizontal, 12).padding(.vertical, 8)
                .background(.quaternary.opacity(0.6), in: RoundedRectangle(cornerRadius: 12))
                .frame(maxWidth: 620, alignment: .trailing)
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
                if let request { ApprovalCard(request: request, onRespond: { onRespond(request.id, $0) }) }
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
    let request: RequestView
    var onRespond: (Bool) -> Void = { _ in }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Label("Approval needed for \(request.toolName)", systemImage: "hand.raised.fill")
                .font(.headline).foregroundStyle(.orange)
            if !request.summary.isEmpty { Text(request.summary).font(.callout) }
            Code(text: request.input)
            HStack(spacing: 10) {
                Button("Deny") { onRespond(false) }
                    .buttonStyle(.bordered)
                Button("Allow") { onRespond(true) }.keyboardShortcut(.defaultAction)
                    .buttonStyle(.borderedProminent)
            }
            #if os(iOS)
            .controlSize(.large)
            #endif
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

/// The message box: text above, a row of choices and the send button below.
struct ComposerBox<Choices: View>: View {
    @Binding var text: String
    let prompt: String
    let running: Bool
    let canSend: Bool
    let send: () -> Void
    let stop: () -> Void
    @ViewBuilder let choices: Choices
    @FocusState private var focused: Bool

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            TextField(prompt, text: $text, axis: .vertical)
                .lineLimit(2...12)
                .textFieldStyle(.plain)
                .font(.body)
                .focused($focused)
                .onSubmit { if ready { send() } }
            HStack(spacing: 10) {
                choices
                Spacer()
                if running {
                    Button(action: stop) { Image(systemName: "stop.fill").frame(width: 14, height: 14) }
                        .buttonStyle(.borderedProminent).tint(.red).clipShape(Circle())
                        .help("Stop (⌘.)")
                        .accessibilityLabel("Stop")
                        .keyboardShortcut(".", modifiers: .command)
                }
                // While an agent works, a typed message can still be sent: it queues.
                if !running || ready {
                    Button(action: send) { Image(systemName: "arrow.up").fontWeight(.semibold).frame(width: 14, height: 14) }
                        .buttonStyle(.borderedProminent).clipShape(Circle())
                        .help(running ? "Queue for next turn (⌘↩)" : "Send (⌘↩)")
                        .accessibilityLabel("Send")
                        .keyboardShortcut(.return, modifiers: .command)
                        .disabled(!ready)
                }
            }
        }
        .padding(12)
        .background(.background, in: RoundedRectangle(cornerRadius: 12))
        .overlay(RoundedRectangle(cornerRadius: 12).strokeBorder(.separator))
        .shadow(color: .black.opacity(0.06), radius: 6, y: 2)
        // On the Mac, typing starts at once. On the phone that would raise the keyboard over
        // the thread before it has been read.
        #if os(macOS)
        .onAppear { focused = true }
        #endif
    }

    private var ready: Bool {
        canSend && !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }
}

struct ThreadComposer: View {
    let running: Bool
    let info: ThreadInfo
    var onSend: (String) -> Void = { _ in }
    var onInterrupt: () -> Void = {}
    @State private var text = ""

    var body: some View {
        ComposerBox(text: $text, prompt: "Reply…", running: running, canSend: true, send: send, stop: onInterrupt) {
            Text("\(info.accountName) · \(info.modelName)").font(.callout).foregroundStyle(.secondary).lineLimit(1)
        }
        .frame(maxWidth: 860)
        .padding(.horizontal, 20)
        .padding(.bottom, 14)
        .padding(.top, 6)
        .frame(maxWidth: .infinity)
    }

    private func send() {
        onSend(text.trimmingCharacters(in: .whitespacesAndNewlines))
        text = ""
    }
}
