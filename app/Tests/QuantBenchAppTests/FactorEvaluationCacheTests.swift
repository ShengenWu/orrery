import Foundation
import Synchronization
import Testing
@testable import QuantBenchApp

@MainActor
@Suite(.serialized)
struct FactorEvaluationCacheTests {
    @Test func sendsFirstUniverseForEvaluationCorrelationAndAgentContext() async throws {
        try await withState { state in
            #expect(state.workspace?.defaultUniverse == nil)
            #expect(state.selectedRun?.universeId == "historical")
            await state.evaluateSelectedFactor(factorId: "momentum")
            await state.correlateFactors(["momentum", "value"])
            let evaluation = try #require(state.factorEval)
            #expect(evaluation.universeId == "first")
            #expect(evaluation.sourceId == "daily")
            #expect(state.factorCorr?.universeId == "first")

            let contexts = AsyncStream<String>.makeStream()
            FactorFixtureProtocol.fixture.withLock { $0.context = contexts.continuation }
            defer { contexts.continuation.finish() }
            await state.syncUiContext()
            var iterator = contexts.stream.makeAsyncIterator()
            let universe = await iterator.next()
            #expect(universe == "first")
        }
    }

    @Test func cacheHitPromotesEntryAndEvictsLeastRecentlyUsed() async throws {
        try await withState { state in
            for index in 0..<32 { await state.evaluateSelectedFactor(factorId: "factor-\(index)") }
            await state.evaluateSelectedFactor(factorId: "factor-0")
            #expect(state.factorEval?.factorId == "factor-0")
            #expect(FactorFixtureProtocol.count(for: "factor-0") == 1)
            await state.evaluateSelectedFactor(factorId: "factor-32")
            #expect(state.cachedFactorEvaluations.count == 32)
            await state.evaluateSelectedFactor(factorId: "factor-0")
            #expect(FactorFixtureProtocol.count(for: "factor-0") == 1)
            await state.evaluateSelectedFactor(factorId: "factor-1")
            #expect(state.factorEval?.factorId == "factor-1")
            #expect(FactorFixtureProtocol.count(for: "factor-1") == 2)
        }
    }

    @Test func sourceRefreshAdvancesRevisionAndForcesFreshEvaluation() async throws {
        try await withState { state in
            await state.evaluateSelectedFactor(factorId: "value")
            let previous = try #require(state.displayedFactorEvaluation)
            let revision = state.dataRevision
            state.selectedTab = .data
            await state.loadSources()
            #expect(state.dataRevision == revision + 1)
            #expect(state.factorEval == previous.result)
            #expect(state.displayedFactorEvaluation?.key == previous.key)
            #expect(state.selectedFactorEvaluationKey != previous.key)
            await state.evaluateSelectedFactor(factorId: "value")
            #expect(FactorFixtureProtocol.count(for: "value") == 2)
            #expect(state.factorEval?.horizon(5)?.ic == 2)
        }
    }

    @Test func repeatedSourceProbePreservesEvaluationUntilSourceDetailsChange() async throws {
        try await withState { state in
            state.selectedTab = .data
            await state.loadSources()
            await state.evaluateSelectedFactor(factorId: "value")
            let revision = state.dataRevision
            let displayed = try #require(state.factorEval)

            await state.loadSources()
            #expect(state.dataRevision == revision)
            #expect(state.factorEval == displayed)
            await state.evaluateSelectedFactor(factorId: "value")
            #expect(FactorFixtureProtocol.count(for: "value") == 1)

            // Change metadata while keeping the source ID and evaluation parameters fixed.
            FactorFixtureProtocol.fixture.withLock {
                $0.sources = $0.sources.replacingOccurrences(of: "Daily", with: "Renamed")
            }
            await state.loadSources()
            #expect(state.dataRevision == revision + 1)
            #expect(state.factorEval == displayed)
            await state.evaluateSelectedFactor(factorId: "value")
            #expect(FactorFixtureProtocol.count(for: "value") == 2)
            #expect(state.factorEval?.horizon(5)?.ic == 2)
        }
    }

