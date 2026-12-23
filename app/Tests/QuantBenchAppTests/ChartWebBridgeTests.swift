import AppKit
import Testing
import WebKit
@testable import QuantBenchApp

@MainActor
struct ChartWebBridgeTests {
    @Test func reloadRestoresChartBeforeActivationOrBundleChange() async throws {
        let chart = ChartHarness()
        defer { chart.close() }
        try await chart.load(bundle: fixture(symbol: "FIXTURE-A"))

        let initial = try await chart.awaitLegend(rows: 2, until: chart.deadline)
        try assertNormalLegend(initial, phase: "initial")
        _ = try await chart.webView.evaluateJavaScript("window.__beforeReload = true;")

        let reloadDeadline = chart.deadline
        try #require(chart.webView.reload() != nil)
        let ready = try await chart.wait(until: reloadDeadline) { chart.readyCount == 2 }
        try #require(ready, "Reload must emit a second main-frame onChartReady")
        let newDocument = try await chart.legend()
        try #require(!newDocument.beforeReload, "Reload assertions must read the new document")
        print("Ready messages: \(chart.readyCount), old document marker: \(newDocument.beforeReload)")
        let reloaded = try await chart.awaitLegend(rows: 2, until: reloadDeadline)
        try assertNormalLegend(reloaded, phase: "reload with original bundle and indicators")
        #expect(reloaded.readouts == initial.readouts)
        #expect(reloaded.priceReadout.hasPrefix("FIXTURE-A"))

        chart.setActive(false)
        let inactive = try await chart.legend()
        #expect(inactive.rows == 2)
        chart.coordinator.pendingBundle = try fixture(symbol: "FIXTURE-B")
        chart.setActive(true)
        let changed = try await chart.wait(until: chart.deadline) {
            chart.logs.contains { $0.hasPrefix("rendered FIXTURE-B: 300 bars") }
        }
        try #require(changed, "Reactivation must render the replacement bundle")
        let replacement = try await chart.legend()
        try assertNormalLegend(replacement, phase: "reactivated with replacement bundle")
        #expect(replacement.priceReadout.hasPrefix("FIXTURE-B"))
        #expect(!chart.logs.contains { $0.hasPrefix("JS error:") || $0.hasPrefix("indicator ") })
        #expect(chart.webView.window == nil)
    }

    @Test func invalidSMAKeepsVolumeLegendAndReportsFailure() async throws {
        let chart = ChartHarness()
        defer { chart.close() }
        try await chart.load(bundle: fixture(symbol: "FIXTURE-A"))
        let initial = try await chart.awaitLegend(rows: 2, until: chart.deadline)
        try assertNormalLegend(initial, phase: "before invalid SMA")

        let config = try #require(chart.coordinator.pendingIndicators.encoded())
        _ = try await chart.webView.evaluateJavaScript("""
            const settings = \(config);
            // The production SMA allocates Array(period); -1 produces a native RangeError.
            settings.overlays[0].params = { period: -1 };
            qbChart.setIndicators(settings, {
                title: document.title, language: document.documentElement.lang
            });
            true;
            """)
        let sawDiagnostic = try await chart.wait(until: chart.deadline) {
            chart.logs.contains { $0.hasPrefix("indicator sma failed:") || $0.hasPrefix("JS error:") }
        }
        #expect(sawDiagnostic, "Invalid SMA must emit an onLog diagnostic")
        let isolated = try await chart.legend()
        let containedRangeError = chart.logs.contains { $0.hasPrefix("indicator sma failed: RangeError:") }
        let uncaught = chart.logs.first { $0.hasPrefix("JS error:") }
        print("Invalid SMA: \(isolated.rows) legend rows, \(isolated.icons) SVGs, "
              + "indicator sma failed RangeError: \(containedRangeError), uncaught: \(uncaught ?? "none")")
        #expect(isolated.rows == 1)
        #expect(isolated.icons == 3)
        #expect(isolated.readouts.first?.hasPrefix("VOL MA 5/20") == true)
        #expect(containedRangeError, "Expected indicator sma failed: RangeError from onLog")
        #expect(isolated.errors.isEmpty)
        #expect(chart.webView.window == nil)
    }

    private func assertNormalLegend(_ legend: ChartHarness.Legend, phase: String) throws {
        let measurement = "\(phase): \(legend.rows) legend rows, \(legend.icons) SVGs, "
            + "\(legend.canvases) canvases, \(legend.errors.count) JS errors, readouts \(legend.readouts)"
        print(measurement)
        try #require(legend.rows == 2, Comment(rawValue: measurement))
        #expect(legend.icons == 6, Comment(rawValue: measurement))
        #expect(legend.canvases >= 1, Comment(rawValue: measurement))
        #expect(legend.readouts.first?.hasPrefix("SMA 20") == true)
        #expect(legend.readouts.last?.hasPrefix("VOL MA 5/20") == true)
        #expect(legend.errors.isEmpty)
    }

