import SwiftUI

/// Start a thread: a project on the server, a Claude account, a title and a model.
struct NewThreadSheet: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    @State private var project = ""
    @State private var account = ""
    @State private var title = ""
    @State private var modelName = "sonnet"
    @State private var newProjectPath = ""
    @State private var newAccountLabel = ""
    @State private var newAccountDir = ""

    private let addNew = "+"

    var body: some View {
        let shell = model.shell
        Form {
            Section("Project") {
                Picker("Project", selection: $project) {
                    ForEach(shell?.projects ?? [], id: \.id) { Text("\($0.name)  ·  \($0.path)").tag($0.id) }
                    Text("Add a project…").tag(addNew)
                }
                if project == addNew {
                    TextField("Path on the server", text: $newProjectPath, prompt: Text("/Users/you/src/app"))
                }
            }
            Section("Claude account") {
                Picker("Account", selection: $account) {
                    ForEach(shell?.accounts ?? [], id: \.id) { Text($0.label).tag($0.id) }
                    Text("Add an account…").tag(addNew)
                }
                if account == addNew {
                    TextField("Label", text: $newAccountLabel, prompt: Text("Personal"))
                    TextField("Signed-in directory on the server (optional)", text: $newAccountDir,
                              prompt: Text("/Users/you/.nix-code/accounts/…"))
                    Text("Leave the directory empty for a new one, then sign in on the server with `CLAUDE_CONFIG_DIR=<dir> claude auth login`.")
                        .font(.caption).foregroundStyle(.secondary)
                }
            }
            Section("Thread") {
                TextField("Title", text: $title, prompt: Text("What is it about?"))
                TextField("Model", text: $modelName)
            }
        }
        .formStyle(.grouped)
        .frame(width: 520)
        .toolbar {
            ToolbarItem(placement: .cancellationAction) { Button("Cancel") { dismiss() } }
            ToolbarItem(placement: .confirmationAction) {
                Button("Start") { Task { await start() } }.disabled(!ready)
            }
        }
        .onAppear {
            project = shell?.projects.first?.id ?? addNew
            account = shell?.accounts.first?.id ?? addNew
        }
    }

    private var ready: Bool {
        !title.isEmpty && !modelName.isEmpty
            && (project != addNew || !newProjectPath.isEmpty)
            && (account != addNew || !newAccountLabel.isEmpty)
    }

    private func start() async {
        var projectId = project
        if project == addNew {
            let path = newProjectPath.trimmingCharacters(in: .whitespaces)
            let name = URL(fileURLWithPath: path).lastPathComponent
            guard let id = await model.addProject(path: path, name: name) else { return }
            projectId = id
        }
        var accountId = account
        if account == addNew {
            let dir = newAccountDir.trimmingCharacters(in: .whitespaces)
            guard let id = await model.addAccount(label: newAccountLabel, configDir: dir.isEmpty ? nil : dir) else { return }
            accountId = id
        }
        model.createThread(project: projectId, account: accountId, title: title, model: modelName)
        dismiss()
    }
}
