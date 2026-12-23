import Foundation
import Network
import Testing
@testable import QuantBenchApp

struct ActiveWorkspacePointerTests {
    @Test func atomicallyReplacesPointerWithCanonicalPathOrExternalURL() throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let workspace = directory.url.appendingPathComponent("workspace")
        let alias = directory.url.appendingPathComponent("workspace-link")
        let path = directory.url.appendingPathComponent("support/active-workspace.json")
        let fm = FileManager.default
        try fm.createDirectory(at: workspace, withIntermediateDirectories: false)
        try fm.createSymbolicLink(at: alias, withDestinationURL: workspace)
        let pointer = ActiveWorkspacePointer(environment: ["QB_ACTIVE_WORKSPACE_FILE": path.path])
        #expect(pointer.url == path)
        try pointer.write(workspace: alias, externalEngine: nil)
        let initial = try record(at: path)
        #expect(initial == ["version": 1, "workspace": EngineProcessManager.canonical(workspace).path])
        let original = try FileHandle(forReadingFrom: path)
        defer { try? original.close() }

        let external = try #require(URL(string: "https://engine.example:1234"))
        try pointer.write(workspace: alias, externalEngine: external)
        #expect(try record(at: path) == ["version": 1, "engine_url": external.absoluteString])
        let originalData = try original.readToEnd()
        let published = try #require(originalData)
        #expect(try JSONSerialization.jsonObject(with: published) as? NSDictionary == initial)
        #expect(try fm.contentsOfDirectory(atPath: path.deletingLastPathComponent().path) == [path.lastPathComponent])

