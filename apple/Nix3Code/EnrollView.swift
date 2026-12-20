import SwiftUI

/// First run: enroll this device with a server. The owner approves the code on the server.
struct EnrollView: View {
    @Environment(AppModel.self) private var model
    /// Adding another host from inside the app, rather than the first run.
    var adding = false
    @State private var server = ""
    @State private var label = Platform.deviceName

    var body: some View {
        VStack(spacing: 18) {
            Image(systemName: "lock.shield").font(.system(size: 44)).foregroundStyle(.tint)
            Text(adding ? "Add a host" : "Enroll this \(Platform.deviceKind)").font(.title)
            if let code = model.enrollmentCode {
                Text("On the server, run:").foregroundStyle(.secondary)
                Text("nix3code devices approve \(code)")
                    .font(.system(.title2, design: .monospaced)).textSelection(.enabled)
                    .padding(12).background(.quaternary, in: RoundedRectangle(cornerRadius: 8))
                HStack { ProgressView().controlSize(.small); Text("Waiting for approval…").foregroundStyle(.secondary) }
            } else {
                Text("Its key stays in this \(Platform.deviceKind)'s Secure Enclave.").foregroundStyle(.secondary)
                // Not a Form: on the phone that hides the field names.
                Grid(alignment: .leadingFirstTextBaseline, horizontalSpacing: 10, verticalSpacing: 10) {
                    GridRow {
                        Text("Server").gridColumnAlignment(.trailing)
                        TextField("Server", text: $server, prompt: Text("host:7341"))
                            .noAutocapitalization()
                            .accessibilityIdentifier("enroll.server")
                    }
                    GridRow {
                        Text("This device")
                        TextField("This device", text: $label)
                    }
                }
                .textFieldStyle(.roundedBorder)
                .frame(maxWidth: 420)
                Button("Enroll") { model.enroll(server: server.trimmingCharacters(in: .whitespaces), label: label) }
                    .keyboardShortcut(.defaultAction)
                    .disabled(server.isEmpty || label.isEmpty)
                if adding { Button("Cancel") { model.addingHost = false }.keyboardShortcut(.cancelAction) }
            }
        }
        .padding(40)
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }
}
