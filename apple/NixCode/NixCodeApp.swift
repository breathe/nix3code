import SwiftUI

@main
struct NixCodeApp: App {
    @State private var model = AppModel.shared

    init() { Snapshot.scheduleIfAsked() }

    var body: some Scene {
        WindowGroup("nix-code") {
            RootView()
                .environment(model)
                .frame(minWidth: 820, minHeight: 520)
        }
    }
}
