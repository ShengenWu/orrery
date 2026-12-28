import AppKit
import SwiftUI
import Testing
@testable import QuantBenchApp

@MainActor
@Suite(.serialized)
struct WindowHitTestingTests {
    private enum Page: String, CaseIterable {
        case factors, overview, data

        @MainActor @ViewBuilder var view: some View {
            switch self {
            case .factors: FactorsView()
            case .overview: OverviewView()
            case .data: DataView()
            }
        }
    }

    @Test func railPassesThroughPageHitTests() async throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let preferences = InMemoryTestPreferences(values: ["launchIntroPlayed": true])
        for page in Page.allCases {
            let state = makeState(in: directory, preferences: preferences)
            state.initialLoadDone = false
            let baseline = pageWindow(page, overlay: false, state: state, preferences: preferences)
            let overlaid = pageWindow(page, overlay: true, state: state, preferences: preferences)
            defer {
                close(baseline)
                close(overlaid)
            }
            let plain = try #require(baseline.contentView)
            let covered = try #require(overlaid.contentView)
            #expect(plain.bounds.size == covered.bounds.size)
            try #require(String(describing: type(of: plain)).contains("NSHostingView"))
            try #require(String(describing: type(of: covered)).contains("NSHostingView"))

            try await wait(in: covered, "Quick veil mounts") { self.introInput(in: covered) != nil }
            let input = try #require(introInput(in: covered))
            let inputParent = try #require(input.superview)
            var pointsInsideInput = 0
            for x in stride(from: 200, through: 1100, by: 150) {
                for y in stride(from: 100, through: 800, by: 140) {
                    let point = NSPoint(x: x, y: y)
                    #expect(!(covered.hitTest(point) is LaunchWordmarkIntro.InputMonitor.InputView))
                    if input.bounds.contains(input.convert(point, from: covered)) { pointsInsideInput += 1 }
                    #expect(input.hitTest(inputParent.convert(point, from: covered)) == nil)
                }
            }
            #expect(pointsInsideInput > 0)
            state.initialLoadDone = true
            try await wait(in: covered, "Quick veil finishes") { state.introFinished }

            // The sidebar lists have their own AppKit hosts. Check their native hit paths
            // and require the full detail grid to stay free of any representable host.
            for x in stride(from: 200, through: 1100, by: 150) {
                for y in stride(from: 100, through: 800, by: 140) {
                    let point = NSPoint(x: x, y: y)
                    let expected = try #require(plain.hitTest(point))
                    let actual = covered.hitTest(point)
                    let expectedPath = try #require(hitPath(from: expected, through: plain))
                    let actualPath = actual.flatMap { hitPath(from: $0, through: covered) }
                    let sample = "\(page.rawValue) (\(x), \(y)): \(actualPath ?? []) vs \(expectedPath)"
                    #expect(actualPath == expectedPath, Comment(rawValue: sample))
                    #expect(actualPath?.contains { $0.contains("TargetView") } == false, Comment(rawValue: sample))
                    if x >= 500 {
                        #expect(actualPath?.contains { $0.contains("AppKitPlatformViewHost") } == false,
                                Comment(rawValue: sample))
                    }
                }
            }
        }
    }

    @Test func wheelEventScrollsDetailThroughRail() async throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let preferences = InMemoryTestPreferences(values: ["launchIntroPlayed": true])
        let state = makeState(in: directory, preferences: preferences)
        let window = offscreenWindow(ZStack(alignment: .trailing) {
            ScrollableDetail()
                .frame(width: 680)
            FloatingRailOverlay { _ in }
        }
        .environmentObject(state)
        .defaultAppStorage(preferences))
        defer { close(window) }
        let content = try #require(window.contentView)
        try await wait(in: content, "Quick veil finishes") { state.introFinished }
        let location = NSPoint(x: 900, y: 450)
        let detail = try #require(descendants(of: content).compactMap { $0 as? NSScrollView }.first { scroll in
            scroll.bounds.contains(scroll.convert(location, from: nil))
                && (scroll.documentView?.bounds.height ?? 0) > scroll.contentView.bounds.height
        })
        let before = detail.contentView.bounds.origin.y
        let wheel = try #require(CGEvent(scrollWheelEvent2Source: nil, units: .line,
                                        wheelCount: 1, wheel1: -8, wheel2: 0, wheel3: 0))
        // A CG-backed event with no associated window flips Y against the primary display.
        // Supply coordinates that decode to the intended point for direct NSWindow dispatch.
        wheel.location = CGPoint(x: location.x, y: CGDisplayBounds(CGMainDisplayID()).height - location.y)
        let event = try #require(NSEvent(cgEvent: wheel))
        try #require(event.type == .scrollWheel)
        try #require(event.windowNumber == 0)
        try #require(event.locationInWindow == location)
        for _ in 0..<4 where detail.contentView.bounds.origin.y == before {
            window.sendEvent(event)
            try await Task.sleep(for: .milliseconds(50))
        }
        let after = detail.contentView.bounds.origin.y
        print("Detail scroll offset after wheel: \(before) -> \(after)")
        #expect(after > before, "Detail scroll offset after wheel: \(before) -> \(after)")
    }

    private enum Launch: CaseIterable {
        case guidedPlays, guidedSwallowsKey, guidedCommand, quickSkip, quickReady
    }

    @Test(arguments: Launch.allCases)
    private func launchIntroBehavior(_ launch: Launch) async throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let startPlayed = launch == .quickSkip || launch == .quickReady
        let preferences = InMemoryTestPreferences(values: ["launchIntroPlayed": startPlayed])
        let state = makeState(in: directory, preferences: preferences)
        state.initialLoadDone = !startPlayed
        var mounts = 0
        var mounted = false
        let window = offscreenWindow(FloatingRailOverlay { _ in }
            .environmentObject(state)
            .defaultAppStorage(preferences)
            .onPreferenceChange(LaunchWordmarkIntro.MountedKey.self) {
                mounted = $0
                if mounted { mounts += 1 }
            })
        defer { close(window) }
        let content = try #require(window.contentView)
        try await wait(in: content, "Intro mounts once") { mounted && self.introInput(in: content) != nil }
        let input = try #require(introInput(in: content))
        if startPlayed {
            // SwiftUI arms the quick veil's input after it mounts. A key sent earlier is dropped, and
            // the veil's own clock keeps running, so observe the armed state instead of sleeping first.
            try await wait(in: content, "Quick veil arms its input") { input.mode == .quick && input.skip != nil }
        }
        if launch == .guidedSwallowsKey || launch == .guidedCommand || launch == .quickSkip {
            let flags: NSEvent.ModifierFlags = launch == .guidedCommand ? .command : []
            let key = try #require(NSEvent.keyEvent(with: .keyDown, location: .zero, modifierFlags: flags,
                                                    timestamp: 0, windowNumber: window.windowNumber, context: nil,
                                                    characters: "a", charactersIgnoringModifiers: "a",
                                                    isARepeat: false, keyCode: 0))
            try #require(key.window === window)
            let result = input.handle(key)
            if launch == .guidedCommand { #expect(result === key) } else { #expect(result == nil) }
        }
        if launch == .quickReady {
            #expect(!state.introFinished)
            state.initialLoadDone = true
        }
        if startPlayed {
            let deadline = ContinuousClock.now + .seconds(2)
            while !state.introFinished, ContinuousClock.now < deadline {
                try await Task.sleep(for: .milliseconds(10))
                content.layoutSubtreeIfNeeded()
            }
            #expect(state.introFinished, "Quick ready and quick skip should finish before the timeout")
        }
        try await wait(in: content, "Initial intro settles") {
            state.introFinished && !mounted && self.introInput(in: content) == nil
        }
        #expect(preferences.object(forKey: "launchIntroPlayed") as? Bool == true)
        #expect(state.gazePulseToken == (startPlayed || NSWorkspace.shared.accessibilityDisplayShouldReduceMotion ? 0 : 1))
        setPlayed(false, in: preferences)
        try await Task.sleep(for: .seconds(1))
        content.layoutSubtreeIfNeeded()
        #expect(mounts == 1)
        #expect(!mounted)
        #expect(state.introFinished)
        #expect(introInput(in: content) == nil)
    }

    private func pageWindow(_ page: Page, overlay: Bool, state: AppState,
                            preferences: InMemoryTestPreferences) -> NSWindow {
        offscreenWindow(ZStack {
            page.view
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .padding(.leading, ContentView.contentLeading)
            if overlay { FloatingRailOverlay { _ in } }
        }
        .environmentObject(state)
        .defaultAppStorage(preferences))
    }

    private func offscreenWindow(_ root: some View) -> NSWindow {
        let frame = CGRect(x: -10_000, y: -10_000, width: 1180, height: 820)
        let window = OffscreenWindow(contentRect: frame, styleMask: .borderless, backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentViewController = NSHostingController(rootView: root)
        window.setFrame(frame, display: false)
        window.contentView?.layoutSubtreeIfNeeded()
        #expect(NSScreen.screens.allSatisfy { !$0.frame.intersects(window.frame) })
        #expect(window.isVisible == false)
        #expect(window.isKeyWindow == false)
        return window
    }

    private func close(_ window: NSWindow) {
        #expect(window.isVisible == false)
        window.contentViewController = nil
        window.close()
    }

    private func hitPath(from hit: NSView, through root: NSView) -> [String]? {
        var path: [String] = []
        var current: NSView? = hit
        while let view = current {
            path.append(String(describing: type(of: view)))
            if view === root { return path }
            current = view.superview
        }
        return nil
    }

    private func descendants(of view: NSView) -> [NSView] {
        view.subviews.flatMap { [$0] + descendants(of: $0) }
    }

    private func introInput(in view: NSView) -> LaunchWordmarkIntro.InputMonitor.InputView? {
        descendants(of: view).compactMap { $0 as? LaunchWordmarkIntro.InputMonitor.InputView }.first
    }

    private func wait(in view: NSView, _ milestone: String, until condition: () -> Bool) async throws {
        let deadline = ContinuousClock.now + .seconds(10)
        while !condition(), ContinuousClock.now < deadline {
            try await Task.sleep(for: .milliseconds(10))
            view.layoutSubtreeIfNeeded()
        }
        try #require(condition(), Comment(rawValue: milestone))
    }

    private func setPlayed(_ value: Bool, in preferences: InMemoryTestPreferences) {
        let key = "launchIntroPlayed"
        preferences.willChangeValue(forKey: key)
        preferences.set(value, forKey: key)
        preferences.didChangeValue(forKey: key)
    }

    private func makeState(in directory: TemporaryTestDirectory, preferences: InMemoryTestPreferences) -> AppState {
        let state = AppState(preferences: preferences,
                             recentStore: RecentWorkspacesStore(fileURL: directory.url.appendingPathComponent("recent.json")),
                             engineManager: EngineProcessManager(binaryURL: directory.url.appendingPathComponent("qb"),
                                                                 logURL: directory.url.appendingPathComponent("engine.log"),
                                                                 symlinkURL: directory.url.appendingPathComponent("bin/qb")),
                             defaultWorkspaceURL: directory.url, environment: [:], detectMCPStatuses: { [] })
        state.initialLoadDone = true
        return state
    }
}

private final class OffscreenWindow: NSWindow {
    override func sendEvent(_ event: NSEvent) {
        if event.type == .scrollWheel, event.windowNumber == 0 {
            // AppKit drops windowless CG-backed scroll events in NSWindow.sendEvent.
            // Route this test event through the actual hit view and its responder chain.
            contentView?.hitTest(event.locationInWindow)?.scrollWheel(with: event)
        } else {
            super.sendEvent(event)
        }
    }
}

private struct ScrollableDetail: NSViewRepresentable {
    private final class Document: NSView {
        override var isFlipped: Bool { true }
    }

    func makeNSView(context: Context) -> NSScrollView {
        let scroll = NSScrollView()
        scroll.hasVerticalScroller = true
        let document = Document(frame: NSRect(x: 0, y: 0, width: 640, height: 1600))
        for row in 0..<40 {
            let field = NSTextField(labelWithString: "Detail row \(row + 1)")
            field.frame = NSRect(x: 24, y: row * 40, width: 240, height: 28)
            document.addSubview(field)
        }
        scroll.documentView = document
        return scroll
    }

    func updateNSView(_ scroll: NSScrollView, context: Context) {}
}
