import AppKit
import Testing
import WebKit
@testable import QuantBenchApp

@Suite(.serialized)
@MainActor
struct ChartWebBridgeTests {
    private static let annotatedBarIndex = 270
    private static let unannotatedBarIndex = 280

    @Test func reloadRestoresChartBeforeActivationOrBundleChange() async throws {
        let chart = ChartHarness()
        defer { chart.close() }
        try await chart.load(bundle: fixture(symbol: "FIXTURE-A"))

        let initial = try await chart.awaitLegend(rows: 2, until: chart.deadline)
        try assertNormalLegend(initial, phase: "initial")
        _ = try await chart.webView.evaluateJavaScript("window.__beforeReload = true;")

        let reloadDeadline = chart.deadline
        try #require(chart.webView.reload() != nil)
        let ready = try await chart.awaitReady(2, until: reloadDeadline)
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

    @Test func volumeLegendUsesLanguageAndPreservesSmallValues() async throws {
        let chart = ChartHarness()
        defer { chart.close() }
        try await chart.load(bundle: fixture(symbol: "VOLUME", volumeBase: 49_968_645))
        _ = try await chart.awaitLegend(rows: 2, until: chart.deadline)
        let config = try #require(chart.coordinator.pendingIndicators.encoded())
        for (language, suffix) in [("zh-Hans", "万"), ("en", "M"), ("zh-Hant", "萬"), ("zh-Hans", "万")] {
            _ = try await chart.webView.evaluateJavaScript("""
                qbChart.setIndicators(\(config), { title: 'Test', language: '\(language)' });
                true;
                """)
            let expected = "^VOL MA 5/20  [0-9.]+\(suffix) / [0-9.]+\(suffix) / [0-9.]+\(suffix)$"
            let matched = try await chart.wait(until: chart.deadline) {
                let rows = try await chart.legend().readouts
                return rows.count == 2 && rows[1].range(of: expected, options: .regularExpression) != nil
            }
            let rows = try await chart.legend().readouts
            print("Volume language \(language): \(rows)")
            #expect(matched, "Expected compact volume readout: \(rows)")
            #expect(rows.first?.range(of: #"^SMA 20  [0-9]+\.[0-9]{2}$"#, options: .regularExpression) != nil)
        }
        let native = try await chart.webView.evaluateJavaScript("new Intl.NumberFormat('en', { notation: 'compact', maximumSignificantDigits: 4 }).format(9999)") as? String
        print("Native en 9999: \(native ?? "nil")")
        #expect(chart.webView.window == nil)
        chart.coordinator.pendingBundle = try fixture(symbol: "SMALL", volumeBase: 9700.9)
        chart.coordinator.flushPending()
        let small = try await chart.wait(until: chart.deadline) {
            let rows = try await chart.legend().readouts
            return rows.last == "VOL MA 5/20  10000 / 9998 / 9990"
        }
        let rows = try await chart.legend().readouts
        print("Small volume: \(rows)")
        #expect(small)
        for language in ["zh-Hans", "zh-Hant", "en"] {
            _ = try await chart.webView.evaluateJavaScript("""
                qbChart.setIndicators(\(config), { title: 'Test', language: '\(language)' });
                true;
                """)
            let found = try await chart.wait(until: chart.deadline) {
                try await chart.legend().readouts.last == "VOL MA 5/20  10000 / 9998 / 9990"
            }
            #expect(found, "Small values must remain unscaled in \(language)")
        }

        chart.coordinator.pendingBundle = try fixture(symbol: "THIRDS", repeatingMean: true)
        chart.coordinator.flushPending()
        let defaultMean = try await chart.wait(until: chart.deadline) {
            try await chart.legend().readouts.last == "VOL MA 5/20  1001 / 1000 / 1000"
        }
        print("Fractional 5/20 volume means: \(try await chart.legend().readouts)")
        #expect(defaultMean, "5/20 fractional means must round to integer shares")
        _ = try await chart.webView.evaluateJavaScript("""
            const thirdsSettings = \(config);
            thirdsSettings.volume.movingAverages.params.fast = 3;
            qbChart.setIndicators(thirdsSettings, { title: 'Test', language: 'en' });
            true;
            """)
        let thirds = try await chart.wait(until: chart.deadline) {
            try await chart.legend().readouts.last == "VOL MA 3/20  1001 / 1000 / 1000"
        }
        let thirdsRows = try await chart.legend().readouts
        print("Repeating 3001/3 volume mean: \(thirdsRows)")
        #expect(thirds, "Repeating 3001/3 mean must round to integer shares: \(thirdsRows)")
    }

    @Test(arguments: ["1d", "5m"])
    func annotationTooltipFollowsCrosshair(_ frequency: String) async throws {
        let chart = ChartHarness()
        defer { chart.close() }
        let bundle = try fixture(symbol: "ANNOTATED", frequency: frequency, annotated: true)
        try await chart.load(bundle: bundle, active: false)
        // Observe the real chart API so the DOM mousemove below can target the exact bar.
        _ = try await chart.webView.evaluateJavaScript("""
            (() => {
                const library = window.LightweightCharts;
                window.LightweightCharts = {
                    ...library,
                    createChart(...args) {
                        const chart = window.__testChart = library.createChart(...args);
                        chart.subscribeCrosshairMove(event => { window.__testCrosshairTime = event.time; });
                        return chart;
                    }
                };
            })();
            """)
        chart.setActive(true)
        let rendered = try await chart.wait(until: chart.deadline) {
            guard chart.logs.contains(where: { $0.hasPrefix("rendered ANNOTATED: 300 bars") }) else { return false }
            // v4.2.3 filters mouse events as touch emulation for the document's first 500 ms.
            return try await chart.webView.evaluateJavaScript("performance.now() >= 500") as? Bool == true
        }
        try #require(rendered)
        #expect(try await chart.annotationTooltip().hidden)

        func hoverBar(_ index: Int) async throws {
            let time = bundle.candles[index].time
            // These fixtures are in January. The source clock is EST, five hours west of UTC.
            let chartTime = bundle.isIntraday ? String(try #require(Int(time)) - 5 * 3600) : "'\(time)'"
            try await chart.moveCrosshair(to: chartTime)
        }

        try await hoverBar(Self.annotatedBarIndex)
        let tooltip = try await chart.annotationTooltip()
        #expect(!tooltip.hidden, "The crosshair must show annotations on the hovered \(frequency) bar")
        #expect(tooltip.texts == bundle.annotations.flatMap { [$0.title, $0.body] })
        #expect(!tooltip.hasMarkup, "HTML-like annotation text must remain literal text")

        _ = try await chart.webView.evaluateJavaScript("qbChart.setTheme('light');")
        try await hoverBar(Self.annotatedBarIndex)
        let themed = try await chart.annotationTooltip()
        #expect(!themed.hidden)
        #expect(themed.background != tooltip.background && themed.foreground != tooltip.foreground)

        try await hoverBar(Self.unannotatedBarIndex)
        #expect(try await chart.annotationTooltip().hidden)
        try await hoverBar(Self.annotatedBarIndex)
        _ = try await chart.webView.evaluateJavaScript("""
            document.querySelector('#main-chart').dispatchEvent(new MouseEvent('mouseleave'));
            """)
        #expect(try await chart.annotationTooltip().hidden)

        try await hoverBar(Self.annotatedBarIndex)
        chart.setActive(false)
        #expect(try await chart.annotationTooltip().hidden)
        chart.setActive(true)
        try await hoverBar(Self.annotatedBarIndex)
        chart.coordinator.pendingBundle = try fixture(symbol: "UNANNOTATED", frequency: frequency)
        chart.coordinator.flushPending()
        let replaced = try await chart.wait(until: chart.deadline) {
            chart.logs.contains { $0.hasPrefix("rendered UNANNOTATED: 300 bars") }
        }
        try #require(replaced)
        let cleared = try await chart.annotationTooltip()
        #expect(cleared.hidden && cleared.texts.isEmpty)
        try await hoverBar(Self.annotatedBarIndex)
        let lastHover = try await chart.annotationTooltip()
        #expect(lastHover.hidden)
        #expect(lastHover.errors.isEmpty)
        #expect(!chart.logs.contains { $0.hasPrefix("JS error:") })
        #expect(chart.webView.window == nil)
        print("Annotation tooltip [\(frequency)]: \(tooltip.texts.count / 2) annotations, plain text \(!tooltip.hasMarkup), JS errors \(lastHover.errors.count), windowless \(chart.webView.window == nil)")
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

    private func fixture(symbol: String, volumeBase: Double = 1_000, repeatingMean: Bool = false,
                         frequency: String = "1d", annotated: Bool = false) throws -> ChartBundle {
        let firstDay = Date(timeIntervalSince1970: 1_704_067_200)
        let intraday = frequency != "1d"
        let candles = (0..<300).map { index in
            let day = firstDay.addingTimeInterval(intraday ? 14.5 * 3600 + Double(index) * 300 : Double(index) * 86_400)
            let time = intraday ? String(Int(day.timeIntervalSince1970)) : String(day.ISO8601Format().prefix(10))
            let price = 50 + Double(index) / 10
            return OhlcvBar(time: time, open: price, high: price + 2,
                            low: price - 1, close: price + 1, volume: repeatingMean ? (index == 299 ? 1001 : 1000) : volumeBase + Double(index), dividend: 0)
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
        var annotations: [ChartAnnotation] = []
        if annotated {
            let time = candles[Self.annotatedBarIndex].time
            let alternateTime = intraday ? Date(timeIntervalSince1970: try #require(Double(time))).ISO8601Format() : time
            annotations = [
                ChartAnnotation(id: "first", runId: runID, symbol: symbol, time: time, author: "fixture",
                                severity: "info", title: "Risk review", body: "<b data-fixture-markup>Literal body</b>\nSecond line",
                                createdAt: firstDay.ISO8601Format()),
                ChartAnnotation(id: "second", runId: runID, symbol: symbol, time: alternateTime, author: "fixture",
                                severity: "warning", title: "Follow-up", body: "Volume > prior close & trend confirmed.",
                                createdAt: firstDay.ISO8601Format())
            ]
        }
        let data = try JSONEncoder().encode(FixtureBundle(frequency: frequency, symbol: symbol, run_id: runID,
                                                          candles: candles, trades: trades, annotations: annotations))
        return try JSONDecoder().decode(ChartBundle.self, from: data)
    }

    private struct FixtureBundle: Encodable {
        let source_id = "fixture-daily"
        let frequency: String
        let symbol: String
        let run_id: String
        let candles: [OhlcvBar]
        let trades: [TradeRecord]
        let annotations: [ChartAnnotation]
        let overlays: [SubSeries] = []
        let sub_series: [SubSeries] = []
    }
}

@MainActor
final class ChartHarness: NSObject, WKScriptMessageHandler {
    struct Legend: Decodable {
        let rows: Int
        let icons: Int
        let canvases: Int
        let errors: [String]
        let beforeReload: Bool
        let readouts: [String]
        let priceReadout: String
    }

    struct AnnotationTooltip: Decodable {
        let hidden: Bool
        let texts: [String]
        let hasMarkup: Bool
        let background: String
        let foreground: String
        let errors: [String]
    }

    let coordinator = TradingViewChartWebView.Coordinator()
    let container: TradingViewChartWebView.ChartContainer
    var webView: WKWebView { container.webView }
    private(set) var readyCount = 0
    private(set) var logs: [String] = []
    private let clock = ContinuousClock()
    var deadline: ContinuousClock.Instant { clock.now + .seconds(5) }
    private var readyWaiter: CheckedContinuation<Void, Never>?
    private var readyTimeout: Task<Void, Never>?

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

    func load(bundle: ChartBundle, active: Bool = true) async throws {
        let html = try #require(Bundle.module.url(forResource: "chart", withExtension: "html",
                                                  subdirectory: "Resources/ChartWeb"))
        coordinator.pendingBundle = bundle
        coordinator.pendingIndicators.overlays = [IndicatorInstance(kind: .sma)]
        setActive(active)
        try #require(webView.window == nil)
        let limit = clock.now + .seconds(20)
        try #require(webView.loadFileURL(html, allowingReadAccessTo: html.deletingLastPathComponent()) != nil)
        let ready = try await awaitReady(1, until: limit)
        try #require(ready, "Initial document must emit main-frame onChartReady")
    }

    func setActive(_ active: Bool) {
        container.setActive(active)
        coordinator.pendingIsActive = active
        coordinator.flushPending()
    }

    /// Suspends until each main-frame onChartReady has raised the count. The callback itself wakes
    /// the count check, so no timer poll sits between the message and the deadline.
    func awaitReady(_ count: Int, until deadline: ContinuousClock.Instant) async throws -> Bool {
        while readyCount != count {
            try Task.checkCancellation()
            if clock.now >= deadline { return false }
            await withTaskCancellationHandler {
                await withCheckedContinuation { continuation in
                    // One main-actor turn joins this recheck to the registration below,
                    // so a callback cannot land unobserved between them.
                    if readyCount == count || clock.now >= deadline { return continuation.resume() }
                    readyWaiter = continuation
                    // Cancellation that predates this waiter found nothing to wake.
                    if Task.isCancelled { return wakeReadyWaiter() }
                    let clock = self.clock
                    readyTimeout = Task { @MainActor in
                        do { try await clock.sleep(until: deadline) } catch { return }
                        self.wakeReadyWaiter()
                    }
                }
            } onCancel: {
                Task { @MainActor in self.wakeReadyWaiter() }
            }
            readyTimeout?.cancel()
            readyTimeout = nil
        }
        return true
    }

    /// Resumes the suspended count check once; the handler, the deadline and cancellation all pass here.
    private func wakeReadyWaiter() {
        guard let waiter = readyWaiter else { return }
        readyWaiter = nil
        waiter.resume()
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

    func moveCrosshair(to chartTime: String) async throws {
        let reachedBar = try await webView.evaluateJavaScript("""
            (() => {
                const x = window.__testChart.timeScale().timeToCoordinate(\(chartTime));
                const pane = document.querySelector('#main-chart .tv-lightweight-charts tr:first-child td:nth-child(2) canvas:last-child');
                if (!pane || x === null) throw new Error('Missing chart bar or plot canvas');
                const bounds = pane.getBoundingClientRect();
                const position = { clientX: bounds.left + x, clientY: bounds.top + bounds.height / 2 };
                pane.dispatchEvent(new MouseEvent('mouseenter', position));
                pane.dispatchEvent(new MouseEvent('mousemove', { ...position, bubbles: true }));
                const expected = window.__testChart.timeScale().coordinateToTime(x);
                const actual = window.__testCrosshairTime ?? null;
                return JSON.stringify({ expected, actual, time: \(chartTime), x, paneWidth: bounds.width });
            })();
            """)
        let details = try #require(reachedBar as? String)
        let values = try #require(JSONSerialization.jsonObject(with: Data(details.utf8)) as? [String: NSObject])
        try #require(values["expected"] == values["actual"] && !(values["actual"] is NSNull),
                     "The real chart crosshair must reach the requested bar: \(details)")
    }

    func annotationTooltip() async throws -> AnnotationTooltip {
        let result = try await webView.evaluateJavaScript("""
            (() => {
                const tooltip = document.querySelector('#annotation-tooltip');
                const style = getComputedStyle(tooltip);
                return JSON.stringify({
                    hidden: tooltip.hidden || !tooltip.getBoundingClientRect().width,
                    texts: [...tooltip.querySelectorAll('section > *')].map(node => node.textContent),
                    hasMarkup: !!tooltip.querySelector('[data-fixture-markup]'),
                    background: style.backgroundColor,
                    foreground: style.color,
                    errors: window.__errs
                });
            })();
            """)
        return try JSONDecoder().decode(AnnotationTooltip.self, from: Data(try #require(result as? String).utf8))
    }

    func userContentController(_ userContentController: WKUserContentController, didReceive message: WKScriptMessage) {
        guard message.frameInfo.isMainFrame, message.webView === webView else { return }
        coordinator.userContentController(userContentController, didReceive: message)
        if message.name == "onChartReady" {
            readyCount += 1
            wakeReadyWaiter()
        }
        if message.name == "onLog", let log = message.body as? String { logs.append(log) }
    }

    func close() {
        TradingViewChartWebView.dismantleNSView(container, coordinator: coordinator)
    }
}
