import AppKit
import SwiftUI
import Testing
@testable import QuantBenchApp

@MainActor
struct ChartRenderSmokeTests {
    private static let size = CGSize(width: 1180, height: 900)
    private static let accent = Color(red: 0.74, green: 0.15, blue: 0.68)

    @Test func factorChartsRasterize() async {
        await #expect(processExitsWith: .success) {
            // Keep a Charts trap in this child, and exit without invoking CrashReporter.
            signal(SIGTRAP) { _exit(128 + $0) }
            signal(SIGILL) { _exit(128 + $0) }
            for scenario in ICScenario.allCases {
                try await Self.renderFactors(scenario)
            }
        }
    }

    private static func renderFactors(_ scenario: ICScenario) async throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let (state, preferences) = try fixture(in: directory.url, host: scenario.rawValue)
        state.evalSourceId = "daily"
        state.selectedTab = .factors
        state.selectedFactorId = state.factors.first?.id
        let factorID = try #require(state.selectedFactorId)
        // factorEval is read-only. Populate it through the real engine response path.
        await state.evaluateSelectedFactor(factorId: factorID)
        let evaluation = try #require(state.factorEval?.horizon(5))
        try #require(state.displayedFactorEvaluation?.key == state.selectedFactorEvaluationKey)
        try #require(!state.isEvaluating && state.factorEvalError == nil)
        let values = evaluation.rankIcSeries.map(\.value)
        try #require(values.count == scenario.months)
        try #require(Set(evaluation.rankIcSeries.map { $0.date.prefix(7) }).count == scenario.months)
        try #require(evaluation.rankIcSeries.allSatisfy { QB.date($0.date) != nil && $0.value.isFinite })
        try #require(values.contains { $0 > 0 } == scenario.hasGain)
        try #require(values.contains { $0 < 0 } == scenario.hasLoss)
        if scenario == .empty { try #require(evaluation.rankIcSeries.isEmpty) }
        try #require(evaluation.quantileCurves.map(\.quantile) == Array(1...5))
        try #require(evaluation.quantileCurves.allSatisfy { curve in
            curve.points.count == 320 && curve.points.allSatisfy { QB.date($0.date) != nil && $0.value.isFinite }
        })

        var chartFrame: CGRect?
        let controller = host(PageHarness(tab: .factors).modifier(LayoutProbeObserver { _, frames in
            chartFrame = frames["factor-monthly-ic-chart"]
        }), state: state, preferences: preferences)
        let notifications = NotificationCenter.default
        let activationObserver = notifications.addObserver(forName: NSApplication.didBecomeActiveNotification,
                                                           object: nil, queue: .main) { _ in
            Issue.record("The offscreen chart renderer became active")
        }
        let windowFrame = CGRect(origin: CGPoint(x: -10_000, y: -10_000), size: size)
        let window = NSWindow(contentRect: windowFrame, styleMask: .borderless, backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        let keyObserver = notifications.addObserver(forName: NSWindow.didBecomeKeyNotification,
                                                    object: window, queue: .main) { _ in
            Issue.record("The offscreen chart window became key")
        }
        defer {
            window.contentViewController = nil
            window.close()
            notifications.removeObserver(keyObserver)
            notifications.removeObserver(activationObserver)
        }

        controller.sizingOptions = []
        window.contentViewController = controller
        window.setFrame(windowFrame, display: false)
        try #require(NSScreen.screens.allSatisfy { !$0.frame.intersects(window.frame) })
        let view = controller.view
        await layout(view)
        let scroll = try #require(descendants(of: view).compactMap { $0 as? NSScrollView }
            .first { $0.bounds.width > size.width / 2 })
        let document = try #require(scroll.documentView)
        let clip = scroll.contentView
        let bounds = view.bounds

        // SwiftUI reports the Canvas frame from the top left. AppKit conversion uses the view's orientation.
        func viewRect(for frame: CGRect) -> CGRect {
            CGRect(x: bounds.minX + frame.minX,
                   y: view.isFlipped ? bounds.minY + frame.minY : bounds.maxY - frame.maxY,
                   width: frame.width, height: frame.height)
        }

        let initialChart = viewRect(for: try #require(chartFrame))
        let chartInClip = clip.convert(initialChart, from: view)
        let origin = CGPoint(x: clip.bounds.minX,
                             y: clip.isFlipped ? chartInClip.maxY - clip.bounds.height : chartInClip.minY)
        clip.scroll(to: clip.constrainBoundsRect(CGRect(origin: origin, size: clip.bounds.size)).origin)
        scroll.reflectScrolledClipView(clip)

        var previousVisible: CGRect?
        var previousChart: CGRect?
        var visibleChart: CGRect?
        for _ in 0..<30 {
            try await Task.sleep(for: .milliseconds(10))
            view.layoutSubtreeIfNeeded()
            let visible = scroll.documentVisibleRect
            let frame = try #require(chartFrame)
            let chart = viewRect(for: frame)
            if visible == previousVisible, frame == previousChart, visible.contains(document.convert(chart, from: view)) {
                visibleChart = chart
                break
            }
            previousVisible = visible
            previousChart = frame
        }
        let chart = try #require(visibleChart, "Wait for two stable layouts with the entire Rank IC chart visible")
        try #require(bounds.contains(chart) && !chart.isEmpty)
        try #require(!window.isVisible && !window.isKeyWindow && !NSApp.isActive)
        let bitmap = try #require(view.bitmapImageRepForCachingDisplay(in: bounds))
        view.cacheDisplay(in: bounds, to: bitmap)
        try #require(!window.isVisible && !window.isKeyWindow && !NSApp.isActive)
        try #require(bitmap.pixelsWide > 0 && bitmap.pixelsHigh > 0 && bitmap.bitmapData != nil)
        let pixels = try RenderedPixels(bitmap)

        // The bitmap rows run from top to bottom. Round each edge once at the actual backing scale.
        let scaleX = CGFloat(pixels.width) / bounds.width
        let scaleY = CGFloat(pixels.height) / bounds.height
        let top = view.isFlipped ? chart.minY - bounds.minY : bounds.maxY - chart.maxY
        let left = chart.minX - bounds.minX
        let minX = (left * scaleX).rounded()
        let minY = (top * scaleY).rounded()
        let maxX = ((left + chart.width) * scaleX).rounded()
        let maxY = ((top + chart.height) * scaleY).rounded()
        let scan = CGRect(x: minX, y: minY, width: maxX - minX, height: maxY - minY)
        try #require(!scan.isEmpty && CGRect(x: 0, y: 0, width: pixels.width, height: pixels.height).contains(scan))
        try #require(abs(scan.width - chart.width * scaleX) <= 1)
        try #require(abs(scan.height - chart.height * scaleY) <= 1)
        let colors = FactorsView.quantileRGB(.light)
        for rgb in colors.suffix(scenario == .mixed ? 5 : 1) {
            let color = Color(.sRGB, red: Double(rgb >> 16) / 255, green: Double((rgb >> 8) & 255) / 255,
                              blue: Double(rgb & 255) / 255)
            try #require(pixels.columnsPainted(with: color) > 200, "Quantile lines must span the plot")
        }
        #expect(pixels.hasVerticalFill(QB.gain, in: scan) == scenario.hasGain, "Gain bars for \(scenario.rawValue)")
        #expect(pixels.hasVerticalFill(QB.loss, in: scan) == scenario.hasLoss, "Loss bars for \(scenario.rawValue)")
    }

    @Test func overviewChartsRasterize() async throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let (state, preferences) = try Self.fixture(in: directory.url)
        let (run, curve) = try ChartFixtures.run(index: 0, count: 320)
        try Self.select(run, curve: curve, in: state)
        let controller = Self.host(OverviewView(), state: state, preferences: preferences)
        await Self.layout(controller.view)
        let pixels = try Self.rasterize(controller.view)
        try #require(pixels.columnsPainted(with: Self.accent) > 400, "Strategy line must span the plot")
        try #require(pixels.columnsPainted(with: QB.loss) > 250, "Drawdown line must span the plot")
    }

    @Test func overviewRefreshesWhenEquityValuesChangeWithoutChangingDates() async throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let (state, preferences) = try Self.fixture(in: directory.url)
        let (run, curve) = try ChartFixtures.run(index: 0, count: 320)
        try Self.select(run, curve: curve, in: state)
        let controller = Self.host(OverviewView(), state: state, preferences: preferences)
        await Self.layout(controller.view)
        let before = try Self.rasterize(controller.view)
        try #require(before.columnsPainted(with: Self.accent) > 400)
        try #require(!before.hasRisesAndFalls(in: Self.accent))

        let (_, replacement) = try ChartFixtures.run(index: 0, count: 320, preview: true)
        try #require(replacement.map(\.date) == curve.map(\.date))
        state.equityCurves[run.runId] = replacement
        await Self.layout(controller.view)
        let after = try Self.rasterize(controller.view)
        #expect(after.columnsPainted(with: Self.accent) > 400)
        #expect(after.hasRisesAndFalls(in: Self.accent))
    }

    @Test(arguments: [false, true]) func sandboxPreviewRasterizes(_ forceProbe: Bool) async throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let (state, preferences) = try Self.fixture(in: directory.url)
        let (run, curve) = try ChartFixtures.run(index: 0, count: 320)
        try Self.select(run, curve: curve, in: state)
        let preview = try ChartFixtures.preview()
        try #require(preview.equityCurve.count == 300)
        try #require(preview.equityCurve.allSatisfy { QB.date($0.date) != nil && $0.equity.isFinite })
        try #require(preview.equityCurve.last?.equity != curve.last?.equity)

        var actions: [() -> Void] = []
        var probes: [String: LayoutProbe] = [:]
        var frames: [String: CGRect] = [:]
        let controller = Self.host(OverviewView().buttonStyle(HeadlessButtonStyle { actions.append($0) })
            .modifier(LayoutProbeObserver { probes = $0; frames = $1 }), state: state, preferences: preferences)
        await Self.layout(controller.view)
        // The sandbox toggle is the only button using the inherited style before opening the panel.
        try #require(actions.count == 1)
        actions[0]()
        await Self.layout(controller.view)
        let base = try Self.rasterize(controller.view)
        try #require(!base.hasRisesAndFalls(in: Self.accent), "The base strategy curve is linear")
        let sliders = Self.descendants(of: controller.view).compactMap { $0 as? NSSlider }
        // The weight slider has 41 ticks from -1 to 1, represented by AppKit as 0...1.
        let key = try #require(probes.keys.first { $0.hasPrefix("sandbox-weight-") })
        let probe = try #require(probes[key])
        let frame = try #require(frames[key])
        let range = try #require(probe.range)
        let step = try #require(probe.step)
        let binding = try #require(probe.value)
        try #require(frame.width > 0 && frame.height > 0)
        try #require(range == -1.0...1.0 && step == 0.05)
        try #require(Int(((range.upperBound - range.lowerBound) / step).rounded()) + 1 == 41)
        try #require(binding.wrappedValue == 0.5)
        if !forceProbe, let slider = sliders.first(where: { $0.numberOfTickMarks == 41 }) {
            print("CONTROL PATH sandbox-weight AppKit")
            try #require(slider.doubleValue == 0.75)
            let action = try #require(slider.action)
            let target = try #require(slider.target)
            slider.doubleValue = 0.625
            try #require(slider.sendAction(action, to: target))
        } else if !forceProbe, let element = accessibilityNode(key, in: controller.view) {
            print("CONTROL PATH sandbox-weight AX")
            try #require(!element.accessibilityFrame().isEmpty)
            element.setAccessibilityValue(0.25)
        } else {
            print("CONTROL PATH sandbox-weight anchor")
            #expect(forceProbe || ProcessInfo.processInfo.operatingSystemVersion.majorVersion >= 27)
            binding.wrappedValue = 0.25
        }
        await Self.layout(controller.view)
        let clock = ContinuousClock()
        let deadline = clock.now + .seconds(5)
        while state.inFlightTasks.backtests == 0 {
            try #require(clock.now < deadline, "The production sandbox must start a backtest preview")
            try await Task.sleep(for: .milliseconds(10))
        }
        while state.inFlightTasks.backtests > 0 {
            try #require(clock.now < deadline, "The sandbox preview must finish")
            try await Task.sleep(for: .milliseconds(10))
        }
        await Self.layout(controller.view)
        let pixels = try Self.rasterize(controller.view)
        try #require(pixels.columnsPainted(with: Self.accent) > 400, "Preview line must span the plot")
        let risesAndFalls = pixels.hasRisesAndFalls(in: Self.accent)
        try #require(risesAndFalls, "The preview curve's oscillations must appear in the production plot")
    }

    @Test func comparisonChartsRasterize() async throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let (state, preferences) = try Self.fixture(in: directory.url)
        let lengths = [301, 347, 393]
        for (index, length) in lengths.enumerated() {
            let (run, curve) = try ChartFixtures.run(index: index, count: length)
            state.runs.append(run)
            state.equityCurves[run.runId] = curve
            state.compareRunIds.append(run.runId)
        }
        try #require(state.compareRunIds.count == 3)
        try #require(state.compareRunIds.compactMap { state.equityCurves[$0]?.count } == lengths)
        let starts = state.runs.compactMap { $0.window?.outOfSample.first }
        let commonStart = try #require(starts.max())
        for id in state.compareRunIds {
            let curve = try #require(state.equityCurves[id])
            try #require(curve.filter { $0.date >= commonStart && QB.date($0.date) != nil && $0.equity > 0 }.count > 200)
        }
        let controller = Self.host(RunCompareView(), state: state, preferences: preferences)
        await Self.layout(controller.view)
        let pixels = try Self.rasterize(controller.view)
        for index in lengths.indices {
            try #require(pixels.columnsPainted(with: ComparePalette.color(index)) > 400,
                         "Run \(index + 1) line must span the plot")
        }
    }

    @Test func sourcesHaveNoChartsImport() throws {
        let sources = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
            .deletingLastPathComponent().deletingLastPathComponent().appendingPathComponent("Sources")
        let enumerator = try #require(FileManager.default.enumerator(at: sources, includingPropertiesForKeys: nil))
        let files = enumerator.compactMap { $0 as? URL }.filter { $0.pathExtension == "swift" }
        try #require(!files.isEmpty)
        let chartImport = try Regex(#"\bimport\s+(?:(?:typealias|struct|class|enum|protocol|let|var|func)\s+)?Charts\b"#)
        let violations = try files.sorted(by: { $0.path < $1.path }).flatMap { file in
            let source = try String(contentsOf: file, encoding: .utf8)
            return source.matches(of: chartImport).map { match in
                let line = 1 + source[..<match.range.lowerBound].count(where: \.isNewline)
                return "\(file.lastPathComponent):\(line)"
            }
        }
        #expect(violations.isEmpty, "Charts imports in app/Sources: \(violations.joined(separator: ", "))")
    }

    private static func fixture(in directory: URL, host: String = "overview")
        throws -> (AppState, InMemoryTestPreferences) {
        let preferences = InMemoryTestPreferences()
        let configuration = URLSessionConfiguration.ephemeral
        configuration.protocolClasses = [ChartFixtureProtocol.self]
        let state = AppState(
            preferences: preferences,
            recentStore: RecentWorkspacesStore(fileURL: directory.appendingPathComponent("recent.json")),
            engineManager: EngineProcessManager(binaryURL: directory.appendingPathComponent("unused-qb"),
                                                logURL: directory.appendingPathComponent("engine.log"),
                                                symlinkURL: directory.appendingPathComponent("bin/qb")),
            client: EngineClient(configuration: configuration),
            defaultWorkspaceURL: directory, environment: [:], detectMCPStatuses: { [] }
        )
        state.client.connect(to: try #require(URL(string: "https://\(host).chart-smoke.invalid")))
        state.factors = [
            FactorSpec(id: "smoke-factor", name: "Smoke factor", version: "1", category: "momentum",
                       source: FactorSource(type: "dsl", expression: "rank(returns(close, 20))"),
                       tags: [], description: "Chart fixture", createdBy: "test")
        ]
        state.sources = [try decodeWire(SourceInfo.self, from: """
        {"id":"daily","name":"Daily","market":"US","frequency":"1d","timezone":"UTC",
         "currency":"USD","adjustment":"raw","path":"fixture","adapter":"csv","fields":["close"],"memberships":[]}
        """)]
        let universe = UniverseInfo(id: "fixture", name: "Fixture", market: "US", kind: "all",
                                    source: "daily", membership: nil, symbols: [])
        state.workspace = WorkspaceInfo(name: "Chart smoke", rootDir: directory.path, baseCurrency: "USD",
                                        defaultUniverse: universe.id, registryPath: "fixture",
                                        sources: state.sources, universes: [universe], markets: [])
        return (state, preferences)
    }

    private static func select(_ run: BacktestRunSummary, curve: [EquityPoint], in state: AppState) throws {
        try #require(curve.count == 320)
        try #require(curve.allSatisfy { QB.date($0.date) != nil && $0.equity > 0 && $0.benchmarkEquity > 0 })
        try #require(curve.contains { $0.drawdown < 0 && $0.equity != $0.benchmarkEquity })
        let window = try #require(run.window)
        try #require(window.outOfSample == run.snoopingGuard.oosWindow)
        try #require(window.outOfSample.count == 2)
        try #require(curve.contains { $0.date == window.outOfSample.first })
        try #require(curve.last?.date == window.outOfSample.last)
        state.runs = [run]
        state.selectedRunId = run.runId
        state.equityCurves[run.runId] = curve
        try #require(state.selectedRun?.runId == run.runId)
    }

    private static func host<V: View>(_ view: V, state: AppState, preferences: InMemoryTestPreferences)
        -> NSHostingController<some View> {
        NSHostingController(rootView: view
            .environmentObject(state)
            .defaultAppStorage(preferences)
            .accentColor(accent)
            .environment(\.colorScheme, .light)
            .background(Color.white))
    }

    private static func layout(_ view: NSView) async {
        view.setFrameSize(size)
        view.layoutSubtreeIfNeeded()
        await Task.yield()
        view.layoutSubtreeIfNeeded()
    }

    private static func rasterize(_ view: NSView) throws -> RenderedPixels {
        try #require(view.window == nil)
        let bounds = view.bounds
        let bitmap = try #require(view.bitmapImageRepForCachingDisplay(in: bounds))
        view.cacheDisplay(in: bounds, to: bitmap)
        try #require(view.window == nil)
        try #require(bitmap.pixelsWide > 0 && bitmap.pixelsHigh > 0 && bitmap.bitmapData != nil)
        return try RenderedPixels(bitmap)
    }

    private static func descendants(of view: NSView) -> [NSView] {
        view.subviews.flatMap { [$0] + descendants(of: $0) }
    }
}

private struct HeadlessButtonStyle: PrimitiveButtonStyle {
    let register: (@escaping () -> Void) -> Void

    func makeBody(configuration: Configuration) -> some View {
        Button(configuration)
            .buttonStyle(.automatic)
            .onAppear { register { configuration.trigger() } }
    }
}

/// Test the rendered marks by color and extent, above what a legend swatch or label can produce.
private struct RenderedPixels {
    let width: Int
    let height: Int
    let rgba: [UInt8]

    init(_ bitmap: NSBitmapImageRep) throws {
        let width = bitmap.pixelsWide
        let height = bitmap.pixelsHigh
        let image = try #require(bitmap.cgImage)
        var bytes = [UInt8](repeating: 0, count: width * height * 4)
        try bytes.withUnsafeMutableBytes { buffer in
            let context = try #require(CGContext(data: buffer.baseAddress, width: width, height: height,
                                                 bitsPerComponent: 8, bytesPerRow: width * 4,
                                                 space: CGColorSpace(name: CGColorSpace.sRGB)!,
                                                 bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue))
            context.draw(image, in: CGRect(x: 0, y: 0, width: width, height: height))
        }
        self.width = width
        self.height = height
        rgba = bytes
    }

    private func matches(_ index: Int, _ rgb: (Int, Int, Int)) -> Bool {
        abs(Int(rgba[index]) - rgb.0) <= 16 && abs(Int(rgba[index + 1]) - rgb.1) <= 16
            && abs(Int(rgba[index + 2]) - rgb.2) <= 16
    }

    private func rgb(_ color: Color) -> (Int, Int, Int) {
        let resolved = NSColor(color).usingColorSpace(.sRGB)!
        return (Int(resolved.redComponent * 255), Int(resolved.greenComponent * 255), Int(resolved.blueComponent * 255))
    }

    func columnsPainted(with color: Color) -> Int {
        let target = rgb(color)
        return (0..<width).count { x in
            (0..<height).contains { y in matches((y * width + x) * 4, target) }
        }
    }

    func hasVerticalFill(_ color: Color, in rect: CGRect) -> Bool {
        let target = rgb(color)
        let minimum = 7 * height / 900
        for x in Int(rect.minX)..<Int(rect.maxX) {
            var streak = 0
            for y in Int(rect.minY)..<Int(rect.maxY) {
                streak = matches((y * width + x) * 4, target) ? streak + 1 : 0
                if streak >= minimum { return true }
            }
        }
        return false
    }

    func hasRisesAndFalls(in color: Color) -> Bool {
        let target = rgb(color)
        // Sample the curve well inside the plot, away from labels and legend swatches.
        let centers = (3...17).compactMap { bucket -> Int? in
            let x = bucket * width / 20
            let rows = (0..<height).filter { matches(($0 * width + x) * 4, target) }
            return rows.isEmpty ? nil : rows[rows.count / 2]
        }
        let changes = zip(centers.dropFirst(), centers).map(-)
        return changes.filter { $0 > 5 }.count >= 3 && changes.filter { $0 < -5 }.count >= 3
    }
}

