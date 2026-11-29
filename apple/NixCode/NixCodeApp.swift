import SwiftUI

@main
struct NixCodeApp: App {
    @State private var model = AppModel.shared

    #if os(macOS)
    init() { Snapshot.scheduleIfAsked() }
    #endif

    var body: some Scene {
        WindowGroup("nix-code") {
            RootView()
                .environment(model)
                #if os(macOS)
                .frame(minWidth: 820, minHeight: 520)
                #endif
        }
    }
}
