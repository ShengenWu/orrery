import WebKit
import Testing
@testable import QuantBenchApp

final class SegmentProtocol: URLProtocol {
    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func stopLoading() {}

    override func startLoading() {
        guard let url = request.url else { return }
        let query = URLComponents(url: url, resolvingAgainstBaseURL: false)?.queryItems ?? []
        let snapshot = query.first { $0.name == "snapshot" }?.value
        let path = "/api/v2/sources/daily"
        let confirmed = url.host == "confirmed.test"
        let body: String
        var status = 200
        if url.path == "\(path)/instruments", query.contains(.init(name: "q", value: "US:ANT")) {
            let evidence = confirmed ? #""security_id":"owner_a","evidence_ids":["a"],"# : ""
            let historical = confirmed ? #""security_id":"owner_b","evidence_ids":["b"],"# : ""
            body = """
            {"source":"daily","snapshot":"fresh","ambiguous":false,"default_segment_id":"right","items":[
            {\(evidence)"matched_symbol":"US:ANT","segment_id":"right","matched_start":"2026-01-02","matched_end":"2026-03-31",
             "reason":"\(confirmed ? "security_change" : "gap_gt_threshold")","confidence":"\(confirmed ? "confirmed" : "unverified")"},
            {\(historical)"matched_symbol":"US:ANT","segment_id":"left","matched_start":"2024-05-01","matched_end":"2024-07-01",
             "reason":"continuity","exit":{"confirmed":\(confirmed)}}]}
            """
        } else if snapshot == "stale" {
            status = 409
            body = #"{"error":{"code":"segment_superseded","candidates":["right"]}}"#
        } else if url.path == "\(path)/gaps", snapshot == "fresh", query.contains(.init(name: "symbol", value: "US:ANT")) {
            let gap = """
            {"left_id":"left","right_id":"right","whole_months":18,"hint":"\(confirmed ? "security_change" : "possible_reuse")"}
            """
            body = """
            {"snapshot":"fresh","symbol":"US:ANT","gaps":[\(url.host == "ordinary.test" ? "" : gap)]}
            """
        } else if url.path.hasPrefix("\(path)/segments/"), url.lastPathComponent == "chart",
                  snapshot == "fresh", query.contains(.init(name: "timeframe", value: "1d")) {
            let key = url.deletingLastPathComponent().lastPathComponent
            let current = key == "right"
            let first = QB.date(current ? "2026-01-02" : "2024-05-01")!
            let formatter = DateFormatter()
            formatter.locale = Locale(identifier: "en_US_POSIX")
            formatter.timeZone = TimeZone(secondsFromGMT: 0)
            formatter.dateFormat = "yyyy-MM-dd"
            let bars = (0..<(current ? 89 : 62)).compactMap { i -> OhlcvBar? in
                let day = first.addingTimeInterval(Double(i * 86400))
                var calendar = Calendar(identifier: .gregorian)
                calendar.timeZone = formatter.timeZone
                guard !calendar.isDateInWeekend(day) else { return nil }
                let x = Double(i)
                let price = (current ? 115 : 38) + 0.23 * x + 6 * sin(x / 8)
                return OhlcvBar(time: formatter.string(from: day), open: price, high: price + 3, low: price - 3,
                                close: price + 2 * cos(x / 3), volume: 200 + 100 * sin(x), dividend: 0)
            }
            let candles = String(decoding: try! JSONEncoder().encode(bars), as: UTF8.self)
            body = """
            {"source":"daily","snapshot":"fresh","segment_id":"\(key)","timeframe":"1d","disputed_ranges":[],
             "candles":\(candles),"annotations":[],"sub_series":[]}
            """
            if url.host == "late.test", current {
                DispatchQueue.global().asyncAfter(deadline: .now() + 0.3) { self.finish(url, body, 200) }
                return
            }
        } else {
            status = 404
            body = "{}"
        }
        finish(url, body, status)
    }

    private func finish(_ url: URL, _ body: String, _ status: Int) {
        let response = HTTPURLResponse(url: url, statusCode: status, httpVersion: nil, headerFields: nil)!
        client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
        client?.urlProtocol(self, didLoad: Data(body.utf8))
        client?.urlProtocolDidFinishLoading(self)
    }
}

@MainActor
struct SecuritySegmentTests {
    static func fixture(_ directory: URL, host: String = "gap.test") throws -> AppState {
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [SegmentProtocol.self]
        let client = EngineClient(configuration: config)
        client.connect(to: URL(string: "https://\(host)")!)
        let state = AppState(preferences: InMemoryTestPreferences(),
                             recentStore: RecentWorkspacesStore(fileURL: directory.appendingPathComponent("recent.json")),
                             client: client, defaultWorkspaceURL: directory, environment: [:], detectMCPStatuses: { [] })
        state.sources = [try JSONDecoder().decode(SourceInfo.self, from: Data("""
        {"id":"daily","name":"US Daily","market":"US","frequency":"1d","status":"active",
         "timezone":"America/New_York","currency":"USD","adjustment":"raw","path":"data","adapter":"standard","fields":[],"memberships":[]}
        """.utf8))]
        state.selectedSymbol = "US:ANT"
        state.chartSourceId = "daily"
        return state
    }