private enum ICScenario: String, CaseIterable {
    case mixed, positive, negative, single, empty

    var months: Int {
        switch self {
        case .mixed, .positive, .negative: 60
        case .single: 1
        case .empty: 0
        }
    }

    var hasGain: Bool { self == .mixed || self == .positive || self == .single }
    var hasLoss: Bool { self == .mixed || self == .negative }
}

private enum ChartFixtures {
    static func evaluation(_ scenario: ICScenario) -> FactorHorizonBatch {
        let points = (0..<scenario.months).map { index in
            let date = String(format: "%04d-%02d-15", 2020 + index / 12, index % 12 + 1)
            let negative = scenario == .negative || (scenario == .mixed && !index.isMultiple(of: 2))
            return DateValuePoint(date: date, value: (negative ? -1 : 1) * (0.10 + Double(index % 7) * 0.025))
        }
        let curves = (1...5).map { quantile in
            QuantileCurve(quantile: quantile, label: "Q\(quantile)", points: (0..<320).map { index in
                DateValuePoint(date: day(index), value: 1 + Double(quantile * index) / 1000)
            })
        }
        let horizons = FactorHorizonBatch.days.map { days in
            FactorHorizon(days: days, isPrimary: days == 5, ic: 0, rankIc: 0, icir: 0, rankIcir: 0,
                          icTStatNW: nil, rankIcTStatNW: nil, nwLag: 0, icPoints: points.count,
                          icPositiveRatio: 0.5, icSeries: points, rankIcSeries: points,
                          curveMethod: days == 1 ? "daily" : "staggered", quantileCurves: curves,
                          quantileAnnual: [0.01, 0.02, 0.03, 0.04, 0.05], longShortAnnual: 0.04,
                          turnover: 0.1, warmupBars: days - 1, warnings: [], error: nil)
        }
        return FactorHorizonBatch(factorId: "smoke-factor", universeId: "fixture", sourceId: "daily",
                                  timeframe: "1d", window: [], quantiles: 5, primaryHorizon: 5,
                                  trial: .init(counted: true, primaryEvalId: "smoke-eval"),
                                  horizons: horizons, warnings: [])
    }

