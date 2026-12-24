import AppKit
import SwiftUI
import Testing
import os
@testable import QuantBenchApp

@MainActor
@Suite(.serialized)
struct StrategyDepthTests {
    @Test func analyticsDecodesNullableEngineFields() throws {
        let analytics = try decodeWire(RunAnalytics.self, from: Self.wire)
        #expect(analytics.runId == "layout-run")
        #expect(analytics.segment == "full")
        #expect(analytics.rollingBars == 126)
        #expect(analytics.barsPerYear == 252)
        #expect(analytics.annualization == "market_default")
        #expect(analytics.rfAnnual == 0.02)
        let month = try #require(analytics.monthlyReturns.first)
        #expect(month.strategyReturn == nil && month.benchmarkReturn == nil && month.excess == nil)
        #expect(month.bars == 1 && month.partial)
        #expect(analytics.rolling.sharpe == [nil, 0.78])
        #expect(analytics.rolling.excessReturn == [nil, 0.03])
        #expect(analytics.rolling.trackingError == [nil, nil])
        #expect(analytics.rolling.informationRatio == [nil, nil])
        #expect(analytics.relative.trackingError == nil)
        #expect(analytics.relative.informationRatio == nil)
        #expect(analytics.relative.activeReturnAnnual == nil)
        #expect(analytics.underwater.maxDurationBars == nil)
        #expect(analytics.underwater.maxDurationStart == nil && analytics.underwater.maxDurationEnd == nil)
        #expect(analytics.underwater.recovered == nil && analytics.underwater.currentDurationBars == nil)
        #expect(analytics.underwater.periods.isEmpty && analytics.hasInsufficientBars)

        let available = try decodeWire(RunAnalytics.self, from: Self.wire
            .replacingOccurrences(of: #""tracking_error":null,"information_ratio":null,"active_return_annual":null"#,
                                  with: #""tracking_error":0.0682,"information_ratio":0.64,"active_return_annual":0.041"#)
            .replacingOccurrences(of: #""max_duration_bars":null,"max_duration_start":null,"max_duration_end":null,"recovered":null,"current_duration_bars":null,"periods":[]"#,
                                  with: #""max_duration_bars":4,"max_duration_start":"2025-01-01","max_duration_end":"2025-01-05","recovered":false,"current_duration_bars":4,"periods":[{"start":"2025-01-01","trough":"2025-01-03","end":"2025-01-05","depth":-0.12,"duration_bars":4}]"#))
        #expect(available.relative.trackingError == 0.0682)
        #expect(available.relative.informationRatio == 0.64 && available.relative.activeReturnAnnual == 0.041)
        #expect(available.underwater.maxDurationBars == 4 && available.underwater.currentDurationBars == 4)
        #expect(available.underwater.maxDurationStart == "2025-01-01")
        #expect(available.underwater.maxDurationEnd == "2025-01-05" && available.underwater.recovered == false)
        let period = try #require(available.underwater.periods.first)
        #expect(period.start == "2025-01-01" && period.trough == "2025-01-03")
        #expect(period.depth == -0.12 && period.end == "2025-01-05" && period.durationBars == 4)
    }

    @Test func fullYearCompoundsToSummaryWithTwelveMonthColumns() throws {
        // NAVs include the previous December close used as the year's opening anchor by E7.
        let closes: [Double] = [102.0, 104.2, 103.3, 111.1, 107.9, 121.5, 118.3,
                                 125.0, 126.3, 132.9, 126.4, 137.3, 140.8]
        try #require(closes.dropLast().allSatisfy { $0 > 0 })
        let months = monthlyReturns(from: closes)
        let summary = try decodeWire([YearlyReturnRow].self, from: """
        [{"year":2025,"strategy_return":0.3803921568627451,"benchmark_return":0.15,"excess_return":0.2303921568627451,"max_dd":-0.05}]
        """)
        let model = MonthlyReturnsTableModel(months: months.reversed())
        let row = try #require(model.rows.first)
        #expect(row.year == summary[0].year)
        #expect(row.months.count == 12)
        #expect(row.months.map(\.value) == months.map(\.strategyReturn))
        let annual = try #require(row.annual.value)
        #expect(abs(annual - summary[0].strategyReturn) <= 1e-9)
        #expect(model.maximum == abs(annual))

        let incomplete = try #require(MonthlyReturnsTableModel(months: [month(12, -0.10, partial: true)]).rows.first)
        #expect(incomplete.months[0].value == nil && !incomplete.months[0].partial)
        #expect(incomplete.months[11].value == -0.10 && incomplete.months[11].partial)
        let incompleteAnnual = try #require(incomplete.annual.value)
        #expect(abs(incompleteAnnual + 0.10) <= 1e-9)
    }

    @Test func bankruptcyYearCompoundsTheLossThroughNegativeNAV() throws {
        let closes = [1.0, 1.25] + Array(repeating: -0.5, count: 11)
        let model = MonthlyReturnsTableModel(months: monthlyReturns(from: closes))
        let annual = try #require(model.rows.first?.annual.value)
        #expect(annual == -1.5)
    }

    @Test func completeYearAtNegativeNAVCompoundsFlat() throws {
        let closes = Array(repeating: -0.5, count: 13)
        let model = MonthlyReturnsTableModel(months: monthlyReturns(from: closes))
        #expect(model.rows.first?.annual.value == 0)
    }

    @Test func completeYearAtZeroNAVCompoundsFlat() throws {
        let closes = Array(repeating: 0.0, count: 13)
        let model = MonthlyReturnsTableModel(months: monthlyReturns(from: closes))
        #expect(model.rows.first?.annual.value == 0)
    }

    @Test(arguments: PriceColorMode.allCases)
    func heatScaleClampsAndFollowsPriceColorMode(_ mode: PriceColorMode) {
        let gain = MonthlyReturnsTableModel.Cell(value: 0.04)
        let loss = MonthlyReturnsTableModel.Cell(value: -0.08)
        #expect(gain.color(mode: mode, maximum: 0.08) == mode.gainColor.opacity(0.425))
        #expect(loss.color(mode: mode, maximum: 0.08) == mode.lossColor.opacity(0.85))
        #expect(gain.color(mode: mode, maximum: 0.01) == mode.gainColor.opacity(0.85))
        #expect(MonthlyReturnsTableModel.Cell.opacity(value: -0.09, maximum: 0.08) == 0.85)
        #expect(MonthlyReturnsTableModel.Cell.opacity(value: 0, maximum: 0) == 0)
        let expectedGain = mode == .greenUp ? PriceColorMode.green : PriceColorMode.red
        let expectedLoss = mode == .greenUp ? PriceColorMode.red : PriceColorMode.green
        #expect(gain.color(mode: mode, maximum: 0.04) == expectedGain.opacity(0.85))
        #expect(loss.color(mode: mode, maximum: 0.08) == expectedLoss.opacity(0.85))
    }

    @Test func winRateCountsMonthsWithBarsAndStrictlyPositiveReturns() {
        let months = [month(1, 0.1, partial: true), month(2, 0), month(3, -0.1), month(4, nil),
                      month(5, 0.4, bars: 0)]
        #expect(RunAnalytics.monthlyWinRate(months) == 0.25)
        #expect(RunAnalytics.monthlyWinRate([month(5, 0.4, bars: 0)]) == nil)
        #expect(RunAnalytics.monthlyWinRate([]) == nil)
    }

    @Test func missingNetExposureProducesOnlyGrossArea() throws {
        let chart = StrategyExposurePanel.chart(points: [point(1, 0.8, nil), point(2, 0.9, nil)], barTimeStyle: .date)
        let area = try #require(chart.area)
        #expect(area.points.map(\.y) == [0.8, 0.9])
        #expect(area.color == Color(nsColor: .systemBlue).opacity(0.18))
        #expect(chart.lines.isEmpty)
        #expect(chart.bars.isEmpty)
    }

    @Test func netExposureUsesActualValuesAndKeepsMissingBarAsGap() throws {
        let chart = StrategyExposurePanel.chart(
            points: [point(1, 0.8, -0.4), point(2, 0.9, nil), point(3, 0.7, 0)], barTimeStyle: .date
        )
        #expect(chart.lines.count == 1)
        let net = try #require(chart.lines.first)
        #expect(net.color == Color(nsColor: .systemCyan))
        #expect(net.points.count == 3)
        #expect(net.points.first?.y == -0.4 && net.points.last?.y == 0)
        #expect(net.points.dropFirst().first?.y.isNaN == true)
    }

    @Test func sandboxPreviewSendsNoAnalyticsRequest() async throws {
        StrategyAnalyticsFixtureProtocol.requests.withLock { $0.removeAll() }
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let session = URLSessionConfiguration.ephemeral
        session.protocolClasses = [StrategyAnalyticsFixtureProtocol.self]
        let endpoint = try #require(URL(string: "http://strategy-depth.invalid"))
        let client = EngineClient(configuration: session)
        client.connect(to: endpoint)
        let (state, preferences) = try LayoutOverflowTests().fixture(tab: .strategies, in: directory.url, client: client)
        let run = try #require(state.selectedRun)
        let scenario = PreviewScenario()
        let controller = NSHostingController(rootView: PreviewHost(run: run, scenario: scenario)
            .environmentObject(state).defaultAppStorage(preferences))
        let window = offscreenWindow(controller, width: 900)
        defer { close(window) }

        // The same mounted run qualifies as saved once preview ends, providing a positive control.
        try await Task.sleep(for: .milliseconds(120))
        #expect(StrategyAnalyticsFixtureProtocol.requests.withLock { $0.isEmpty })
        scenario.isPreview = false
        for _ in 0..<80 {
            window.contentView?.layoutSubtreeIfNeeded()
            if StrategyAnalyticsFixtureProtocol.requests.withLock({ !$0.isEmpty }) { break }
            try await Task.sleep(for: .milliseconds(15))
        }
        let requests = StrategyAnalyticsFixtureProtocol.requests.withLock { $0 }
        #expect(requests.count == 1)
        let request = try #require(requests.first)
        #expect(request.httpMethod == "GET")
        #expect(request.url?.path == "/api/v1/runs/\(run.runId)/analytics")
        #expect(request.url?.query == "segment=full")
        await client.cancelInFlightRequests()
    }

    @Test(arguments: [CGFloat(560), 780, 1120])
    func depthCardsFitDetailGridAtThreeWidths(width: CGFloat) throws {
        let analytics = try Self.layoutAnalytics()
        let exposure = StrategyExposurePanel(points: [point(1, 0.8, -0.1), point(2, 0.9, 0.25)], barTimeStyle: .date)
        let cards = StrategyAnalyticsPanels(analytics: analytics, barTimeStyle: .date, priceColorMode: .greenUp)
        let view = Grid(horizontalSpacing: 14, verticalSpacing: 14) {
            GridRow { Color.clear.frame(height: 1); Color.clear.frame(height: 1) }
            VStack(spacing: 14) { exposure; cards }
        }
        .environment(\.locale, Locale(identifier: "en"))
        let controller = NSHostingController(rootView: view)
        let window = offscreenWindow(controller, width: width)
        defer { close(window) }
        let grid = controller.sizeThatFits(in: CGSize(width: width, height: 740))
        let table = NSHostingController(rootView: MonthlyReturnsTable(
            model: MonthlyReturnsTableModel(months: analytics.monthlyReturns), priceColorMode: .redUp
        )).sizeThatFits(in: CGSize(width: width - 32, height: 300))
        print("F4 width \(width): grid \(grid.width), table \(table.width), table allowance \(width - 32)")
        #expect(grid.width > 0 && grid.width <= width + 0.5)
        #expect(table.width > 0 && table.width <= width - 32 + 0.5)
    }

    static func layoutAnalytics() throws -> RunAnalytics {
        let months = (1...12).map { month in
            let value = month == 1 ? 1.234 : Double(month % 7 - 3) / 29
            return """
            {"year":2025,"month":\(month),"return":\(value),"bars":16,"partial":\(month == 12)}
            """
        }.joined(separator: ",")
        return try decodeWire(RunAnalytics.self, from: wire
            .replacingOccurrences(of: #"[{"year":2025,"month":1,"return":null,"benchmark_return":null,"excess":null,"bars":1,"partial":true}]"#,
                                  with: "[\(months)]")
            .replacingOccurrences(of: #""max_duration_bars":null"#, with: #""max_duration_bars":142"#)
            .replacingOccurrences(of: #""warnings":["insufficient_bars","no_benchmark"]"#, with: #""warnings":[]"#))
    }

    private func offscreenWindow(_ controller: NSViewController, width: CGFloat) -> NSWindow {
        let frame = CGRect(x: -10_000, y: -10_000, width: width, height: 740)
        let window = NSWindow(contentRect: frame, styleMask: .borderless, backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentViewController = controller
        window.setFrame(frame, display: false)
        window.contentView?.layoutSubtreeIfNeeded()
        #expect(!NSScreen.screens.contains { $0.frame.intersects(window.frame) })
        #expect(!window.isVisible && !window.isKeyWindow && !NSApplication.shared.isActive)
        return window
    }

    private func close(_ window: NSWindow) {
        #expect(!window.isVisible && !window.isKeyWindow && !NSApplication.shared.isActive)
        window.contentViewController = nil
        window.close()
    }

    private func month(_ month: Int, _ value: Double?, bars: Int = 20, partial: Bool = false) -> RunAnalytics.MonthlyReturn {
        .init(year: 2025, month: month, strategyReturn: value, benchmarkReturn: nil, excess: nil, bars: bars, partial: partial)
    }

    private func monthlyReturns(from closes: [Double]) -> [RunAnalytics.MonthlyReturn] {
        zip(closes, closes.dropFirst()).enumerated().map { index, pair in
            month(index + 1, pair.0 > 0 ? pair.1 / pair.0 - 1 : 0)
        }
    }

    private func point(_ day: Int, _ gross: Double, _ net: Double?) -> EquityPoint {
        .init(date: "2025-01-0\(day)", equity: 1, drawdown: 0, benchmarkEquity: 1, benchmarkDrawdown: 0,
              dailyReturn: 0, grossExposure: gross, cash: nil, marginUsed: nil, netExposure: net)
    }

    nonisolated static let wire = """
    {"run_id":"layout-run","segment":"full","bars_per_year":252,"annualization":"market_default","rf_annual":0.02,"rolling_bars":126,
     "monthly_returns":[{"year":2025,"month":1,"return":null,"benchmark_return":null,"excess":null,"bars":1,"partial":true}],
     "rolling":{"dates":["2025-01-02","2025-01-03"],"sharpe":[null,0.78],"excess_return":[null,0.03],"tracking_error":[null,null],"information_ratio":[null,null]},
     "relative":{"tracking_error":null,"information_ratio":null,"active_return_annual":null},
     "underwater":{"max_duration_bars":null,"max_duration_start":null,"max_duration_end":null,"recovered":null,"current_duration_bars":null,"periods":[]},
     "warnings":["insufficient_bars","no_benchmark"]}
    """
}

@MainActor
private final class PreviewScenario: ObservableObject {
    @Published var isPreview = true
}

private struct PreviewHost: View {
    let run: BacktestRunSummary
    @ObservedObject var scenario: PreviewScenario

    var body: some View {
        StrategyDepthSection(run: run, isPreview: scenario.isPreview, priceColorMode: .greenUp)
    }
}

private final class StrategyAnalyticsFixtureProtocol: URLProtocol {
    static let requests = OSAllocatedUnfairLock(initialState: [URLRequest]())

    override class func canInit(with request: URLRequest) -> Bool {
        request.url?.host == "strategy-depth.invalid"
    }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }

    override func startLoading() {
        let request = self.request
        Self.requests.withLock { $0.append(request) }
        guard let url = request.url,
              let response = HTTPURLResponse(url: url, statusCode: 200, httpVersion: nil, headerFields: nil) else {
            client?.urlProtocol(self, didFailWithError: URLError(.badURL))
            return
        }
        client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
        client?.urlProtocol(self, didLoad: Data(StrategyDepthTests.wire.utf8))
        client?.urlProtocolDidFinishLoading(self)
    }

    override func stopLoading() {}
}