    @Test(arguments: ["gap.test", "confirmed.test", "ordinary.test"])
    func selectionAndSwitch(host: String) async throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let state = try Self.fixture(directory.url, host: host)
        let hits = try await state.client.searchSegments(source: "daily", query: "US:ANT").selections()
        try #require(hits.count == 2)
        #expect(hits[0].current && !hits[1].current)
        #expect(hits.allSatisfy { $0.item.company == nil })
        #expect(hits[0].id != hits[1].id)
        state.segmentSelection = hits[0]
        await state.loadChart()
        let bundle = try #require(state.replayBundle)
        if host == "gap.test" {
            #expect(bundle.segmentBreak?.warning == "行情中断 18 个月，前后疑似不同公司")
            #expect(bundle.candles.first?.time == "2024-05-01")
            state.showCurrentSegment()
            #expect(state.replayBundle == nil)
            await state.loadChart()
        }
        #expect(state.replayBundle?.segmentBreak == nil)
        #expect(state.replayBundle?.candles.first?.time == "2026-01-02")
        state.segmentSelection = hits[1]
        await state.loadChart()
        #expect(state.replayBundle?.candles.last?.time == "2024-07-01")
        #expect(state.replayBundle?.segmentBreak == nil)
    }

    @Test func supersededRequiresNewSelection() async throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let state = try Self.fixture(directory.url)
        let hit = try await state.client.searchSegments(source: "daily", query: "US:ANT").selections()[0]
        state.segmentSelection = SegmentSelection(source: "daily", snapshot: "stale", item: hit.item, current: true)
        await state.loadChart()
        #expect(state.showSymbolSearch && state.replayBundle == nil)
        let query = try #require(state.segmentReselection)
        let refreshed = try await state.client.searchSegments(source: "daily", query: query)
        #expect(refreshed.snapshot == "fresh")
        #expect(state.segmentSelection?.snapshot == "stale")
    }

    @Test func lateChartCannotReplaceHistoricalSelection() async throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let state = try Self.fixture(directory.url, host: "late.test")
        let hits = try await state.client.searchSegments(source: "daily", query: "US:ANT").selections()
        state.segmentSelection = hits[0]
        let first = Task { await state.loadChart() }
        try await Task.sleep(for: .milliseconds(40))
        state.segmentSelection = hits[1]
        await state.loadChart()
        await first.value
        #expect(state.replayBundle?.candles.last?.time == "2024-07-01")
        #expect(!state.showSymbolSearch)
    }

    @Test func webChartReservesGapAndResetsIndicators() async throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let state = try Self.fixture(directory.url)
        let hits = try await state.client.matchingSegments(source: "daily", query: "US:ANT")
        state.segmentSelection = hits.first
        await state.loadChart()
        let chart = ChartHarness()
        defer { chart.close() }
        try await chart.load(bundle: #require(state.replayBundle))
        let visible = try await chart.wait(until: chart.deadline) {
            try await chart.webView.evaluateJavaScript("document.querySelector('#segment-gap').offsetWidth > 20") as? Bool == true
        }
        #expect(visible)
        let reset = try await chart.webView.evaluateJavaScript("""
        IndicatorMath.createCache()([{close:1},{close:3},{close:20},{close:24}],1,'sma',{period:2},2).line
        """) as? [Any]
        #expect(reset?[2] is NSNull)
        #expect(reset?[3] as? Double == 22)
        state.showCurrentSegment()
        await state.loadChart()
        chart.coordinator.pendingBundle = state.replayBundle
        chart.coordinator.flushPending()
        let hidden = try await chart.wait(until: chart.deadline) {
            try await chart.webView.evaluateJavaScript("document.querySelector('#segment-gap').hidden") as? Bool == true
        }
        #expect(hidden)
        #expect(!chart.logs.contains { $0.hasPrefix("JS error:") || $0.hasPrefix("indicator ") })
        #expect(chart.webView.window == nil)
    }

    @Test func reasonsAndLegacyFallback() {
        let raw = "segment_identity_disputed US:ANT seg_a 2026-03-02 price_date=2026-01-02 price=120"
        #expect(SegmentLimitations.explanation(raw) == "US:ANT  2026-03-02  标的身份存疑，已冻结持仓")
        #expect(SegmentLimitations.explanation("unrelated") == nil)
        #expect(QB.formatTradeReason("segment_gap_liquidation") == "行情长期中断，已清仓")
        #expect(QB.formatTradeReason("future_reason") == "future_reason")
    }
}
