import AppKit
import SwiftUI
import Testing
import Vision
@testable import QuantBenchApp

@MainActor
struct StrategyExportTests {
    private let metadata = StrategyExport.Metadata(universeName: "Synthetic & Co", sourceName: "Synthetic Data", timezone: "UTC")
    private let saved = StrategyExportSelection(runId: "synthetic-run", generation: 1)

    @Test func htmlEscapesUserInputAndEmbedsOnlyTheAvailableCharts() throws {
        let data = sample(name: "<script>alert(\"x\")</script> & https://example.invalid/path | [link]")
        let report = StrategyExport(data: data, metadata: metadata)
        let images = try ChartSnapshot.render(report, data: data, timezone: "UTC", priceColorMode: .greenUp)
        let html = report.html(images: images)
        #expect(html.contains("&lt;script&gt;alert(&quot;x&quot;)&lt;/script&gt; &amp;"))
        #expect(html.contains("Synthetic &amp; Co"))
        #expect(html.contains("Synthetic &lt;Creator&gt;"))
        #expect(!html.localizedCaseInsensitiveContains("<script"))
        #expect(!html.localizedCaseInsensitiveContains("http://"))
        #expect(!html.localizedCaseInsensitiveContains("https://"))
        #expect(!html.contains("<link") && !html.contains("<a "))
        #expect(!html.contains("src=\"/"))
        #expect(images.count == 4)
        #expect(html.components(separatedBy: "data:image/png;base64,").count == 5)
        #expect(html.contains("<thead><tr>"))
        #expect(html.contains(QB.signedPct(data.summary.metrics.full.totalReturn)))
        #expect(html.contains(QB.num(data.summary.metrics.outOfSample.sharpe)))
        #expect(html.contains(QB.signedPct(0.01)))
        #expect(html.contains(QB.num(0.97)))
        for image in images.values {
            #expect(image.prefix(8) == Data([137, 80, 78, 71, 13, 10, 26, 10]))
            let bitmap = try #require(NSBitmapImageRep(data: image))
            #expect(bitmap.pixelsWide == 1736)
            #expect(bitmap.pixelsHigh >= 440)
            let background = bitmap.colorAt(x: 0, y: 0)?.usingColorSpace(.deviceRGB)
            #expect((background?.whiteEquivalent ?? 0) > 0.95)
            let marks = stride(from: 0, to: bitmap.pixelsHigh, by: 6).contains { y in
                stride(from: 100, to: bitmap.pixelsWide - 100, by: 6).contains { x in
                    (bitmap.colorAt(x: x, y: y)?.usingColorSpace(.deviceRGB)?.whiteEquivalent ?? 1) < 0.7
                }
            }
            #expect(marks)
        }
    }

    @Test func shortSeriesAndMissingExposureAreOmitted() throws {
        let short = sample(rolling: false, netExposure: false)
        let report = StrategyExport(data: short, metadata: metadata)
        let images = try ChartSnapshot.render(report, data: short, timezone: "UTC", priceColorMode: .greenUp)
        #expect(Set(images.keys) == [.equity, .drawdown, .exposure])
        #expect(report.html(images: images).components(separatedBy: "data:image/png;base64,").count == 4)
        #expect(!report.sections.contains { $0.chart == .rolling })
        #expect(!report.html(images: images).contains(String(localized: "滚动 6 个月")))
        let exposure = ChartSnapshot.model(.exposure, data: short, style: .date, priceColorMode: .greenUp)
        #expect(exposure.area != nil && exposure.lines.isEmpty)
        let both = ChartSnapshot.model(.exposure, data: sample(), style: .date, priceColorMode: .greenUp)
        #expect(both.area != nil && both.lines.count == 1)

        let equityOnly = sample(rolling: false, equityOnly: true)
        let imported = StrategyExport(data: equityOnly, metadata: metadata)
        #expect(!imported.sections.contains { $0.chart == .exposure })
        let withoutEquity = StrategyExport(data: sample(equityCount: 0), metadata: metadata)
        #expect(withoutEquity.sections.compactMap(\.chart) == [.rolling])
    }

