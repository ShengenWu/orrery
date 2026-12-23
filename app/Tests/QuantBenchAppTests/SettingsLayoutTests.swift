#if DEBUG
import AppKit
import SwiftUI
import Testing
@testable import QuantBenchApp

@MainActor
struct SettingsLayoutTests {
    @Test func workspacePathAndActionsFitGroupedForm() async throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let workspace = directory.url
            .appendingPathComponent(String(repeating: "synthetic-workspace-", count: 5), isDirectory: true)
        let preferences = InMemoryTestPreferences(values: ["settingsTab": SettingsTab.engine.rawValue])
        let state = AppState(
            preferences: preferences,
            recentStore: RecentWorkspacesStore(fileURL: directory.url.appendingPathComponent("recent.json")),
            engineManager: EngineProcessManager(binaryURL: directory.url.appendingPathComponent("unused-qb"),
                                                logURL: directory.url.appendingPathComponent("engine.log"),
                                                symlinkURL: directory.url.appendingPathComponent("bin/qb")),
            defaultWorkspaceURL: workspace, environment: [:], detectMCPStatuses: { [] }
        )
        let trust = try decodeWire(WorkspaceTrustInfo.self, from: """
        {"trusted":true,"has_local_registry":true,"registry_sha256":"\(String(repeating: "a", count: 64))"}
        """)
        state.setWorkspaceTrustForTesting(trust)

        var bounds: [SettingsBoundsKey.Part: CGRect] = [:]
        var formWidth: CGFloat = 0
        let root = SettingsView()
            .environmentObject(state)
            .defaultAppStorage(preferences)
            .overlayPreferenceValue(SettingsBoundsKey.self) { anchors in
                GeometryReader { _ in
                    Color.clear
                        .onGeometryChange(for: CGFloat.self) { $0.size.width } action: { formWidth = $0 }
                        .onGeometryChange(for: [SettingsBoundsKey.Part: CGRect].self) { geometry in
                            anchors.mapValues { geometry[$0] }
                        } action: { bounds = $0 }
                }
            }
        let controller = NSHostingController(rootView: root)
        let window = NSWindow(contentRect: CGRect(x: -10_000, y: -10_000, width: 640, height: 460),
                              styleMask: [.titled], backing: .buffered, defer: true)
        window.isReleasedWhenClosed = false
        window.contentViewController = controller
        defer {
            #expect(window.isVisible == false)
            window.close()
        }
        #expect(window.isVisible == false)
        #expect(workspace.path.count >= 70)
        #expect(trust.registrySha256?.count == 64)

        let clock = ContinuousClock()
        let deadline = clock.now + .seconds(5)
        repeat {
            controller.view.superview?.layoutSubtreeIfNeeded()
            controller.view.layoutSubtreeIfNeeded()
            if bounds.count == 5 { break }
            try await Task.sleep(for: .milliseconds(20))
        } while clock.now < deadline

        #expect(formWidth == 640)
        try #require(bounds.count == 5, "Measured settings anchors: \(bounds.keys)")
        let content = try #require(bounds[.content])
        let path = try #require(bounds[.workspacePath])
        let reveal = try #require(bounds[.revealWorkspace])
        let open = try #require(bounds[.openWorkspace])
        let revoke = try #require(bounds[.revokeTrust])
        print("Workspace layout: width \(formWidth), path height \(path.height), midY \(path.midY), "
              + "Finder Y \(reveal.minY)...\(reveal.maxY), Open Y \(open.minY)...\(open.maxY), "
              + "Finder maxX \(reveal.maxX), Open minX \(open.minX), "
              + "Open right delta \(open.maxX - content.maxX), Revoke right delta \(revoke.maxX - content.maxX), "
              + "visible \(window.isVisible)")
        #expect(path.height > 0 && path.height < 20)
        #expect((reveal.minY...reveal.maxY).contains(path.midY))
        #expect((open.minY...open.maxY).contains(path.midY))
        #expect(abs(open.maxX - content.maxX) <= 1)
        #expect(abs(revoke.maxX - content.maxX) <= 1)
        #expect(reveal.maxX < open.minX)
    }
}
#endif
