import XCTest

/// Taps through the app against the fixture servers (see `scripts/test-ios`): the list, an
/// approval, the new-thread screen with its menus, folder browser and add-login sheet, a
/// message sent and answered, and forgetting a host. Each step saves a screenshot.
final class Walkthrough: XCTestCase {
    private let app = XCUIApplication()
    private let env = ProcessInfo.processInfo.environment
    private var step = 0

    override func setUp() {
        continueAfterFailure = false
        app.launchEnvironment["NIX_CODE_AUTO_ENROLL"] = env["NIX_CODE_SERVERS"] ?? ""
        app.launch()
    }

    @MainActor
    func testWalkthrough() throws {
        // The list, with threads from both hosts.
        wait(app.staticTexts["Waiting on you"], 40)
        wait(button(containing: "Upgrade the kernel module build"))
        shot("list")

        // An approval: allow it and the turn carries on to its end.
        button(containing: "Install the server as a launchd service").tap()
        wait(app.buttons["Allow"])
        shot("approval")
        app.buttons["Allow"].tap()
        gone(app.buttons["Allow"])
        wait(app.buttons["Send"])
        shot("approved")
        back()

        // A new thread: host, folder, login, model.
        app.buttons["New Thread"].tap()
        wait(app.staticTexts["What should Claude work on?"])
        shot("draft")

        hostMenu.tap()
        shot("host-menu")
        button(containing: "macbook", last: true).tap()

        button(containing: "folder", identifier: "draft.folder").tap()
        let path = app.textFields["Path on macbook"]
        wait(path)
        shot("folders")
        app.buttons["Home folder"].tap()
        wait(app.buttons["folder.src"])
        app.buttons["folder.src"].tap()
        wait(app.buttons["folder.website"])
        app.buttons["folder.website"].tap()
        wait(app.buttons["Choose website"])
        shot("folders-website")
        app.buttons["Choose website"].tap()
        gone(path)

        button(containing: "login", identifier: "draft.login").tap()
        shot("login-menu")
        app.buttons["Add a login…"].tap()
        let name = app.textFields["login.name"]
        wait(name)
        shot("add-login")
        name.tap()
        name.typeText("phone")
        app.buttons["login.add"].tap()
        gone(name)
        wait(button(containing: "Claude (phone)"))

        button(containing: "model", identifier: "draft.model").tap()
        shot("model-menu")
        button(containing: "Haiku").tap()
        shot("draft-filled")

        // Send it; the fixture's Claude answers "ok".
        let message = app.textFields["Describe the task…"].exists ? app.textFields["Describe the task…"] : app.textViews.firstMatch
        message.tap()
        message.typeText("Say hi")
        app.buttons["Send"].tap()
        wait(app.staticTexts["ok"], 20)
        shot("sent")
        back()

        // The hosts sheet: forget the second host and its threads leave the list.
        app.buttons["Hosts"].tap()
        let second = app.staticTexts["max-framework"]
        wait(second)
        shot("hosts")
        second.swipeLeft()
        wait(app.buttons["Forget"])
        app.buttons["Forget"].tap()
        wait(app.staticTexts["Forget max-framework?"])
        shot("forget-confirm")
        app.buttons.matching(identifier: "Forget").element(boundBy: 0).tap()
        gone(second)
        shot("hosts-after")

        // Adding a host swaps the sheet for the enrollment screen.
        button(containing: "Add a host").tap()
        wait(app.staticTexts["Add a host"])
        shot("add-host")
        app.buttons["Cancel"].tap()
        gone(app.staticTexts["Add a host"])
        gone(button(containing: "Upgrade the kernel module build"))
        shot("forgotten")
    }

    // MARK: Helpers

    private var hostMenu: XCUIElement { app.buttons["draft.host"] }

    private func button(containing text: String, identifier: String? = nil, last: Bool = false) -> XCUIElement {
        if let identifier { return app.buttons[identifier] }
        let matches = app.buttons.containing(NSPredicate(format: "label CONTAINS %@", text))
        return last ? matches.element(boundBy: matches.count - 1) : matches.firstMatch
    }

    private func wait(_ element: XCUIElement, _ seconds: TimeInterval = 10, file: StaticString = #filePath, line: UInt = #line) {
        if !element.waitForExistence(timeout: seconds) {
            shot("failed")
            XCTFail("never appeared: \(element)\n\(app.debugDescription)", file: file, line: line)
        }
    }

    private func gone(_ element: XCUIElement, _ seconds: TimeInterval = 10, file: StaticString = #filePath, line: UInt = #line) {
        if !element.waitForNonExistence(timeout: seconds) {
            shot("failed")
            XCTFail("still there: \(element)", file: file, line: line)
        }
    }

    private func back() {
        app.navigationBars.buttons.element(boundBy: 0).tap()
    }

    /// Saves the screen as `<NIX_CODE_SHOTS>/NN-name.png`.
    private func shot(_ name: String) {
        step += 1
        guard let dir = env["NIX_CODE_SHOTS"] else { return }
        let file = URL(fileURLWithPath: dir).appendingPathComponent(String(format: "%02d-%@.png", step, name))
        try? XCUIScreen.main.screenshot().pngRepresentation.write(to: file)
    }
}
