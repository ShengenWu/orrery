import AppKit
import SwiftUI
import Synchronization
import Testing
@testable import QuantBenchApp

@MainActor
@Suite(.serialized)
struct HorizonTests {
    @Test func decodesNullableShortSamplesAndErroredHorizons() throws {
        let batch = try JSONDecoder().decode(FactorHorizonBatch.self, from: HorizonFixture.response)
        #expect(batch.horizons.map(\.days) == [1, 5, 10, 20])
        #expect(batch.horizons.filter(\.isPrimary).map(\.days) == [5])
        #expect(batch.primaryHorizon == 5)
        #expect(!batch.trial.counted)
        #expect(batch.trial.primaryEvalId == "momentum-5")
        let shortPrimary = try JSONDecoder().decode(FactorHorizonBatch.self, from: HorizonFixture.response(primary: 10))
        #expect(shortPrimary.primaryHorizon == 10)
        #expect(shortPrimary.horizons.filter(\.isPrimary).map(\.days) == [10])
        #expect(!shortPrimary.trial.counted)
        #expect(shortPrimary.trial.primaryEvalId == nil)
        let short = try #require(batch.horizon(10))
        #expect(short.error == nil)
        #expect(short.warnings == ["few_cohorts"])
        #expect(short.ic == nil && short.rankIc == nil && short.icir == nil && short.rankIcir == nil)
        #expect(short.icPositiveRatio == nil && short.rankIcTStatNW == nil)
        #expect(short.quantileCurves.count == 5 && short.turnover == 0.07)
        let failed = try #require(batch.horizon(20))
        #expect(failed.error == "no complete cohorts")
        #expect(failed.turnover == nil && failed.longShortAnnual == nil)
        #expect(failed.quantileCurves.isEmpty && failed.quantileAnnual.isEmpty)
    }

    @Test func usesSelectedHorizonForMetricsAndFormatsOnlyTheSpearmanTStat() throws {
        let batch = try JSONDecoder().decode(FactorHorizonBatch.self, from: HorizonFixture.response)
        let primary = FactorsView.EvaluationMetrics(horizon: batch.horizon(5), isLoading: false)
        let primaryValues = try #require(primary.values)
        #expect(primaryValues.rankIc == "+0.048")
        #expect(primaryValues.rankIcir == "0.49")
        #expect(primaryValues.icPositiveRatio == "62%")
        #expect(primaryValues.longShortAnnual == "+11.8%")
        #expect(primaryValues.turnover == "16.4%")
        #expect(primaryValues.days == String(localized: "\(5) 日"))
        #expect(primary.rankIcBadge == "t=2.31")

        let daily = FactorsView.EvaluationMetrics(horizon: batch.horizon(1), isLoading: false)
        let dailyValues = try #require(daily.values)
        #expect(dailyValues.rankIc == "-0.024")
        #expect(dailyValues.rankIcir == "-0.21")
        #expect(dailyValues.icPositiveRatio == "38%")
        #expect(dailyValues.longShortAnnual == "-2.0%")
        #expect(dailyValues.turnover == "48.2%")
        #expect(dailyValues.days == String(localized: "\(1) 日"))
        #expect(daily.rankIcBadge == nil)

        let short = FactorsView.EvaluationMetrics(horizon: batch.horizon(10), isLoading: false)
        let shortValues = try #require(short.values)
        #expect(shortValues.rankIc == "—")
        #expect(shortValues.rankIcir == "—")
        #expect(shortValues.icPositiveRatio == "—")
        #expect(shortValues.turnover == "7.0%")
        #expect(short.rankIcBadge == nil)
    }

