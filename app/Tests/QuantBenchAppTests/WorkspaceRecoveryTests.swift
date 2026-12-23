import Foundation
import Testing
@testable import QuantBenchApp

struct WorkspaceRecoveryTests {
    @Test(arguments: [Duration.milliseconds(29_999), .seconds(30)])
    func secondRecoveryRequiresThirtySecondsOfStability(connectedFor: Duration) {
        let workspace = URL(fileURLWithPath: "/fixtures/first")
        let firstDisconnect = ContinuousClock().now
        var state = EngineRecoveryState()
        let didStart = state.disconnect(workspace: workspace, at: firstDisconnect, canRecover: true)
        #expect(didStart)
        #expect(state.recoveryEpoch == 1)
        let duplicate = state.disconnect(workspace: workspace, at: firstDisconnect, canRecover: true)
        #expect(!duplicate)
        state.beginConnection()
        let reconnected = firstDisconnect + .seconds(5)
        state.didConnect(at: reconnected)
        let retried = state.disconnect(workspace: workspace, at: reconnected + connectedFor, canRecover: true)
        #expect(retried == (connectedFor == .seconds(30)))
        #expect(state.recoveryEpoch == (retried ? 2 : 1))
        #expect(state.isInterrupted)
    }

    @Test func rollingBudgetSurvivesWorkspaceHandoffsAndExpiresAtTenMinutes() {
        let workspace = URL(fileURLWithPath: "/fixtures/first")
        let other = URL(fileURLWithPath: "/fixtures/second")
        let start = ContinuousClock().now
        var state = EngineRecoveryState()
        for seconds in [0, 60, 120] {
            let now = start + .seconds(seconds)
            let admitted = state.disconnect(workspace: workspace, at: now, canRecover: true)
            #expect(admitted)
            state.beginConnection()
            state.didConnect(at: now + .seconds(1))
        }
        state.resetConnection()
        let differentWorkspace = state.disconnect(workspace: other, at: start + .seconds(599), canRecover: true)
        #expect(differentWorkspace)
        state.resetConnection()
        let beforeExpiry = state.disconnect(workspace: workspace, at: start + .milliseconds(599_999), canRecover: true)
        #expect(!beforeExpiry)
        #expect(state.recoveryEpoch == 4)
        state.resetConnection()
        let atExpiry = state.disconnect(workspace: workspace, at: start + .seconds(600), canRecover: true)
        #expect(atExpiry)
        #expect(state.recoveryEpoch == 5)
    }

    @Test func replacementCanDisconnectWhileTheRecoveryIsStillInFlight() {
        let workspace = URL(fileURLWithPath: "/fixtures/first")
        let start = ContinuousClock().now
        var state = EngineRecoveryState()
        let didStart = state.disconnect(workspace: workspace, at: start, canRecover: true)
        #expect(didStart)
        state.beginConnection()
        let replacementRetry = state.disconnect(workspace: workspace, at: start + .seconds(31), canRecover: false)
        #expect(!replacementRetry)
        #expect(state.isInterrupted)
        #expect(state.recoveryEpoch == 1)
    }

    @MainActor
    @Test(arguments: [
        ("demo", "US:SPY", "US:BENCH"),
        ("demo", "US:DEMO_ALPHA", "US:DEMO_ALPHA"),
        ("demo", "US:BENCH", "US:BENCH"),
        ("demo", "US:OUTSIDE_POOL", "US:OUTSIDE_POOL"),
        ("pending", "US:SPY", "US:SPY"),
        ("crypto", "US:SPY", "CRYPTO:COIN_A"),
    ])
    func refreshValidatesSymbolAgainstDemoWorkspace(host: String, selected: String, expected: String) async throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let state = makeState(directory.url)
        state.client.connect(to: try #require(URL(string: "http://\(host).test")))
        state.selectedSymbol = selected
        await state.refreshAll()
        #expect(state.isConnected)
        #expect(state.selectedSymbol == expected)
        #expect(state.sources(forMarket: "CRYPTO").map { $0.frequency } == ["1h"])
        #expect(state.chartSources(forMarket: "CRYPTO").map { $0.frequency } == ["1h"])
    }