    static func run(index: Int, count: Int, preview: Bool = false) throws -> (BacktestRunSummary, [EquityPoint]) {
        let curve = (0..<count).map { i in
            let equity = preview ? 1 + Double(i) * 0.004 + sin(Double(i) / 13) * 0.22
                : 1 + Double(i) * (0.0015 + Double(index) * 0.0008)
            return EquityPoint(date: day(i), equity: equity, drawdown: -Double(i % 51) / 400,
                               benchmarkEquity: 1 + Double(i) * 0.001, benchmarkDrawdown: -0.02,
                               dailyReturn: 0.001, grossExposure: 1, cash: nil, marginUsed: nil, netExposure: nil)
        }
        let oos = [day(61 + index), day(count - 1)]
        let spec = try decodeWire(StrategySpecSummary.self, from: """
        {"id":"smoke","name":"Smoke run","signals":[{"factor_id":"smoke-factor","weight":0.5}],
         "portfolio":{"direction":"long_only","weighting":"equal","rebalance":"daily"}}
        """)
        let metrics = PerformanceMetrics(totalReturn: 0.5, cagr: 0.2, annualVol: 0.1, sharpe: 2, sortino: 3,
                                         maxDd: -0.1, calmar: 2, turnoverAnnual: 0.1, winRate: 0.6, tradeCount: 20)
        let run = BacktestRunSummary(
            runId: "smoke-\(index)", strategyId: spec.id, strategyName: "Smoke run \(index + 1)",
            universeId: "fixture", sourceId: "daily", timeframe: "1d",
            window: RunWindow(inSample: [day(0), day(60 + index)], outOfSample: oos), benchmark: "SPY",
            execution: nil, parentRunId: nil, sweepId: nil, purpose: nil, hypothesisId: nil,
            changeNote: "", createdAt: "2024-05-01", createdBy: "test", verdict: "unreviewed", verdictReason: "",
            snoopingGuard: SnoopingGuard(oosWindow: oos, oosAccessCount: 0, isTrulyUnseen: true, complianceWarnings: []),
            metrics: RunMetricsBundle(full: metrics, inSample: metrics, outOfSample: metrics,
                                      benchmarkFull: metrics, benchmarkOos: metrics),
            costSensitivity: [], yearlyReturns: [], spec: spec, origin: nil
        )
        return (run, curve)
    }

