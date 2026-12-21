import Foundation
import Testing
@testable import QuantBenchApp

@MainActor
struct TranslocationTests {
    @Test func noticeTargetsApplicationsFolderInsteadOfRunningBundle() {
        let target = AgentMCPManager.applicationsFolderURL
        #expect(target.isFileURL)
        #expect(target.path == "/Applications")
        #expect(target != Bundle.main.bundleURL)
    }

    @Test func onlyResolvedTranslocationComponentMatches() throws {
        for path in ["/Applications/Orrery.app", "/Users/test/Applications/Orrery.app",
                     "/src/app/.build/Orrery.app", "/tmp/MyAppTranslocation/Orrery.app"] {
            #expect(!EngineProcessManager.isTranslocated(URL(fileURLWithPath: path)))
        }
        let dir = try TemporaryTestDirectory()
        defer { dir.remove() }
        let moved = dir.url.appendingPathComponent("AppTranslocation/UUID/d/Orrery.app")
        let alias = dir.url.appendingPathComponent("alias")
        try FileManager.default.createDirectory(at: moved, withIntermediateDirectories: true)
        try FileManager.default.createSymbolicLink(at: alias, withDestinationURL: moved)
        #expect(EngineProcessManager.isTranslocated(moved))
        #expect(EngineProcessManager.isTranslocated(alias))
    }

    @Test func translocatedLaunchNeitherCreatesNorReplacesLink() throws {
        let dir = try TemporaryTestDirectory()
        defer { dir.remove() }
        let link = dir.url.appendingPathComponent("bin/qb")
        let binary = dir.url.appendingPathComponent("qb")
        let manager = EngineProcessManager(binaryURL: binary, symlinkURL: link,
            bundleURL: dir.url.appendingPathComponent("AppTranslocation/UUID/d/Orrery.app"))
        manager.syncStableQbSymlink()
        let files = FileManager.default
        #expect(!files.fileExists(atPath: link.deletingLastPathComponent().path))
        try files.createDirectory(at: link.deletingLastPathComponent(), withIntermediateDirectories: true)
        try files.createSymbolicLink(atPath: link.path, withDestinationPath: "previous")
        manager.syncStableQbSymlink()
        #expect(try files.destinationOfSymbolicLink(atPath: link.path) == "previous")
    }

    @Test func installedLaunchRepairsDanglingAndLiveTranslocatedLinks() throws {
        let dir = try TemporaryTestDirectory()
        defer { dir.remove() }
        let files = FileManager.default
        let app = dir.url.appendingPathComponent("Applications/Orrery.app")
        let binary = app.appendingPathComponent("Contents/MacOS/qb")
        let moved = dir.url.appendingPathComponent("AppTranslocation/UUID/d/Orrery.app/Contents/MacOS/qb")
        for path in [binary, moved] {
            try files.createDirectory(at: path.deletingLastPathComponent(), withIntermediateDirectories: true)
            try Data().write(to: path)
        }
        let link = dir.url.appendingPathComponent("qb")
        let manager = EngineProcessManager(binaryURL: binary, symlinkURL: link, bundleURL: app)
        for old in [dir.url.appendingPathComponent("missing"), moved] {
            try files.createSymbolicLink(at: link, withDestinationURL: old)
            manager.syncStableQbSymlink()
            #expect(try files.destinationOfSymbolicLink(atPath: link.path) == binary.path)
            try files.removeItem(at: link)
        }
    }
}
