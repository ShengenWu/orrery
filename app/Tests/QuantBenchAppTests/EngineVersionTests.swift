import Darwin
import Foundation
import Testing
@testable import QuantBenchApp

struct EngineVersionTests {
    private let version = "qb 0.1.0 (abcdef12)"

    private struct Fixture {
        let temporary: TemporaryTestDirectory
        let workspace: URL
        let metadata: URL
        let binary: URL

        init() throws {
            temporary = try TemporaryTestDirectory()
            workspace = temporary.url.appendingPathComponent("sample workspace", isDirectory: true)
            metadata = workspace.appendingPathComponent(".quant-bench/daemon.json")
            binary = temporary.url.appendingPathComponent("qb")
            try FileManager.default.createDirectory(at: metadata.deletingLastPathComponent(),
                                                    withIntermediateDirectories: true)
            try Data().write(to: workspace.appendingPathComponent("quant-bench.toml"))
            let script = """
            #!/bin/sh
            [ "$#" -eq 1 ] && [ "$1" = --version ] || exit 1
            echo 'qb 0.1.0 (abcdef12)'
            """
            try script.write(to: binary, atomically: true, encoding: .utf8)
            try FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: binary.path)
        }

        func publish(version: String?) throws {
            var record: [String: Any] = ["pid": 4321, "port": 12345, "workspace": workspace.path]
            record["version"] = version
            try JSONSerialization.data(withJSONObject: record).write(to: metadata)
        }

        func find() async throws -> Result<EngineConnection, EngineStartError> {
            let found = await EngineProcessManager.findRunningEngine(workspace: workspace, binary: binary,
                                                                      probe: { _ in workspace })
            return try #require(found)
        }
    }

    @Test func sameVersionReusesOnlyTheRequestedWorkspace() async throws {
        let f = try Fixture()
        defer { f.temporary.remove() }
        try f.publish(version: version)
        let connection = try await f.find().get()
        #expect(connection.mode == .reused)
        #expect(connection.baseURL.absoluteString == "http://127.0.0.1:12345")
        let other = await EngineProcessManager.findRunningEngine(workspace: f.workspace, binary: f.binary,
                                                                  probe: { _ in f.temporary.url })
        #expect(other == nil)
    }

    @Test func mismatchedBuildAndLegacyDaemonAreNeverReusedOrRewritten() async throws {
        let f = try Fixture()
        defer { f.temporary.remove() }
        for old in ["qb 0.1.0 (11111111)", nil] {
            try f.publish(version: old)
            let before = try Data(contentsOf: f.metadata)
            guard case .failure(let error) = try await f.find() else {
                Issue.record("Expected a version conflict")
                return
            }
            #expect(error.message.contains("pid 4321"))
            #expect(error.message.contains(old ?? "未知/旧版"))
            #expect(error.conflict?.record.pid == 4321)
            #expect(try Data(contentsOf: f.metadata) == before)
        }
    }

    @Test func processArgumentsExcludeEnvironmentAndKeepSpaces() {
        let bytes: [UInt8] = [4, 0, 0, 0] + Array(
            "/bin/qb\0\0\0qb\0serve\0--workspace\0/tmp/with spaces\0--workspace=/tmp/other\0".utf8)
        #expect(EngineProcessIdentity.decodeArguments(bytes[...]) == ["qb", "serve", "--workspace", "/tmp/with spaces"])
        #expect(EngineProcessIdentity.decodeArguments(bytes.prefix(20)) == nil)
    }

    @Test func stoppingRequiresFreshMetadataAndTheExactServingProcess() async throws {
        let f = try Fixture()
        defer { f.temporary.remove() }
        try f.publish(version: nil)
        guard case .failure(let error) = try await f.find() else {
            Issue.record("Expected legacy engine")
            return
        }
        let conflict = try #require(error.conflict)
        var signals: [pid_t] = []
        func stop(_ arguments: [String], executable: String = "/tmp/qb", probe: URL? = nil) async -> Bool {
            await EngineProcessManager.stopConflictingEngine(conflict, probe: { _ in probe ?? f.workspace },
                inspect: { pid in
                    #expect(pid == 4321)
                    return EngineProcessIdentity(executable: executable, arguments: arguments, directory: f.temporary.url)
                }, signal: { pid, signal in
                    #expect(signal == SIGTERM)
                    signals.append(pid)
                    return 0
                })
        }
        let valid = ["qb", "serve", "--workspace", f.workspace.path]
        #expect(await stop(valid, executable: "/tmp/other") == false)
        #expect(await stop(["qb", "mcp", "--workspace", f.workspace.path]) == false)
        #expect(await stop(["qb", "serve", "--workspace", f.temporary.url.path]) == false)
        #expect(await stop(valid + ["--workspace=other"]) == false)
        #expect(await stop(valid, probe: f.temporary.url) == false)
        #expect(signals.isEmpty)
        let alias = f.temporary.url.appendingPathComponent("alias")
        try FileManager.default.createSymbolicLink(at: alias, withDestinationURL: f.workspace)
        #expect(await stop(["qb", "serve", "--workspace=alias"]))
        #expect(await stop(valid))
        try f.publish(version: version)
        #expect(await stop(valid) == false)
        #expect(signals == [4321, 4321])
    }
}