    @MainActor
    @Test func demoSeedRetriesOnlyUnfinishedWorkAndKeepsBenchmarkFallback() async throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let source = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
            .appendingPathComponent("../../../examples/demo-workspace").standardizedFileURL
        let workspace = try DemoWorkspace.prepare(destinationRoot: directory.url, bundledDemoURL: source)
        let configuration = URLSessionConfiguration.ephemeral
        configuration.protocolClasses = [DemoRegistryProtocol.self]
        let datasets = URLSession(configuration: configuration)
        defer { datasets.invalidateAndCancel() }
        let state = makeState(workspace)
        state.client.connect(to: try #require(URL(string: "http://seed.test")))
        let marker = DemoWorkspace.marker(in: workspace)

        var connectionChecks = 0
        await #expect(throws: CancellationError.self) {
            try await DemoWorkspace.seed(client: state.client, workspace: workspace, datasetSession: datasets) {
                connectionChecks += 1
                return connectionChecks == 1
            }
        }
        #expect(DemoRegistryProtocol.seed.posts.isEmpty)
        #expect(!FileManager.default.fileExists(atPath: marker.path))

        await #expect(throws: NSError.self) {
            try await DemoWorkspace.seed(client: state.client, workspace: workspace, datasetSession: datasets)
        }
        #expect(!FileManager.default.fileExists(atPath: marker.path))
        #expect(DemoRegistryProtocol.seed.posts == ["datasets", "factors", "factors", "runs", "runs"])

        try await DemoWorkspace.seed(client: state.client, workspace: workspace, datasetSession: datasets)
        let successfulPosts = DemoRegistryProtocol.seed.posts
        #expect(successfulPosts == ["datasets", "factors", "factors", "runs", "runs", "runs"])
        #expect(try String(contentsOf: marker, encoding: .utf8) == #"{"version":1}"#)

        try await DemoWorkspace.seed(client: state.client, workspace: workspace, datasetSession: datasets)
        #expect(DemoRegistryProtocol.seed.posts == successfulPosts)

        await state.refreshAll()
        #expect(state.isConnected)
        #expect(state.factors.map(\.id) == ["demo_momentum_20", "demo_channel_40"])
        #expect(state.runs.map(\.strategyId) == ["demo_rank_multifactor", "demo_rule_turtle_4h"])
        #expect(state.selectedSymbol == "US:BENCH")
    }

    @MainActor
    @Test func searchShowsIntradayAndOpensDailyFirstWhenBothExist() throws {
        let sources = try [
            source("z-daily", frequency: "1d"),
            source("a-hourly", frequency: "1h"),
            source("m-minute", frequency: "5m"),
            source("unavailable", frequency: "4h", status: "unavailable"),
        ]
        let instruments = [
            InstrumentInfo(id: "US:ABC", sourceId: "a-hourly", start: "2025-01-01", end: "2025-12-01", name: "Intraday", kind: nil),
            InstrumentInfo(id: "US:ABC", sourceId: "z-daily", start: "2020-01-01", end: "2025-12-01", name: "Daily", kind: nil),
            InstrumentInfo(id: "US:ABCD", sourceId: "m-minute", start: "2025-01-01", end: "2025-12-01", name: nil, kind: nil),
            InstrumentInfo(id: "US:ABCE", sourceId: "unavailable", start: "2025-01-01", end: "2025-12-01", name: nil, kind: nil),
        ]
        let hits = InstrumentSearchSheet.rankedHits(instruments, sources: sources, query: "ABC") { _ in "a-hourly" }
        #expect(hits.map { $0.id } == ["US:ABC", "US:ABCD"])
        let daily = try #require(hits.first)
        #expect(daily.name == "Daily")
        #expect(daily.sources.map { $0.id } == ["z-daily", "a-hourly"])
        #expect(daily.sources.map { $0.label } == ["z-daily (1d)", "a-hourly (1h)"])
        #expect(hits.last?.sources.map { $0.label } == ["m-minute (5m)"])
    }

    @MainActor
    @Test(arguments: [
        ("1d", 86.0, 88.0),
        ("4h", 43.0, 44.0),
        ("1h", 12.0, 13.0),
        ("5m", 1.1, 1.2),
        ("1m", 0.22, 0.23),
    ])
    func focusTradeUsesCurrentChartTimeframe(frequency: String, minDays: Double, maxDays: Double) throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let state = makeState(directory.url)
        state.client.connect(to: try #require(URL(string: "http://demo.test")))
        state.sources = [try source("chart", frequency: frequency)]
        state.selectChartSource("chart")
        let trade = TradeRecord(id: "trade", runId: "run", date: "2025-07-09T12:00:00Z", symbol: "US:SPY",
                                side: "buy", price: 1, weightBefore: 0, weightAfter: 1, weightDelta: 1,
                                realizedPnlPct: nil, holdingDays: nil, reason: "", quantity: nil, partial: nil)
        state.focusTrade(trade)

        #expect(state.chartTimeframe == frequency)
        #expect(state.selectedTradeId == trade.id)
        let range = try #require(state.chartFocusRange)
        #expect(range.count == 2)
        let midpoint = try #require(QB.parseBarTime(trade.date))
        let offsets = try range.map { try #require(QB.parseBarTime($0)).timeIntervalSince(midpoint) / 86400 }
        #expect((-maxDays ... -minDays).contains(offsets[0]))
        #expect((minDays ... maxDays).contains(offsets[1]))
        #expect(range.allSatisfy { $0.contains("T") == (frequency != "1d") })
        state.shutdownEngine()
    }

    @MainActor
    private func makeState(_ url: URL) -> AppState {
        let configuration = URLSessionConfiguration.ephemeral
        configuration.protocolClasses = [DemoRegistryProtocol.self]
        return AppState(preferences: InMemoryTestPreferences(),
                        recentStore: RecentWorkspacesStore(fileURL: url.appendingPathComponent("recent.json")),
                        engineManager: EngineProcessManager(binaryURL: url.appendingPathComponent("qb"),
                                                            logURL: url.appendingPathComponent("engine.log"),
                                                            symlinkURL: url.appendingPathComponent("bin/qb")),
                        client: EngineClient(configuration: configuration),
                        defaultWorkspaceURL: url, environment: [:], detectMCPStatuses: { [] })
    }
}

