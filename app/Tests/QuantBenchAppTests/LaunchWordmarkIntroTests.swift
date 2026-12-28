import AppKit
import SwiftUI
import Testing
@testable import QuantBenchApp

@MainActor
@Test func reducedMotionShowsStaticWordmarkThenFadesWithoutLanding() {
    let first = LaunchWordmarkIntro.frame(at: 0, readyAt: nil, reduceMotion: true)
    #expect(first.written == 1)
    #expect(first.share == 1)
    #expect(first.cometAngle == 40)
    #expect(first.opacity == 1)
    #expect(!first.isFlying)
    #expect(LaunchWordmarkIntro.frame(at: 0.4, readyAt: 0, reduceMotion: true) == first)

    let fading = LaunchWordmarkIntro.frame(at: 0.5, readyAt: nil, reduceMotion: true)
    #expect(fading.share == 1)
    #expect(fading.cometAngle == first.cometAngle)
    #expect(fading.opacity > 0 && fading.opacity < 1)
    #expect(!fading.isFlying)

    let gone = LaunchWordmarkIntro.frame(at: 0.6, readyAt: 0, reduceMotion: true)
    #expect(gone.opacity == 0)
    #expect(!gone.isFlying)
    #expect(!LaunchWordmarkIntro.frame(at: 6, readyAt: nil, reduceMotion: true).isFlying)
}

@MainActor
@Test
func guidedKeyIsSwallowedAndFullPlaybackPersists() throws {
    let directory = try TemporaryTestDirectory()
    defer { directory.remove() }
    let defaults = InMemoryTestPreferences()
    let state = launchState(directory: directory, defaults: defaults)
    state.initialLoadDone = true
    var mounted = false
    let overlay = FloatingRailOverlay { _ in }
        .environmentObject(state)
        .defaultAppStorage(defaults)
        .onPreferenceChange(LaunchWordmarkIntro.MountedKey.self) { mounted = $0 }
    let clock = ManualLaunchIntroClock()
    let controller = NSHostingController(rootView: clock.wrap(overlay))
    let window = launchWindow()
    window.contentViewController = controller
    defer {
        clock.cancelScheduledLanding()
        window.contentViewController = nil
    }
    clock.render(in: controller.view)
    try #require(mounted, "Intro mounted")
    let input = try #require(introInput(in: controller.view))
    let key = try #require(NSEvent.keyEvent(with: .keyDown, location: .zero, modifierFlags: [],
                                           timestamp: 0, windowNumber: window.windowNumber, context: nil,
                                           characters: "a", charactersIgnoringModifiers: "a", isARepeat: false,
                                           keyCode: 0))
    try #require(key.window === window)
    #expect(input.handle(key) == nil)
    #expect(!state.introFinished)
    if NSWorkspace.shared.accessibilityDisplayShouldReduceMotion {
        clock.advance(to: 601, in: controller.view)
    } else {
        clock.advance(to: 3_301, in: controller.view)
        #expect(!state.introFinished)
        clock.advance(to: 3_301 + ManualLaunchIntroClock.landingCompletionDelay, in: controller.view)
    }
    try #require(state.introFinished, "Intro finished")
    #expect(defaults.bool(forKey: "launchIntroPlayed"))
    #expect(state.gazePulseToken == (NSWorkspace.shared.accessibilityDisplayShouldReduceMotion ? 0 : 1))
    #expect(!window.isVisible)
}

@MainActor
@Test(arguments: [true, false])
func playedIntroMountsQuickVeil(ready: Bool) throws {
    let directory = try TemporaryTestDirectory()
    defer { directory.remove() }
    let defaults = InMemoryTestPreferences()
    defaults.set(true, forKey: "launchIntroPlayed")
    let state = launchState(directory: directory, defaults: defaults)
    state.initialLoadDone = ready
    var mounts = 0
    let clock = ManualLaunchIntroClock()
    let controller = NSHostingController(rootView: clock.wrap(FloatingRailOverlay { _ in }
        .environmentObject(state)
        .defaultAppStorage(defaults)
        .onPreferenceChange(LaunchWordmarkIntro.MountedKey.self) { if $0 { mounts += 1 } }))
    let window = launchWindow()
    window.contentViewController = controller
    defer { window.contentViewController = nil }
    clock.render(in: controller.view)
    try #require(introInput(in: controller.view) != nil)
    // With neither readiness nor input, the quick veil departs at its maximum hold.
    let departure = ready ? 350 : 2_500
    clock.advance(to: departure, in: controller.view)
    #expect(!state.introFinished)
    clock.advance(to: departure + 100, in: controller.view)
    #expect(!state.introFinished)
    clock.advance(to: departure + 199, in: controller.view)
    #expect(!state.introFinished)
    clock.advance(to: departure + 201, in: controller.view)
    try #require(state.introFinished, "Intro finished")
    try #require(introInput(in: controller.view) == nil, "Quick input monitor retired")
    #expect(state.initialLoadDone == ready)
    #expect(mounts == 1)
    #expect(defaults.bool(forKey: "launchIntroPlayed"))
    #expect(state.gazePulseToken == 0)
    #expect(!window.isVisible)
}