    @Test func averagesMonthlySpearmanWithOppositePearsonSigns() throws {
        let batch = try JSONDecoder().decode(FactorHorizonBatch.self, from: HorizonFixture.response)
        let five = try #require(batch.horizon(5))
        #expect(five.ic == -0.2 && five.rankIc == 0.048)
        #expect(five.icir == -1.9 && five.rankIcir == 0.49)
        #expect(five.icTStatNW == -9.4)
        #expect(FactorsView.monthlyRankIc(five, palette: .greenUp).map(\.point.y) == [0.25, -0.125])
        let one = try #require(batch.horizon(1))
        #expect(FactorsView.monthlyRankIc(one, palette: .greenUp).map(\.point.y) == [-0.25, 0.125])
        #expect(FactorsView.monthlyRankIc(try #require(batch.horizon(10)), palette: .greenUp).isEmpty)
    }

    @Test func switchingActualButtonsAddsZeroRequests() async throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        HorizonFixtureProtocol.requests.withLock { $0.removeAll() }
        let (state, preferences) = try HorizonFixture.state(in: directory.url, online: true)
        let factor = try #require(state.selectedFactorId)
        await state.evaluateSelectedFactor(factorId: factor)
        let host = OffscreenFactors(state: state, preferences: preferences, size: CGSize(width: 1092, height: 1260))
        defer { host.close() }
        try await host.settle()
        // Let the app's existing debounced UI-context request finish before measuring the switch.
        try await Task.sleep(for: .milliseconds(300))
        let before = HorizonFixtureProtocol.requests.withLock { $0 }
        let evaluations = before.filter { $0.path.hasSuffix("/evaluate_horizons") }
        #expect(evaluations.count == 1)
        #expect(before.allSatisfy { !$0.path.hasSuffix("/evaluate") })
        let request = try #require(evaluations.first)
        #expect(request.path == "/api/v1/factors/\(factor)/evaluate_horizons")
        #expect(request.method == "POST")
        #expect(request.horizons == [1, 5, 10, 20])
        #expect(request.primary == state.selectedFactorEvaluationKey?.forwardDays)
        #expect(request.quantiles == 5)
        #expect(request.universe == "fixture")
        #expect(request.source == "daily")

        let chartFrame = try #require(host.frames["factor-quantile-chart"])
        let stripFrame = try #require(host.frames["factor-horizon-strip"])
        #expect(chartFrame.width == 1092 - ContentView.sidebarIdealWidth - 2 * FactorsView.detailHorizontalPadding - 32)
        #expect(stripFrame.minX == chartFrame.minX && stripFrame.maxX == chartFrame.maxX)
        #expect(stripFrame.minY > chartFrame.maxY)
        #expect(host.root.bounds.contains(stripFrame))
        for days in FactorHorizonBatch.days {
            let cell = try #require(host.frames["factor-horizon-\(days)"])
            #expect(stripFrame.contains(cell))
            #expect(!cell.intersects(chartFrame))
        }
        let initialCurve = try #require(host.probes["factor-quantile-chart"]?.titles.first)
        let originalAnnual = try #require(host.probes["factor-annualized-chart"]?.titles.first)
        let originalMonthly = try #require(host.probes["factor-monthly-ic-chart"]?.titles.first)
        #expect(originalMonthly.contains("0.25"))
        #expect(host.probes["factor-horizon-5"]?.selected == "5")
        #expect(host.probes["factor-rank-ic-t-stat"]?.titles == ["t=2.31"])
        #expect(host.probes["factor-horizon-20"]?.value == nil)