private func source(_ id: String, frequency: String, market: String = "US", status: String = "active") throws -> SourceInfo {
    let json = """
    {"id":"\(id)","name":"\(id)","market":"\(market)","frequency":"\(frequency)","status":"\(status)",
     "timezone":"UTC","currency":"USD","adjustment":"raw","path":"data","adapter":"standard","fields":[],"memberships":[]}
    """
    return try JSONDecoder().decode(SourceInfo.self, from: Data(json.utf8))
}

private final class DemoRegistryProtocol: URLProtocol {
    static let seed = DemoSeedFixture()

    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func stopLoading() {}

    override func startLoading() {
        do {
            let url = try #require(request.url)
            let (status, data) = if url.host == "seed.test", ["datasets", "factors", "runs"].contains(url.lastPathComponent) {
                try Self.seed.respond(to: request, url: url)
            } else {
                (200, try payload(for: url))
            }
            let response = try #require(HTTPURLResponse(url: url, statusCode: status, httpVersion: nil,
                                                        headerFields: ["Content-Type": "application/json"]))
            client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
            client?.urlProtocol(self, didLoad: data)
            client?.urlProtocolDidFinishLoading(self)
        } catch {
            client?.urlProtocol(self, didFailWithError: error)
        }
    }

    private func payload(for url: URL) throws -> Data {
        switch url.lastPathComponent {
        case "workspace":
            // Mirror the source, universe and benchmark relationships in examples/demo-workspace/registry.toml.
            let cryptoOnly = url.host == "crypto.test"
            let sources = try [
                source("demo_us_daily", frequency: "1d", status: cryptoOnly ? "unavailable" : "active"),
                source("demo_crypto_hourly", frequency: "1h", market: "CRYPTO"),
            ]
            let markets = [
                MarketInfo(market: "US", primarySource: "demo_us_daily", defaultBenchmark: "US:BENCH", execution: execution),
                MarketInfo(market: "CRYPTO", primarySource: "demo_crypto_hourly", defaultBenchmark: "CRYPTO:COIN_A", execution: execution),
            ]
            let universes = [
                UniverseInfo(id: "demo_us_8", name: "Demo US", market: "US", kind: "static", source: nil, membership: nil,
                             symbols: ["US:DEMO_ALPHA", "US:DEMO_BETA"]),
                UniverseInfo(id: "demo_crypto_4", name: "Demo crypto", market: "CRYPTO", kind: "static", source: nil, membership: nil,
                             symbols: ["CRYPTO:COIN_A", "CRYPTO:COIN_B"]),
            ]
            return try JSONEncoder().encode(WorkspaceInfo(name: "Orrery Demo", rootDir: "/fixtures/demo-workspace",
                                                          baseCurrency: "USD", defaultUniverse: "demo_us_8",
                                                          registryPath: "/fixtures/demo-workspace/registry.toml",
                                                          sources: sources, universes: universes, markets: markets))
        case "instruments":
            if url.host == "pending.test" { throw URLError(.cannotConnectToHost) }
            if URLComponents(url: url, resolvingAgainstBaseURL: false)?.queryItems?.contains(
                URLQueryItem(name: "q", value: "OUTSIDE_POOL")
            ) == true {
                return try JSONEncoder().encode([
                    InstrumentInfo(id: "US:OUTSIDE_POOL", sourceId: "demo_us_daily",
                                   start: "2020-01-01", end: "2025-01-01", name: nil, kind: nil)
                ])
            }
            return Data("[]".utf8)
        default:
            return Data("[]".utf8)
        }
    }

    private var execution: ExecutionConfig {
        ExecutionConfig(signalLagBars: 1, fillPrice: "next_open", commissionBps: 0, slippageBps: 0,
                        spreadBps: 0, cashRateAnnual: nil, account: nil, constraints: nil)
    }
}