@MainActor
private func launchState(directory: TemporaryTestDirectory, defaults: InMemoryTestPreferences) -> AppState {
    AppState(preferences: defaults,
             recentStore: RecentWorkspacesStore(fileURL: directory.url.appendingPathComponent("recent.json")),
             engineManager: EngineProcessManager(binaryURL: directory.url.appendingPathComponent("qb"),
                                                 logURL: directory.url.appendingPathComponent("engine.log"),
                                                 symlinkURL: directory.url.appendingPathComponent("bin/qb")),
             defaultWorkspaceURL: directory.url, environment: [:], detectMCPStatuses: { [] })
}

@MainActor
private func launchWindow() -> NSWindow {
    NSWindow(contentRect: CGRect(x: -10_000, y: -10_000, width: 640, height: 480),
             styleMask: [.titled], backing: .buffered, defer: false)
}

@MainActor
private func introInput(in view: NSView) -> LaunchWordmarkIntro.InputMonitor.InputView? {
    (view as? LaunchWordmarkIntro.InputMonitor.InputView) ?? view.subviews.lazy.compactMap { introInput(in: $0) }.first
}

@MainActor
@Test func guidedCommandQReachesApplication() throws {
    try checkCommandQ(mode: .guided, expectedSkips: 0)
}

@MainActor
@Test func quickCommandQSkipsAndReachesApplication() throws {
    try checkCommandQ(mode: .quick, expectedSkips: 1)
}

@MainActor
private func checkCommandQ(mode: LaunchWordmarkIntro.Mode, expectedSkips: Int) throws {
    let input = LaunchWordmarkIntro.InputMonitor.InputView()
    let window = launchWindow()
    window.contentView = input
    defer { window.contentView = nil }
    var skips = 0
    input.mode = mode
    input.skip = { skips += 1 }
    let event = try #require(NSEvent.keyEvent(with: .keyDown, location: .zero, modifierFlags: [.command],
                                              timestamp: 0, windowNumber: window.windowNumber, context: nil,
                                              characters: "q", charactersIgnoringModifiers: "q", isARepeat: false,
                                              keyCode: 12))
    #expect(input.handle(event) === event)
    try #require(event.window === window)
    #expect(skips == expectedSkips)
    #expect(!window.isVisible)
}

@MainActor
@Test(arguments: [false, true])
func mouseInputLetsTitleBarAndWindowlessEventsThrough(quick: Bool) throws {
    let input = LaunchWordmarkIntro.InputMonitor.InputView()
    let window = launchWindow()
    window.contentView = input
    defer { window.contentView = nil }
    var skips = 0
    input.mode = quick ? .quick : .guided
    input.skip = { skips += 1 }

    func mouseDown(_ type: NSEvent.EventType, y: CGFloat, windowNumber: Int) throws -> NSEvent {
        try #require(NSEvent.mouseEvent(with: type, location: NSPoint(x: 20, y: y), modifierFlags: [],
                                        timestamp: 0, windowNumber: windowNumber, context: nil,
                                        eventNumber: 1, clickCount: 1, pressure: 1))
    }

    let title = try mouseDown(.leftMouseDown, y: window.contentLayoutRect.maxY, windowNumber: window.windowNumber)
    try #require(title.window === window)
    #expect(input.handle(title) === title)
    let windowless = try mouseDown(.leftMouseDown, y: 20, windowNumber: 0)
    #expect(input.handle(windowless) === windowless)
    #expect(skips == 0)

    for type in [NSEvent.EventType.leftMouseDown, .rightMouseDown, .otherMouseDown] {
        let click = try mouseDown(type, y: 20, windowNumber: window.windowNumber)
        try #require(click.window === window)
        #expect(input.handle(click) == nil)
    }
    #expect(skips == (quick ? 3 : 0))
    #expect(!window.isVisible)
}

@MainActor
@Test(arguments: [
    (0.0 as TimeInterval?, 0.35, 0.55),
    (1.0 as TimeInterval?, 1.0, 1.2),
    (nil as TimeInterval?, 2.5, 2.7),
])
func quickOpacityHoldsThenFades(readyAt: TimeInterval?, departure: TimeInterval, end: TimeInterval) {
    for (elapsed, expected) in [
        (0, 1.0), (departure.nextDown, 1), (departure, 1),
        ((departure + end) / 2, 0.5), (end, 0), (end.nextUp, 0),
    ] {
        let opacity = LaunchWordmarkIntro.quickOpacity(at: elapsed, readyAt: readyAt)
        #expect(abs(opacity - expected) < 1e-12, "elapsed: \(elapsed), ready: \(String(describing: readyAt))")
    }
}

@Test func landingPulseRespectsCompletionAndReducedMotion() {
    #expect(!FloatingRailOverlay.shouldPulse(completed: false, reduceMotion: false))
    #expect(!FloatingRailOverlay.shouldPulse(completed: false, reduceMotion: true))
    #expect(FloatingRailOverlay.shouldPulse(completed: true, reduceMotion: false))
    #expect(!FloatingRailOverlay.shouldPulse(completed: true, reduceMotion: true))
}
