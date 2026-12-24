import SwiftUI

/// Static UniFFI view-model fixtures for offline Xcode `#Preview` canvases and UI iteration.
/// Compiled in both Debug and Release builds so schema changes never silently break previews.
enum PreviewFixtures {
    private static let nowMs = Int64(Date().timeIntervalSince1970 * 1000)

    static let hosts: [HostView] = [
        HostView(
            id: "mac",
            name: "m5-max-toast",
            address: "m5-max-toast:7341",
            connection: ConnectionView(state: .online, message: nil),
            catalog: nil
        ),
        HostView(
            id: "linux",
            name: "max-framework",
            address: "max-framework:7341",
            connection: ConnectionView(state: .online, message: nil),
            catalog: nil
        ),
        HostView(
            id: "mini",
            name: "work-mini",
            address: "work-mini:7341",
            connection: ConnectionView(state: .offline, message: nil),
            catalog: nil
        ),
    ]

    static let macInfo = ThreadInfo(
        hostId: "mac",
        hostName: "m5-max-toast",
        projectName: "nix3code",
        projectPath: "/Users/ncohen/software/oss/nix3code",
        addDirs: [],
        accountId: "acc-claude",
        accountName: "Claude (personal)",
        model: "claude-sonnet-4-6",
        modelName: "Sonnet 4.6",
        permissionMode: "acceptEdits",
        branch: "nix3code/checkpoint-rollback"
    )

    static let linuxInfo = ThreadInfo(
        hostId: "linux",
        hostName: "max-framework",
        projectName: "nixos-home",
        projectPath: "/home/ncohen/software/nixos-home",
        addDirs: ["/home/ncohen/software/oss/provable"],
        accountId: "acc-agy",
        accountName: "Antigravity (personal)",
        model: "gemini-4-neon",
        modelName: "Gemini 4 Neon",
        permissionMode: "plan",
        branch: nil
    )

    static let sidebarThreads: [ThreadRow] = [
        ThreadRow(
            reviews: [],
            id: "t-waiting",
            title: "Run migration & verify rollback",
            info: macInfo,
            state: .waiting,
            pendingRequests: 1,
            pinned: false,
            archived: false,
            updatedAt: nowMs - 20_000
        ),
        ThreadRow(
            reviews: [ReviewLink(messageId: "review-1", threadId: "t-pinned", label: "In progress · Review for Design doc & architecture notes")],
            id: "t-running",
            title: "Refactor multi-host view models",
            info: macInfo,
            state: .running,
            pendingRequests: 0,
            pinned: false,
            archived: false,
            updatedAt: nowMs - 90_000
        ),
        ThreadRow(
            reviews: [ReviewLink(messageId: "review-1", threadId: "t-running", label: "In progress · Review by Refactor multi-host view models")],
            id: "t-pinned",
            title: "Design doc & architecture notes",
            info: macInfo,
            state: .idle,
            pendingRequests: 0,
            pinned: true,
            archived: false,
            updatedAt: nowMs - 7_200_000
        ),
        ThreadRow(
            reviews: [],
            id: "t-idle-1",
            title: "Add property-based tests for fold parity",
            info: macInfo,
            state: .idle,
            pendingRequests: 0,
            pinned: false,
            archived: false,
            updatedAt: nowMs - 1_800_000
        ),
        ThreadRow(
            reviews: [],
            id: "t-idle-2",
            title: "Deploy pinned clis offer to max-framework",
            info: linuxInfo,
            state: .idle,
            pendingRequests: 0,
            pinned: false,
            archived: false,
            updatedAt: nowMs - 86_400_000
        ),
        ThreadRow(
            reviews: [],
            id: "t-archived",
            title: "Phase 0 Secure Enclave spike",
            info: macInfo,
            state: .idle,
            pendingRequests: 0,
            pinned: false,
            archived: true,
            updatedAt: nowMs - 432_000_000
        ),
    ]

    static let pendingRequest = RequestView(
        id: "req-1",
        itemId: "item-tool-2",
        toolName: "Bash",
        summary: "cargo test --workspace",
        input: "{\n  \"command\": \"cargo test --workspace\"\n}",
        questions: [],
        secretPrompt: nil,
        state: .pending
    )

    static let questionRequest = RequestView(
        id: "req-q1",
        itemId: nil,
        toolName: "AskUserQuestion",
        summary: "Which storage layout?",
        input: "{}",
        questions: [
            QuestionView(
                header: "Storage",
                question: "Which checkpoint storage strategy should we use?",
                multiSelect: false,
                options: [
                    QuestionOptionView(label: "Hidden git refs (Recommended)", description: "Zero impact on branches or user index"),
                    QuestionOptionView(label: "Patch files in SQLite", description: "Works outside git repositories"),
                ]
            )
        ],
        secretPrompt: nil,
        state: .pending
    )