    @Test func scopeChangesSelectIndependentEntries() async throws {
        try await withState { state in
            await state.evaluateSelectedFactor(factorId: "value")
            state.evalUniverseId = "second"
            await state.evaluateSelectedFactor(factorId: "value")
            #expect(state.factorEval?.universeId == "second")
            state.evalSourceId = "alternate"
            await state.evaluateSelectedFactor(factorId: "value")
            #expect(state.factorEval?.sourceId == "alternate")
            state.evalWindow = .oneYear
            await state.evaluateSelectedFactor(factorId: "value")
            #expect(state.factorEval?.window.count == 2)
            #expect(FactorFixtureProtocol.count(for: "value") == 4)
            state.evalWindow = .all
            state.evalSourceId = nil
            state.evalUniverseId = nil
            await state.evaluateSelectedFactor(factorId: "value")
            #expect(FactorFixtureProtocol.count(for: "value") == 4)
            #expect(state.factorEval?.horizon(5)?.ic == 1)
        }
    }

    @Test(arguments: [false, true])
    func responseFromEarlierScopeOrRevisionCannotReplaceCurrentDisplay(refreshSources: Bool) async throws {
        try await withState { state in
            await state.evaluateSelectedFactor(factorId: "value")
            let captured = AsyncStream<() -> Void>.makeStream()
            FactorFixtureProtocol.fixture.withLock { $0.heldEvaluation = captured.continuation }
            defer { captured.continuation.finish() }
            state.evalWindow = .oneYear
            let earlier = Task { await state.evaluateSelectedFactor(factorId: "value") }
            var iterator = captured.stream.makeAsyncIterator()
            let sendResponse = try #require(await iterator.next())
            if refreshSources {
                state.selectedTab = .data
                await state.loadSources()
                #expect(state.factorEval?.horizon(5)?.ic == 1)
                sendResponse()
                await earlier.value
                #expect(state.factorEval?.horizon(5)?.ic == 1)
                #expect(state.displayedFactorEvaluation?.key != state.selectedFactorEvaluationKey)
            } else {
                state.evalWindow = .all
                await state.evaluateSelectedFactor(factorId: "value")
                sendResponse()
                await earlier.value
                #expect(state.factorEval?.horizon(5)?.ic == 1)
            }
            #expect(state.cachedFactorEvaluations.count == 1)
        }
    }

    @Test func warmingOnlyRequestsTheSelectedFactorOnceAndKeepsThePreviousScopeDuringMiss() async throws {
        try await withState { state in
            await state.evaluateSelectedFactor(factorId: "value")
            let previous = try #require(state.displayedFactorEvaluation)
            state.selectedFactorId = "momentum"
            state.evalUniverseId = "second"
            state.evalWindow = .oneYear

            let pending = AsyncStream<() -> Void>.makeStream()
            FactorFixtureProtocol.fixture.withLock { $0.heldEvaluation = pending.continuation }
            defer { pending.continuation.finish() }
            let warm = Task { await state.warmSelectedFactorIfNeeded() }
            var iterator = pending.stream.makeAsyncIterator()
            let complete = try #require(await iterator.next())

            await state.warmSelectedFactorIfNeeded()
            #expect(state.isEvaluating)
            #expect(state.factorEval == previous.result)
            #expect(state.displayedFactorEvaluation?.key == previous.key)
            #expect(state.displayedFactorEvaluation?.universeName == "First")
            #expect(state.displayedFactorEvaluation?.window == .all)
            #expect(FactorFixtureProtocol.count(for: "momentum") == 1)

            complete()
            await warm.value
            await state.warmSelectedFactorIfNeeded()
            #expect(FactorFixtureProtocol.count(for: "momentum") == 1)
            #expect(FactorFixtureProtocol.count(for: "value") == 1)
            #expect(state.displayedFactorEvaluation?.key == state.selectedFactorEvaluationKey)
            #expect(state.displayedFactorEvaluation?.universeName == "Second")
            #expect(state.displayedFactorEvaluation?.window == .oneYear)
            #expect(!state.isEvaluating)
        }
    }

    @Test func failureKeepsPreviousResultAndAllowsRetry() async throws {
        try await withState { state in
            await state.evaluateSelectedFactor(factorId: "value")
            let previous = try #require(state.displayedFactorEvaluation)
            FactorFixtureProtocol.fixture.withLock { $0.failingFactorId = "momentum" }
            await state.evaluateSelectedFactor(factorId: "momentum")
            #expect(state.factorEval == previous.result)
            #expect(state.displayedFactorEvaluation?.key == previous.key)
            #expect(state.factorEvalError != nil)
            #expect(!state.isEvaluating)

            FactorFixtureProtocol.fixture.withLock { $0.failingFactorId = nil }
            await state.evaluateSelectedFactor(factorId: "momentum")
            #expect(state.factorEval?.factorId == "momentum")
            #expect(state.factorEvalError == nil)
            #expect(FactorFixtureProtocol.count(for: "momentum") == 2)
        }
    }