    static func preview() throws -> BacktestPreview {
        let (summary, points) = try run(index: 0, count: 300, preview: true)
        return BacktestPreview(summary: summary, equityCurve: points)
    }

    private static func day(_ offset: Int) -> String {
        let start = Date(timeIntervalSince1970: 1_704_067_200) // 2024-01-01 UTC
        return start.addingTimeInterval(Double(offset) * 86_400)
            .formatted(.iso8601.year().month().day().dateSeparator(.dash))
    }
}

private final class ChartFixtureProtocol: URLProtocol {
    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func stopLoading() {}

    override func startLoading() {
        guard let url = request.url else { return }
        do {
            let data: Data
            switch url.lastPathComponent {
            case "evaluate_horizons":
                let scenario = try #require(ICScenario(rawValue: url.host?.components(separatedBy: ".").first ?? ""))
                data = try JSONEncoder().encode(ChartFixtures.evaluation(scenario))
            case "preview":
                guard request.httpMethod == "POST", request.value(forHTTPHeaderField: "X-QB-Preview-Gen") != nil else {
                    throw URLError(.badServerResponse)
                }
                data = try JSONEncoder().encode(ChartFixtures.preview())
            default:
                data = Data("[]".utf8)
            }
            let response = try #require(HTTPURLResponse(url: url, statusCode: 200, httpVersion: nil,
                                                        headerFields: ["Content-Type": "application/json"]))
            client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
            client?.urlProtocol(self, didLoad: data)
            client?.urlProtocolDidFinishLoading(self)
        } catch {
            client?.urlProtocol(self, didFailWithError: error)
        }
    }
}