    @Test func markdownHasTheSameTablesInOrderAndEscapesCells() {
        let report = StrategyExport(data: sample(name: "Synthetic [name]\n<script> & #"),
                                    metadata: .init(universeName: "A | B\r\nC & D", sourceName: "Synthetic", timezone: "UTC"))
        let markdown = report.markdown()
        #expect(markdown.hasPrefix("# Synthetic &#91;name&#93; &lt;script&gt; &amp; &#35;\n\n"))
        #expect(markdown.contains("A &#124; B C &amp; D"))
        #expect(!markdown.contains("data:image") && !markdown.contains("<script>"))
        let html = report.html(images: [:])
        #expect(html.components(separatedBy: "<table>").count == report.sections.count + 2)
        let tables = markdown.split(separator: "\n").filter { $0.hasPrefix("|") }
        let sections = [report.metadata] + report.sections.map(\.table)
        #expect(tables.count == sections.reduce(0) { $0 + $1.rows.count + 2 })
        var index = 0
        for table in sections {
            #expect(tables[index + 1] == "| " + Array(repeating: "---", count: table.headers.count).joined(separator: " | ") + " |")
            for line in tables[index..<(index + 2 + table.rows.count)] {
                #expect(line.filter { $0 == "|" }.count == table.headers.count + 1)
            }
            index += table.rows.count + 2
        }
        #expect(markdown.split(separator: "\n").filter { $0.hasPrefix("## ") }.map { String($0.dropFirst(3)) } ==
                report.sections.map(\.title))
        #expect(markdown.contains(QB.signedPct(0.12345)))
        #expect(!markdown.contains("trade-0"))
        #expect(!html.contains("trade-0"))
    }

    @Test func threeCSVFilesUseAPIHeadersAndRFC4180() {
        let files = StrategyExport.csv(sample(equityCount: 2))
        let equity = String(decoding: files.equity, as: UTF8.self)
        let trades = String(decoding: files.trades, as: UTF8.self)
        let monthly = String(decoding: files.monthly, as: UTF8.self)
        #expect(equity.hasPrefix("date,equity,benchmark_equity,drawdown,daily_return,gross_exposure,net_exposure\r\n"))
        #expect(trades.hasPrefix("id,run_id,date,symbol,side,price,weight_before,weight_after,weight_delta,realized_pnl_pct,holding_days,reason,quantity,partial\r\n"))
        #expect(monthly.hasPrefix("year,month,return,benchmark_return,excess,bars,partial\r\n"))
        #expect(equity.components(separatedBy: "\r\n").count - 1 == 3)
        #expect(trades.components(separatedBy: "\r\n").count - 1 == 2)
        #expect(monthly.components(separatedBy: "\r\n").count - 1 == 3)
        #expect(trades.contains("\"ACME,\"\"X\"\"\""))
        #expect(trades.contains("\"Signal,\"\",\nsecond line\",2.0,true\r\n"))
        #expect(monthly.contains("2025,1,0.02,0.01,0.01,20,false\r\n"))
        #expect(monthly.contains("2025,2,-0.02,,,8,true\r\n"))
        for file in [files.equity, files.trades, files.monthly] {
            #expect(file.prefix(3) != Data([0xEF, 0xBB, 0xBF]))
        }
    }

    @Test(arguments: [200_000, 200_001])
    func tradePagingAdvancesByActualCountAndTruncatesOnlyAboveTheLimit(total: Int) async throws {
        let data = sample()
        let fixture = LoaderFixture(data)
        let trade = makeTrade(reason: "synthetic")
        fixture.page = { _, limit, offset in
            let count = max(0, min(total - offset, limit, 4_301))
            return (Array(repeating: trade, count: count), total)
        }
        let loaded = try await fixture.loader.load(runId: saved.runId, format: .csv) { true }
        #expect(loaded.trades.count == 200_000)
        #expect(loaded.tradesTruncated == (total > 200_000))
        #expect(fixture.pages.first?.0 == 0)
        #expect(fixture.pages.dropFirst().first?.0 == 4_301)
        #expect(fixture.pages.last.map { $0.0 + $0.1 } == 200_000)
        #expect(fixture.requests.sorted() == ["analytics", "equity", "summary"])
        if loaded.tradesTruncated {
            #expect(StrategyExport.csv(loaded).trades.reduce(0) { $0 + ($1 == 10 ? 1 : 0) } == 200_001)
        }
    }

    @Test func emptyPageBeforeTotalAndFailedFetchAreErrors() async {
        let fixture = LoaderFixture(sample())
        fixture.page = { _, _, _ in ([], 1) }
        await #expect(throws: StrategyExportError.invalidResponse) {
            try await fixture.loader.load(runId: saved.runId, format: .csv) { true }
        }
        fixture.summaryError = URLError(.badServerResponse)
        await #expect(throws: URLError.self) {
            try await fixture.loader.load(runId: saved.runId, format: .html) { true }
        }
    }

    @Test func selectionAndSheetProtectAgainstPreviewStaleResultsAndDuplicateOperations() async throws {
        for (run, selected, preview, handoff) in [
            (saved.runId, saved.runId, true, false),
            (saved.runId, saved.runId, false, true),
            (saved.runId, "other-run", false, false),
            ("", "", false, false),
            ("preview", "preview", false, false)
        ] {
            #expect(StrategyExportSelection.current(runId: run, selectedRunId: selected, generation: 1,
                                                     isPreview: preview, isWorkspaceHandoff: handoff) == nil)
        }
        #expect(StrategyExportSelection.current(runId: saved.runId, selectedRunId: saved.runId, generation: 1,
                                                 isPreview: false, isWorkspaceHandoff: false) == saved)
        let fixture = LoaderFixture(sample())
        await #expect(throws: CancellationError.self) {
            try await fixture.loader.load(runId: saved.runId, format: .html) { false }
        }
        await #expect(throws: CancellationError.self) {
            try await fixture.loader.load(runId: "preview", format: .csv) { true }
        }
        #expect(fixture.requests.isEmpty && fixture.pages.isEmpty)

        for format in [StrategyExportFormat.html, .markdown] {
            fixture.requests = []
            let result = try await fixture.loader.load(runId: saved.runId, format: format) { true }
            #expect(result.dsr?.runId == saved.runId)
            #expect(fixture.requests.sorted() == ["analytics", "dsr", "equity", "summary"])
            #expect(fixture.pages.isEmpty)
        }
        var current = true
        fixture.afterSummary = { current = false }
        fixture.requests = []
        await #expect(throws: CancellationError.self) {
            try await fixture.loader.load(runId: saved.runId, format: .html) { current }
        }
        #expect(!fixture.requests.contains("dsr"))
        fixture.afterSummary = {}
        let model = ExportSheetModel(format: .csv)
        var runs = 0
        model.start { format in
            #expect(format == .csv)
            runs += 1
            return .truncated
        }
        model.start { _ in runs += 1; return .saved }
        #expect(model.phase == .working)
        await waitForModel(model)
        #expect(model.phase == .truncated && !model.canExport && runs == 1)
        let failure = ExportSheetModel()
        failure.start { _ in throw StrategyExportError.invalidResponse }
        await waitForModel(failure)
        #expect(failure.phase == .failed(StrategyExportError.invalidResponse.localizedDescription))
        let cancel = ExportSheetModel()
        cancel.start { _ in try await Task.sleep(for: .seconds(5)); return .saved }
        cancel.cancel()
        #expect(cancel.phase == .idle)
    }

    @Test func injectedSavePanelCancelAndCompanionCollisionsDoNotWrite() async throws {
        let fixture = LoaderFixture(sample())
        var destinationRequests = 0
        let cancelled = sheet(fixture: fixture, model: ExportSheetModel()) { format, filename in
            destinationRequests += 1
            #expect(format == .markdown && filename.hasPrefix("Synthetic Strategy-"))
            #expect(filename.suffix(10).split(separator: "-").map(\.count) == [4, 2, 2])
            return nil
        }
        #expect(try await cancelled.export(.markdown) == .idle)
        #expect(destinationRequests == 1)
        fixture.summaryError = URLError(.cannotConnectToHost)
        await #expect(throws: URLError.self) { try await cancelled.export(.csv) }
        #expect(destinationRequests == 1)
        fixture.summaryError = nil

        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let primary = directory.url.appending(component: "Synthetic.csv")
        let trades = directory.url.appending(component: "Synthetic-trades.csv")
        let monthly = directory.url.appending(component: "Synthetic-monthly.csv")
        let original = Data("original".utf8)
        try original.write(to: monthly)
        let destination = ExportDestination(url: primary, primaryExists: false)
        let files = StrategyExport.csv(sample())
        #expect(throws: StrategyExportError.companionExists) { try destination.write(files) }
        #expect(try Data(contentsOf: monthly) == original)
        #expect(!FileManager.default.fileExists(atPath: primary.path))
        #expect(!FileManager.default.fileExists(atPath: trades.path))
        try FileManager.default.removeItem(at: monthly)

        // A file created at the primary path before the write must survive. Roll back both new companions.
        try original.write(to: primary)
        #expect(throws: CocoaError.self) { try destination.write(files) }
        #expect(try Data(contentsOf: primary) == original)
        #expect(!FileManager.default.fileExists(atPath: trades.path))
        #expect(!FileManager.default.fileExists(atPath: monthly.path))
        let authorized = ExportDestination(url: primary, primaryExists: true)
        try authorized.write(files)
        #expect(try Data(contentsOf: primary) == files.equity)
        #expect(try Data(contentsOf: trades) == files.trades)
        #expect(try Data(contentsOf: monthly) == files.monthly)
    }

    @Test func localizedSheetRendersOffscreen() throws {
        let directory = try checking("Create screenshot test directory") { try TemporaryTestDirectory() }
        defer { directory.remove() }
        let catalog = try checking("Compile screenshot localization catalog") { try CompiledCatalog(in: directory.url) }
        let output = ProcessInfo.processInfo.environment["ORRERY_EXPORT_SCREENSHOTS"].map {
            URL(fileURLWithPath: $0, isDirectory: true)
        }
        for (language, fileCount, notice) in [
            ("en", "3 files will be created", "Trades truncated to the first 200,000 records"),
            ("zh-Hans", "将生成 3 个文件", "成交记录已截断，仅包含前 200000 条"),
            ("zh-Hant", "將產生 3 個檔案", "成交紀錄已截斷，僅包含前 200000 筆")
        ] {
            let bundle = try checking("Load screenshot localization \(language)") { try catalog.bundle(for: language) }
            #expect(bundle.localizedString(forKey: "将生成 3 个文件", value: nil, table: nil) == fileCount)
            #expect(ExportSheet.truncationNotice(bundle: bundle) == notice)
            let localized = StrategyExport(data: sample(), metadata: metadata, bundle: bundle)
            let html = localized.html(images: [:])
            #expect(html.contains("lang=\"\(language)\""))
            if language == "en" {
                let equity = try #require(localized.sections.first { $0.chart == .equity }, "Missing English equity section")
                #expect(equity.table.headers == ["Date", "Strategy", "Benchmark"])
                #expect(html.contains("<th scope=\"col\">Strategy</th>"))
                #expect(localized.markdown().contains("| Date | Strategy | Benchmark |"))
                #expect(!html.contains("Strategies") && !localized.markdown().contains("Strategies"))
            }

            for scheme in [ColorScheme.light, .dark] {
                let style = scheme == .light ? "light" : "dark"
                let context = "\(language) \(style)"
                func render(_ format: StrategyExportFormat, _ phase: ExportSheetModel.Phase = .idle) throws -> SheetPNG {
                    let view = sheet(fixture: LoaderFixture(sample()), model: ExportSheetModel(format: format, phase: phase),
                                     bundle: bundle) { _, _ in Issue.record("Unexpected save panel"); return nil }
                    return try capture(view, language: language, scheme: scheme, context: "\(context) \(format) \(phase)")
                }
                let htmlSheet = try render(.html)
                let csv = try render(.csv)
                let truncated = try render(.csv, .truncated)
                expectNotice(fileCount, in: csv.bitmap, comparedTo: htmlSheet.bitmap, context: context)
                expectNotice(notice, in: truncated.bitmap, comparedTo: csv.bitmap, context: context)

                if let output, language != "zh-Hant" {
                    if language == "en" {
                        let image = try #require(csv.bitmap.cgImage, "Missing \(context) CSV image for OCR")
                        let strings = try checking("\(context) CSV Vision OCR") { try recognizedText(in: image) }
                        #expect(strings.contains("Export Strategy Report"))
                        #expect(strings.contains("3 files will be created"))
                        #expect(strings.contains("Markdown"))
                        print("Local OCR \(context) CSV: \(strings)")
                        if scheme == .light {
                            let image = try #require(truncated.bitmap.cgImage, "Missing \(context) truncated image for OCR")
                            let strings = try checking("\(context) truncated Vision OCR") { try recognizedText(in: image) }
                            #expect(strings.contains("Trades truncated to the first 200,000 records"))
                            print("Local OCR \(context) truncated: \(strings)")
                        }
                    }
                    let file = output.appending(component: "export-\(language)-\(style).png")
                    try checking("Write \(file.lastPathComponent)") { try csv.data.write(to: file, options: .atomic) }
                }
            }
        }
    }

    private typealias SheetPNG = (bitmap: NSBitmapImageRep, data: Data)

    private func capture(_ sheet: ExportSheet, language: String, scheme: ColorScheme, context: String) throws -> SheetPNG {
        let content = sheet
            .environment(\.locale, Locale(identifier: language))
            .environment(\.colorScheme, scheme)
            .background(Color(nsColor: .windowBackgroundColor))
        let controller = NSHostingController(rootView: content)
        let appearance = NSAppearance(named: scheme == .dark ? .darkAqua : .aqua)
        controller.view.appearance = appearance
        let fittingSize = controller.sizeThatFits(in: CGSize(width: 390, height: 500))
        let size = CGSize(width: fittingSize.width.rounded(.up), height: fittingSize.height.rounded(.up))
        let frame = CGRect(origin: CGPoint(x: -10_000, y: -10_000), size: size)
        let window = NSWindow(contentRect: frame, styleMask: .borderless, backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.appearance = appearance
        let keyWindow = NSApp.keyWindow
        let observer = NotificationCenter.default.addObserver(
            forName: NSApplication.didBecomeActiveNotification, object: nil, queue: .main
        ) { _ in Issue.record("The offscreen export sheet activated the application") }
        defer {
            NotificationCenter.default.removeObserver(observer)
            #expect(!window.isVisible && !window.isKeyWindow && NSApp.keyWindow === keyWindow, "\(context) focus")
            window.contentViewController = nil
            window.close()
        }
        window.contentViewController = controller
        window.setFrame(frame, display: false)
        let view = controller.view
        view.layoutSubtreeIfNeeded()
        #expect(NSScreen.screens.allSatisfy { !$0.frame.intersects(window.frame) }, "\(context) offscreen frame")
        #expect(!window.isVisible && !window.isKeyWindow, "\(context) window visibility")
        let bitmap = try #require(view.bitmapImageRepForCachingDisplay(in: view.bounds), "\(context) bitmap allocation")
        view.cacheDisplay(in: view.bounds, to: bitmap)
        #expect(bitmap.size.width == 390 && bitmap.size.height > 150, "\(context) sheet size")
        let png = try #require(bitmap.representation(using: .png, properties: [:]), "\(context) PNG encoding")
        #expect(png.prefix(8) == Data([137, 80, 78, 71, 13, 10, 26, 10]), "\(context) PNG signature")
        let decoded = try #require(NSBitmapImageRep(data: png), "\(context) PNG decoding")
        #expect(decoded.pixelsWide == bitmap.pixelsWide && decoded.pixelsHigh == bitmap.pixelsHigh, "\(context) PNG dimensions")
        return (bitmap, png)
    }

    private func expectNotice(_ notice: String, in withNotice: NSBitmapImageRep,
                              comparedTo withoutNotice: NSBitmapImageRep, context: String) {
        // An inserted text row pushes the footer down by its height plus the VStack spacing.
        // Compare the same left-side pixels, clear of the right-aligned footer actions.
        let top = Int(withoutNotice.size.height) - 52
        let band = top..<(top + 27)
        #expect(withNotice.size.height > withoutNotice.size.height + 20, "\(context) added row for \(notice)")
        #expect(!hasTextInk(in: withoutNotice, band: band), "\(context) empty baseline for \(notice)")
        #expect(hasTextInk(in: withNotice, band: band), "\(context) visible pixels for \(notice)")
    }

    private func hasTextInk(in bitmap: NSBitmapImageRep, band: Range<Int>) -> Bool {
        let scale = Double(bitmap.pixelsWide) / bitmap.size.width
        let columns = Int(24 * scale)..<Int(180 * scale)
        let rows = Int(Double(band.lowerBound) * scale)..<Int(Double(band.upperBound) * scale)
        guard let background = bitmap.colorAt(x: 10, y: rows.lowerBound)?.usingColorSpace(.deviceRGB) else { return false }
        return rows.contains { y in
            columns.contains { x in
                guard let pixel = bitmap.colorAt(x: x, y: y)?.usingColorSpace(.deviceRGB) else { return false }
                return abs(pixel.whiteEquivalent - background.whiteEquivalent) > 0.35
            }
        }
    }

    private struct ScreenshotFailure: Error, CustomStringConvertible {
        let stage: String
        let cause: Error

        var description: String { "\(stage) failed: \(String(reflecting: cause))" }
    }

    private func checking<T>(_ stage: String, _ body: () throws -> T) throws -> T {
        do {
            return try body()
        } catch {
            throw ScreenshotFailure(stage: stage, cause: error)
        }
    }

    private func waitForModel(_ model: ExportSheetModel) async {
        let deadline = ContinuousClock.now + .seconds(3)
        while model.phase == .working && ContinuousClock.now < deadline {
            await Task.yield()
        }
    }

    private func recognizedText(in image: CGImage) throws -> String {
        let request = VNRecognizeTextRequest()
        request.recognitionLanguages = ["en-US"]
        try VNImageRequestHandler(cgImage: image).perform([request])
        return request.results?.compactMap { $0.topCandidates(1).first?.string }.joined(separator: " ") ?? ""
    }

    private func sheet(
        fixture: LoaderFixture, model: ExportSheetModel, bundle: Bundle = .main,
        choose: @escaping (StrategyExportFormat, String) async throws -> ExportDestination?
    ) -> ExportSheet {
        ExportSheet(selection: saved, loader: fixture.loader,
                    isCurrent: { true }, metadata: { _ in metadata }, priceColorMode: .greenUp,
                    chooseDestination: choose, bundle: bundle, model: model)
    }

    private func makeTrade(reason: String) -> TradeRecord {
        TradeRecord(id: "trade-0", runId: saved.runId, date: "2025-01-02", symbol: "ACME,\"X\"", side: "buy",
                    price: 10, weightBefore: 0, weightAfter: 0.2, weightDelta: 0.2, realizedPnlPct: nil,
                    holdingDays: nil, reason: reason, quantity: 2, partial: true)
    }

    private func sample(
        name: String = "Synthetic Strategy", rolling: Bool = true, netExposure: Bool = true,
        equityOnly: Bool = false, equityCount: Int = 8
    ) -> StrategyExportData {
        let stats = PerformanceMetrics(totalReturn: 0.12345, cagr: 0.1, annualVol: 0.127, sharpe: 1.234, sortino: 1.24,
                                       maxDd: -0.095, calmar: 1.05, turnoverAnnual: 0.25, winRate: 0.75, tradeCount: 1)
        let window = RunWindow(inSample: ["2024-01-01", "2024-12-31"], outOfSample: ["2025-01-01", "2025-12-31"])
        let summary = BacktestRunSummary(
            runId: saved.runId, strategyId: "synthetic-strategy", strategyName: name, universeId: "synthetic-universe",
            sourceId: "synthetic-data", timeframe: "1d", window: window, benchmark: "SYNTH",
            execution: .init(signalLagBars: 1, fillPrice: "next_open", commissionBps: 2, slippageBps: 3,
                             spreadBps: 1, cashRateAnnual: 0.01, account: nil, constraints: nil),
            parentRunId: nil, sweepId: nil, purpose: nil, hypothesisId: nil, changeNote: "", createdAt: "2025-01-01",
            createdBy: "Synthetic <Creator>", verdict: "unreviewed", verdictReason: "",
            snoopingGuard: .init(oosWindow: window.outOfSample, oosAccessCount: 0, isTrulyUnseen: true, complianceWarnings: []),
            metrics: .init(full: stats, inSample: stats, outOfSample: stats, benchmarkFull: stats, benchmarkOos: stats),
            costSensitivity: [.init(totalBps: 6, fullCagr: 0.1, fullSharpe: 1.15, oosCagr: 0.09, oosSharpe: 1.11)],
            yearlyReturns: [.init(year: 2025, strategyReturn: 0.1, benchmarkReturn: 0.01, excessReturn: 0.09, maxDd: -0.02)],
            spec: nil, origin: equityOnly ? .init(kind: "equity", path: "/synthetic", report: nil) : nil
        )
        let points = (0..<equityCount).map { index in
            let value = Double(index)
            return EquityPoint(date: "2025-01-0\(index + 1)", equity: 1 + value * 0.025, drawdown: -value * 0.02,
                               benchmarkEquity: 1 + value * 0.012, benchmarkDrawdown: -value * 0.009,
                               dailyReturn: 0.025, grossExposure: equityOnly ? 0 : 0.5 + value * 0.025,
                               cash: nil, marginUsed: nil, netExposure: netExposure ? 0.1 + value * 0.05 : nil)
        }
        let analytics = RunAnalytics(
            runId: saved.runId, segment: "full", barsPerYear: 252, annualization: "synthetic", rfAnnual: 0.01,
            rollingBars: 126, monthlyReturns: [
                .init(year: 2025, month: 1, strategyReturn: 0.02, benchmarkReturn: 0.01, excess: 0.01, bars: 20, partial: false),
                .init(year: 2025, month: 2, strategyReturn: -0.02, benchmarkReturn: nil, excess: nil, bars: 8, partial: true)
            ],
            rolling: .init(dates: ["2025-07-01", "2025-07-02", "2025-07-03"], sharpe: rolling ? [nil, 1.2, 1.7] : [nil, nil, nil],
                           excessReturn: [nil, 0.01, 0.02], trackingError: [], informationRatio: []),
            relative: .init(trackingError: 0.04, informationRatio: 0.38, activeReturnAnnual: 0.034),
            underwater: .init(maxDurationBars: 10, maxDurationStart: "2025-01-01", maxDurationEnd: "2025-01-15",
                              recovered: true, currentDurationBars: 0, periods: []),
            warnings: []
        )
        let estimate = RunDsr.Estimate(nTrials: 9, srZero: 0.5, dsr: 0.97, reason: nil)
        let dsr = RunDsr(runId: saved.runId, segment: "full", family: estimate, global: estimate, effectiveDsr: 0.97, reason: nil)
        return StrategyExportData(summary: summary, equity: points, analytics: analytics, dsr: dsr,
                                  trades: [makeTrade(reason: "Signal,\",\nsecond line")], tradesTruncated: false)
    }

    @MainActor
    private final class LoaderFixture {
        var requests: [String] = []
        var pages: [(Int, Int)] = []
        var summaryError: Error?
        var afterSummary: () -> Void = {}
        var page: (String, Int, Int) -> (trades: [TradeRecord], total: Int) = { _, _, _ in ([], 0) }
        let data: StrategyExportData

        init(_ data: StrategyExportData) { self.data = data }

        var loader: StrategyExportLoader {
            StrategyExportLoader(summary: { runId in
                #expect(runId == self.data.summary.runId)
                self.requests.append("summary")
                if let error = self.summaryError { throw error }
                self.afterSummary()
                return self.data.summary
            }, equity: { _ in
                self.requests.append("equity")
                return self.data.equity
            }, analytics: { _ in
                self.requests.append("analytics")
                return self.data.analytics
            }, dsr: { _ in
                self.requests.append("dsr")
                return try #require(self.data.dsr)
            }, tradesPage: { id, limit, offset in
                self.pages.append((offset, limit))
                return self.page(id, limit, offset)
            })
        }
    }
}

private extension NSColor {
    var whiteEquivalent: CGFloat { (redComponent + greenComponent + blueComponent) / 3 }
}