    static let secretPrompt = SecretPromptView(
        name: "DEPLOY_TOKEN",
        prompt: "Enter the staging deploy token for this release."
    )

    static let diffs: [FileDiffView] = [
        FileDiffView(
            path: "crates/server/src/git.rs",
            oldPath: nil,
            change: .modified,
            added: 2,
            removed: 1,
            lines: [
                DiffLineView(kind: .hunk, text: "@@ -190,6 +190,7 @@ impl Git {", old: nil, new: nil),
                DiffLineView(kind: .context, text: "    pub fn restore(&self, dir: &Path, commit: &str) -> Result<()> {", old: 190, new: 190),
                DiffLineView(kind: .removed, text: "        let top = dir.to_path_buf();", old: 191, new: nil),
                DiffLineView(kind: .added, text: "        let top = self.toplevel(dir)", old: nil, new: 191),
                DiffLineView(kind: .added, text: "            .ok_or_else(|| Error(\"not in a git repo\".into()))?;", old: nil, new: 192),
                DiffLineView(kind: .context, text: "        std::fs::create_dir_all(&self.scratch)?;", old: 192, new: 193),
            ],
            tooLarge: false
        ),
        FileDiffView(
            path: "crates/store/src/migrations/011_lifecycle_rollback.sql",
            oldPath: nil,
            change: .added,
            added: 3,
            removed: 0,
            lines: [
                DiffLineView(kind: .hunk, text: "@@ -0,0 +1,3 @@", old: nil, new: nil),
                DiffLineView(kind: .added, text: "ALTER TABLE threads ADD COLUMN pinned INTEGER NOT NULL DEFAULT 0;", old: nil, new: 1),
                DiffLineView(kind: .added, text: "ALTER TABLE threads ADD COLUMN archived INTEGER NOT NULL DEFAULT 0;", old: nil, new: 2),
                DiffLineView(kind: .added, text: "ALTER TABLE turns ADD COLUMN rolled_back INTEGER NOT NULL DEFAULT 0;", old: nil, new: 3),
            ],
            tooLarge: false
        ),
    ]