        // Invoke the same closure as the actual button without posting a system input event.
        let one = try #require(host.probes["factor-horizon-1"]?.value)
        one.wrappedValue = 1
        try await host.settle()
        #expect(host.probes["factor-horizon-1"]?.selected == "1")
        #expect(host.probes["factor-rank-ic-t-stat"] == nil)
        #expect(try #require(host.probes["factor-quantile-chart"]?.titles.first) != initialCurve)
        #expect(try #require(host.probes["factor-annualized-chart"]?.titles.first) != originalAnnual)
        let monthly = try #require(host.probes["factor-monthly-ic-chart"]?.titles.first)
        #expect(monthly.contains("-0.25") && monthly != originalMonthly)
        let ten = try #require(host.probes["factor-horizon-10"]?.value)
        ten.wrappedValue = 10
        try await host.settle()
        #expect(host.probes["factor-horizon-10"]?.selected == "10")
        #expect(state.factorEval?.primaryHorizon == 5)
        #expect(HorizonFixtureProtocol.requests.withLock { $0.count } - before.count == 0,
                "Switching horizons must add zero network requests")
    }

    @Test func quantileHoverStillDrawsAboveTheStrip() async throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let (state, preferences) = try HorizonFixture.state(in: directory.url, online: true)
        await state.evaluateSelectedFactor(factorId: try #require(state.selectedFactorId))
        let pointer = NativeChart.Pointer()
        let host = OffscreenFactors(state: state, preferences: preferences, size: CGSize(width: 1092, height: 1140),
                                    page: PageHarness(tab: .factors, quantilePointer: pointer))
        defer { host.close() }
        try await host.settle()
        let chart = try #require(host.frames["factor-quantile-chart"])
        let strip = try #require(host.frames["factor-horizon-strip"])
        let baseline = try host.raster(chart)
        let unhoveredStrip = try host.raster(strip)
        pointer.update(.active(CGPoint(x: chart.width / 2, y: chart.height / 2)))
        try await host.settle()
        #expect(try host.raster(chart) != baseline)
        #expect(try host.raster(strip) == unhoveredStrip)
        pointer.update(.ended)
        try await host.settle()
        #expect(try host.raster(chart) == baseline)
    }

    @Test func archiveWidthKeepsBothMenusInTheirViewport() async throws {
        if Bundle.main.localizedString(forKey: "全部", value: nil, table: nil) != "All" {
            try runWithEnglishCatalog()
            return
        }
        let frames = try await scopeFrames(width: 1180, sidebar: 360)
        #expect(frames.menus.maxX <= frames.viewport.maxX)
        #expect(frames.window.minY >= frames.viewport.maxY)
        let standardSidebar = try await scopeFrames(width: 1180, sidebar: 280)
        #expect(standardSidebar.menus.maxX <= standardSidebar.viewport.maxX)
        let wide = try await scopeFrames(width: 1320, sidebar: 360)
        #expect(wide.menus.maxX <= wide.viewport.maxX)
        #expect(wide.window.minY < wide.viewport.maxY)
    }

    private func runWithEnglishCatalog() throws {
        let flag = "ORRERY_ENGLISH_SCOPE_TEST"
        let environment = ProcessInfo.processInfo.environment
        try #require(environment[flag] == nil, "The isolated test bundle did not load its English catalog")
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let fileManager = FileManager.default
        let contents = directory.url.appendingPathComponent("Offscreen.app/Contents")
        let resources = contents.appendingPathComponent("Resources")
        let executable = contents.appendingPathComponent("MacOS/ScopeTest")
        try fileManager.createDirectory(at: resources, withIntermediateDirectories: true)
        try fileManager.createDirectory(at: executable.deletingLastPathComponent(), withIntermediateDirectories: true)
        _ = try CompiledCatalog(in: resources)
        // Only this language is present in the test app, independent of host preferences.
        for language in ["zh-Hans", "zh-Hant"] {
            try fileManager.removeItem(at: resources.appendingPathComponent("\(language).lproj"))
        }
        let plist = try PropertyListSerialization.data(fromPropertyList: [
            "CFBundleIdentifier": "org.orrery.offscreen-scope-test",
            "CFBundleExecutable": executable.lastPathComponent,
            "CFBundlePackageType": "APPL",
            "CFBundleDevelopmentRegion": "en",
            "LSBackgroundOnly": true,
        ], format: .xml, options: 0)
        try plist.write(to: contents.appendingPathComponent("Info.plist"))
        let original = try #require(Bundle.main.executableURL)
        let invocation = ProcessInfo.processInfo.arguments
        let bundleFlag = try #require(invocation.firstIndex(of: "--test-bundle-path"))
        try #require(invocation.indices.contains(bundleFlag + 1))
        let testBundle = invocation[bundleFlag + 1]
        try fileManager.copyItem(at: original, to: executable)
        let child = Process()
        child.executableURL = executable
        child.arguments = ["--test-bundle-path", testBundle, "--filter", "archiveWidthKeepsBothMenusInTheirViewport",
                           testBundle, "--testing-library", "swift-testing"]
        child.environment = environment.merging([flag: "1"]) { _, childValue in childValue }
        let output = Pipe()
        child.standardOutput = output
        child.standardError = output
        try child.run()
        let log = String(decoding: output.fileHandleForReading.readDataToEndOfFile(), as: UTF8.self)
        child.waitUntilExit()
        #expect(child.terminationStatus == 0 && log.contains("Test run with 1 test"), Comment(rawValue: log))
    }

    func scopeFrames(width: CGFloat, sidebar: CGFloat) async throws -> (menus: CGRect, viewport: CGRect, window: CGRect) {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let (state, preferences) = try HorizonFixture.state(in: directory.url, online: false)
        let host = OffscreenFactors(state: state, preferences: preferences, size: CGSize(width: width, height: 740),
                                    page: PageHarness(tab: .factors, sidebarWidth: sidebar))
        defer { host.close() }
        try await host.settle()
        return try (#require(host.frames["factor-scope-menu-content"]),
                    #require(host.frames["factor-scope-menu-viewport"]),
                    #require(host.frames["factor-scope-window"]))
    }
}

