import AppKit
import Combine
import CoreFoundation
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

    @Test func railPassesThroughPageHitTests() throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let preferences = InMemoryTestPreferences(values: ["launchIntroPlayed": true])
        for page in Page.allCases {
            let state = makeState(in: directory, preferences: preferences)
            state.initialLoadDone = false
            let clock = ManualLaunchIntroClock()
            let baseline = pageWindow(page, overlay: false, state: state, preferences: preferences, clock: clock)
            let overlaid = pageWindow(page, overlay: true, state: state, preferences: preferences, clock: clock)
            defer {
                close(baseline)
                close(overlaid)
            }
            let plain = try #require(baseline.contentView)
            let covered = try #require(overlaid.contentView)
            #expect(plain.bounds.size == covered.bounds.size)
            try #require(String(describing: type(of: plain)).contains("NSHostingView"))
            try #require(String(describing: type(of: covered)).contains("NSHostingView"))

            clock.render(in: covered)
            let input = try #require(introInput(in: covered), "Quick veil mounts")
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
            #expect(!state.introFinished)
            state.initialLoadDone = true
            clock.render(in: covered)
            clock.advance(to: 350, in: covered)
            #expect(!state.introFinished)
            clock.advance(to: 450, in: covered)
            #expect(!state.introFinished)
            clock.advance(to: 550, in: covered)
            try #require(state.introFinished, "Quick veil finishes")
            try #require(introInput(in: covered) == nil)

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
        let clock = ManualLaunchIntroClock()
        let window = offscreenWindow(ZStack(alignment: .trailing) {
            ScrollableDetail()
                .frame(width: 680)
            clock.wrap(FloatingRailOverlay { _ in })
        }
        .environmentObject(state)
        .defaultAppStorage(preferences))
        defer { close(window) }
        let content = try #require(window.contentView)
        clock.render(in: content)
        clock.advance(to: 550, in: content)
        try #require(state.introFinished, "Quick veil finishes")
        try await finishWindowUpdate()
        clock.render(in: content)
        try #require(introInput(in: content) == nil, "Quick veil input monitor retires")

        let location = NSPoint(x: 900, y: 450)
        let detail = try #require(descendants(of: content).compactMap { $0 as? NSScrollView }.first { scroll in
            scroll.bounds.contains(scroll.convert(location, from: nil))
                && (scroll.documentView?.bounds.height ?? 0) > scroll.contentView.bounds.height
        })
        let clip = detail.contentView
        let before = clip.bounds.origin.y
        let wheel = try #require(CGEvent(scrollWheelEvent2Source: nil, units: .line,
                                        wheelCount: 1, wheel1: -8, wheel2: 0, wheel3: 0))
        // A CG-backed event with no associated window flips Y against the primary display.
        // Supply coordinates that decode to the intended point for direct NSWindow dispatch.
        wheel.location = CGPoint(x: location.x, y: CGDisplayBounds(CGMainDisplayID()).height - location.y)
        let event = try #require(NSEvent(cgEvent: wheel))
        try #require(event.type == .scrollWheel)
        try #require(event.windowNumber == 0)
        try #require(event.locationInWindow == location)
        let (changes, boundsChanged) = AsyncStream<Void>.makeStream(bufferingPolicy: .bufferingNewest(1))
        clip.postsBoundsChangedNotifications = true
        let observer = NotificationCenter.default.addObserver(
            forName: NSView.boundsDidChangeNotification, object: clip, queue: nil
        ) { _ in
            boundsChanged.yield(())
        }
        let deadline = DispatchWorkItem { boundsChanged.finish() }
        defer {
            deadline.cancel()
            boundsChanged.finish()
            NotificationCenter.default.removeObserver(observer)
        }
        DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(200), execute: deadline)
        window.sendEvent(event)
        if clip.bounds.origin.y <= before {
            for await _ in changes {
                if clip.bounds.origin.y > before { break }
            }
        }
        let after = clip.bounds.origin.y
        print("Detail scroll offset after wheel: \(before) -> \(after)")
        #expect(after > before, "Detail scroll offset after wheel: \(before) -> \(after)")
    }

    private func finishWindowUpdate() async throws {
        // SwiftUI can finish the intro during layout while AppKit still has pending window updates.
        await withCheckedContinuation { continuation in
            let observer = CFRunLoopObserverCreateWithHandler(
                nil, CFRunLoopActivity.beforeWaiting.rawValue, false, CFIndex.max
            ) { observer, _ in
                CFRunLoopObserverInvalidate(observer)
                continuation.resume()
            }
            CFRunLoopAddObserver(CFRunLoopGetMain(), observer, .commonModes)
        }
        try Task.checkCancellation()
    }

    private enum Launch: CaseIterable {
        case guidedPlays, guidedSwallowsKey, guidedCommand, quickSkip, quickReady
    }

    private enum IntroEvent: Equatable {
        case mounted(Bool, at: Int)
        case ready(at: Int)
        case key(at: Int)
        case finished(at: Int)
        case sample(at: Int, ready: Bool, finished: Bool, mounted: Bool, hasInput: Bool, played: Bool, pulse: Int)
    }

    @Test(arguments: Launch.allCases)
    private func launchIntroBehavior(_ launch: Launch) async throws {
        _ = try await exerciseLaunch(launch, pause: false)
    }

    @Test(arguments: [Launch.quickReady, .quickSkip])
    private func launchIntroIgnoresWallClockPause(_ launch: Launch) async throws {
        let uninterrupted = try await exerciseLaunch(launch, pause: false)
        let interrupted = try await exerciseLaunch(launch, pause: true)
        #expect(interrupted == uninterrupted)
    }

    private func exerciseLaunch(_ launch: Launch, pause: Bool) async throws -> [IntroEvent] {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let startPlayed = launch == .quickSkip || launch == .quickReady
        let preferences = InMemoryTestPreferences(values: ["launchIntroPlayed": startPlayed])
        let state = makeState(in: directory, preferences: preferences)
        state.initialLoadDone = !startPlayed
        let clock = ManualLaunchIntroClock()
        var events: [IntroEvent] = []
        var finishedAt: Int?
        var mounts = 0
        var mounted = false
        let finishObserver = state.$introFinished.dropFirst().sink { finished in
            if finished {
                finishedAt = clock.milliseconds
                events.append(.finished(at: clock.milliseconds))
            }
        }
        defer { finishObserver.cancel() }
        let window = offscreenWindow(clock.wrap(FloatingRailOverlay { _ in }
            .environmentObject(state)
            .defaultAppStorage(preferences)
            .onPreferenceChange(LaunchWordmarkIntro.MountedKey.self) {
                mounted = $0
                if mounted { mounts += 1 }
                events.append(.mounted(mounted, at: clock.milliseconds))
            }))
        defer {
            clock.cancelScheduledLanding()
            close(window)
        }
        let content = try #require(window.contentView)

        func sample() {
            events.append(.sample(at: clock.milliseconds, ready: state.initialLoadDone, finished: state.introFinished,
                                  mounted: mounted, hasInput: introInput(in: content) != nil,
                                  played: preferences.bool(forKey: "launchIntroPlayed"), pulse: state.gazePulseToken))
        }

        func advance(to milliseconds: Int) {
            clock.advance(to: milliseconds, in: content)
            sample()
        }

        func pauseAtCurrentFrame() async throws {
            sample()
            if pause {
                // Exceed both the old two-second check and the full 2.7-second quick veil
                // fallback, without advancing this window's animation clock.
                let start = ContinuousClock.now
                try await Task.sleep(for: .milliseconds(3_100))
                let elapsed = start.duration(to: .now)
                #expect(elapsed > .milliseconds(2_700))
                print("Intro pause \(launch) at \(clock.milliseconds) ms virtual: \(elapsed) real")
            }
            clock.render(in: content)
            sample()
        }

        clock.render(in: content)
        try #require(mounted, "Intro mounts once")
        let input = try #require(introInput(in: content))
        try #require(input.mode == (startPlayed ? .quick : .guided))
        try #require(input.skip != nil)
        #expect(!state.introFinished)
        sample()

        if launch == .guidedSwallowsKey || launch == .guidedCommand || launch == .quickSkip {
            let flags: NSEvent.ModifierFlags = launch == .guidedCommand ? .command : []
            let key = try #require(NSEvent.keyEvent(with: .keyDown, location: .zero, modifierFlags: flags,
                                                    timestamp: 0, windowNumber: window.windowNumber, context: nil,
                                                    characters: "a", charactersIgnoringModifiers: "a",
                                                    isARepeat: false, keyCode: 0))
            try #require(key.window === window)
            events.append(.key(at: clock.milliseconds))
            let result = input.handle(key)
            if launch == .guidedCommand { #expect(result === key) } else { #expect(result == nil) }
        }

        if launch == .quickReady {
            advance(to: 350)
            #expect(!state.introFinished)
            advance(to: 400)
            try await pauseAtCurrentFrame()
            #expect(!state.introFinished)
            events.append(.ready(at: clock.milliseconds))
            state.initialLoadDone = true
            clock.render(in: content)
        } else if launch == .quickSkip {
            try await pauseAtCurrentFrame()
            #expect(!state.introFinished)
        }

        if startPlayed {
            let trigger = clock.milliseconds
            advance(to: trigger + 100)
            #expect(!state.introFinished)
            #expect(mounted && introInput(in: content) != nil)
            advance(to: trigger + 199)
            #expect(!state.introFinished)
            // Step past the fade boundary to account for Date's floating-point representation.
            advance(to: trigger + 201)
            let finish = try #require(finishedAt)
            #expect(finish <= trigger + 2_000, "Quick ready and quick skip should finish before the timeout")
            #expect(state.initialLoadDone == (launch == .quickReady))
        } else if NSWorkspace.shared.accessibilityDisplayShouldReduceMotion {
            advance(to: 400)
            #expect(!state.introFinished)
            advance(to: 500)
            #expect(!state.introFinished)
            advance(to: 601)
        } else {
            advance(to: 900)
            #expect(!state.introFinished)
            advance(to: 2_500)
            #expect(!state.introFinished)
            advance(to: 3_000)
            #expect(!state.introFinished)
            advance(to: 3_150)
            #expect(!state.introFinished)
            advance(to: 3_301)
            #expect(!state.introFinished)
            advance(to: 3_301 + ManualLaunchIntroClock.landingCompletionDelay)
        }

        try #require(state.introFinished && !mounted && introInput(in: content) == nil, "Initial intro settles")
        #expect(clock.milliseconds <= 10_000)
        #expect(preferences.object(forKey: "launchIntroPlayed") as? Bool == true)
        #expect(state.gazePulseToken == (startPlayed || NSWorkspace.shared.accessibilityDisplayShouldReduceMotion ? 0 : 1))
        setPlayed(false, in: preferences)
        clock.render(in: content)
        advance(to: clock.milliseconds + 1_000)
        #expect(mounts == 1)
        #expect(!mounted)
        #expect(state.introFinished)
        #expect(introInput(in: content) == nil)
        return events
    }

    private func pageWindow(_ page: Page, overlay: Bool, state: AppState,
                            preferences: InMemoryTestPreferences, clock: ManualLaunchIntroClock) -> NSWindow {
        offscreenWindow(clock.wrap(ZStack {
            page.view
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .padding(.leading, ContentView.contentLeading)
            if overlay { FloatingRailOverlay { _ in } }
        }
        .environmentObject(state)
        .defaultAppStorage(preferences)))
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
