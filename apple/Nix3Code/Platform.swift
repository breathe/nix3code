import SwiftUI
#if canImport(AppKit)
import AppKit
#endif
#if canImport(UIKit)
import UIKit
#endif

/// The few things that differ between the Mac and the phone.
@MainActor
enum Platform {
    /// What this device calls itself, as the default label when enrolling.
    static var deviceName: String {
        #if os(macOS)
        Host.current().localizedName ?? "Mac"
        #else
        UIDevice.current.name
        #endif
    }

    /// "Mac", "iPhone" or "iPad", for sentences about this device.
    static var deviceKind: String {
        #if os(macOS)
        "Mac"
        #else
        UIDevice.current.userInterfaceIdiom == .pad ? "iPad" : "iPhone"
        #endif
    }

    static func copy(_ text: String) {
        #if os(macOS)
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(text, forType: .string)
        #else
        UIPasteboard.general.string = text
        #endif
    }
}

extension View {
    /// On the phone, a pushed screen's title sits in the bar rather than large below it.
    func inlineTitle() -> some View {
        #if os(macOS)
        self
        #else
        navigationBarTitleDisplayMode(.inline)
        #endif
    }

    /// A menu drawn as its label alone. The Mac needs to be told, and to keep its size; the
    /// phone draws menus that way already and must be free to shrink.
    @ViewBuilder func macMenu() -> some View {
        #if os(macOS)
        menuStyle(.borderlessButton).fixedSize()
        #else
        lineLimit(1)
        #endif
    }

    /// A popover or sheet's size. The Mac needs one; the phone presents them as sheets that
    /// size themselves.
    @ViewBuilder func panelSize(width: CGFloat, height: CGFloat?) -> some View {
        #if os(macOS)
        frame(width: width, height: height)
        #else
        frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .top)
        #endif
    }

    /// On the phone, where a row has no room for words, just the icon (its title stays for
    /// accessibility).
    @ViewBuilder func compactLabel() -> some View {
        #if os(macOS)
        self
        #else
        labelStyle(.iconOnly)
        #endif
    }

    /// Names, paths and addresses are typed as they are: no capital letters, no corrections.
    @ViewBuilder func noAutocapitalization() -> some View {
        #if os(macOS)
        self
        #else
        textInputAutocapitalization(.never).autocorrectionDisabled()
        #endif
    }
}