        // A directory at the destination forces rename to fail after the temporary file was written.
        try fm.removeItem(at: path)
        try fm.createDirectory(at: path, withIntermediateDirectories: false)
        #expect(throws: POSIXError.self) { try pointer.write(workspace: alias, externalEngine: nil) }
        #expect(try fm.contentsOfDirectory(atPath: path.deletingLastPathComponent().path) == [path.lastPathComponent])
    }

    @MainActor
    @Test func successfulWorkspaceSwitchReplacesBootstrapPointer() async throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let first = directory.url.appendingPathComponent("first")
        let second = directory.url.appendingPathComponent("second")
        let missing = directory.url.appendingPathComponent("missing")
        let path = directory.url.appendingPathComponent("active-workspace.json")
        for workspace in [first, second] {
            try FileManager.default.createDirectory(at: workspace, withIntermediateDirectories: false)
            try "[workspace]\nname = 'Test'\n".write(to: workspace.appendingPathComponent("quant-bench.toml"),
                                                       atomically: true, encoding: .utf8)
        }
        let listener = try await eventListener()
        defer { listener.cancel() }
        let port = try #require(listener.port)
        let binary = directory.url.appendingPathComponent("qb-fixture")
        let script = """
            #!/bin/sh
            printf '%s\\n' '{"event":"listening","port":\(port.rawValue)}'
            exec /bin/cat >/dev/null
            """
        try script.write(to: binary, atomically: true, encoding: .utf8)
        try FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: binary.path)
        let configuration = URLSessionConfiguration.ephemeral
        configuration.protocolClasses = [PointerEngineProtocol.self]
        configuration.connectionProxyDictionary = [:]
        let manager = EngineProcessManager(binaryURL: binary, logURL: directory.url.appendingPathComponent("engine.log"),
                                           symlinkURL: directory.url.appendingPathComponent("bin/qb"))
        let state = AppState(preferences: InMemoryTestPreferences(),
                             recentStore: RecentWorkspacesStore(fileURL: directory.url.appendingPathComponent("recent.json")),
                             engineManager: manager, client: EngineClient(configuration: configuration),
                             defaultWorkspaceURL: first, environment: ["QB_ACTIVE_WORKSPACE_FILE": path.path],
                             detectMCPStatuses: { [] })
        defer { state.shutdownEngine() }
        state.selectedTab = .strategies
        await state.bootstrap()
        let initial = try record(at: path)
        #expect(initial == ["version": 1, "workspace": EngineProcessManager.canonical(first).path])
        await state.performWorkspaceSwitch(to: missing)
        #expect(try record(at: path) == initial)
        await state.performWorkspaceSwitch(to: second)
        let switched = try record(at: path)
        #expect(switched == ["version": 1, "workspace": EngineProcessManager.canonical(second).path])
        state.shutdownEngine()
        #expect(try record(at: path) == switched)
    }

    @Test func commandsAndRegisteredJSONFollowAppWhileLegacyConfigStillRegisters() throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let path = directory.url.appendingPathComponent("mcp.json")
        let external = "https://engine.example:1234"
        let workspace = "/local workspace"
        #expect(AgentMCPManager.launchCommand(workspacePath: workspace, engineURL: external).hasSuffix(" mcp --follow-app"))
        #expect(AgentMCPManager.launchCommand(workspacePath: nil, engineURL: external).hasSuffix(" mcp --engine-url \"\(external)\""))

        for (workspacePath, arguments) in [(workspace, ["mcp", "--follow-app"]),
                                           (nil, ["mcp", "--engine-url", external])] {
            try AgentMCPManager.install(.cursor, workspacePath: workspacePath, engineURL: external, configURL: path)
            let object = try JSONSerialization.jsonObject(with: Data(contentsOf: path)) as? [String: Any]
            let servers = object?["mcpServers"] as? [String: [String: Any]]
            #expect(servers?["quant-bench"]?["args"] as? [String] == arguments)
        }
        // A custom server key also exercises detection by the command and args.
        try #"{"mcpServers":{"research":{"command":"/test/bin/qb","args":["mcp","--workspace","/local workspace"]}}}"#
            .write(to: path, atomically: true, encoding: .utf8)
        #expect(AgentMCPManager.isConfigured(.cursor, configURLs: [path]))
    }

    private func record(at path: URL) throws -> NSDictionary {
        let object = try JSONSerialization.jsonObject(with: Data(contentsOf: path))
        return try #require(object as? NSDictionary)
    }

    private func eventListener() async throws -> NWListener {
        let parameters = NWParameters.tcp
        parameters.requiredLocalEndpoint = .hostPort(host: "127.0.0.1", port: .any)
        let listener = try NWListener(using: parameters)
        let queue = DispatchQueue(label: "ActiveWorkspacePointerTests.events")
        listener.newConnectionHandler = { connection in
            connection.start(queue: queue)
            // Hold the WebSocket upgrade until the App disconnects or switches workspaces.
            connection.receive(minimumIncompleteLength: 4096, maximumLength: 4096) { _, _, _, _ in
                connection.cancel()
            }
        }
        try await withCheckedThrowingContinuation { (ready: CheckedContinuation<Void, Error>) in
            listener.stateUpdateHandler = { state in
                switch state {
                case .ready:
                    listener.stateUpdateHandler = nil
                    ready.resume()
                case .failed(let error):
                    listener.stateUpdateHandler = nil
                    listener.cancel()
                    ready.resume(throwing: error)
                default:
                    break
                }
            }
            listener.start(queue: queue)
        }
        return listener
    }
}

private final class PointerEngineProtocol: URLProtocol {
    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func startLoading() {
        guard let url = request.url, let response = HTTPURLResponse(url: url, statusCode: 200, httpVersion: nil,
                                                                     headerFields: ["Content-Type": "application/json"]) else { return }
        let body = url.path == "/api/v1/workspace"
            ? #"{"name":"Fixture","root_dir":"/fixture","base_currency":"USD","registry_path":"/fixture/registry.toml","sources":[],"universes":[],"markets":[]}"#
            : "[]"
        client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
        client?.urlProtocol(self, didLoad: Data(body.utf8))
        client?.urlProtocolDidFinishLoading(self)
    }
    override func stopLoading() {}
}