private final class DemoSeedFixture: @unchecked Sendable {
    private let lock = NSLock()
    private var posted: [String] = []
    private var hasDataset = false
    private var factors: [FactorSpec] = []
    private var runs: [[String: Any]] = []
    private var shouldFailTurtle = true

    var posts: [String] { lock.withLock { posted } }

    func respond(to request: URLRequest, url: URL) throws -> (Int, Data) {
        try lock.withLock {
            let endpoint = url.lastPathComponent
            if request.httpMethod == "GET" {
                switch endpoint {
                case "datasets":
                    return (200, Data((hasDataset ? #"[{"id":"demo_sector"}]"# : "[]").utf8))
                case "factors": return (200, try JSONEncoder().encode(factors))
                default: return (200, try JSONSerialization.data(withJSONObject: runs))
                }
            }

            posted.append(endpoint)
            switch endpoint {
            case "datasets":
                #expect(url.query == "id=demo_sector&source=demo_us_daily")
                #expect(request.value(forHTTPHeaderField: "Content-Type") == "application/vnd.apache.arrow.stream")
                hasDataset = true
                return (201, Data("{}".utf8))
            case "factors":
                let factor = try JSONDecoder().decode(FactorSpec.self, from: body(request))
                factors.append(factor)
                return (201, try JSONEncoder().encode(factor))
            default:
                let payload = try #require(try JSONSerialization.jsonObject(with: body(request)) as? [String: Any])
                let strategy = try #require(payload["strategy"] as? [String: Any])
                let id = try #require(strategy["id"] as? String)
                if id == "demo_rule_turtle_4h", shouldFailTurtle {
                    shouldFailTurtle = false
                    return (500, Data(#"{"error":"injected Turtle failure"}"#.utf8))
                }
                let zero: [String: Any] = ["total_return": 0, "cagr": 0, "annual_vol": 0, "sharpe": 0,
                                           "sortino": 0, "max_dd": 0, "calmar": 0, "turnover_annual": 0,
                                           "win_rate": 0, "trade_count": 0]
                let run: [String: Any] = [
                    "run_id": id, "strategy_id": id, "strategy_name": strategy["name"] ?? "",
                    "change_note": strategy["change_note"] ?? "", "created_at": "", "created_by": "user",
                    "verdict": "", "verdict_reason": "", "cost_sensitivity": [], "yearly_returns": [],
                    "snooping_guard": ["oos_window": [], "oos_access_count": 0, "is_truly_unseen": true, "compliance_warnings": []],
                    "metrics": ["full": zero, "in_sample": zero, "out_of_sample": zero,
                                "benchmark_full": zero, "benchmark_oos": zero]
                ]
                runs.append(run)
                return (201, try JSONSerialization.data(withJSONObject: run))
            }
        }
    }

    private func body(_ request: URLRequest) throws -> Data {
        if let data = request.httpBody { return data }
        let stream = try #require(request.httpBodyStream)
        stream.open()
        defer { stream.close() }
        var data = Data()
        var buffer = [UInt8](repeating: 0, count: 4096)
        while stream.hasBytesAvailable {
            let count = stream.read(&buffer, maxLength: buffer.count)
            guard count > 0 else { break }
            data.append(contentsOf: buffer.prefix(count))
        }
        return data
    }
}
