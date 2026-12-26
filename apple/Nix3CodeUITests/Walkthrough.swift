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
        app.launchEnvironment["NIX3CODE_AUTO_ENROLL"] = env["NIX3CODE_SERVERS"] ?? ""
        app.launchEnvironment["NIX3CODE_FIXTURE_LABEL"] = env["NIX3CODE_FIXTURE_LABEL"]
        // On the Mac, a scratch data directory: never the user's own enrollments.
        if let data = env["NIX3CODE_APP_DATA"] { app.launchEnvironment["NIX3CODE_APP_DATA"] = data }
        app.launch()
    }

    #if os(iOS)
    @MainActor
    func testGuidedLogins() throws {
        XCTAssertEqual(env["NIX3CODE_GUIDE_TEST"], "1")
        wait(button(containing: "Upgrade the kernel module build"), 40)
        let guide = app.buttons["login.guide"]
        wait(guide)
        guide.tap()
        let next = app.buttons["login.next"]
        wait(next)
        var remaining: Set<String> = ["macbook", "max-framework"]
        let field = app.secureTextFields["signin.code"]
        for _ in 0..<2 {
            wait(next)
            let target = try XCTUnwrap(remaining.first { next.label.hasSuffix(" on " + $0) })
            remaining.remove(target)
            next.tap()
            wait(field)
            field.tap()
            field.typeText("good-code")
            app.buttons["signin.finish"].tap()
            gone(field)
            wait(app.staticTexts["Signed in to Claude (guided) on \(target)."])
        }
        wait(app.staticTexts["No more sign-ins are waiting on connected devices."])
        app.buttons["Done"].tap()
        gone(guide)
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

        // A message sent while Claude works waits in the queue, and can be withdrawn.
        button(containing: "Refactor the markdown parser").tap()
        wait(app.staticTexts["Then update the tests to match"])
        let reply = app.textFields["Reply…"].exists ? app.textFields["Reply…"] : app.textViews.firstMatch
        reply.tap()
        reply.typeText("And run them")
        app.buttons["Send"].tap()
        wait(app.staticTexts["And run them"])
        shot("queued")
        app.buttons.matching(identifier: "Remove queued message").element(boundBy: 1).tap()
        gone(app.staticTexts["And run them"])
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

        // A new login signs in: a wrong code is refused, the right one finishes it.
        let code = app.secureTextFields["signin.code"]
        wait(code)
        shot("sign-in")
        code.tap()
        code.typeText("wrong")
        app.buttons["signin.finish"].tap()
        wait(app.staticTexts["Claude didn't confirm this login. Start again and approve the new request in your browser."])
        shot("sign-in-refused")
        app.buttons["Start again"].tap()
        wait(code)
        code.tap()
        code.typeText("good-code")
        app.buttons["signin.finish"].tap()
        gone(code)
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

    #else
    /// The same journey on the Mac, where menus, the folder popover and the host's context
    /// menu are different controls.
    @MainActor
    func testWalkthrough() throws {
        wait(app.staticTexts["Waiting on you"], 40)
        wait(button(containing: "Upgrade the kernel module build"))
        shot("list")

        button(containing: "Install the server as a launchd service").click()
        wait(app.buttons["Allow"])
        shot("approval")
        app.buttons["Allow"].click()
        gone(app.buttons["Allow"])
        shot("approved")

        app.buttons["New Thread"].firstMatch.click()
        wait(app.staticTexts["What should Claude work on?"])
        shot("draft")

        app.menuButtons["draft.host"].click()
        shot("host-menu")
        app.menuItems.containing(NSPredicate(format: "title CONTAINS %@", "macbook")).firstMatch.click()

        app.buttons["draft.folder"].click()
        let path = app.textFields["Path on macbook"]
        wait(path)
        shot("folders")
        app.buttons["Home folder"].click()
        wait(app.buttons["folder.src"])
        app.buttons["folder.src"].click()
        wait(app.buttons["folder.website"])
        app.buttons["folder.website"].click()
        wait(app.buttons["Choose website"])
        shot("folders-website")
        app.buttons["Choose website"].click()
        gone(path)

        app.menuButtons["draft.login"].click()
        shot("login-menu")
        app.menuItems["Add a login…"].click()
        let name = app.textFields["login.name"]
        wait(name)
        shot("add-login")
        name.click()
        name.typeText("desk")
        app.buttons["login.add"].click()

        let code = app.secureTextFields["signin.code"]
        wait(code)
        shot("sign-in")
        code.click()
        code.typeText("wrong")
        app.buttons["signin.finish"].click()
        wait(app.staticTexts["Claude didn't confirm this login. Start again and approve the new request in your browser."])
        shot("sign-in-refused")
        app.buttons["Start again"].click()
        wait(code)
        code.click()
        code.typeText("good-code")
        app.buttons["signin.finish"].click()
        gone(code)

        app.menuButtons["draft.model"].click()
        shot("model-menu")
        app.menuItems.containing(NSPredicate(format: "title CONTAINS %@", "Haiku")).firstMatch.click()
        shot("draft-filled")

        let message = app.textFields["Describe the task…"].exists ? app.textFields["Describe the task…"] : app.textViews.firstMatch
        message.click()
        message.typeText("Say hi")
        app.buttons["Send"].click()
        wait(app.staticTexts["ok"], 20)
        shot("sent")

        let second = app.staticTexts["max-framework"].firstMatch
        wait(second)
        second.rightClick()
        shot("host-context")
        app.menuItems.containing(NSPredicate(format: "title CONTAINS %@", "Forget max-framework")).firstMatch.click()
        wait(app.buttons["Forget"])
        shot("forget-confirm")
        app.buttons["Forget"].click()
        gone(button(containing: "Upgrade the kernel module build"))
        shot("forgotten")

        button(containing: "Add a host").click()
        wait(app.staticTexts["Add a host"])
        shot("add-host")
        app.buttons["Cancel"].click()
        gone(app.staticTexts["Add a host"])
    }
    #endif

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

    #if os(iOS)
    private func back() {
        app.navigationBars.buttons.element(boundBy: 0).tap()
    }
    #endif

    /// Saves the screen as `<NIX3CODE_SHOTS>/NN-name.png`.
    private func shot(_ name: String) {
        step += 1
        guard let dir = env["NIX3CODE_SHOTS"] else { return }
        let file = URL(fileURLWithPath: dir).appendingPathComponent(String(format: "%02d-%@.png", step, name))
        // On the Mac only the app's own window: never the rest of the screen.
        #if os(macOS)
        let image = app.windows.firstMatch.screenshot()
        #else
        let image = XCUIScreen.main.screenshot()
        #endif
        try? image.pngRepresentation.write(to: file)
    }
}
