import SwiftUI
import Foundation
import Testing
@testable import QuantBenchApp

@Suite struct WireDecodingTests {
    @Test(arguments: [false, true])
    func decodesWorkspaceWithOptionalTrustAndSourceStatus(_ current: Bool) throws {
        let sourceStatus = current ? #", "status": "conflict", "status_detail": "Field conflict", "conflicting_fields": ["close"]"# : ""
        let trust = current ? #", "trust": {"trusted": true, "has_local_registry": true, "registry_sha256": "digest"}"# : ""
        let workspace = try decodeWire(WorkspaceInfo.self, from: """
        {
          "name": "Research", "root_dir": "/fixtures/research", "base_currency": "USD",
          "default_universe": "large-cap", "registry_path": "/fixtures/research/registry.toml",
          "sources": [{
            "id": "daily", "name": "Daily", "market": "US", "frequency": "1d", "timezone": "America/New_York",
            "currency": "USD", "adjustment": "raw", "path": "/fixtures/data", "adapter": "parquet",
            "fields": ["close"], "memberships": []\(sourceStatus)
          }],
          "universes": [], "markets": []\(trust)
        }
        """)

        #expect(workspace.name == "Research")
        #expect(workspace.rootDir == "/fixtures/research")
        #expect(workspace.defaultUniverse == "large-cap")
        let source = try #require(workspace.source("daily"))
        #expect(source.status == (current ? .conflict : .active))
        #expect(source.isActive == !current)
        #expect(source.statusDetail == (current ? "Field conflict" : nil))
        #expect(source.conflictingFields == (current ? ["close"] : []))
        if current {
            let info = try #require(workspace.trust)
            #expect(info.trusted)
            #expect(info.hasLocalRegistry)
            #expect(info.registrySha256 == "digest")
        } else {
            #expect(workspace.trust == nil)
        }
    }

    @Test(arguments: [false, true])
    func decodesRunWithOptionalResearchMetadata(_ current: Bool) throws {
        let metrics = """
        {"total_return": 0.12, "cagr": 0.06, "annual_vol": 0.2, "sharpe": 0.3, "sortino": 0.4,
         "max_dd": -0.05, "calmar": 1.2, "turnover_annual": 0.5, "win_rate": 0.75, "trade_count": 4}
        """
        let research = current
            ? #", "sweep_id": "sweep-42", "timeframe": "4h", "purpose": "evaluation", "hypothesis_id": "hyp-7", "execution_assumptions":{"known_limitations":["segment_identity_disputed"]}"# : ""
        let run = try decodeWire(BacktestRunSummary.self, from: """
        {
          "run_id": "run-1", "strategy_id": "rank", "strategy_name": "Rank",
          "change_note": "baseline", "created_at": "2025-01-02T14:30:00Z", "created_by": "human",
          "verdict": "unreviewed", "verdict_reason": "",
          "snooping_guard": {"oos_window": [], "oos_access_count": 0, "is_truly_unseen": true, "compliance_warnings": []},
          "metrics": {"full": \(metrics), "in_sample": \(metrics), "out_of_sample": \(metrics),
                      "benchmark_full": \(metrics), "benchmark_oos": \(metrics)},
          "cost_sensitivity": [], "yearly_returns": []\(research)
        }
        """)

        #expect(run.executionAssumptions?.known_limitations == (current ? ["segment_identity_disputed"] : nil))
        #expect(run.id == "run-1")
        #expect(run.strategyId == "rank")
        #expect(run.metrics.outOfSample.tradeCount == 4)
        #expect(run.snoopingGuard.isTrulyUnseen)
        #expect(run.sweepId == (current ? "sweep-42" : nil))
        #expect(run.timeframe == (current ? "4h" : nil))
        #expect(run.purpose == (current ? "evaluation" : nil))
        #expect(run.hypothesisId == (current ? "hyp-7" : nil))
    }

    @Test(arguments: [false, true])
    func decodesEquityWithOptionalAccountFields(_ current: Bool) throws {
        let account = current ? #", "cash": 650, "margin_used": 250, "net_exposure": -0.25"# : ""
        let equity = try decodeWire(EquityPoint.self, from: """
        {
          "date": "2025-01-02", "equity": 1050, "drawdown": -0.02, "benchmark_equity": 1020,
          "benchmark_drawdown": -0.03, "daily_return": 0.05, "gross_exposure": 0.5\(account)
        }
        """)

        #expect(equity.id == "2025-01-02")
        #expect(equity.equity == 1050)
        #expect(equity.benchmarkEquity == 1020)
        #expect(equity.cash == (current ? 650 : nil))
        #expect(equity.marginUsed == (current ? 250 : nil))
        #expect(equity.netExposure == (current ? -0.25 : nil))
    }

