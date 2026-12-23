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
@Test(arguments: [true, false])
func launchIntroPersistsOnlyFullPlayback(complete: Bool) async throws {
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
    let controller = NSHostingController(rootView: overlay)
    let window = launchWindow()
    window.contentViewController = controller
    defer { window.contentViewController = nil }
    controller.view.layoutSubtreeIfNeeded()
    try await pollIntro("intro mounted") { mounted }
    if !complete {
        let input = try #require(introInput(in: controller.view))
        let key = try #require(NSEvent.keyEvent(with: .keyDown, location: .zero, modifierFlags: [],
                                               timestamp: 0, windowNumber: window.windowNumber, context: nil,
                                               characters: "a", charactersIgnoringModifiers: "a", isARepeat: false,
                                               keyCode: 0))
        #expect(input.handle(key) == nil)
    }
    try await pollIntro("intro finished") { state.introFinished }
    #expect(defaults.bool(forKey: "launchIntroPlayed") == complete)
    if !complete { #expect(state.gazePulseToken == 0) }
    #expect(!window.isVisible)
}

@MainActor
@Test func playedIntroDoesNotMountOrPulse() async throws {
    let directory = try TemporaryTestDirectory()
    defer { directory.remove() }
    let defaults = InMemoryTestPreferences()
    defaults.set(true, forKey: "launchIntroPlayed")
    let state = launchState(directory: directory, defaults: defaults)
    state.initialLoadDone = true
    var everMounted = false
    let controller = NSHostingController(rootView: FloatingRailOverlay { _ in }
        .environmentObject(state)
        .defaultAppStorage(defaults)
        .onPreferenceChange(LaunchWordmarkIntro.MountedKey.self) { everMounted = everMounted || $0 })
    let window = launchWindow()
    window.contentViewController = controller
    defer { window.contentViewController = nil }
    controller.view.layoutSubtreeIfNeeded()
    try await pollIntro("intro finished") { state.introFinished }
    #expect(!everMounted)
    #expect(introInput(in: controller.view) == nil)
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
private func pollIntro(_ milestone: String, _ condition: () -> Bool) async throws {
    let deadline = ContinuousClock.now + .seconds(45)
    while !condition(), ContinuousClock.now < deadline {
        try await Task.sleep(for: .milliseconds(20))
    }
    try #require(condition(), Comment(rawValue: milestone))
}

@MainActor
@Test func commandQSkipsIntroAndReachesApplication() throws {
    let input = LaunchWordmarkIntro.InputMonitor.InputView()
    let window = launchWindow()
    window.contentView = input
    defer { window.contentView = nil }
    var skips = 0
    input.skip = { skips += 1 }
    let event = try #require(NSEvent.keyEvent(with: .keyDown, location: .zero, modifierFlags: [.command],
                                              timestamp: 0, windowNumber: window.windowNumber, context: nil,
                                              characters: "q", charactersIgnoringModifiers: "q", isARepeat: false,
                                              keyCode: 12))
    #expect(input.handle(event) === event)
    #expect(skips == 1)
    #expect(!window.isVisible)
}
