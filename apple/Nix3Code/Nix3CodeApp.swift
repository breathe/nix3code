import SwiftUI

@main
struct Nix3CodeApp: App {
    @State private var model = AppModel.shared

    #if os(macOS)
    init() { Snapshot.scheduleIfAsked() }
    #endif

    var body: some Scene {
        WindowGroup("nix3code") {
            RootView()
                .environment(model)
                #if os(macOS)
                .frame(minWidth: 820, minHeight: 520)
                #endif
        }
    }
}
