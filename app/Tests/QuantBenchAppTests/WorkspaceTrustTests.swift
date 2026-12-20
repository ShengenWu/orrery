import CoreFoundation
import Foundation
import Testing
@testable import QuantBenchApp

@Suite struct WorkspaceTrustTests {
    @Test(arguments: [
        ("never_trusted", WorkspaceTrustReason.neverTrusted, "未信任"),
        ("registry_changed", WorkspaceTrustReason.registryChanged, "注册表已变更")
    ])
    func decodesTrustReasonsAndAdapterCommand(_ code: String, _ reason: WorkspaceTrustReason, _ label: String) throws {
        let trust = try decodeWire(WorkspaceTrustInfo.self, from: """
        {
          "trusted": false, "has_local_registry": true, "registry_sha256": "digest", "reason": "\(code)",
          "custom_adapters": [{"source_id": "private-prices", "adapter_path": "python3",
                               "argv": ["-m", "fixtures.adapter", "--format", "csv"], "data_path": "data/prices.csv"}]
        }
        """)

        #expect(!trust.trusted)
        #expect(trust.hasLocalRegistry)
        #expect(trust.registrySha256 == "digest")
        #expect(trust.reason == reason)
        #expect(trust.statusLabel == label)
        let command = try #require(trust.customAdapters.first)
        #expect(command.id == "private-prices")
        #expect(command.adapterPath == "python3")
        #expect(command.argv == ["-m", "fixtures.adapter", "--format", "csv"])
        #expect(command.dataPath == "data/prices.csv")
    }

    @Test func defaultsOmittedTrustMetadata() throws {
        let trust = try decodeWire(WorkspaceTrustInfo.self, from: #"{"trusted": true, "has_local_registry": false}"#)

        #expect(trust.trusted)
        #expect(!trust.hasLocalRegistry)
        #expect(trust.statusLabel == "已信任")
        #expect(trust.registrySha256 == nil)
        #expect(trust.reason == nil)
        #expect(trust.customAdapters.isEmpty)
    }

    @MainActor
    @Test func declinesOnlyForSameWorkspacePathAndRegistryDigest() async throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let suiteName = "QuantBenchAppTests.trust.decline"
        let preferences = try #require(UserDefaults(suiteName: suiteName))
        preferences.removePersistentDomain(forName: suiteName)
        defer { removeTestPreferences(preferences, suiteName: suiteName) }
        let state = makeState(in: directory.url, preferences: preferences, environment: [:])

        #expect(state.engineMode == .managed)
        #expect(!state.isExternalEngine)
        #expect(state.mcpTarget.workspacePath == directory.url.path)
        state.client.connect(to: TrustFixtureProtocol.Stage.initial.url)
        await state.refreshAll()
        #expect(state.showTrustSheet)
        let initial = try #require(state.trustReview)
        #expect(initial.key.path == "/fixtures/original")
        #expect(initial.key.sha256 == "registry-one")
        state.declineWorkspaceTrust(initial)
        #expect(!state.showTrustSheet)

        state.client.connect(to: TrustFixtureProtocol.Stage.sameRegistry.url)
        await state.refreshAll()
        #expect(state.workspaceTrust?.reason == .registryChanged)
        #expect(!state.showTrustSheet)
        state.openWorkspaceTrustSheet(inSettings: true)
        #expect(state.showSettingsTrustSheet)
        let sameKey = try #require(state.trustReview)
        #expect(sameKey.info.reason == .registryChanged)
        #expect(sameKey.key == initial.key)
        state.declineWorkspaceTrust(sameKey)
        #expect(!state.showSettingsTrustSheet)

        state.client.connect(to: TrustFixtureProtocol.Stage.newRegistry.url)
        await state.refreshAll()
        #expect(state.showTrustSheet)
        let newRegistry = try #require(state.trustReview)
        #expect(newRegistry.key.path == initial.key.path)
        #expect(newRegistry.key.sha256 == "registry-two")
        state.declineWorkspaceTrust(newRegistry)

        state.client.connect(to: TrustFixtureProtocol.Stage.newPath.url)
        await state.refreshAll()
        #expect(state.showTrustSheet)
        let newPath = try #require(state.trustReview)
        #expect(newPath.key.path == "/fixtures/moved")
        #expect(newPath.key.sha256 == newRegistry.key.sha256)
    }

    @MainActor
    @Test func externalEngineUsesConfiguredURLAndDoesNotOpenReview() async throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let suiteName = "QuantBenchAppTests.trust.external"
        let preferences = try #require(ExternalEngineTestDefaults(suiteName: suiteName))
        preferences.removePersistentDomain(forName: suiteName)
        defer { removeTestPreferences(preferences, suiteName: suiteName) }

