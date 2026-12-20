#if os(macOS)
import AppKit
import SwiftUI

/// For `scripts/render-app`: draw the window into a PNG and quit. The app draws itself, so
/// this works with the screen locked and needs no screen-recording permission.
///
///   NIX3CODE_SNAPSHOT=<file.png>   where to write
///   NIX3CODE_WINDOW=<w>x<h>        the window's size in points
///   NIX3CODE_PANEL=folders|login|host|diff   draw that popover or sheet alone, in place of the window
@MainActor
enum Snapshot {
    static func scheduleIfAsked() {
        let env = ProcessInfo.processInfo.environment
        guard let path = env["NIX3CODE_SNAPSHOT"] else { return }
        let size = env["NIX3CODE_WINDOW"]?.split(separator: "x").compactMap { Double($0) } ?? []
        Task {
            // Let the connection, the thread and the layout settle.
            try? await Task.sleep(for: .seconds(1.5))
            guard let window = NSApp.windows.first(where: { $0.contentView != nil && $0.frame.height > 200 }) else { exit(1) }
            if size.count == 2 { window.setFrame(NSRect(x: 60, y: 60, width: size[0], height: size[1]), display: true) }
            try? await Task.sleep(for: .seconds(2))
            if let panel = env["NIX3CODE_PANEL"], !panel.isEmpty {
                await drawPanel(panel, to: path)
                exit(0)
            }
            // The frame view includes the title bar and toolbar.
            guard let view = window.contentView?.superview ?? window.contentView,
                  let rep = view.bitmapImageRepForCachingDisplay(in: view.bounds) else { exit(1) }
            view.cacheDisplay(in: view.bounds, to: rep)
            guard let png = rep.representation(using: .png, properties: [:]) else { exit(1) }
            try? png.write(to: URL(fileURLWithPath: path))
            // The sidebar's glass doesn't draw into a bitmap, so its rows go in a file of their own.
            let rows = ImageRenderer(content: SidebarRows().environment(AppModel.shared).frame(width: 280).background(.background))
            rows.scale = 2
            if let image = rows.nsImage, let tiff = image.tiffRepresentation,
               let side = NSBitmapImageRep(data: tiff)?.representation(using: .png, properties: [:]) {
                try? side.write(to: URL(fileURLWithPath: path.replacingOccurrences(of: ".png", with: "-sidebar.png")))
            }
            exit(0)
        }
    }

    /// Popovers and sheets don't draw into the window's bitmap, so each goes in a window of
    /// its own, against the first host.
    private static func drawPanel(_ name: String, to path: String) async {
        let model = AppModel.shared
        guard let host = model.hosts.first else { exit(1) }
        let view: AnyView
        switch name {
        case "folders":
            view = AnyView(DirectoryPicker(host: host.id, hostName: host.name, start: nil,
                                           recent: (model.shell?.projects ?? []).filter { $0.hostId == host.id }) { _ in })
        case "login":
            view = AnyView(AddLoginSheet(host: host.id, hostName: host.name) { _ in })
        case "settings":
            view = AnyView(SettingsView().frame(width: 560, height: 560))
        case "domain":
            view = AnyView(DomainEditor(draft: (model.shell?.domains.first { $0.name == "employer" }).map(DomainDraft.init) ?? DomainDraft(host: host.id),
                                        hostName: host.name))
        case "diff":
            // The diff of the open thread's first turn that changed something.
            guard let thread = model.thread, let turn = thread.turns.first(where: { $0.changes != nil }) else { exit(1) }
            view = AnyView(TurnDiffView(threadId: thread.id, turnId: turn.id))
        case "host":
            view = AnyView(EnrollView(adding: true).frame(width: 520, height: 420))
        default:
            exit(1)
        }
        let hosting = NSHostingView(rootView: view.environment(model).background(.background))
        let window = NSWindow(contentRect: NSRect(origin: .zero, size: hosting.fittingSize), styleMask: [.borderless], backing: .buffered, defer: false)
        window.contentView = hosting
        window.orderFront(nil)
        try? await Task.sleep(for: .seconds(1.5))
        guard let rep = hosting.bitmapImageRepForCachingDisplay(in: hosting.bounds) else { exit(1) }
        hosting.cacheDisplay(in: hosting.bounds, to: rep)
        guard let png = rep.representation(using: .png, properties: [:]) else { exit(1) }
        try? png.write(to: URL(fileURLWithPath: path))
    }
}
#endif