    @Test func workspaceHandoffClearsAllEntries() async throws {
        try await withState { state in
            await state.evaluateSelectedFactor(factorId: "value")
            await state.evaluateSelectedFactor(factorId: "momentum")
            #expect(state.cachedFactorEvaluations.count == 2)
            let pending = AsyncStream<() -> Void>.makeStream()
            FactorFixtureProtocol.fixture.withLock { $0.heldEvaluation = pending.continuation }
            defer { pending.continuation.finish() }
            let earlier = Task { await state.evaluateSelectedFactor(factorId: "pending") }
            var iterator = pending.stream.makeAsyncIterator()
            _ = try #require(await iterator.next())
            let target = state.workspaceURL.appendingPathComponent("next")
            try FileManager.default.createDirectory(at: target, withIntermediateDirectories: false)
            try Data("[workspace]\n".utf8).write(to: target.appendingPathComponent("quant-bench.toml"))

            // The fixture's log path is a directory, so startup stops before spawning any engine.
            let generation = state.workspaceGeneration
            await state.performWorkspaceSwitch(to: target)
            await earlier.value
            #expect(state.workspaceGeneration == generation + 1)
            #expect(state.engineStartError != nil)
            #expect(state.cachedFactorEvaluations.isEmpty)
            #expect(state.factorEval == nil)
            #expect(state.displayedFactorEvaluation == nil)
        }
    }

    private func withState(_ test: (AppState) async throws -> Void) async throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let logDirectory = directory.url.appendingPathComponent("engine.log")
        try FileManager.default.createDirectory(at: logDirectory, withIntermediateDirectories: false)
        FactorFixtureProtocol.fixture.withLock { $0 = .init() }
        let configuration = URLSessionConfiguration.ephemeral
        configuration.protocolClasses = [FactorFixtureProtocol.self]
        let state = AppState(
            preferences: InMemoryTestPreferences(),
            recentStore: RecentWorkspacesStore(fileURL: directory.url.appendingPathComponent("recent.json")),
            engineManager: EngineProcessManager(binaryURL: directory.url.appendingPathComponent("unused-qb"),
                                               logURL: logDirectory,
                                               symlinkURL: directory.url.appendingPathComponent("bin/qb")),
            client: EngineClient(configuration: configuration), defaultWorkspaceURL: directory.url,
            environment: [:], detectMCPStatuses: { [] }
        )
        defer { state.shutdownEngine() }
        state.client.connect(to: URL(string: "https://factor-cache.invalid")!)
        await state.refreshAll()
        try #require(state.isConnected)
        try await test(state)
    }
}

private final class FactorFixtureProtocol: URLProtocol {
    struct State {
        var sources = FactorFixtureProtocol.sources
        var counts: [String: Int] = [:]
        var context: AsyncStream<String>.Continuation?
        var heldEvaluation: AsyncStream<() -> Void>.Continuation?
        var failingFactorId: String?
    }

    static let fixture = Mutex(State())
    private static let sources = """
    [{
      "id":"daily","name":"Daily","market":"US","frequency":"1d","timezone":"UTC","currency":"USD",
      "adjustment":"raw","path":"/fixture","adapter":"standard","fields":["close"],"memberships":[]
    }]
    """
    private static let runMetrics = """
    {"total_return":0,"cagr":0,"annual_vol":0,"sharpe":0,"sortino":0,"max_dd":0,"calmar":0,
     "turnover_annual":0,"win_rate":0,"trade_count":0}
    """

    static func count(for id: String) -> Int { fixture.withLock { $0.counts[id, default: 0] } }

    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func stopLoading() {}