        let fromPreferences = makeState(in: directory.url, preferences: preferences,
                                        environment: ["QB_ENGINE_URL": "file:///unsupported"])
        #expect(fromPreferences.isExternalEngine)
        #expect(fromPreferences.mcpTarget.engineURL == "https://preferred.invalid")

        let externalURL = TrustFixtureProtocol.Stage.initial.url
        let fromEnvironment = makeState(in: directory.url, preferences: preferences,
                                        environment: ["QB_ENGINE_URL": " \(externalURL.absoluteString)\n"])
        #expect(fromEnvironment.isExternalEngine)
        #expect(fromEnvironment.mcpTarget.workspacePath == nil)
        #expect(fromEnvironment.mcpTarget.engineURL == externalURL.absoluteString)
        fromEnvironment.client.connect(to: externalURL)
        await fromEnvironment.refreshAll()
        let trust = try #require(fromEnvironment.workspaceTrust)
        #expect(!trust.trusted)
        #expect(!trust.customAdapters.isEmpty)
        #expect(!fromEnvironment.showTrustSheet)
        fromEnvironment.openWorkspaceTrustSheet(inSettings: true)
        #expect(!fromEnvironment.showSettingsTrustSheet)
        #expect(fromEnvironment.trustReview == nil)
    }

    private func removeTestPreferences(_ preferences: UserDefaults, suiteName: String) {
        preferences.removePersistentDomain(forName: suiteName)
        _ = CFPreferencesAppSynchronize(suiteName as CFString)
        let file = FileManager.default.homeDirectoryForCurrentUser
            .appendingPathComponent("Library/Preferences", isDirectory: true)
            .appendingPathComponent("\(suiteName).plist")
        do {
            try FileManager.default.removeItem(at: file)
        } catch CocoaError.fileNoSuchFile {
            return
        } catch {
            Issue.record("Could not remove test preferences \(file.lastPathComponent): \(error)")
        }
    }

    @MainActor
    private func makeState(in directory: URL, preferences: UserDefaults, environment: [String: String]) -> AppState {
        let configuration = URLSessionConfiguration.ephemeral
        configuration.protocolClasses = [TrustFixtureProtocol.self]
        return AppState(preferences: preferences,
                        recentStore: RecentWorkspacesStore(fileURL: directory.appendingPathComponent("recent-workspaces.json")),
                        engineManager: EngineProcessManager(binaryURL: directory.appendingPathComponent("qb"),
                                                            logURL: directory.appendingPathComponent("engine.log"),
                                                            symlinkURL: directory.appendingPathComponent("bin/qb")),
                        client: EngineClient(configuration: configuration), defaultWorkspaceURL: directory,
                        environment: environment, detectMCPStatuses: { [] })
    }
}

private final class ExternalEngineTestDefaults: UserDefaults {
    // Keep the fixture in memory so cfprefsd cannot rewrite its plist after teardown.
    override func string(forKey defaultName: String) -> String? {
        defaultName == "engineURL" ? "https://preferred.invalid" : super.string(forKey: defaultName)
    }
}

private final class TrustFixtureProtocol: URLProtocol {
    enum Stage: String {
        case initial, sameRegistry, newRegistry, newPath

        var url: URL { URL(string: "https://workspace.invalid/\(rawValue)")! }

        var workspace: String {
            let path = self == .newPath ? "/fixtures/moved" : "/fixtures/original"
            let digest = self == .initial || self == .sameRegistry ? "registry-one" : "registry-two"
            let reason = self == .initial ? "never_trusted" : "registry_changed"
            return """
            {
              "name": "Research", "root_dir": "\(path)", "base_currency": "USD", "registry_path": "\(path)/registry.toml",
              "sources": [], "universes": [], "markets": [],
              "trust": {"trusted": false, "has_local_registry": true, "registry_sha256": "\(digest)", "reason": "\(reason)",
                        "custom_adapters": [{"source_id": "prices", "adapter_path": "python3",
                                             "argv": ["adapter.py"], "data_path": "prices.csv"}]}
            }
            """
        }
    }

    override class func canInit(with request: URLRequest) -> Bool { true }

    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }

    override func startLoading() {
        guard let url = request.url, let stageName = url.pathComponents.dropFirst().first,
              let stage = Stage(rawValue: stageName), request.httpMethod == "GET",
              let response = HTTPURLResponse(url: url, statusCode: 200, httpVersion: nil,
                                             headerFields: ["Content-Type": "application/json"]) else {
            client?.urlProtocol(self, didFailWithError: URLError(.unsupportedURL))
            return
        }
        let body: String
        switch url.pathComponents.last {
        case "workspace": body = stage.workspace
        case "factors", "runs": body = "[]"
        default:
            client?.urlProtocol(self, didFailWithError: URLError(.unsupportedURL))
            return
        }
        client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
        client?.urlProtocol(self, didLoad: Data(body.utf8))
        client?.urlProtocolDidFinishLoading(self)
    }

    override func stopLoading() {}
}
