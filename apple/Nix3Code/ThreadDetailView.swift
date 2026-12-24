import SwiftUI
import UniformTypeIdentifiers

/// Actions a pure thread view can invoke, decoupled from `AppModel` for offline `#Preview`s.
struct ThreadActions {
    var send: (String, [AttachmentInput]) -> Void = { _, _ in }
    var steer: (String, [AttachmentInput]) -> Void = { _, _ in }
    var interrupt: () -> Void = {}
    var editQueued: (String, String) -> Void = { _, _ in }
    var moveQueued: (String, UInt32) -> Void = { _, _ in }
    var unqueue: (String) -> Void = { _ in }
    var setMode: (String) -> Void = { _ in }
    var respond: (String, Bool) -> Void = { _, _ in }
    var answerQuestions: (String, [String: String]) -> Void = { _, _ in }
    var answerSecret: (String, String?) -> Void = { _, _ in }
    var overrideGuardian: (String) -> Void = { _ in }
    var rename: (String) -> Void = { _ in }
    var pin: (Bool) -> Void = { _ in }
    var archive: () -> Void = {}
    var rollback: (String) -> Void = { _ in }
    var loadDiff: (String) async -> [FileDiffView]? = { _ in [] }
    var searchFiles: (String) async -> [String] = { _ in [] }
    var openTerminal: (() -> Void)? = nil
}

/// Thin `AppModel` binding for a thread.
struct ThreadDetailView: View {
    @Environment(AppModel.self) private var model
    let thread: ThreadView
    @State private var showTerminal = false

    var body: some View {
        ThreadContentView(
            thread: thread,
            actions: ThreadActions(
                send: { model.send($0, attachments: $1) },
                steer: { model.steer($0, attachments: $1) },
                interrupt: { model.interrupt() },
                editQueued: { model.editQueued($0, text: $1) },
                moveQueued: { model.moveQueued($0, to: $1) },
                unqueue: { model.unqueue($0) },
                setMode: { model.setThreadMode($0) },
                respond: { model.respond($0, allow: $1) },
                answerQuestions: { model.respondQuestions($0, answers: $1) },
                answerSecret: { model.respondSecret($0, secret: $1) },
                overrideGuardian: { model.overrideGuardianDenial($0) },
                rename: { model.renameThread(thread.id, title: $0) },
                pin: { model.pinThread(thread.id, pinned: $0) },
                archive: { model.archiveThread(thread.id, archived: true) },
                rollback: { model.rollbackTurn(thread: thread.id, turn: $0, toBefore: true) },
                loadDiff: { await model.turnDiff(thread: thread.id, turn: $0) },
                searchFiles: { query in
                    guard !thread.info.projectPath.isEmpty else { return [] }
                    return await model.searchFiles(host: thread.info.hostId, path: thread.info.projectPath, query: query)
                },
                openTerminal: { showTerminal = true }
            )
        )
        .sheet(isPresented: $showTerminal) {
            ThreadTerminalSheet(thread: thread)
        }
    }
}

/// Pure, value-driven thread view: its turns and items, approval/question cards, diffs, and composer.
struct ThreadContentView: View {
    let thread: ThreadView
    var actions = ThreadActions()
    /// Only auto-scroll as text streams while the user is already near the bottom.
    @State private var atBottom = true

    var body: some View {
        VStack(spacing: 0) {
            ThreadHeader(info: thread.info, host: thread.info.hostName)
            if let latest = thread.admissions.first {
                VStack(alignment: .leading, spacing: 4) {
                    Text("Provable · " + latest).fontWeight(.medium)
                    ForEach(Array(thread.admissions.dropFirst().enumerated()), id: \.offset) { _, task in
                        Text(task).frame(maxWidth: .infinity, alignment: .leading).textSelection(.enabled)
                    }
                }
                .font(.caption.monospacedDigit())
                .padding(.horizontal)
                .padding(.vertical, 6)
            }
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
                                onAnswerQuestions: actions.answerQuestions,
                                onAnswerSecret: actions.answerSecret,
                                onOverrideGuardian: actions.overrideGuardian,
                                onRollback: { actions.rollback(turn.id) },
                                onLoadDiff: { await actions.loadDiff(turn.id) }
                            )
                        }
                        ForEach(Array(thread.queued.enumerated()), id: \.element.id) { index, message in
                            QueuedRow(
                                message: message,
                                canMoveUp: index > 0,
                                canMoveDown: index + 1 < thread.queued.count,
                                onEdit: { actions.editQueued(message.id, $0) },
                                onMoveUp: { actions.moveQueued(message.id, UInt32(index - 1)) },
                                onMoveDown: { actions.moveQueued(message.id, UInt32(index + 1)) },
                                onUnqueue: { actions.unqueue(message.id) }
                            )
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
                onSteer: actions.steer,
                onInterrupt: actions.interrupt,
                onSetMode: actions.setMode,
                onRename: actions.rename,
                onPin: actions.pin,
                onArchive: actions.archive,
                onOpenTerminal: actions.openTerminal,
                onSearchFiles: actions.searchFiles
            )
        }
        .navigationTitle(thread.title)
        .inlineTitle()
        .toolbar {
            if let openTerminal = actions.openTerminal {
                ToolbarItem {
                    Button { openTerminal() } label: {
                        Label("Terminal", systemImage: "terminal")
                    }
                    .help("Open an interactive terminal in this thread's working directory")
                    .accessibilityIdentifier("thread.terminal")
                }
            }
        }
    }
}