    override func startLoading() {
        guard let url = request.url else { return }
        switch url.lastPathComponent {
        case "workspace":
            send("""
            {"name":"Fixture","root_dir":"/fixture","base_currency":"USD","registry_path":"/fixture/registry.toml",
             "sources":\(Self.sources),
             "universes":[{"id":"first","name":"First","market":"US","kind":"static","symbols":["US:SPY"]},
                          {"id":"second","name":"Second","market":"US","kind":"static","symbols":["US:SPY"]}],
             "markets":[{"market":"US","primary_source":"daily","default_benchmark":"US:SPY",
                "execution":{"signal_lag_bars":1,"fill_price":"next_open","commission_bps":0,"slippage_bps":0,"spread_bps":0}}]}
            """)
        case "factors":
            send("[]")
        case "runs":
            send("""
            [{"run_id":"baseline","strategy_id":"rank","strategy_name":"Rank","change_note":"",
              "created_at":"2025-01-02T14:30:00Z","created_by":"human","universe_id":"historical",
              "verdict":"unreviewed","verdict_reason":"",
              "snooping_guard":{"oos_window":[],"oos_access_count":0,"is_truly_unseen":true,"compliance_warnings":[]},
              "metrics":{"full":\(Self.runMetrics),"in_sample":\(Self.runMetrics),"out_of_sample":\(Self.runMetrics),
                         "benchmark_full":\(Self.runMetrics),"benchmark_oos":\(Self.runMetrics)},
              "cost_sensitivity":[],"yearly_returns":[]}]
            """)
        case "sources":
            send(Self.fixture.withLock { $0.sources })
        case "evaluate_horizons", "correlation", "context":
            respondToPost(url)
        default:
            client?.urlProtocol(self, didFailWithError: URLError(.unsupportedURL))
        }
    }

    private func respondToPost(_ url: URL) {
        guard let payload = body(),
              let fields = try? JSONSerialization.jsonObject(with: payload) as? [String: Any] else {
            client?.urlProtocol(self, didFailWithError: URLError(.cannotDecodeContentData))
            return
        }
        let universe = fields["universe_id"] as? String ?? "omitted"
        let source = fields["source_id"] as? String ?? "omitted"
        if url.lastPathComponent == "context" {
            _ = Self.fixture.withLock { $0.context?.yield(universe) }
            send(payload)
        } else if url.lastPathComponent == "correlation" {
            send("""
            {"factor_ids":["momentum","value"],"universe_id":"\(universe)","source_id":"\(source)",
             "window":[],"forward_days":5,"sample_dates":0,"value_corr":[],"ic_corr":[],"mean_rank_ic":[]}
            """)
        } else {
            let id = url.deletingLastPathComponent().lastPathComponent
            let (count, held, shouldFail) = Self.fixture.withLock { state in
                state.counts[id, default: 0] += 1
                defer { state.heldEvaluation = nil }
                return (state.counts[id, default: 0], state.heldEvaluation, state.failingFactorId == id)
            }
            if shouldFail {
                client?.urlProtocol(self, didFailWithError: URLError(.badServerResponse))
                return
            }
            let window = (fields["window"] as? [String] ?? []).map { "\"\($0)\"" }.joined(separator: ",")
            let primary = fields["primary_horizon"] as? Int ?? 5
            let horizons = (fields["horizons"] as? [Int] ?? []).map { days in
                """
                {"horizon":\(days),"is_primary":\(days == primary),"ic":\(count),"rank_ic":0,
                 "icir":0,"rank_icir":0,"ic_t_stat_nw":null,"rank_ic_t_stat_nw":null,
                 "nw_lag":0,"ic_points":0,"ic_positive_ratio":0,"ic_series":[],"rank_ic_series":[],
                 "curve_method":"staggered","quantile_curves":[],"quantile_annual":[],
                 "long_short_annual":0,"turnover":0,"warmup_bars":\(days - 1),"warnings":[],"error":null}
                """
            }.joined(separator: ",")
            let response = """
            {"factor_id":"\(id)","universe_id":"\(universe)","source_id":"\(source)","window":[\(window)],
             "timeframe":"1d","quantiles":5,"primary_horizon":\(primary),
             "trial":{"counted":true,"primary_eval_id":"\(id)-\(count)"},
             "horizons":[\(horizons)],"warnings":[]}
            """
            if let held {
                held.yield { self.send(response) }
                held.finish()
            } else {
                send(response)
            }
        }
    }

    private func body() -> Data? {
        if let data = request.httpBody { return data }
        guard let stream = request.httpBodyStream else { return nil }
        stream.open()
        defer { stream.close() }
        var result = Data()
        var buffer = [UInt8](repeating: 0, count: 4096)
        while true {
            let count = stream.read(&buffer, maxLength: buffer.count)
            if count < 0 { return nil }
            if count == 0 { return result }
            result.append(contentsOf: buffer.prefix(count))
        }
    }

    private func send(_ json: String) { send(Data(json.utf8)) }

    private func send(_ data: Data) {
        guard let url = request.url,
              let response = HTTPURLResponse(url: url, statusCode: 200, httpVersion: nil,
                                             headerFields: ["Content-Type": "application/json"]) else { return }
        client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
        client?.urlProtocol(self, didLoad: data)
        client?.urlProtocolDidFinishLoading(self)
    }
}
