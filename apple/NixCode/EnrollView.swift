import SwiftUI

/// First run: enroll this Mac with a server. The owner approves the code on the server.
struct EnrollView: View {
    @Environment(AppModel.self) private var model
    @State private var server = ""
    @State private var label = Host.current().localizedName ?? "Mac"

    var body: some View {
        VStack(spacing: 18) {
            Image(systemName: "lock.shield").font(.system(size: 44)).foregroundStyle(.tint)
            Text("Enroll this Mac").font(.title)
            switch model.phase {
            case .enrolling(let code):
                Text("On the server, run:").foregroundStyle(.secondary)
                Text("nix-code devices approve \(code)")
                    .font(.system(.title2, design: .monospaced)).textSelection(.enabled)
                    .padding(12).background(.quaternary, in: RoundedRectangle(cornerRadius: 8))
                HStack { ProgressView().controlSize(.small); Text("Waiting for approval…").foregroundStyle(.secondary) }
            default:
                Text("Its key stays in this Mac's Secure Enclave.").foregroundStyle(.secondary)
                Form {
                    TextField("Server", text: $server, prompt: Text("host:7341"))
                    TextField("This device", text: $label)
                }
                .formStyle(.grouped)
                .frame(maxWidth: 420)
                Button("Enroll") { model.enroll(server: server.trimmingCharacters(in: .whitespaces), label: label) }
                    .keyboardShortcut(.defaultAction)
                    .disabled(server.isEmpty || label.isEmpty)
            }
        }
        .padding(40)
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }
}