@MainActor
private final class OffscreenFactors {
    let controller: NSHostingController<AnyView>
    let window: NSWindow
    let frame: CGRect
    let framesBox: Frames
    let observers: [NSObjectProtocol]
    var root: NSView { controller.view }
    var frames: [String: CGRect] { framesBox.frames }
    var probes: [String: LayoutProbe] { framesBox.probes }

    final class Frames {
        var frames: [String: CGRect] = [:]
        var probes: [String: LayoutProbe] = [:]
    }

    private struct ProbeSnapshot: Equatable {
        let frames: [String: CGRect]
        let titles: [String: [String]]
        let selection: [String: String]
    }

    init(state: AppState, preferences: InMemoryTestPreferences, size: CGSize, page: PageHarness? = nil) {
        let box = Frames()
        framesBox = box
        controller = NSHostingController(rootView: AnyView(
            (page ?? PageHarness(tab: .factors)).environmentObject(state).defaultAppStorage(preferences)
                .environment(\.locale, Locale(identifier: "en"))
                .frame(width: size.width, height: size.height)
                .overlayPreferenceValue(LayoutProbeKey.self) { probes in
                    GeometryReader { _ in
                        Color.clear.onGeometryChange(for: ProbeSnapshot.self) { geometry in
                            ProbeSnapshot(frames: probes.mapValues { geometry[$0.anchor] },
                                          titles: probes.mapValues(\.titles),
                                          selection: probes.compactMapValues(\.selected))
                        } action: { snapshot in
                            box.frames = snapshot.frames
                            box.probes = probes
                        }
                    }
                    .allowsHitTesting(false)
                }
        ))
        frame = CGRect(origin: CGPoint(x: -10_000, y: -10_000), size: size)
        window = NSWindow(contentRect: frame, styleMask: .borderless, backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        let notifications = NotificationCenter.default
        observers = [
            notifications.addObserver(forName: NSApplication.didBecomeActiveNotification, object: nil, queue: .main) { _ in
                Issue.record("Offscreen harness activated the application")
            },
            notifications.addObserver(forName: NSWindow.didBecomeKeyNotification, object: window, queue: .main) { _ in
                Issue.record("Offscreen test window became key")
            },
        ]
        controller.sizingOptions = []
        window.contentViewController = controller
        window.setFrame(frame, display: false)
    }

    func settle() async throws {
        for _ in 0..<8 {
            root.layoutSubtreeIfNeeded()
            try await Task.sleep(for: .milliseconds(15))
        }
        checkHidden()
    }

    func close() {
        checkHidden()
        window.contentViewController = nil
        window.close()
        observers.forEach(NotificationCenter.default.removeObserver)
    }

    func raster(_ frame: CGRect) throws -> Data {
        let rect = CGRect(x: frame.minX, y: root.isFlipped ? frame.minY : root.bounds.height - frame.maxY,
                          width: frame.width, height: frame.height)
        let bitmap = try #require(root.bitmapImageRepForCachingDisplay(in: rect))
        root.cacheDisplay(in: rect, to: bitmap)
        return try #require(bitmap.representation(using: .png, properties: [:]))
    }

    private func checkHidden() {
        #expect(NSScreen.screens.allSatisfy { !$0.frame.intersects(window.frame) })
        #expect(!window.isVisible && !window.isKeyWindow)
        #expect(NSApp?.isActive != true)
    }
}

enum HorizonFixture {
    @MainActor
    static func state(in directory: URL, online: Bool) throws -> (AppState, InMemoryTestPreferences) {
        let configuration = URLSessionConfiguration.ephemeral
        configuration.protocolClasses = [HorizonFixtureProtocol.self]
        let client = EngineClient(configuration: configuration)
        if online { client.connect(to: URL(string: "https://horizons.fixture.invalid")!) }
        let (state, preferences) = try LayoutOverflowTests().fixture(tab: .factors, in: directory, client: client)
        let source = try decodeWire(SourceInfo.self, from: """
        {"id":"daily","name":"Daily","market":"US","frequency":"1d","timezone":"America/New_York",
         "currency":"USD","adjustment":"raw","path":"fixtures/prices","adapter":"csv","fields":["close"],"memberships":[]}
        """)
        let universe = UniverseInfo(id: "fixture", name: "US Liquid Equities", market: "US", kind: "all",
                                    source: source.id, membership: nil, symbols: [])
        state.workspace = WorkspaceInfo(name: "Horizons fixture", rootDir: directory.path, baseCurrency: "USD",
                                        defaultUniverse: universe.id, registryPath: "fixtures/registry",
                                        sources: [source], universes: [universe], markets: [])
        state.sources = [source]
        state.evalSourceId = source.id
        state.factors = [FactorSpec(id: "momentum", name: "20D Vol-Adjusted Momentum", version: "1", category: "momentum",
                                    source: FactorSource(type: "dsl", expression: "rank(returns(close, 20))"),
                                    tags: [], description: "", createdBy: "test", requires: ["close"])]
        state.selectedFactorId = "momentum"
        return (state, preferences)
    }

