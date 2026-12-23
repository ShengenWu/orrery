import Foundation
import Testing
@testable import QuantBenchApp

struct DemoWorkspaceTests {
    @Test func makesWritableCopyAndKeepsExistingWorkspace() throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let source = try makeDemo(in: directory)
        let config = source.appendingPathComponent("quant-bench.toml")
        try FileManager.default.setAttributes([.posixPermissions: 0o444], ofItemAtPath: config.path)
        let root = directory.url.appendingPathComponent("workspaces")
        let demo = try DemoWorkspace.prepare(destinationRoot: root, bundledDemoURL: source)
        #expect(demo.path == root.appendingPathComponent("demo").path)
        let copy = demo.appendingPathComponent("quant-bench.toml")
        #expect(try String(contentsOf: copy, encoding: .utf8) == "bundled")
        let permissions = try FileManager.default.attributesOfItem(atPath: copy.path)[.posixPermissions] as? Int
        #expect(permissions == 0o644)
        try "edited".write(to: copy, atomically: true, encoding: .utf8)
        try "new".write(to: source.appendingPathComponent("new"), atomically: true, encoding: .utf8)
        #expect(try DemoWorkspace.prepare(destinationRoot: root, bundledDemoURL: source) == demo)
        #expect(try String(contentsOf: copy, encoding: .utf8) == "edited")
        #expect(!FileManager.default.fileExists(atPath: demo.appendingPathComponent("new").path))
        #expect(try String(contentsOf: config, encoding: .utf8) == "bundled")
    }

    @Test(arguments: ["directory", "file", "dangling symlink"])
    func preservesOccupiedDestination(kind: String) throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let source = try makeDemo(in: directory)
        let demo = directory.url.appendingPathComponent("demo")
        let files = FileManager.default
        switch kind {
        case "directory": try files.createDirectory(at: demo, withIntermediateDirectories: false)
        case "file": try "placeholder".write(to: demo, atomically: true, encoding: .utf8)
        default: try files.createSymbolicLink(at: demo, withDestinationURL: directory.url.appendingPathComponent("missing"))
        }
        let before = try files.attributesOfItem(atPath: demo.path)
        #expect(throws: DemoWorkspace.CopyError.self) {
            try DemoWorkspace.prepare(destinationRoot: directory.url, bundledDemoURL: source)
        }
        let after = try files.attributesOfItem(atPath: demo.path)
        #expect(before[.systemFileNumber] as? UInt64 == after[.systemFileNumber] as? UInt64)
        #expect(Set(try files.contentsOfDirectory(atPath: directory.url.path)) == ["demo", "bundled"])
    }

    @Test func removesStagingAfterCopyFailureAndLeavesLinkTargetAlone() throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let source = try makeDemo(in: directory)
        let file = directory.url.appendingPathComponent("external")
        try "external".write(to: file, atomically: true, encoding: .utf8)
        try FileManager.default.createSymbolicLink(at: source.appendingPathComponent("link"), withDestinationURL: file)
        let root = directory.url.appendingPathComponent("workspaces")
        #expect(throws: DemoWorkspace.CopyError.self) {
            try DemoWorkspace.prepare(destinationRoot: root, bundledDemoURL: source)
        }
        #expect(try FileManager.default.contentsOfDirectory(atPath: root.path).isEmpty)
        #expect(try String(contentsOf: file, encoding: .utf8) == "external")
    }

    private func makeDemo(in directory: TemporaryTestDirectory) throws -> URL {
        let source = directory.url.appendingPathComponent("bundled", isDirectory: true)
        try FileManager.default.createDirectory(at: source, withIntermediateDirectories: false)
        try "bundled".write(to: source.appendingPathComponent("quant-bench.toml"), atomically: true, encoding: .utf8)
        return source
    }
}

struct BundledLicenseTests {
    @Test func locatesExtensionlessResourcesAndHidesMissingRows() throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let url = directory.url.appendingPathComponent("Fixture.app")
        let resources = url.appendingPathComponent("Contents/Resources")
        try FileManager.default.createDirectory(at: resources, withIntermediateDirectories: true)
        let plist = try PropertyListSerialization.data(
            fromPropertyList: ["CFBundleIdentifier": "dev.quantbench.license.fixture"], format: .xml, options: 0
        )
        try plist.write(to: url.appendingPathComponent("Contents/Info.plist"))
        for file in ["LICENSE", "NOTICE.txt", "THIRD_PARTY_LICENSES"] {
            try Data().write(to: resources.appendingPathComponent(file))
        }
        let bundle = try #require(Bundle(url: url))
        let licenses = BundledLicense.available(in: bundle)
        #expect(licenses.map(\.name) == ["LICENSE", "THIRD_PARTY_LICENSES"])
        #expect(licenses.map { String(localized: $0.title) } == ["开源许可（Apache 2.0）", "第三方开源许可"])
        #expect(licenses.map { $0.url.deletingLastPathComponent().path } == [resources.path, resources.path])
    }
}
