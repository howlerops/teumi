// The phone app on a simulated iPhone, as a person uses it: signs in, answers a
// question, leaves, is called back by an alert and answers from there. The
// bridge is the stand-in of app/phone (`cargo run -p teumi-app-phone`), which
// the workflow starts on the same Mac; the alert is the one cloud/bridge makes,
// given to the simulator in place of Apple (.github/workflows/phone-app.yml).

import XCTest

final class PhoneTests: XCTestCase {
    let app = XCUIApplication(bundleIdentifier: "dev.howlerops.teumi")
    let springboard = XCUIApplication(bundleIdentifier: "com.apple.springboard")
    let bridge = "http://127.0.0.1:8899"

    override func setUp() {
        continueAfterFailure = false
    }

    func named(_ words: String, in app: XCUIApplication? = nil) -> XCUIElement {
        (app ?? self.app).descendants(matching: .any).matching(
            NSPredicate(format: "label == %@ OR placeholderValue == %@", words, words)
        ).firstMatch
    }

    func see(_ words: String, _ time: TimeInterval = 20, line: UInt = #line) {
        // A row reads as one: what it says stands among its other words.
        let shown = app.descendants(matching: .any).matching(
            NSPredicate(format: "label CONTAINS %@ OR placeholderValue == %@", words, words)
        ).firstMatch
        if !shown.waitForExistence(timeout: time) {
            picture("not there: \(words)")
            XCTFail("never saw: \(words)\n\(app.debugDescription)", line: line)
        }
    }

    func gone(_ words: String, line: UInt = #line) {
        let left = expectation(for: NSPredicate(format: "exists == false"), evaluatedWith: named(words))
        wait(for: [left], timeout: 20)
    }

    func picture(_ name: String) {
        let shot = XCTAttachment(screenshot: XCUIScreen.main.screenshot())
        shot.name = name
        shot.lifetime = .keepAlways
        add(shot)
    }

    /// The stand-in asks its question again, and its alert comes a moment later.
    func ask() {
        var request = URLRequest(url: URL(string: bridge + "/test/ask")!)
        request.httpMethod = "POST"
        let asked = expectation(description: "asked")
        URLSession.shared.dataTask(with: request) { _, answer, _ in
            XCTAssertEqual((answer as? HTTPURLResponse)?.statusCode, 204)
            asked.fulfill()
        }.resume()
        wait(for: [asked], timeout: 10)
    }

    func testAQuestionIsAnsweredHereAndFromItsAlert() {
        app.launch()
        see("owner token", 60)
        picture("1 sign-in")
        named("the bridge, like bridge.example.com").tap()
        app.typeText(bridge)
        named("owner token").tap()
        app.typeText("owner-token")
        picture("2 sign-in with the keyboard")
        app.typeText("\n")

        // iOS asks whether the app may show alerts, once.
        let allow = springboard.buttons["Allow"]
        if allow.waitForExistence(timeout: 20) {
            picture("3 the question of iOS")
            allow.tap()
        }
        see("old work")
        picture("4 the chats")
        let chat = app.descendants(matching: .any).matching(
            NSPredicate(format: "label CONTAINS %@", "fix the router")).firstMatch
        chat.tap()
        see("rm -rf build")
        picture("5 a question")
        sleep(1)
        named("allow once").tap()
        gone("allow once")
        picture("6 answered")

        // Written with the keyboard up, which covers nothing of it.
        named("Message").tap()
        app.typeText("and the docs")
        XCTAssertTrue(named("send").isHittable)
        picture("7 writing")
        named("send").tap()

        // Away from the app; the alert leads back to the question.
        XCUIDevice.shared.press(.home)
        ask()
        let alert = springboard.descendants(matching: .any).matching(
            NSPredicate(format: "label CONTAINS %@", "A chat waits for your approval.")).firstMatch
        XCTAssertTrue(alert.waitForExistence(timeout: 30), "no alert came")
        picture("8 the alert")
        alert.tap()
        XCTAssertTrue(app.wait(for: .runningForeground, timeout: 20))
        see("rm -rf build")
        picture("9 the question, from the alert")
        sleep(1)
        named("deny").tap()
        gone("deny")
    }

    /// An alert that starts the app, which then needs its sign-in of before.
    func testAnAlertStartsTheApp() {
        app.terminate()
        XCUIDevice.shared.press(.home)
        ask()
        let alert = springboard.descendants(matching: .any).matching(
            NSPredicate(format: "label CONTAINS %@", "A chat waits for your approval.")).firstMatch
        XCTAssertTrue(alert.waitForExistence(timeout: 30), "no alert came")
        alert.tap()
        XCTAssertTrue(app.wait(for: .runningForeground, timeout: 30))
        see("rm -rf build", 40)
        picture("10 started by the alert")
    }
}
