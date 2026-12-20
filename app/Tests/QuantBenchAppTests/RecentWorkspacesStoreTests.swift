import Foundation
import Testing
@testable import QuantBenchApp

@Suite struct RecentWorkspacesStoreTests {
    @Test func appendsAndMovesReopenedWorkspaceToFront() throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let file = directory.url.appendingPathComponent("recent-workspaces.json")
        let store = RecentWorkspacesStore(fileURL: file)
        let first = try workspace("first", named: "From TOML", in: directory.url)
        let second = try workspace("second", in: directory.url)

        let firstEntry = try #require(store.recordOpened(first, now: at(1)).first)
        #expect(firstEntry.path == first.standardizedFileURL.path)
        #expect(firstEntry.name == "From TOML")
        #expect(firstEntry.lastOpenedAt == at(1))

        store.recordOpened(second, now: at(2))
        #expect(store.load().map(\.name) == ["second", "From TOML"])

        let reopened = store.recordOpened(first, name: "Renamed", now: at(3))
        #expect(reopened.map(\.path) == [first.standardizedFileURL.path, second.standardizedFileURL.path])
        #expect(reopened.map(\.name) == ["Renamed", "second"])
        #expect(reopened.first?.lastOpenedAt == at(3))
        #expect(RecentWorkspacesStore(fileURL: file).load() == reopened)
    }

    @Test func keepsOnlyTenMostRecentEntries() throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let store = RecentWorkspacesStore(fileURL: directory.url.appendingPathComponent("recent-workspaces.json"))
        for index in 0..<12 {
            let url = try workspace("workspace-\(index)", in: directory.url)
            store.recordOpened(url, now: at(index))
        }

        let names = store.load().map(\.name)
        #expect(names == (2...11).reversed().map { "workspace-\($0)" })
    }

    @Test func marksMissingWorkspaceInvalidUntilExplicitlyRemoved() throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let store = RecentWorkspacesStore(fileURL: directory.url.appendingPathComponent("recent-workspaces.json"))
        let kept = try workspace("kept", in: directory.url)
        let removed = try workspace("removed", in: directory.url)
        let keptPath = kept.standardizedFileURL.path
        let removedPath = removed.standardizedFileURL.path
        store.recordOpened(kept, now: at(1))
        store.recordOpened(removed, now: at(2))
        #expect(store.validateAll() == [keptPath: true, removedPath: true])

        try FileManager.default.removeItem(at: removed)
        #expect(store.validateAll() == [keptPath: true, removedPath: false])
        #expect(store.load().map(\.path) == [removedPath, keptPath])
        #expect(!FileManager.default.fileExists(atPath: removed.path))
        #expect(store.remove(path: removedPath).map(\.path) == [keptPath])
        #expect(store.load().map(\.path) == [keptPath])
        #expect(store.validateAll() == [keptPath: true])
    }

    @Test func createsNeitherStorageOnReadNorMissingWorkspaceOnRecord() throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let storage = directory.url.appendingPathComponent("storage", isDirectory: true)
        let missing = directory.url.appendingPathComponent("missing", isDirectory: true)
        let path = missing.standardizedFileURL.path
        let store = RecentWorkspacesStore(fileURL: storage.appendingPathComponent("recent-workspaces.json"))

        #expect(store.load().isEmpty)
        #expect(store.validateAll().isEmpty)
        #expect(store.remove(path: path).isEmpty)
        #expect(!FileManager.default.fileExists(atPath: storage.path))

        #expect(store.recordOpened(missing, now: at(1)).map(\.path) == [path])
        #expect(store.validateAll() == [path: false])
        #expect(!FileManager.default.fileExists(atPath: missing.path))
    }

    @Test func treatsDamagedJSONAsEmptyAndRecoversOnWrite() throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let file = directory.url.appendingPathComponent("recent-workspaces.json")
        let store = RecentWorkspacesStore(fileURL: file)
        let damaged = Data("{incomplete".utf8)
        try damaged.write(to: file)

        #expect(store.load().isEmpty)
        #expect(try Data(contentsOf: file) == damaged)

        let url = try workspace("recovered", in: directory.url)
        let entries = store.recordOpened(url, now: at(1))
        #expect(entries.map(\.name) == ["recovered"])
        #expect(store.load() == entries)
    }

    private func workspace(_ directory: String, named name: String? = nil, in root: URL) throws -> URL {
        let url = root.appendingPathComponent(directory, isDirectory: true)
        try FileManager.default.createDirectory(at: url, withIntermediateDirectories: false)
        let config = name.map { "[workspace]\nname = \"\($0)\"\n" } ?? "[workspace]\n"
        try config.write(to: url.appendingPathComponent("quant-bench.toml"), atomically: true, encoding: .utf8)
        return url
    }

    private func at(_ second: Int) -> Date {
        Date(timeIntervalSince1970: 1_735_689_600 + Double(second))
    }
}