    static let response = response(primary: 5)

    static func response(primary: Int) -> Data {
        let evalId = primary == 5 ? "\"momentum-5\"" : "null"
        return Data("""
        {"factor_id":"momentum","universe_id":"fixture","source_id":"daily","timeframe":"1d",
         "window":["2020-01-01","2025-12-31"],"quantiles":5,"primary_horizon":\(primary),
         "trial":{"counted":false,"primary_eval_id":\(evalId)},"warnings":[],"horizons":[
         \(row(1, isPrimary: false, ic: "0.2", rankIc: "-0.024", icir: "1.9", rankIcir: "-0.21", ratio: "0.38",
               tStat: "null", turnover: "0.482", annual: "-0.02", sign: -1)),
         \(row(5, isPrimary: primary == 5, ic: "-0.2", rankIc: "0.048", icir: "-1.9", rankIcir: "0.49", ratio: "0.62",
               tStat: "2.314", turnover: "0.164", annual: "0.118", sign: 1)),
         \(row(10, isPrimary: primary == 10, ic: "null", rankIc: "null", icir: "null", rankIcir: "null", ratio: "null",
               tStat: "null", turnover: "0.07", annual: "0.05", sign: nil)),
         {"horizon":20,"is_primary":false,"curve_method":"staggered","nw_lag":0,"ic_points":0,
          "ic_series":[],"rank_ic_series":[],"quantile_curves":[],"quantile_annual":[],"warmup_bars":19,
          "warnings":[],"error":"no complete cohorts"}]}
        """.utf8)
    }