    private func fixture(symbol: String) throws -> ChartBundle {
        let firstDay = Date(timeIntervalSince1970: 1_704_067_200)
        let candles = (0..<300).map { index in
            let day = firstDay.addingTimeInterval(Double(index) * 86_400)
            let price = 50 + Double(index) / 10
            return OhlcvBar(time: String(day.ISO8601Format().prefix(10)), open: price, high: price + 2,
                            low: price - 1, close: price + 1, volume: Double(1_000 + index), dividend: 0)
        }
        let runID = "fixture-strategy-run"
        let trades = [40, 240].map { index in
            let isBuy = index == 40
            return TradeRecord(id: "trade-\(index)", runId: runID, date: candles[index].time, symbol: symbol,
                               side: isBuy ? "buy" : "sell", price: candles[index].close,
                               weightBefore: isBuy ? 0 : 1, weightAfter: isBuy ? 1 : 0,
                               weightDelta: isBuy ? 1 : -1, realizedPnlPct: nil, holdingDays: nil,
                               reason: "fixture", quantity: nil, partial: nil)
        }
        let data = try JSONEncoder().encode(FixtureBundle(symbol: symbol, run_id: runID, candles: candles, trades: trades))
        return try JSONDecoder().decode(ChartBundle.self, from: data)
    }

    private struct FixtureBundle: Encodable {
        let source_id = "fixture-daily"
        let symbol: String
        let run_id: String
        let candles: [OhlcvBar]
        let trades: [TradeRecord]
        let annotations: [ChartAnnotation] = []
        let overlays: [SubSeries] = []
        let sub_series: [SubSeries] = []
    }
}

@MainActor
private final class ChartHarness: NSObject, WKScriptMessageHandler {
    struct Legend: Decodable {
        let rows: Int
        let icons: Int
        let canvases: Int
        let errors: [String]
        let beforeReload: Bool
        let readouts: [String]
        let priceReadout: String
    }

    let coordinator = TradingViewChartWebView.Coordinator()
    let container: TradingViewChartWebView.ChartContainer
    var webView: WKWebView { container.webView }
    private(set) var readyCount = 0
    private(set) var logs: [String] = []
    private let clock = ContinuousClock()
    var deadline: ContinuousClock.Instant { clock.now + .seconds(5) }

    override init() {
        let config = WKWebViewConfiguration()
        config.websiteDataStore = .nonPersistent()
        container = TradingViewChartWebView.ChartContainer(webView: WKWebView(frame: .zero, configuration: config))
        super.init()
        for name in ["onChartReady", "onLog"] {
            config.userContentController.add(self, name: name)
        }
        config.userContentController.addUserScript(WKUserScript(source: """
            window.__errs = [];
            window.addEventListener('error', event => window.__errs.push(event.message));
            window.addEventListener('unhandledrejection', event => window.__errs.push(String(event.reason)));
            """, injectionTime: .atDocumentStart, forMainFrameOnly: true))
        coordinator.webView = webView
        webView.navigationDelegate = coordinator
        container.setFrameSize(NSSize(width: 800, height: 480))
    }

    func load(bundle: ChartBundle) async throws {
        let html = try #require(Bundle.module.url(forResource: "chart", withExtension: "html",
                                                  subdirectory: "Resources/ChartWeb"))
        coordinator.pendingBundle = bundle
        coordinator.pendingIndicators.overlays = [IndicatorInstance(kind: .sma)]
        setActive(true)
        try #require(webView.window == nil)
        let limit = deadline
        try #require(webView.loadFileURL(html, allowingReadAccessTo: html.deletingLastPathComponent()) != nil)
        let ready = try await wait(until: limit) { readyCount == 1 }
        try #require(ready, "Initial document must emit main-frame onChartReady")
    }

    func setActive(_ active: Bool) {
        container.setActive(active)
        coordinator.pendingIsActive = active
        coordinator.flushPending()
    }

    func wait(until deadline: ContinuousClock.Instant, for predicate: () async throws -> Bool) async throws -> Bool {
        repeat {
            if try await predicate() { return true }
            if clock.now >= deadline { return false }
            try await clock.sleep(until: min(deadline, clock.now + .milliseconds(20)))
        } while true
    }

    func awaitLegend(rows: Int, until deadline: ContinuousClock.Instant) async throws -> Legend {
        var snapshot = try await legend()
        _ = try await wait(until: deadline) {
            if snapshot.rows == rows { return true }
            snapshot = try await legend()
            return snapshot.rows == rows
        }
        return snapshot
    }

    func legend() async throws -> Legend {
        let result = try await webView.evaluateJavaScript("""
            JSON.stringify({
                rows: document.querySelectorAll('#indicator-legend .indicator-row').length,
                icons: document.querySelectorAll('#indicator-legend svg').length,
                canvases: document.querySelectorAll('#main-chart canvas').length,
                errors: window.__errs,
                beforeReload: window.__beforeReload === true,
                readouts: [...document.querySelectorAll('#indicator-legend .indicator-readout')]
                    .map(node => node.textContent),
                priceReadout: document.querySelector('#legend').textContent
            });
            """)
        return try JSONDecoder().decode(Legend.self, from: Data(try #require(result as? String).utf8))
    }

    func userContentController(_ userContentController: WKUserContentController, didReceive message: WKScriptMessage) {
        guard message.frameInfo.isMainFrame, message.webView === webView else { return }
        coordinator.userContentController(userContentController, didReceive: message)
        if message.name == "onChartReady" { readyCount += 1 }
        if message.name == "onLog", let log = message.body as? String { logs.append(log) }
    }

    func close() {
        TradingViewChartWebView.dismantleNSView(container, coordinator: coordinator)
    }
}