    @Test(arguments: [false, true])
    func decodesTradeWithOptionalFillFields(_ current: Bool) throws {
        let fill = current ? #", "quantity": 12.5, "partial": true"# : ""
        let trade = try decodeWire(TradeRecord.self, from: """
        {
          "id": "trade-1", "run_id": "run-1", "date": "2025-01-02", "symbol": "US:SPY",
          "side": "sell", "price": 100, "weight_before": 0.5, "weight_after": 0.25,
          "weight_delta": -0.25, "reason": "scale_reduce"\(fill)
        }
        """)

        #expect(trade.runId == "run-1")
        #expect(trade.weightDelta == -0.25)
        #expect(trade.reason == "scale_reduce")
        #expect(trade.quantity == (current ? 12.5 : nil))
        #expect(trade.partial == (current ? true : nil))
    }

    @Test(arguments: [false, true])
    func decodesChartWithMissingAndNumericPointValues(_ current: Bool) throws {
        let timing = current ? #", "frequency": "4h", "timezone": "UTC""# : ""
        let chart = try decodeWire(ChartBundle.self, from: """
        {
          "source_id": "prices", "symbol": "US:SPY", "candles": [], "trades": [], "annotations": [],
          "overlays": [{"id": "sma", "name": "SMA", "points": [
            {"date": "2025-01-02", "value": null}, {"date": "2025-01-03", "value": 102.25}
          ]}],
          "sub_series": [{"id": "momentum", "name": "Momentum", "points": [
            {"date": "2025-01-02", "value": -0.25}, {"date": "2025-01-03", "value": null}
          ]}]\(timing)
        }
        """)

        #expect(chart.sourceId == "prices")
        #expect(chart.frequency == (current ? "4h" : "1d"))
        #expect(chart.timezone == (current ? "UTC" : "America/New_York"))
        #expect(chart.isIntraday == current)
        let overlay = try #require(chart.overlays.first)
        let subSeries = try #require(chart.subSeries.first)
        #expect(overlay.points.map(\.date) == ["2025-01-02", "2025-01-03"])
        #expect(overlay.points.map(\.value) == [nil, 102.25])
        #expect(subSeries.points.map(\.value) == [-0.25, nil])
    }
}

func decodeWire<T: Decodable>(_ type: T.Type, from json: String) throws -> T {
    try JSONDecoder().decode(type, from: Data(json.utf8))
}

private final class DsrAndDeleteProtocol: URLProtocol {
    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func stopLoading() {}

    override func startLoading() {
        let url = request.url!
        var status = 200
        let body: String
        switch (request.httpMethod, url.absoluteString) {
        case ("GET", "https://fixture.invalid/api/v1/runs/good/dsr?segment=full"):
            body = """
            {"run_id":"good","segment":"full","effective_dsr":0.95,
             "family_dsr":{"dsr":0.98,"n_trials":3,"sr_zero":0.04},
             "global_dsr":{"dsr":0.95,"n_trials":12,"sr_zero":0.08}}
            """
        case ("GET", "https://fixture.invalid/api/v1/runs/study%2Fone/dsr?segment=out_of_sample"):
            body = """
            {"run_id":"study/one","segment":"out_of_sample","reason":"too_short",
             "family_dsr":{"n_trials":1,"sr_zero":0},"global_dsr":{"n_trials":1,"sr_zero":0}}
            """
        case ("DELETE", "https://fixture.invalid/api/v1/sources/example"),
             ("DELETE", "https://fixture.invalid/api/v1/universes/example"):
            status = 204
            body = ""
        default:
            status = 404
            body = #"{"error":"missing"}"#
        }
        let response = HTTPURLResponse(url: url, statusCode: status, httpVersion: nil, headerFields: nil)!
        client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
        client?.urlProtocol(self, didLoad: Data(body.utf8))
        client?.urlProtocolDidFinishLoading(self)
    }
}

@MainActor
struct RunFactTests {
    func client() -> EngineClient {
        let configuration = URLSessionConfiguration.ephemeral
        configuration.protocolClasses = [DsrAndDeleteProtocol.self]
        let client = EngineClient(configuration: configuration)
        client.connect(to: URL(string: "https://fixture.invalid")!)
        return client
    }