/// Permission/interaction mode picker shared by `DraftView` and `ThreadComposer`.
struct PermissionModeMenu: View {
    let mode: String
    let disabled: Bool
    let onSelect: (String) -> Void

    private static let standardModes: [(id: String, label: String, icon: String)] = [
        ("plan", "Plan", "map"),
        ("default", "Default", "shield"),
        ("acceptEdits", "Accept edits", "pencil.and.outline"),
        ("auto", "Auto", "sparkles"),
    ]

    private static let bypassMode: (id: String, label: String, icon: String) = (
        "bypassPermissions", "Full access", "exclamationmark.shield"
    )

    private static let allModes: [(id: String, label: String, icon: String)] =
        standardModes + [bypassMode]

    private var current: (id: String, label: String, icon: String) {
        Self.allModes.first { $0.id == mode } ?? Self.standardModes[1]
    }

    var body: some View {
        Menu {
            ForEach(Self.standardModes, id: \.id) { m in
                Button { onSelect(m.id) } label: {
                    if m.id == mode {
                        Label(m.label, systemImage: "checkmark")
                    } else {
                        Label(m.label, systemImage: m.icon)
                    }
                }
            }
            Divider()
            Button { onSelect(Self.bypassMode.id) } label: {
                if Self.bypassMode.id == mode {
                    Label(Self.bypassMode.label, systemImage: "checkmark")
                } else {
                    Label(Self.bypassMode.label, systemImage: Self.bypassMode.icon)
                }
            }
        } label: {
            Label(current.label, systemImage: current.icon)
        }
        .macMenu()
        .disabled(disabled)
        .help("Permission mode for this thread")
        .accessibilityIdentifier("thread.mode")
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
                if info.permissionMode != "default" {
                    let badge: (String, String) = switch info.permissionMode {
                    case "plan": ("Plan", "map")
                    case "acceptEdits": ("Accept edits", "pencil.and.outline")
                    case "auto": ("Auto", "sparkles")
                    case "bypassPermissions": ("Full access", "exclamationmark.shield")
                    default: (info.permissionMode, "shield")
                    }
                    Label(badge.0, systemImage: badge.1)
                        .foregroundStyle(info.permissionMode == "bypassPermissions" ? Color.orange : Color.accentColor)
                }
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
    var onAnswerQuestions: (String, [String: String]) -> Void = { _, _ in }
    var onAnswerSecret: (String, String?) -> Void = { _, _ in }
    var onOverrideGuardian: (String) -> Void = { _ in }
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
                    onRespond: onRespond,
                    onAnswerQuestions: onAnswerQuestions,
                    onAnswerSecret: onAnswerSecret,
                    onOverrideGuardian: onOverrideGuardian
                )
            }
            // Approvals not tied to a shown tool call.
            ForEach(requests.filter { r in r.state == .pending && !items.contains { $0.id == r.itemId } && r.itemId == nil }, id: \.id) { request in
                RequestCard(
                    request: request,
                    onRespond: { onRespond(request.id, $0) },
                    onAnswerQuestions: { onAnswerQuestions(request.id, $0) },
                    onAnswerSecret: { onAnswerSecret(request.id, $0) }
                )
            }
            if let note = turn.note {
                Label(note, systemImage: noteIcon)
                    .font(.callout)
                    .foregroundStyle(noteColor)
                    .padding(turn.errorKind != .none ? 10 : 0)
                    .background(
                        turn.errorKind != .none ? AnyShapeStyle(noteColor.opacity(0.08)) : AnyShapeStyle(.clear),
                        in: RoundedRectangle(cornerRadius: 8)
                    )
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

    private var noteIcon: String {
        switch turn.errorKind {
        case .authExpired: "key.slash"
        case .rateLimited: "clock.badge.exclamationmark"
        case .overloaded: "bolt.slash"
        case .other: "exclamationmark.triangle"
        case .none: turn.state == .failed ? "exclamationmark.triangle" : "stop.circle"
        }
    }

    private var noteColor: Color {
        switch turn.errorKind {
        case .rateLimited, .overloaded: .orange
        case .authExpired, .other: .red
        case .none: turn.state == .failed ? .red : .secondary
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

/// A message sent while an agent is working: it becomes the next turn. It can be edited, reordered, or withdrawn.
struct QueuedRow: View {
    let message: QueuedView
    var canMoveUp = false
    var canMoveDown = false
    var onEdit: (String) -> Void = { _ in }
    var onMoveUp: () -> Void = {}
    var onMoveDown: () -> Void = {}
    var onUnqueue: () -> Void = {}
    @State private var editing = false
    @State private var draft = ""

    var body: some View {
        VStack(alignment: .trailing, spacing: 3) {
            Text(message.text)
                .padding(.horizontal, 12).padding(.vertical, 8)
                .background(.quaternary.opacity(0.3), in: RoundedRectangle(cornerRadius: 12))
                .overlay(RoundedRectangle(cornerRadius: 12).strokeBorder(.quaternary, style: StrokeStyle(lineWidth: 1, dash: [4, 3])))
                .foregroundStyle(.secondary)
            HStack(spacing: 8) {
                Label("Queued", systemImage: "clock").font(.caption).foregroundStyle(.secondary)
                if canMoveUp {
                    Button(action: onMoveUp) { Image(systemName: "arrow.up.circle") }
                        .buttonStyle(.plain).foregroundStyle(.secondary)
                        .help("Move earlier in queue")
                }
                if canMoveDown {
                    Button(action: onMoveDown) { Image(systemName: "arrow.down.circle") }
                        .buttonStyle(.plain).foregroundStyle(.secondary)
                        .help("Move later in queue")
                }
                Button {
                    draft = message.text
                    editing = true
                } label: { Image(systemName: "pencil") }
                    .buttonStyle(.plain).foregroundStyle(.secondary)
                    .help("Edit queued message")
                Button(action: onUnqueue) { Image(systemName: "xmark.circle.fill") }
                    .buttonStyle(.plain).foregroundStyle(.secondary)
                    .help("Don't send this")
                    .accessibilityLabel("Remove queued message")
            }
            .font(.caption)
        }
        .frame(maxWidth: 620, alignment: .trailing)
        .frame(maxWidth: .infinity, alignment: .trailing)
        .alert("Edit queued message", isPresented: $editing) {
            TextField("Message", text: $draft)
            Button("Cancel", role: .cancel) {}
            Button("Save") {
                let trimmed = draft.trimmingCharacters(in: .whitespacesAndNewlines)
                if !trimmed.isEmpty { onEdit(trimmed) }
            }
        }
    }
}

struct ItemRow: View {
    let item: ItemView
    let request: RequestView?
    var onRespond: (String, Bool) -> Void = { _, _ in }
    var onAnswerQuestions: (String, [String: String]) -> Void = { _, _ in }
    var onAnswerSecret: (String, String?) -> Void = { _, _ in }
    var onOverrideGuardian: (String) -> Void = { _ in }

    var body: some View {
        switch item.kind {
        case .user:
            if let sender = item.senderLabel {
                VStack(alignment: .leading, spacing: 4) {
                    Label(sender, systemImage: "cpu")
                        .font(.caption.weight(.medium))
                        .foregroundStyle(.orange)
                    Text(item.text)
                }
                .padding(.horizontal, 12).padding(.vertical, 8)
                .background(.orange.opacity(0.12), in: RoundedRectangle(cornerRadius: 12))
                .overlay(RoundedRectangle(cornerRadius: 12).strokeBorder(.orange.opacity(0.3)))
                .frame(maxWidth: 620, alignment: .leading)
                .frame(maxWidth: .infinity, alignment: .leading)
            } else {
                Text(item.text)
                    .padding(.horizontal, 12).padding(.vertical, 8)
                    .background(.quaternary.opacity(0.6), in: RoundedRectangle(cornerRadius: 12))
                    .frame(maxWidth: 620, alignment: .trailing)
                    .frame(maxWidth: .infinity, alignment: .trailing)
            }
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
                if item.canOverrideGuardian {
                    HStack(spacing: 8) {
                        Button("Override & Allow") { onOverrideGuardian(item.id) }
                            .buttonStyle(.borderedProminent)
                            .tint(.orange)
                            .controlSize(.small)
                        Text("Explicitly approve this guardian-denied action.")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                }
                if let request {
                    RequestCard(
                        request: request,
                        onRespond: { onRespond(request.id, $0) },
                        onAnswerQuestions: { onAnswerQuestions(request.id, $0) },
                        onAnswerSecret: { onAnswerSecret(request.id, $0) }
                    )
                }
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

/// Renders a `SecretCard` (`RequestSecret`), `QuestionCard` (`AskUserQuestion`), or `ApprovalCard`.
struct RequestCard: View {
    let request: RequestView
    var onRespond: (Bool) -> Void = { _ in }
    var onAnswerQuestions: ([String: String]) -> Void = { _ in }
    var onAnswerSecret: (String?) -> Void = { _ in }

    var body: some View {
        if let secret = request.secretPrompt {
            SecretCard(secret: secret, onSubmit: { onAnswerSecret($0) }, onDecline: { onAnswerSecret(nil) })
        } else if !request.questions.isEmpty {
            QuestionCard(request: request, onSubmit: onAnswerQuestions, onSkip: { onRespond(false) })
        } else {
            ApprovalCard(request: request, onRespond: onRespond)
        }
    }
}

struct SecretCard: View {
    let secret: SecretPromptView
    var onSubmit: (String) -> Void = { _ in }
    var onDecline: () -> Void = {}
    @State private var value = ""

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            Label("Secret requested: \(secret.name)", systemImage: "key.fill")
                .font(.headline).foregroundStyle(.purple)
            if !secret.prompt.isEmpty {
                Text(secret.prompt).font(.callout)
            }
            Text("Delivered directly in memory; never written to the thread log.")
                .font(.caption).foregroundStyle(.secondary)
            SecureField("Enter \(secret.name)…", text: $value)
                .textFieldStyle(.roundedBorder)
                .onSubmit { submit() }
            HStack(spacing: 10) {
                Button("Decline", action: onDecline).buttonStyle(.bordered)
                Button("Deliver Secret") { submit() }
                    .buttonStyle(.borderedProminent)
                    .disabled(value.isEmpty)
            }
        }
        .padding(12)
        .background(.purple.opacity(0.06), in: RoundedRectangle(cornerRadius: 10))
        .overlay(RoundedRectangle(cornerRadius: 10).strokeBorder(.purple.opacity(0.35)))
    }

    private func submit() {
        guard !value.isEmpty else { return }
        let out = value
        value = ""
        onSubmit(out)
    }
}

struct QuestionCard: View {
    let request: RequestView
    var onSubmit: ([String: String]) -> Void = { _ in }
    var onSkip: () -> Void = {}
    @State private var chosen: [String: Set<String>] = [:]
    @State private var custom: [String: String] = [:]

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Label("Question from agent", systemImage: "questionmark.circle.fill")
                .font(.headline).foregroundStyle(.blue)
            ForEach(request.questions, id: \.question) { q in
                VStack(alignment: .leading, spacing: 6) {
                    if !q.header.isEmpty {
                        Text(q.header).font(.caption).fontWeight(.semibold).foregroundStyle(.secondary)
                    }
                    Text(q.question).font(.callout).fontWeight(.medium)
                    ForEach(q.options, id: \.label) { opt in
                        let selected = chosen[q.question]?.contains(opt.label) ?? false
                        Button { toggle(q, opt.label) } label: {
                            HStack(alignment: .top, spacing: 8) {
                                Image(systemName: icon(multi: q.multiSelect, selected: selected))
                                    .foregroundStyle(selected ? AnyShapeStyle(.tint) : AnyShapeStyle(.secondary))
                                VStack(alignment: .leading, spacing: 2) {
                                    Text(opt.label).font(.callout)
                                    if !opt.description.isEmpty {
                                        Text(opt.description).font(.caption).foregroundStyle(.secondary)
                                    }
                                }
                                Spacer()
                            }
                            .padding(8)
                            .background(selected ? Color.accentColor.opacity(0.1) : Color.clear, in: RoundedRectangle(cornerRadius: 7))
                            .overlay(RoundedRectangle(cornerRadius: 7).strokeBorder(selected ? Color.accentColor.opacity(0.4) : Color.secondary.opacity(0.25)))
                        }
                        .buttonStyle(.plain)
                    }
                    TextField("Or type a custom answer…", text: Binding(
                        get: { custom[q.question] ?? "" },
                        set: { custom[q.question] = $0 }
                    ))
                    .textFieldStyle(.roundedBorder)
                    .font(.callout)
                }
            }
            HStack(spacing: 10) {
                Button("Dismiss", action: onSkip).buttonStyle(.bordered)
                Button("Submit") { onSubmit(buildAnswers()) }
                    .buttonStyle(.borderedProminent)
                    .disabled(buildAnswers().isEmpty)
            }
        }
        .padding(12)
        .background(.blue.opacity(0.06), in: RoundedRectangle(cornerRadius: 10))
        .overlay(RoundedRectangle(cornerRadius: 10).strokeBorder(.blue.opacity(0.35)))
    }

    private func icon(multi: Bool, selected: Bool) -> String {
        if multi { return selected ? "checkmark.square.fill" : "square" }
        return selected ? "largecircle.fill.circle" : "circle"
    }

    private func toggle(_ q: QuestionView, _ label: String) {
        var set = chosen[q.question] ?? []
        if q.multiSelect {
            if set.contains(label) { set.remove(label) } else { set.insert(label) }
        } else {
            set = [label]
        }
        chosen[q.question] = set
    }

    private func buildAnswers() -> [String: String] {
        var out: [String: String] = [:]
        for q in request.questions {
            var parts = q.options.map(\.label).filter { chosen[q.question]?.contains($0) == true }
            let extra = (custom[q.question] ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
            if !extra.isEmpty { parts.append(extra) }
            if !parts.isEmpty { out[q.question] = parts.joined(separator: ", ") }
        }
        return out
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
    var allowEmptyText: Bool = false
    let send: () -> Void
    let stop: () -> Void
    var steer: (() -> Void)? = nil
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
                    if let steer, ready {
                        Button("Steer", action: steer)
                            .buttonStyle(.bordered)
                            .controlSize(.small)
                            .help("Interrupt the current turn and run this next")
                    }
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
        canSend && (allowEmptyText || !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
    }
}

struct ThreadComposer: View {
    let running: Bool
    let info: ThreadInfo
    var onSend: (String, [AttachmentInput]) -> Void = { _, _ in }
    var onSteer: (String, [AttachmentInput]) -> Void = { _, _ in }
    var onInterrupt: () -> Void = {}
    var onSetMode: (String) -> Void = { _ in }
    var onRename: (String) -> Void = { _ in }
    var onPin: (Bool) -> Void = { _ in }
    var onArchive: () -> Void = {}
    var onOpenTerminal: (() -> Void)? = nil
    var onSearchFiles: (String) async -> [String] = { _ in [] }
    @State private var text = ""
    @State private var mentions: [String] = []
    @State private var attachments: [AttachmentInput] = []
    @State private var pickingFiles = false

    /// Active `@query` token at the end of the composer, if any.
    private var mentionQuery: String? {
        guard let at = text.lastIndex(of: "@") else { return nil }
        if at > text.startIndex {
            let prev = text[text.index(before: at)]
            if !prev.isWhitespace { return nil }
        }
        let after = text[text.index(after: at)...]
        if after.contains(where: \.isWhitespace) { return nil }
        return String(after)
    }

    /// Matching `/` slash commands when the composer starts with `/`.
    private var matchingSlashCommands: [SlashCommandView] {
        let trimmed = text.trimmingCharacters(in: .whitespaces)
        guard trimmed.hasPrefix("/"), !trimmed.contains(where: \.isWhitespace) else { return [] }
        return slashCommands(prefix: trimmed)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            if !matchingSlashCommands.isEmpty {
                ScrollView(.horizontal, showsIndicators: false) {
                    HStack(spacing: 6) {
                        ForEach(matchingSlashCommands, id: \.name) { cmd in
                            Button { pickSlash(cmd) } label: {
                                HStack(spacing: 4) {
                                    Text(cmd.usage).font(.caption.monospaced()).fontWeight(.medium)
                                    Text(cmd.description).font(.caption).foregroundStyle(.secondary)
                                }
                                .padding(.horizontal, 8).padding(.vertical, 4)
                                .background(.quaternary, in: RoundedRectangle(cornerRadius: 6))
                            }
                            .buttonStyle(.plain)
                        }
                    }
                }
            } else if mentionQuery != nil, !mentions.isEmpty {
                ScrollView(.horizontal, showsIndicators: false) {
                    HStack(spacing: 6) {
                        ForEach(mentions, id: \.self) { file in
                            Button { insertMention(file) } label: {
                                Label(file, systemImage: "doc.text")
                                    .font(.caption.monospaced())
                                    .padding(.horizontal, 8).padding(.vertical, 4)
                                    .background(.quaternary, in: RoundedRectangle(cornerRadius: 6))
                            }
                            .buttonStyle(.plain)
                        }
                    }
                }
            }
            if !attachments.isEmpty {
                ScrollView(.horizontal, showsIndicators: false) {
                    HStack(spacing: 6) {
                        ForEach(Array(attachments.enumerated()), id: \.offset) { idx, att in
                            HStack(spacing: 4) {
                                Label(att.name, systemImage: "paperclip")
                                    .font(.caption)
                                Button {
                                    attachments.remove(at: idx)
                                } label: {
                                    Image(systemName: "xmark.circle.fill")
                                        .font(.caption)
                                        .foregroundStyle(.secondary)
                                }
                                .buttonStyle(.plain)
                            }
                            .padding(.horizontal, 8).padding(.vertical, 4)
                            .background(.quaternary, in: RoundedRectangle(cornerRadius: 6))
                        }
                    }
                }
            }
            ComposerBox(
                text: $text,
                prompt: "Reply… (@ to mention a file, / for commands)",
                running: running,
                canSend: true,
                allowEmptyText: !attachments.isEmpty,
                send: send,
                stop: onInterrupt,
                steer: steer
            ) {
                Button { pickingFiles = true } label: {
                    Image(systemName: "paperclip")
                }
                .buttonStyle(.plain)
                .help("Attach file or image")
                Text("\(info.accountName) · \(info.modelName)").font(.callout).foregroundStyle(.secondary).lineLimit(1)
                PermissionModeMenu(mode: info.permissionMode, disabled: running, onSelect: onSetMode)
            }
            .fileImporter(
                isPresented: $pickingFiles,
                allowedContentTypes: [.item],
                allowsMultipleSelection: true
            ) { result in
                if case .success(let urls) = result {
                    attachFiles(urls)
                }
            }
        }
        .frame(maxWidth: 860)
        .padding(.horizontal, 20)
        .padding(.bottom, 14)
        .padding(.top, 6)
        .frame(maxWidth: .infinity)
        .task(id: mentionQuery) {
            guard let q = mentionQuery else { mentions = []; return }
            mentions = await onSearchFiles(q)
        }
    }

    private func pickSlash(_ cmd: SlashCommandView) {
        if cmd.usage.contains("<") {
            text = "\(cmd.name) "
        } else {
            text = cmd.name
            send()
        }
    }

    private func insertMention(_ file: String) {
        guard let at = text.lastIndex(of: "@") else { return }
        text = String(text[..<at]) + "@\(file) "
        mentions = []
    }

    private func attachFiles(_ urls: [URL]) {
        for url in urls where attachments.count < 8 {
            let scoped = url.startAccessingSecurityScopedResource()
            defer { if scoped { url.stopAccessingSecurityScopedResource() } }
            guard let data = try? Data(contentsOf: url), data.count <= 10 * 1024 * 1024 else { continue }
            let mime = UTType(filenameExtension: url.pathExtension)?.preferredMIMEType ?? "application/octet-stream"
            attachments.append(AttachmentInput(
                name: url.lastPathComponent,
                mimeType: mime,
                dataB64: data.base64EncodedString()
            ))
        }
    }

    private func send() {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        if attachments.isEmpty, let action = parseSlashCommand(input: trimmed) {
            text = ""
            mentions = []
            switch action {
            case .setMode(let mode): onSetMode(mode)
            case .rename(let title): onRename(title)
            case .pin(let pinned): onPin(pinned)
            case .archive: onArchive()
            case .openTerminal: onOpenTerminal?()
            case .interrupt: onInterrupt()
            }
            return
        }
        onSend(trimmed, attachments)
        text = ""
        mentions = []
        attachments = []
    }

    private func steer() {
        onSteer(text.trimmingCharacters(in: .whitespacesAndNewlines), attachments)
        text = ""
        mentions = []
        attachments = []
    }
}