    static let richThread = ThreadView(
        admissions: ["main · 9e74b7bc · running  •  Checks running · clippy"],
        id: "t-waiting",
        title: "Run migration & verify rollback",
        info: macInfo,
        state: .waiting,
        pinned: true,
        archived: false,
        turns: [
            TurnView(
                id: "turn-1",
                ordinal: 1,
                state: .completed,
                heading: nil,
                note: nil,
                errorKind: .none,
                startedAt: nowMs - 180_000,
                endedAt: nowMs - 142_000,
                costUsd: 0.042,
                changes: ChangesView(summary: "2 files changed", added: 5, removed: 1),
                canRollback: true,
                rolledBack: false
            ),
            TurnView(
                id: "turn-2",
                ordinal: 2,
                state: .running,
                heading: nil,
                note: nil,
                errorKind: .none,
                startedAt: nowMs - 25_000,
                endedAt: nil,
                costUsd: nil,
                changes: nil,
                canRollback: false,
                rolledBack: false
            ),
        ],
        items: [
            ItemView(
                id: "item-u1",
                turnId: "turn-1",
                kind: .user,
                state: .done,
                text: "Implement checkpoint rollback without touching HEAD or ignored files.",
                blocks: [],
                toolName: nil,
                toolSummary: nil,
                toolInput: nil,
                result: nil,
                isError: false,
                senderLabel: nil,
                canOverrideGuardian: false
            ),
            ItemView(
                id: "item-think-1",
                turnId: "turn-1",
                kind: .thinking,
                state: .done,
                text: "Use a temporary GIT_INDEX_FILE with git read-tree + ls-files --others --exclude-standard so ignored files and the checkout's own index stay untouched.",
                blocks: [],
                toolName: nil,
                toolSummary: nil,
                toolInput: nil,
                result: nil,
                isError: false,
                senderLabel: nil,
                canOverrideGuardian: false
            ),
            ItemView(
                id: "item-tool-1",
                turnId: "turn-1",
                kind: .tool,
                state: .done,
                text: "",
                blocks: [],
                toolName: "Edit",
                toolSummary: "crates/server/src/git.rs",
                toolInput: "{\n  \"file_path\": \"crates/server/src/git.rs\"\n}",
                result: "Updated Git::restore",
                isError: false,
                senderLabel: nil,
                canOverrideGuardian: false
            ),
            ItemView(
                id: "item-a1",
                turnId: "turn-1",
                kind: .assistant,
                state: .done,
                text: "Implemented `Git::restore` using a scratch index.",
                blocks: [
                    MdBlock(
                        kind: .paragraph,
                        depth: 0,
                        quoted: false,
                        spans: [
                            MdSpan(text: "Implemented ", bold: false, italic: false, code: false, strike: false, link: nil),
                            MdSpan(text: "Git::restore", bold: false, italic: false, code: true, strike: false, link: nil),
                            MdSpan(text: " using a scratch index so ", bold: false, italic: false, code: false, strike: false, link: nil),
                            MdSpan(text: "HEAD", bold: true, italic: false, code: true, strike: false, link: nil),
                            MdSpan(text: " and ", bold: false, italic: false, code: false, strike: false, link: nil),
                            MdSpan(text: ".gitignore", bold: false, italic: false, code: true, strike: false, link: nil),
                            MdSpan(text: "d files remain untouched.", bold: false, italic: false, code: false, strike: false, link: nil),
                        ],
                        code: "",
                        cells: []
                    ),
                    MdBlock(
                        kind: .code(language: "rust"),
                        depth: 0,
                        quoted: false,
                        spans: [],
                        code: "run_with_index(&[\"read-tree\", commit])?;\nrun_with_index(&[\"checkout-index\", \"--all\", \"--force\"])?;",
                        cells: []
                    ),
                ],
                toolName: nil,
                toolSummary: nil,
                toolInput: nil,
                result: nil,
                isError: false,
                senderLabel: nil,
                canOverrideGuardian: false
            ),
            ItemView(
                id: "item-u2",
                turnId: "turn-2",
                kind: .user,
                state: .done,
                text: "Run the full test suite to verify.",
                blocks: [],
                toolName: nil,
                toolSummary: nil,
                toolInput: nil,
                result: nil,
                isError: false,
                senderLabel: nil,
                canOverrideGuardian: false
            ),
            ItemView(
                id: "item-tool-2",
                turnId: "turn-2",
                kind: .tool,
                state: .streaming,
                text: "",
                blocks: [],
                toolName: "Bash",
                toolSummary: "cargo test --workspace",
                toolInput: "{\n  \"command\": \"cargo test --workspace\"\n}",
                result: nil,
                isError: false,
                senderLabel: nil,
                canOverrideGuardian: false
            ),
        ],
        requests: [pendingRequest],
        queued: [
            QueuedView(id: "q-1", text: "After tests pass, also update docs/status.md.")
        ]
    )
}

#Preview("Thread — Rich Conversation") {
    ThreadContentView(
        thread: PreviewFixtures.richThread,
        actions: ThreadActions(loadDiff: { _ in PreviewFixtures.diffs })
    )
    .frame(width: 900, height: 760)
}

#Preview("Sidebar — Multi-Host") {
    VStack(spacing: 0) {
        ScrollView {
            SidebarContentView(
                threads: PreviewFixtures.sidebarThreads,
                severalHosts: true,
                selection: "t-waiting"
            )
        }
        HostListContent(hosts: PreviewFixtures.hosts)
    }
    .frame(width: 280, height: 640)
}

#Preview("Diff — Turn Changes") {
    TurnDiffSheet(files: PreviewFixtures.diffs)
}

#Preview("Approval Card") {
    ApprovalCard(request: PreviewFixtures.pendingRequest)
        .padding(20)
        .frame(width: 560)
}

#Preview("Question Card") {
    QuestionCard(request: PreviewFixtures.questionRequest)
        .padding(20)
        .frame(width: 560)
}

#Preview("Secret Card") {
    SecretCard(secret: PreviewFixtures.secretPrompt)
        .padding(20)
        .frame(width: 560)
}

#Preview("Terminal Sheet") {
    TerminalSheetContent(
        terminal: TerminalView(
            info: TerminalInfoView(
                id: "term-1",
                hostId: "mac",
                threadId: "t-waiting",
                cwd: "/Users/ncohen/software/oss/nix3code",
                shell: "/bin/zsh",
                cols: 80,
                rows: 24,
                state: .running,
                exitCode: nil,
                exitSignal: nil,
                statusLabel: "Running"
            ),
            text: "$ git status -s\n M crates/server/src/engine/terminals.rs\n$ cargo test -p nc-server --test terminals\nrunning 4 tests\ntest result: ok. 4 passed; 0 failed",
            rawB64: ""
        ),
        loading: false
    )
}
