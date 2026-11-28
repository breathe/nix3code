import AppKit
import SwiftUI

/// For `scripts/render-app`: draw the window into a PNG and quit. The app draws itself, so
/// this works with the screen locked and needs no screen-recording permission.
///
///   NIX_CODE_SNAPSHOT=<file.png>   where to write
///   NIX_CODE_WINDOW=<w>x<h>        the window's size in points
@MainActor
enum Snapshot {
    static func scheduleIfAsked() {
        let env = ProcessInfo.processInfo.environment
        guard let path = env["NIX_CODE_SNAPSHOT"] else { return }
        let size = env["NIX_CODE_WINDOW"]?.split(separator: "x").compactMap { Double($0) } ?? []
        Task {
            // Let the connection, the thread and the layout settle.
            try? await Task.sleep(for: .seconds(1.5))
            guard let window = NSApp.windows.first(where: { $0.contentView != nil && $0.frame.height > 200 }) else { exit(1) }
            if size.count == 2 { window.setFrame(NSRect(x: 60, y: 60, width: size[0], height: size[1]), display: true) }
            try? await Task.sleep(for: .seconds(2))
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
}
