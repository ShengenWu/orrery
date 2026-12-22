import AppKit
import SwiftUI
import Testing
@testable import QuantBenchApp

@MainActor
struct SafeAreaLayoutTests {
    @Test func unifiedToolbarKeepsRailAndPageBelowTopInset() async throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let preferences = InMemoryTestPreferences()
        let state = AppState(
            preferences: preferences,
            recentStore: RecentWorkspacesStore(fileURL: directory.url.appendingPathComponent("recent.json")),
            engineManager: EngineProcessManager(binaryURL: directory.url.appendingPathComponent("unused-qb"),
                                                logURL: directory.url.appendingPathComponent("engine.log"),
                                                symlinkURL: directory.url.appendingPathComponent("bin/qb")),
            defaultWorkspaceURL: directory.url, environment: [:], detectMCPStatuses: { [] }
        )
        state.introFinished = true
        state.selectedTab = .factors

        var rail: CGRect?
        var page: [PageBoundsKey.Part: CGRect] = [:]
        let root = OrreryRootView(appState: state)
            .defaultAppStorage(preferences)
            .overlayPreferenceValue(RailAnchorKey.self) { anchors in
                GeometryReader { _ in
                    Color.clear.onGeometryChange(for: CGRect?.self) { geometry in
                        anchors[.tab(.factors)].map { geometry[$0] }
                    } action: { rail = $0 }
                }
                .ignoresSafeArea(.container, edges: .top)
            }
            .overlayPreferenceValue(PageBoundsKey.self) { anchors in
                GeometryReader { _ in
                    Color.clear.onGeometryChange(for: [PageBoundsKey.Part: CGRect].self) { geometry in
                        anchors.mapValues { geometry[$0] }
                    } action: { page = $0 }
                }
                .ignoresSafeArea(.container, edges: .top)
            }
        let controller = NSHostingController(rootView: root)
        let window = NSWindow(contentRect: CGRect(x: -10_000, y: -10_000, width: 1180, height: 800),
                              styleMask: [.titled, .resizable, .fullSizeContentView], backing: .buffered, defer: true)
        window.isReleasedWhenClosed = false
        window.toolbar = NSToolbar(identifier: "SafeAreaLayoutTests")
        window.toolbarStyle = .unified
        window.contentViewController = controller
        defer {
            #expect(window.isVisible == false)
            window.close()
        }
        #expect(window.isVisible == false)
        #expect(window.isKeyWindow == false)
        controller.view.superview?.layoutSubtreeIfNeeded()
        controller.view.layoutSubtreeIfNeeded()
        await Task.yield()
        controller.view.layoutSubtreeIfNeeded()

        let topInset = controller.view.safeAreaInsets.top
        let railFrame = try #require(rail)
        let viewport = try #require(page[.viewport])
        let detail = try #require(page[.detailViewport])
        let measurement = "Unified toolbar: inset \(topInset) pt, rail minY \(railFrame.minY) pt, "
            + "page minY \(viewport.minY) pt, detail minY \(detail.minY) pt, visible \(window.isVisible)"
        print(measurement)
        try #require(topInset > 0, Comment(rawValue: measurement))
        #expect(railFrame.minY >= topInset - 0.5, Comment(rawValue: measurement))
        #expect(viewport.minY >= topInset - 0.5, Comment(rawValue: measurement))
        #expect(detail.minY >= topInset - 0.5, Comment(rawValue: measurement))
    }
}
