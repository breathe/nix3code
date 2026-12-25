import SwiftUI

/// First run or pairing another declared host: enroll this device's hardware key with a server.
/// When `~/.config/nix3code/client.json` (`nix3code.client.v1`) is deployed by Nix, hosts are
/// listed read-only with a one-click Enroll button; otherwise manual entry stays available (iOS).
struct EnrollView: View {
    @Environment(AppModel.self) private var model
    /// Adding another host from inside the app, rather than the first run.
    var adding = false
    @State private var server = ""
    @State private var label = Platform.deviceName

    var body: some View {
        VStack(spacing: 18) {
            Image(systemName: "lock.shield").font(.system(size: 44)).foregroundStyle(.tint)
            Text(adding ? "Enroll host" : "Enroll this \(Platform.deviceKind)").font(.title)
            if let pairing = model.pairing {
                let command = "nix3code devices approve \(pairing.code)"
                let target = model.declaredHosts.hosts.first { $0.address == pairing.server }?.name ?? pairing.server
                Text("Approve \(pairing.device) on \(target)")
                    .font(.headline)
                Text("Open a terminal on \(pairing.server) or connect over SSH. Run this command there to grant this device owner access.")
                    .foregroundStyle(.secondary).multilineTextAlignment(.center)
                HStack {
                    Text(command).font(.callout.monospaced()).textSelection(.enabled)
                    Button { Platform.copy(command) } label: { Label("Copy command", systemImage: "doc.on.doc").labelStyle(.iconOnly) }
                }
                .padding(10).background(.quaternary, in: RoundedRectangle(cornerRadius: 8))
                HStack { ProgressView().controlSize(.small); Text("Waiting for \(target) to approve this device…").foregroundStyle(.secondary) }
            } else if model.declaredHosts.managed {
                Text("Hosts are declared read-only by Nix. Pick a host to pair this \(Platform.deviceKind)'s Secure Enclave key.")
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .multilineTextAlignment(.center)
                    .frame(maxWidth: 440)
                if let err = model.declaredHosts.error {
                    Text(err).font(.callout).foregroundStyle(.red)
                }
                if model.unpairedDeclaredHosts.isEmpty {
                    Text("All declared hosts are already enrolled.")
                        .foregroundStyle(.secondary)
                } else {
                    VStack(spacing: 10) {
                        ForEach(model.unpairedDeclaredHosts, id: \.address) { host in
                            HStack(spacing: 12) {
                                VStack(alignment: .leading, spacing: 2) {
                                    Text(host.name).font(.headline)
                                    Text(host.address).font(.caption.monospaced()).foregroundStyle(.secondary)
                                }
                                Spacer()
                                Button("Enroll") {
                                    model.enroll(server: host.address, label: Platform.deviceName)
                                }
                                .buttonStyle(.borderedProminent)
                            }
                            .padding(10)
                            .background(.quaternary.opacity(0.5), in: RoundedRectangle(cornerRadius: 8))
                        }
                    }
                    .frame(maxWidth: 440)
                }
                if adding { Button("Close") { model.addingHost = false }.keyboardShortcut(.cancelAction) }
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