    @Test func runFactsAndDeletionRoutes() async throws {
        let client = client()
        let loaded = await DsrCard.load(client: client, runId: "good")
        #expect(loaded?.runId == "good")
        let absent = await DsrCard.load(client: client, runId: "missing")
        #expect(absent == nil)
        let good = try await client.fetchRunDsr(runId: "good")
        #expect(good.family.nTrials == 3 && good.global.nTrials == 12)
        #expect(!DsrCard.isFlagged(good))
        let missing = try await client.fetchRunDsr(runId: "study/one", segment: "out_of_sample")
        #expect(missing.effectiveDsr == nil)
        #expect(DsrCard.isFlagged(missing))
        let flagged = RunDsr(runId: "good", segment: "full", family: good.family, global: good.global,
                             effectiveDsr: 0.99, reason: "flag")
        #expect(DsrCard.isFlagged(flagged))
        let low = RunDsr(runId: "good", segment: "full", family: good.family, global: good.global,
                         effectiveDsr: 0.94, reason: nil)
        #expect(DsrCard.isFlagged(low))
        try await client.deleteSource(id: "example")
        try await client.deleteUniverse(id: "example")
        await #expect(throws: Error.self) { try await client.deleteSource(id: "unknown") }
    }

    @Test func dsrCardReservesHeightDuringLoading() async throws {
        let client = client()
        let audit = SnoopingGuard(oosWindow: [], oosAccessCount: 3, isTrulyUnseen: false, complianceWarnings: [])
        var result: RunDsr?
        let binding = Binding<RunDsr?>(get: { result }, set: { result = $0 })
        func card(_ id: String) -> some View {
            DsrCard(client: client, runId: id, audit: audit, report: binding).content
        }
        let controller = NSHostingController(rootView: card("good"))
        let window = NSWindow(contentRect: CGRect(x: -10000, y: -10000, width: 180, height: 140),
                              styleMask: .borderless, backing: .buffered, defer: true)
        window.contentViewController = controller
        defer { window.contentViewController = nil }
        func size() -> CGSize {
            controller.view.layoutSubtreeIfNeeded()
            return controller.sizeThatFits(in: CGSize(width: 180, height: 140))
        }
        let initial = size()
        #expect(initial.width > 0 && initial.height > 0)
        #expect(DsrCard.current(result, runId: "good") == nil)
        let metric = NSHostingController(rootView: MetricTile(label: "样本外年化", value: "0%", detail: "基准同期 0%"))
        let reference = metric.sizeThatFits(in: CGSize(width: 180, height: 140))
        #expect(initial.height == reference.height)
        let loaded = try #require(await DsrCard.load(client: client, runId: "good"))
        controller.rootView = card("good")
        result = loaded
        #expect(size() == initial)
        #expect(result?.runId == "good")
        #expect(DsrCard.current(result, runId: "good")?.runId == "good")
        controller.rootView = card("missing")
        result = loaded
        #expect(size() == initial)
        #expect(result?.runId == "good")
        #expect(DsrCard.current(result, runId: "missing") == nil)
        #expect(!window.isVisible)
    }

    @Test func provenanceAndBuiltInUniverse() {
        let cases: [(String, String?)] = [
            (" ", nil), ("USER", nil), ("engine", nil), ("Python", nil), ("import", nil),
            ("QB bench", nil), ("test", nil), ("Fixture", nil), ("Human:UI", nil), ("system:seed", nil),
            ("import:cli", nil), ("import:other", nil), ("Agent", "Agent"), ("agent:mcp", "Agent"),
            ("IMPORT:agent", "Agent"), ("Claude", "Claude"), (" Codex ", "Codex"), ("星云", "星云"),
            ("myagent", "myagent"), ("agentic", "agentic")
        ]
        for (raw, expected) in cases { #expect(CreatorBadge.displayName(raw) == expected) }
        func universe(_ id: String, source: String?) -> UniverseInfo {
            UniverseInfo(id: id, name: id, market: "US", kind: "all", source: source, membership: nil, symbols: [])
        }
        #expect(!DataView.canDelete(universe("us_all", source: nil)))
        #expect(DataView.canDelete(universe("us_all", source: "custom")))
        #expect(DataView.canDelete(universe("custom", source: nil)))
    }
}
