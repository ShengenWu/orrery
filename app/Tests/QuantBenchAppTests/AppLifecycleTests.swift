import AppKit
import Testing
@testable import QuantBenchApp

@MainActor
struct AppLifecycleTests {
    @Test func appStaysRunningAfterClosingLastWindow() {
        #expect(!AppDelegate().applicationShouldTerminateAfterLastWindowClosed(NSApplication.shared))
    }

    @Test func bootstrapStartsEngineOnlyOnce() async throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let root = directory.url
        let stub = root.appendingPathComponent("qb")
        let starts = root.appendingPathComponent("starts.txt")
        // Exit before the listening handshake so the manager has no child or
        // connection to reuse if bootstrap reaches it a second time.
        try """
            #!/bin/sh
            printf 'start\\n' >> "$(/usr/bin/dirname "$0")/starts.txt"
            exit 1
            """.write(to: stub, atomically: true, encoding: .utf8)
        try FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: stub.path)
        let state = AppState(
            preferences: InMemoryTestPreferences(),
            recentStore: RecentWorkspacesStore(fileURL: root.appendingPathComponent("recent.json")),
            engineManager: EngineProcessManager(binaryURL: stub, logURL: root.appendingPathComponent("engine.log"),
                                                symlinkURL: root.appendingPathComponent("bin/qb")),
            defaultWorkspaceURL: root,
            environment: ["QB_ACTIVE_WORKSPACE_FILE": root.appendingPathComponent("active.json").path],
            detectMCPStatuses: { [] }
        )
        defer { state.shutdownEngine() }

        await state.bootstrap()
        #expect(try String(contentsOf: starts, encoding: .utf8) == "start\n")
        await state.bootstrap()
        #expect(try String(contentsOf: starts, encoding: .utf8) == "start\n")
    }
}
