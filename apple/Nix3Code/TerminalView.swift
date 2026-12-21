import SwiftUI

/// Pure, value-driven interactive PTY terminal sheet (decoupled from `AppModel` for `#Preview`s).
struct TerminalSheetContent: View {
    let terminal: TerminalView?
    let loading: Bool
    var onSendLine: (String) -> Void = { _ in }
    var onSendControl: ([UInt8]) -> Void = { _ in }
    var onNewTerminal: () -> Void = {}
    var onCloseTerminal: () -> Void = {}

    @State private var input = ""
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        VStack(spacing: 0) {
            HStack(spacing: 10) {
                Image(systemName: "terminal")
                    .foregroundStyle(.secondary)
                if let terminal {
                    VStack(alignment: .leading, spacing: 2) {
                        Text(terminal.info.cwd)
                            .font(.headline.monospaced())
                            .lineLimit(1)
                            .truncationMode(.middle)
                        Text("\(terminal.info.shell) • \(terminal.info.cols)×\(terminal.info.rows) • \(terminal.info.statusLabel)")
                            .font(.caption)
                            .foregroundStyle(terminal.info.state == .running ? Color.secondary : Color.orange)
                    }
                } else {
                    Text(loading ? "Opening terminal…" : "Terminal")
                        .font(.headline)
                }
                Spacer()
                if let terminal, terminal.info.state == .running {
                    Button("Ctrl-C") { onSendControl([0x03]) }
                        .buttonStyle(.bordered)
                        .controlSize(.small)
                    Button("Kill", role: .destructive) { onCloseTerminal() }
                        .buttonStyle(.bordered)
                        .controlSize(.small)
                } else if !loading {
                    Button("New Shell") { onNewTerminal() }
                        .buttonStyle(.borderedProminent)
                        .controlSize(.small)
                }
                Button("Done") { dismiss() }
                    .keyboardShortcut(.cancelAction)
            }
            .padding(.horizontal, 16)
            .padding(.vertical, 10)

            Divider()

            ScrollViewReader { scroll in
                ScrollView {
                    let bodyText = terminal?.text ?? (loading ? "Starting shell…" : "No active terminal.")
                    Text(bodyText.isEmpty ? " " : bodyText)
                        .font(.system(.footnote, design: .monospaced))
                        .foregroundStyle(.white)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .textSelection(.enabled)
                        .padding(12)
                    Color.clear.frame(height: 1).id("term-end")
                }
                .background(Color.black.opacity(0.92))
                .onChange(of: terminal?.text) {
                    scroll.scrollTo("term-end", anchor: .bottom)
                }
                .onAppear {
                    scroll.scrollTo("term-end", anchor: .bottom)
                }
            }

            Divider()

            HStack(spacing: 8) {
                TextField("Send command…", text: $input)
                    .textFieldStyle(.plain)
                    .font(.system(.body, design: .monospaced))
                    .disabled(terminal?.info.state != .running)
                    .onSubmit { submit() }
                Button("Run") { submit() }
                    .buttonStyle(.borderedProminent)
                    .controlSize(.small)
                    .disabled(terminal?.info.state != .running)
            }
            .padding(.horizontal, 14)
            .padding(.vertical, 10)
        }
        #if os(macOS)
        .frame(minWidth: 680, minHeight: 420)
        #endif
    }

    private func submit() {
        let line = input
        input = ""
        onSendLine(line + "\n")
    }
}

/// Thin `AppModel` binding for a thread's interactive PTY terminal sheet.
struct ThreadTerminalSheet: View {
    @Environment(AppModel.self) private var model
    let thread: ThreadView

    @State private var activeId: String?
    @State private var loading = false

    private var current: TerminalView? {
        activeId.flatMap { model.terminals[$0] }
    }

    var body: some View {
        TerminalSheetContent(
            terminal: current,
            loading: loading,
            onSendLine: { text in
                if let id = activeId { model.sendTerminalInput(id, text: text) }
            },
            onSendControl: { bytes in
                if let id = activeId { model.sendTerminalBytes(id, bytes: bytes) }
            },
            onNewTerminal: { Task { await openFresh() } },
            onCloseTerminal: {
                if let id = activeId {
                    model.closeTerminal(id)
                    activeId = nil
                }
            }
        )
        .task(id: thread.id) {
            await attachOrOpen()
        }
    }

    private func attachOrOpen() async {
        loading = true
        defer { loading = false }
        let existing = await model.listTerminals(host: thread.info.hostId, threadId: thread.id)
        if let running = existing.first(where: { $0.state == .running }),
           let view = await model.subscribeTerminal(host: thread.info.hostId, terminalId: running.id)
        {
            activeId = view.info.id
            return
        }
        await openFresh()
    }

    private func openFresh() async {
        loading = true
        defer { loading = false }
        if let view = await model.openTerminal(forThread: thread.id) {
            activeId = view.info.id
        }
    }
}
