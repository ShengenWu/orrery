import AppKit
import CryptoKit
import SwiftUI
import Synchronization
import Testing
import Vision
@testable import QuantBenchApp

@MainActor
@Suite(.serialized)
struct ClassicFactorLibraryTests {
    @Test func browsingAndSwitchingUseOnlyCatalogReads() async throws {
        let fixture = try await Fixture()
        defer { fixture.close() }
        let library = fixture.library
        let entries = library.entries(for: fixture.scope)
        #expect(Set(entries.map(\.library)) == Set(ClassicFactor.Library.allCases))
        let factor = try #require(entries.first)
        library.select(factor.id)
        #expect(library.selected(in: fixture.scope)?.formula == factor.formula)
        #expect(factor.explanation.text(in: Locale(identifier: "zh-TW")) == factor.explanation.zhHant)
        #expect(factor.explanation.text(in: Locale(identifier: "zh-CN")) == factor.explanation.zh)
        #expect(factor.explanation.text(in: Locale(identifier: "en-US")) == factor.explanation.en)

        let unsupported = try #require(entries.first { !$0.isSupported })
        library.select(unsupported.id)
        #expect(library.selected(in: fixture.scope)?.reason == "The source does not provide market cap.")
        await library.evaluate(unsupported, key: fixture.key(unsupported), appState: fixture.state)
        await library.adopt(unsupported, appState: fixture.state)
        fixture.state.factorPageSection = .mine
        library.abandonPendingEvaluation()
        await library.evaluate(factor, key: fixture.key(factor), appState: fixture.state)
        fixture.state.factorPageSection = .classic
        await library.load(fixture.scope, client: fixture.state.client)
        #expect(ClassicFixtureProtocol.requests.map(\.method) == ["GET"])
        #expect(ClassicFixtureProtocol.requests.first?.source == "daily")
    }