    private static func row(_ days: Int, isPrimary: Bool, ic: String, rankIc: String, icir: String, rankIcir: String, ratio: String,
                            tStat: String, turnover: String, annual: String, sign: Double?) -> String {
        let rank = sign.map { """
            [{"date":"2024-01-02","value":\($0 * 0.375)},
             {"date":"2024-01-03","value":\($0 * 0.125)},
             {"date":"2024-02-15","value":\(-$0 * 0.125)}]
            """ } ?? "[]"
        let pearson = sign.map { """
            [{"date":"2024-01-02","value":\(-$0 * 0.9)},
             {"date":"2024-01-03","value":\(-$0 * 0.7)},
             {"date":"2024-02-15","value":\($0 * 0.6)}]
            """ } ?? "[]"
        let curves = (1...5).map { index in
            """
            {"quantile":\(index),"label":"Q\(index)","points":[
             {"date":"2024-01-02","value":1},
             {"date":"2024-02-15","value":\(1 + Double(days * index) / 100)}]}
            """
        }.joined(separator: ",")
        return """
        {"horizon":\(days),"is_primary":\(isPrimary),"ic":\(ic),"rank_ic":\(rankIc),"icir":\(icir),
         "rank_icir":\(rankIcir),"ic_t_stat_nw":\(sign.map { String(-$0 * 9.4) } ?? "null"),
         "rank_ic_t_stat_nw":\(tStat),"nw_lag":0,"ic_points":\(sign == nil ? 0 : 3),
         "ic_positive_ratio":\(ratio),"ic_series":\(pearson),"rank_ic_series":\(rank),
         "curve_method":"\(days == 1 ? "daily" : "staggered")","quantile_curves":[\(curves)],
         "quantile_annual":[\(days == 1 ? "0.12,0.10,0.08,0.06,0.04" : "0.01,0.02,0.03,0.04,0.05")],
         "long_short_annual":\(annual),"turnover":\(turnover),"warmup_bars":\(days - 1),
         "warnings":\(sign == nil ? "[\"few_cohorts\"]" : "[]"),"error":null}
        """
    }
}

private final class HorizonFixtureProtocol: URLProtocol {
    struct Request: Sendable {
        let path: String
        let method: String?
        let horizons: [Int]?
        let primary: Int?
        let quantiles: Int?
        let universe: String?
        let source: String?
    }

    static let requests = Mutex<[Request]>([])

    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func stopLoading() {}

    override func startLoading() {
        guard let url = request.url else { return }
        var data = request.httpBody ?? Data()
        if data.isEmpty, let stream = request.httpBodyStream {
            stream.open()
            defer { stream.close() }
            var bytes = [UInt8](repeating: 0, count: 1024)
            while true {
                let count = stream.read(&bytes, maxLength: bytes.count)
                guard count > 0 else { break }
                data.append(contentsOf: bytes.prefix(count))
            }
        }
        let fields = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any]
        Self.requests.withLock {
            $0.append(Request(path: url.path, method: request.httpMethod, horizons: fields?["horizons"] as? [Int],
                              primary: fields?["primary_horizon"] as? Int, quantiles: fields?["quantiles"] as? Int,
                              universe: fields?["universe_id"] as? String, source: fields?["source_id"] as? String))
        }
        let response = HTTPURLResponse(url: url, statusCode: 200, httpVersion: nil,
                                       headerFields: ["Content-Type": "application/json"])!
        client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
        client?.urlProtocol(self, didLoad: url.lastPathComponent == "evaluate_horizons" ? HorizonFixture.response : data)
        client?.urlProtocolDidFinishLoading(self)
    }
}