    @Test func trialAndAdoptionKeepTheServerIdentityAndExpressionHistory() async throws {
        let fixture = try await Fixture()
        defer { fixture.close() }
        let factor = try #require(fixture.library.entries(for: fixture.scope).first)
        let library = fixture.library
        library.select(factor.id)
        #expect(fixture.state.factors.allSatisfy { $0.id != factor.id })
        await library.evaluate(factor, key: fixture.key(factor), appState: fixture.state)
        let trial = try #require(library.result(for: fixture.key(factor)))
        #expect(trial.factorId == factor.id)
        #expect(trial.trial.counted)
        let requests = ClassicFixtureProtocol.requests.filter { $0.method == "POST" }
        #expect(requests.count == 1)
        #expect(requests.first?.path == "/api/v1/factors/\(factor.id)/evaluate_horizons")
        #expect(requests.first?.source == "daily")
        #expect(requests.first?.universe == "universe")
        #expect(requests.first?.horizons == [1, 5, 10, 20])
        let before = try await fixture.history(for: factor.id)
        #expect(before.count == 1)
        #expect(before.first?.evalId == trial.trial.primaryEvalId)

        await library.adopt(factor, appState: fixture.state)
        await library.adopt(factor, appState: fixture.state)
        #expect(ClassicFixtureProtocol.requests.filter { $0.method == "POST" }.count == 2)
        #expect(ClassicFixtureProtocol.requests.contains {
            $0.path == "/api/v1/classic-factors/alpha101/6/adopt" && $0.body == "{}"
        })
        let adopted = try #require(fixture.state.factors.first { $0.id == factor.id })
        let expression = try #require(adopted.source.expression)
        #expect(expression == factor.expression)
        #expect(before.first?.exprHash == ClassicFixtureProtocol.hash(expression))
        #expect(try await fixture.history(for: adopted.id) == before)
        #expect(library.result(for: fixture.key(factor)) == trial)

        fixture.state.factorPageSection = .mine
        library.abandonPendingEvaluation()
        await fixture.state.evaluateSelectedFactor(factorId: adopted.id)
        #expect(fixture.state.factorEval?.trial.primaryEvalId == trial.trial.primaryEvalId)
        #expect(fixture.state.factorEval?.trial.counted == false)
        #expect(try await fixture.history(for: adopted.id) == before)
    }

    @Test func resultsSurviveSelectionChangesAndClearWithTheWorkspace() async throws {
        let fixture = try await Fixture()
        defer { fixture.close() }
        let library = fixture.library
        let supported = library.entries(for: fixture.scope).filter(\.isSupported)
        let first = try #require(supported.first)
        library.select(first.id)
        await library.evaluate(first, key: fixture.key(first), appState: fixture.state)
        library.select(supported[1].id)
        #expect(library.result(for: fixture.key(first)) != nil)
        #expect(library.result(for: fixture.key(supported[1])) == nil)
        library.invalidateResults()
        #expect(library.result(for: fixture.key(first)) == nil)
    }

    @Test func unsupportedReasonsFollowTheAppLanguage() throws {
        func reason(_ text: String) throws -> String {
            let entry = try JSONSerialization.data(withJSONObject: [
                "library": "alpha101", "id": "1", "name": "1", "formula_original": "x", "expression": NSNull(),
                "fields": [], "explanation": ["zh": "", "zh_hant": "", "en": ""], "citation": "",
                "status": "unsupported", "reason": text
            ])
            return try JSONDecoder().decode(ClassicFactor.self, from: entry).unsupportedReason(bundle: .main)
        }
        #expect(try reason("source 'daily' does not provide the required daily fields: vwap, cap").hasSuffix("vwap, cap"))
        #expect(try !reason("Unbound source mapping: MKT").contains("Unbound"))
        #expect(try !reason("Pointwise verification failed through rank").contains("Pointwise"))
        let combined = "Required operator behavior: ts_wma; Unbound source mapping: MKT"
        #expect(try reason(combined) == combined)
    }

    @Test(arguments: [false, true])
    func lateTrialCannotReplaceTheCurrentSelection(switchSection: Bool) async throws {
        let fixture = try await Fixture()
        defer { fixture.close() }
        let library = fixture.library
        let supported = library.entries(for: fixture.scope).filter(\.isSupported)
        let first = try #require(supported.first)
        let second = supported[1]
        let held = AsyncStream<() -> Void>.makeStream()
        ClassicFixtureProtocol.state.withLock { $0.holdTrial = held.continuation }
        defer { held.continuation.finish() }
        library.select(first.id)
        let early = Task { await library.evaluate(first, key: fixture.key(first), appState: fixture.state) }
        var iterator = held.stream.makeAsyncIterator()
        let respond = try #require(await iterator.next())
        await library.evaluate(first, key: fixture.key(first), appState: fixture.state)
        #expect(ClassicFixtureProtocol.requests.filter { $0.method == "POST" }.count == 1)

        if switchSection {
            fixture.state.factorPageSection = .mine
            library.abandonPendingEvaluation()
            fixture.state.factorPageSection = .classic
        } else {
            library.select(second.id)
            await library.evaluate(second, key: fixture.key(second), appState: fixture.state)
        }
        respond()
        await early.value
        #expect(library.result(for: fixture.key(first)) == nil)
        #expect(library.result(for: fixture.key(second))?.factorId == (switchSection ? nil : second.id))
        #expect(fixture.state.selectedFactorId == "mine")
    }

    @Test func factorPageRendersOffscreen() async throws {
        let fixture = try await Fixture()
        defer { fixture.close() }
        let compiled = try checking("Compile factor screenshot catalog") {
            try CompiledCatalog(in: fixture.directory.url)
        }
        let output = ProcessInfo.processInfo.environment["ORRERY_CLASSIC_SCREENSHOTS"].map {
            URL(fileURLWithPath: $0, isDirectory: true)
        }
        let entries = fixture.library.entries(for: fixture.scope)
        let supported = try #require(entries.first)
        let unsupported = try #require(entries.first { !$0.isSupported })

        for language in ["zh-Hans", "zh-Hant", "en"] {
            let bundle = try checking("Load factor screenshot bundle \(language)") {
                try compiled.bundle(for: language)
            }
            for key in ["我的", "经典库", "搜索", "暂不支持", "收入我的因子", "重新评估"] {
                #expect(bundle.localizedString(forKey: key, value: "__missing__", table: nil) != "__missing__")
            }
            for scheme in [ColorScheme.light, .dark] {
                let style = scheme == .light ? "light" : "dark"
                var renderedStates: Set<Data> = []
                for mode in ["mine", "trial", "unsupported"] {
                    fixture.state.factorPageSection = mode == "mine" ? .mine : .classic
                    fixture.state.isConnected = mode != "mine"
                    if mode == "mine" {
                        fixture.state.selectedFactorId = "mine"
                        await fixture.state.warmSelectedFactorIfNeeded()
                    } else {
                        let entry = mode == "trial" ? supported : unsupported
                        fixture.library.select(entry.id)
                    }

                    let context = "\(language) \(style) \(mode)"
                    let shot: (image: CGImage, png: Data)
                    do {
                        shot = try await screenshot(fixture: fixture, language: language, scheme: scheme, bundle: bundle,
                                                    expectsChart: mode != "unsupported")
                    } catch {
                        throw ScreenshotFailure(stage: "\(context) bitmap capture", cause: error)
                    }
                    if let output, language != "zh-Hant" {
                        let file = output.appending(component: "factor-\(language)-\(style)-\(mode).png")
                        try checking("Write \(file.lastPathComponent)") { try shot.png.write(to: file, options: .atomic) }
                    }
                    #expect(renderedStates.insert(shot.png).inserted, "Distinct bitmap for \(context)")
                    // Match the export screenshot test. Vision runs as part of local PNG evidence capture.
                    guard output != nil, language == "en", scheme == .light else { continue }
                    let strings = try checking("\(context) Vision text recognition") {
                        try recognizedText(in: shot.image)
                    }
                    if mode == "mine" {
                        #expect(strings.contains("Search") && strings.contains("Synthetic momentum"))
                    } else {
                        #expect(strings.contains("Alpha101") && strings.contains("Alpha158") && strings.contains("Alpha191"))
                        #expect(strings.contains("Unsupported") && strings.contains("Add to My Factors"))
                        #expect(mode == "trial" || strings.contains("market cap"))
                        if mode == "trial" {
                            #expect(strings.contains("Rank IC") && strings.contains("Equity by group"))
                        }
                    }
                }
            }
        }
    }

    private struct ScreenshotFailure: Error, CustomStringConvertible {
        let stage: String
        let cause: Error

        var description: String {
            let error = cause as NSError
            return "\(stage) failed: \(String(reflecting: cause)) (\(error.domain) \(error.code))"
        }
    }

    private func checking<T>(_ stage: String, _ body: () throws -> T) throws -> T {
        do {
            return try body()
        } catch {
            throw ScreenshotFailure(stage: stage, cause: error)
        }
    }

    private func screenshot(fixture: Fixture, language: String, scheme: ColorScheme,
                            bundle: Bundle, expectsChart: Bool) async throws -> (image: CGImage, png: Data) {
        let size = CGSize(width: 1280, height: 1080)
        let appearance = NSAppearance(named: scheme == .dark ? .darkAqua : .aqua)
        var frames: [String: CGRect] = [:]
        let controller = NSHostingController(rootView:
            PageHarness(tab: .factors, sidebarWidth: 285, library: fixture.library)
                .environmentObject(fixture.state)
                .defaultAppStorage(fixture.preferences)
                .environment(\.locale, Locale(identifier: language))
                .environment(\.colorScheme, scheme)
                .environment(\.factorPageBundle, bundle)
                .frame(width: size.width, height: size.height)
                .background(Color(nsColor: .windowBackgroundColor))
                .modifier(LayoutProbeObserver { _, measured in frames = measured })
        )
        let frame = CGRect(origin: CGPoint(x: -10_000, y: -10_000), size: size)
        let window = NSWindow(contentRect: frame, styleMask: .borderless, backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.appearance = appearance
        controller.view.appearance = appearance
        controller.sizingOptions = []
        let keyWindow = NSApp.keyWindow
        let notifications = NotificationCenter.default
        let activation = notifications.addObserver(forName: NSApplication.didBecomeActiveNotification,
                                                    object: nil, queue: .main) { _ in
            Issue.record("Offscreen factor capture activated the application")
        }
        defer {
            notifications.removeObserver(activation)
            #expect(!window.isVisible && !window.isKeyWindow && NSApp.keyWindow === keyWindow)
            window.contentViewController = nil
            window.close()
        }
        window.contentViewController = controller
        window.setFrame(frame, display: false)
        #expect(NSScreen.screens.allSatisfy { !$0.frame.intersects(window.frame) })
        for _ in 0..<4 {
            controller.view.layoutSubtreeIfNeeded()
            try await Task.sleep(for: .milliseconds(20))
        }
        // Opening a factor evaluates it without another action.
        let deadline = ContinuousClock.now + .seconds(10)
        while expectsChart, frames["factor-quantile-chart"] == nil, ContinuousClock.now < deadline {
            controller.view.layoutSubtreeIfNeeded()
            try await Task.sleep(for: .milliseconds(20))
        }
        let view = controller.view
        let search = try #require(frames["labels-sidebar-search"])
        let filter = try #require(frames["labels-filter-card-button"])
        #expect(search.maxX <= filter.minX)
        #expect(abs(search.midY - filter.midY) < 3)
        #expect((frames["factor-quantile-chart"] != nil) == expectsChart)
        let bitmap = try #require(view.bitmapImageRepForCachingDisplay(in: view.bounds))
        view.cacheDisplay(in: view.bounds, to: bitmap)
        #expect(bitmap.size == size)
        let image = try #require(bitmap.cgImage)
        let png = try #require(bitmap.representation(using: .png, properties: [:]))
        let decoded = try #require(NSBitmapImageRep(data: png))
        #expect(decoded.pixelsWide == image.width && decoded.pixelsHigh == image.height)
        return (image, png)
    }

    private func recognizedText(in image: CGImage) throws -> String {
        let request = VNRecognizeTextRequest()
        request.recognitionLanguages = ["en-US"]
        try VNImageRequestHandler(cgImage: image).perform([request])
        return request.results?.compactMap { $0.topCandidates(1).first?.string }.joined(separator: " ") ?? ""
    }

    @MainActor
    private struct Fixture {
        let directory: TemporaryTestDirectory
        let preferences: InMemoryTestPreferences
        let state: AppState
        let library = ClassicFactorLibrary()

        init() async throws {
            ClassicFixtureProtocol.state.withLock { $0 = .init() }
            directory = try TemporaryTestDirectory()
            preferences = InMemoryTestPreferences()
            let configuration = URLSessionConfiguration.ephemeral
            configuration.protocolClasses = [ClassicFixtureProtocol.self]
            state = AppState(
                preferences: preferences,
                recentStore: RecentWorkspacesStore(fileURL: directory.url.appending(component: "recent.json")),
                engineManager: EngineProcessManager(binaryURL: directory.url.appending(component: "unused-qb"),
                                                   logURL: directory.url.appending(component: "engine.log"),
                                                   symlinkURL: directory.url.appending(path: "bin/qb")),
                client: EngineClient(configuration: configuration), defaultWorkspaceURL: directory.url,
                environment: [:], detectMCPStatuses: { [] }
            )
            state.factorPageSection = .classic
            state.client.connect(to: URL(string: "https://classic-fixture.invalid")!)
            state.workspace = ClassicFixtureProtocol.workspace
            state.isConnected = true
            state.factors = [ClassicFixtureProtocol.mine]
            state.selectedFactorId = "mine"
            await library.load(scope, client: state.client)
        }

        var scope: ClassicFactorLibrary.CatalogScope {
            .init(workspaceGeneration: state.workspaceGeneration, dataRevision: state.dataRevision, sourceId: "daily")
        }

        func key(_ factor: ClassicFactor) -> FactorEvaluationKey {
            .init(scope: .init(workspaceGeneration: scope.workspaceGeneration, dataRevision: scope.dataRevision,
                               universeId: "universe", sourceId: "daily", window: nil), factorId: factor.id)
        }

        func history(for id: String) async throws -> [ClassicFixtureProtocol.History] {
            try await state.client.getQuery("/api/v1/factor-evals", [.init(name: "factor_id", value: id)])
        }

        func close() {
            state.shutdownEngine()
            directory.remove()
        }
    }
}

private final class ClassicFixtureProtocol: URLProtocol {
    struct History: Encodable, Decodable, Equatable {
        let evalId: String
        let exprHash: String

        enum CodingKeys: String, CodingKey {
            case evalId = "eval_id", exprHash = "expr_hash"
        }
    }

    struct Call {
        let path: String
        let method: String
        let source: String?
        let universe: String?
        let horizons: [Int]?
        let body: String
    }

    struct State {
        var calls: [Call] = []
        var history: [String: History] = [:]
        var holdTrial: AsyncStream<() -> Void>.Continuation?
    }

    static let state = Mutex(State())
    static var requests: [Call] { state.withLock { $0.calls } }
    private static let expression = "-1 * ts_corr(open, volume, 10)"

    static func hash(_ expression: String) -> String {
        SHA256.hash(data: Data(expression.utf8)).map { String(format: "%02x", $0) }.joined()
    }

    override class func canInit(with request: URLRequest) -> Bool { request.url?.host == "classic-fixture.invalid" }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func stopLoading() {}

    override func startLoading() {
        guard let url = request.url else { return }
        let data = body()
        let fields = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any]
        let query = URLComponents(url: url, resolvingAgainstBaseURL: false)?.queryItems ?? []
        let method = request.httpMethod ?? "GET"
        Self.state.withLock {
            $0.calls.append(Call(path: url.path, method: method,
                                 source: fields?["source_id"] as? String ?? query.first { $0.name == "source_id" }?.value,
                                 universe: fields?["universe_id"] as? String, horizons: fields?["horizons"] as? [Int],
                                 body: String(decoding: data, as: UTF8.self)))
        }
        switch (method, url.path) {
        case ("GET", "/api/v1/classic-factors"):
            respond(Self.catalog)
        case ("GET", "/api/v1/factor-evals"):
            let id = query.first { $0.name == "factor_id" }?.value ?? ""
            let history = Self.state.withLock { $0.history[id].map { [$0] } ?? [] }
            respond(try! JSONEncoder().encode(history))
        case ("POST", "/api/v1/classic-factors/alpha101/6/adopt"):
            respond(try! JSONEncoder().encode(Self.factor(id: "classic.alpha101.6", name: "Alpha101 6",
                                                          expression: Self.expression, category: "Alpha101")), status: 201)
        case ("POST", "/api/v1/ui-context"):
            respond(Data("{}".utf8))
        case ("POST", let path) where path.hasSuffix("/evaluate_horizons"):
            let id = url.deletingLastPathComponent().lastPathComponent
            let (record, counted, held) = Self.state.withLock { state in
                let existing = state.history[id]
                let record = existing ?? History(evalId: "trial-\(id)", exprHash: Self.hash(Self.expression))
                state.history[id] = record
                let held = state.holdTrial
                state.holdTrial = nil
                return (record, existing == nil, held)
            }
            let result = Self.trial(id: id, record: record, counted: counted)
            if let held {
                held.yield { self.respond(result) }
            } else {
                respond(result)
            }
        default:
            respond(Data(#"{"error":"Unexpected stub request"}"#.utf8), status: 404)
        }
    }

    private func body() -> Data {
        if let data = request.httpBody { return data }
        guard let stream = request.httpBodyStream else { return Data() }
        var data = Data()
        var buffer = [UInt8](repeating: 0, count: 1024)
        stream.open()
        defer { stream.close() }
        while true {
            let count = stream.read(&buffer, maxLength: buffer.count)
            guard count > 0 else { return data }
            data.append(contentsOf: buffer.prefix(count))
        }
    }

    private func respond(_ data: Data, status: Int = 200) {
        let response = HTTPURLResponse(url: request.url!, statusCode: status, httpVersion: nil,
                                       headerFields: ["Content-Type": "application/json"])!
        client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
        client?.urlProtocol(self, didLoad: data)
        client?.urlProtocolDidFinishLoading(self)
    }

    private static func entry(_ library: String, _ id: String, _ name: String,
                              _ expression: String, reason: String? = nil) -> [String: Any] {
        [
            "library": library, "id": id, "name": name, "formula_original": expression,
            "expression": expression, "fields": reason == nil ? ["open", "volume"] : ["cap"],
            "explanation": reason == nil ? [
                "en": "Measures the inverse relationship between opening price and volume over ten days.",
                "zh": "衡量最近十日开盘价与成交量的反向关系。",
                "zh_hant": "衡量最近十日開盤價與成交量的反向關係。"
            ] : [
                "en": "Ranks market capitalization across stocks.",
                "zh": "按市值对股票进行截面排名。",
                "zh_hant": "按市值對股票進行橫截面排名。"
            ],
            "citation": "Synthetic catalog fixture",
            "status": reason == nil ? "supported" : "unsupported",
            "reason": reason as Any? ?? NSNull()
        ]
    }

    static var catalog: Data {
        try! JSONSerialization.data(withJSONObject: [
            entry("alpha101", "6", "Alpha101 6", expression),
            entry("alpha101", "12", "Alpha101 12", "sign(ts_delta(volume, 1)) * -ts_delta(close, 1)"),
            entry("alpha101", "56", "Alpha101 56", "cs_rank(cap)", reason: "The source does not provide market cap."),
            entry("alpha158", "KMID", "KMID", "(close - open) / open"),
            entry("alpha158", "KLEN", "KLEN", "(high - low) / open"),
            entry("alpha158", "ROC20", "ROC20", "ts_delay(close, 20) / close"),
            entry("alpha191", "2", "Alpha191 2", "-ts_delta((2 * close - high - low) / (high - low), 1)"),
            entry("alpha191", "14", "Alpha191 14", "close - ts_delay(close, 5)")
        ])
    }

    static let mine = factor(id: "mine", name: "Synthetic momentum", expression: "ts_ret(close, 20)", category: "Research")

    private static func factor(id: String, name: String, expression: String, category: String) -> FactorSpec {
        FactorSpec(id: id, name: name, version: "1.0", category: category,
                   source: .init(type: "dsl", expression: expression), tags: [], description: "", createdBy: "Orrery",
                   requires: ["close"], scope: "time_series")
    }

    static var workspace: WorkspaceInfo {
        let data = Data("""
        {"name":"Synthetic workspace","root_dir":"/synthetic","base_currency":"USD","default_universe":"universe",
         "registry_path":"/synthetic/registry.toml",
         "sources":[{"id":"daily","name":"Synthetic daily","market":"US","frequency":"1d","timezone":"America/New_York",
           "currency":"USD","adjustment":"raw","path":"/synthetic/data","adapter":"standard",
           "fields":["open","close","volume"],"memberships":[]}],
         "universes":[{"id":"universe","name":"Synthetic universe","market":"US","kind":"static","symbols":["US:A","US:B"]}],
         "markets":[{"market":"US","primary_source":"daily","default_benchmark":"US:A",
           "execution":{"signal_lag_bars":1,"fill_price":"next_open","commission_bps":0,"slippage_bps":0,"spread_bps":0}}]}
        """.utf8)
        return try! JSONDecoder().decode(WorkspaceInfo.self, from: data)
    }

    private static func trial(id: String, record: History, counted: Bool) -> Data {
        let dates = (0..<36).map { index in String(format: "%04d-%02d-15", 2022 + index / 12, 1 + index % 12) }
        let horizons: [FactorHorizon] = FactorHorizonBatch.days.map { days in
            let rank = [1: 0.031, 5: 0.055, 10: 0.049, 20: 0.036][days]!
            let monthly = dates.enumerated().map { index, date in
                DateValuePoint(date: date, value: rank + sin(Double(index) * 1.8) * 0.12)
            }
            let curves: [QuantileCurve] = (1...5).map { q in
                let points = dates.enumerated().map { index, date in
                    let x = Double(index) / 35
                    return DateValuePoint(date: date, value: 1 + pow(x, 1.45) * Double(q * q) * 0.085
                                          + sin(x * 16) * Double(q) * 0.018 * x)
                }
                return QuantileCurve(quantile: q, label: "Q\(q)", points: points)
            }
            return FactorHorizon(days: days, isPrimary: days == 5, ic: rank, rankIc: rank,
                                 icir: 0.54, rankIcir: 0.54, icTStatNW: 3.92, rankIcTStatNW: 3.92,
                                 nwLag: 4, icPoints: dates.count, icPositiveRatio: 0.64,
                                 icSeries: monthly, rankIcSeries: monthly, curveMethod: "synthetic",
                                 quantileCurves: curves, quantileAnnual: [0.018, 0.04, 0.08, 0.12, 0.16],
                                 longShortAnnual: 0.142, turnover: 0.158, warmupBars: 10, warnings: [], error: nil)
        }
        let batch = FactorHorizonBatch(factorId: id, universeId: "universe", sourceId: "daily", timeframe: "1d",
                                       window: ["2022-01-15", "2024-12-15"], quantiles: 5, primaryHorizon: 5,
                                       trial: .init(counted: counted, primaryEvalId: record.evalId),
                                       horizons: horizons, warnings: [])
        return try! JSONEncoder().encode(batch)
    }
}
