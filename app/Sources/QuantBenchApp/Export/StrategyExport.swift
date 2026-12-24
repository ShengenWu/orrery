import Foundation

enum StrategyExportFormat: String, CaseIterable, Identifiable {
    case html, markdown, csv

    var id: Self { self }
    var fileExtension: String { self == .markdown ? "md" : rawValue }

    var label: String {
        switch self {
        case .html: "HTML"
        case .markdown: "Markdown"
        case .csv: "CSV"
        }
    }
}

struct StrategyExportData {
    let summary: BacktestRunSummary
    let equity: [EquityPoint]
    let analytics: RunAnalytics
    let dsr: RunDsr?
    let trades: [TradeRecord]
    let tradesTruncated: Bool

    static func isSavedRunId(_ runId: String) -> Bool {
        !runId.isEmpty && runId != "preview"
    }
}

enum StrategyExportError: LocalizedError {
    case invalidResponse, chartRendering, companionExists

    var errorDescription: String? {
        switch self {
        case .invalidResponse: String(localized: "回测数据不完整或不匹配")
        case .chartRendering: String(localized: "无法生成报告图表")
        case .companionExists: String(localized: "同目录下已有成交或月度 CSV，请选择其他文件名。")
        }
    }
}

extension EngineClient {
    func fetchExportRunSummary(runId: String) async throws -> BacktestRunSummary {
        let url = baseURL.appending(path: "api/v1/runs").appending(component: runId)
        return try await request(URLRequest(url: url))
    }
}

@MainActor
struct StrategyExportLoader {
    static let tradeLimit = 200_000
    private static let pageSize = 5_000

    let summary: (String) async throws -> BacktestRunSummary
    let equity: (String) async throws -> [EquityPoint]
    let analytics: (String) async throws -> RunAnalytics
    let dsr: (String) async throws -> RunDsr
    let tradesPage: (String, Int, Int) async throws -> (trades: [TradeRecord], total: Int)

    init(
        summary: @escaping (String) async throws -> BacktestRunSummary,
        equity: @escaping (String) async throws -> [EquityPoint],
        analytics: @escaping (String) async throws -> RunAnalytics,
        dsr: @escaping (String) async throws -> RunDsr,
        tradesPage: @escaping (String, Int, Int) async throws -> (trades: [TradeRecord], total: Int)
    ) {
        self.summary = summary
        self.equity = equity
        self.analytics = analytics
        self.dsr = dsr
        self.tradesPage = tradesPage
    }

    init(client: EngineClient) {
        self.init(
            summary: client.fetchExportRunSummary,
            equity: client.fetchEquityCurve,
            analytics: client.fetchRunAnalytics,
            dsr: { try await client.fetchRunDsr(runId: $0) },
            tradesPage: { try await client.fetchTradesPage(runId: $0, limit: $1, offset: $2) }
        )
    }

    func load(runId: String, format: StrategyExportFormat, isCurrent: () -> Bool) async throws -> StrategyExportData {
        func checkCurrent() throws {
            try Task.checkCancellation()
            guard StrategyExportData.isSavedRunId(runId), isCurrent() else { throw CancellationError() }
        }
        try checkCurrent()
        async let fetchedSummary = summary(runId)
        async let fetchedEquity = equity(runId)
        async let fetchedAnalytics = analytics(runId)
        let (run, points, analysis) = try await (fetchedSummary, fetchedEquity, fetchedAnalytics)
        try checkCurrent()
        guard run.runId == runId, analysis.runId == runId, analysis.segment == "full" else {
            throw StrategyExportError.invalidResponse
        }

        var trades: [TradeRecord] = []
        var truncated = false
        var report: RunDsr?
        if format == .csv {
            var expectedTotal: Int?
            while trades.count < Self.tradeLimit {
                let limit = min(Self.pageSize, Self.tradeLimit - trades.count)
                let page = try await tradesPage(runId, limit, trades.count)
                try checkCurrent()
                guard page.total == (expectedTotal ?? page.total),
                      page.trades.count <= limit, page.total >= trades.count + page.trades.count,
                      page.trades.allSatisfy({ $0.runId == runId }) else {
                    throw StrategyExportError.invalidResponse
                }
                expectedTotal = page.total
                trades.append(contentsOf: page.trades)
                if trades.count == page.total { break }
                guard !page.trades.isEmpty else { throw StrategyExportError.invalidResponse }
                truncated = trades.count == Self.tradeLimit
            }
        } else {
            let result = try await dsr(runId)
            try checkCurrent()
            guard result.runId == runId, result.segment == "full" else { throw StrategyExportError.invalidResponse }
            report = result
        }
        return StrategyExportData(summary: run, equity: points, analytics: analysis, dsr: report,
                                  trades: trades, tradesTruncated: truncated)
    }
}

struct StrategyExport {
    struct Metadata {
        let universeName: String?
        let sourceName: String?
        let timezone: String
    }

    struct Table {
        let headers: [String]
        let rows: [[String]]
    }

    struct Section {
        let title: String
        let table: Table
        var chart: ChartSnapshot.Kind?
    }

    let title: String
    let language: String
    let metadata: Table
    let sections: [Section]

    init(data: StrategyExportData, metadata names: Metadata, bundle: Bundle = .main) {
        let run = data.summary
        let analysis = data.analytics
        let style = QB.BarTimeStyle(timeframe: run.timeframe, timezone: names.timezone)
        let lastPoint = data.equity.last(where: { $0.equity.isFinite && QB.date($0.date) != nil })
        let columnNames = [String(localized: "指标", bundle: bundle), String(localized: "数值", bundle: bundle)]
        let strategy = String(localized: "策略曲线", bundle: bundle)
        let benchmark = String(localized: "基准", bundle: bundle)
        let excess = String(localized: "超额", bundle: bundle)
        let date = String(localized: "日期", bundle: bundle)
        let drawdown = String(localized: "回撤", bundle: bundle)
        let year = String(localized: "年份", bundle: bundle)
        let cagr = String(localized: "年化", bundle: bundle)
        let sharpe = String(localized: "夏普", bundle: bundle)

        func row(_ label: String, _ value: String?) -> [String]? {
            guard let value, !value.isEmpty else { return nil }
            return [label, value]
        }
        func barTime(_ value: String) -> String {
            QB.date(value).map { QB.formatBarTime($0, style: style) } ?? value
        }
        func window(_ values: [String]) -> String? {
            guard values.count == 2, values.allSatisfy({ !$0.isEmpty }) else { return nil }
            return values.map(barTime).joined(separator: " – ")
        }
        func pct(_ value: Double?) -> String? {
            value.flatMap { $0.isFinite ? QB.pct($0) : nil }
        }
        func signedPct(_ value: Double?) -> String? {
            value.flatMap { $0.isFinite ? QB.signedPct($0) : nil }
        }
        func num(_ value: Double?, digits: Int = 2) -> String? {
            value.flatMap { $0.isFinite ? QB.num($0, digits: digits) : nil }
        }

        title = run.strategyName
        language = bundle.bundleURL.pathExtension == "lproj"
            ? bundle.bundleURL.deletingPathExtension().lastPathComponent
            : bundle.preferredLocalizations.first ?? "zh-Hans"
        let inSample = run.window.flatMap { window($0.inSample) }
        let outOfSample = window(run.window?.outOfSample ?? run.snoopingGuard.oosWindow)
        let fallbackWindow = inSample == nil && outOfSample == nil
            ? window([data.equity.first?.date ?? "", data.equity.last?.date ?? ""]) : nil
        metadata = Table(headers: [String(localized: "项目", bundle: bundle), String(localized: "数值", bundle: bundle)], rows: [
            row(String(localized: "ID", bundle: bundle), run.runId),
            row(String(localized: "样本内", bundle: bundle), inSample),
            row(String(localized: "样本外", bundle: bundle), outOfSample),
            row(String(localized: "区间", bundle: bundle), fallbackWindow),
            row(String(localized: "标的池", bundle: bundle), names.universeName ?? run.universeId),
            row(String(localized: "数据源", bundle: bundle), names.sourceName ?? run.sourceId),
            row(String(localized: "创建者", bundle: bundle), CreatorBadge.displayName(run.createdBy) ?? run.createdBy)
        ].compactMap { $0 })

        var content: [Section] = []
        func add(_ title: String, _ headers: [String], _ rows: [[String]], chart: ChartSnapshot.Kind? = nil) {
            guard !rows.isEmpty else { return }
            content.append(Section(title: title, table: Table(headers: headers, rows: rows), chart: chart))
        }
        func metrics(_ title: String, _ rows: [[String]?], chart: ChartSnapshot.Kind? = nil) {
            add(title, columnNames, rows.compactMap { $0 }, chart: chart)
        }

        let full = run.metrics.full
        let oos = run.metrics.outOfSample
        let equityOnly = run.origin?.kind == "equity"
        metrics(String(localized: "核心指标", bundle: bundle), [
            row(String(localized: "累计收益", bundle: bundle), signedPct(full.totalReturn)),
            row(String(localized: "样本外年化", bundle: bundle), signedPct(oos.cagr)),
            row(String(localized: "基准同期", bundle: bundle), signedPct(run.metrics.benchmarkOos.cagr)),
            row(String(localized: "样本内年化", bundle: bundle), signedPct(run.metrics.inSample.cagr)),
            row(String(localized: "样本外夏普", bundle: bundle), num(oos.sharpe)),
            row(String(localized: "样本外最大回撤", bundle: bundle), pct(oos.maxDd)),
            row(String(localized: "年化波动", bundle: bundle), QB.pct(oos.annualVol, digits: 1)),
            row(String(localized: "超额年化", bundle: bundle), signedPct(oos.cagr - run.metrics.benchmarkOos.cagr)),
            row(String(localized: "索提诺", bundle: bundle), num(oos.sortino)),
            row(String(localized: "卡玛", bundle: bundle), num(oos.calmar)),
            row(String(localized: "年化换手", bundle: bundle), equityOnly ? nil : num(full.turnoverAnnual, digits: 1).map { $0 + "×" }),
            row(String(localized: "胜率", bundle: bundle), equityOnly ? nil : QB.pct(full.winRate, digits: 1)),
            row(String(localized: "交易次数", bundle: bundle), equityOnly ? nil : String(full.tradeCount))
        ])

        if let lastPoint {
            add(String(localized: "净值曲线", bundle: bundle), [date, strategy, benchmark],
                [[barTime(lastPoint.date), num(lastPoint.equity) ?? "—", num(lastPoint.benchmarkEquity) ?? "—"]], chart: .equity)
        }
        if let point = data.equity.last(where: { $0.drawdown.isFinite && QB.date($0.date) != nil }) {
            add(drawdown, [date, strategy, benchmark],
                [[barTime(point.date), pct(point.drawdown) ?? "—", pct(point.benchmarkDrawdown) ?? "—"]], chart: .drawdown)
        }
        if !equityOnly, let point = data.equity.last(where: { $0.grossExposure.isFinite && QB.date($0.date) != nil }) {
            let latestNet = pct(point.netExposure)
            metrics(String(localized: "组合仓位与净敞口", bundle: bundle), [
                row(date, barTime(point.date)),
                row(String(localized: "总仓位", bundle: bundle), pct(point.grossExposure)),
                row(String(localized: "净敞口", bundle: bundle), latestNet)
            ], chart: .exposure)
        }
        add(String(localized: "月度收益", bundle: bundle),
            [year, String(localized: "月份", bundle: bundle), strategy, benchmark, excess,
             String(localized: "K 线数", bundle: bundle), String(localized: "非完整月份", bundle: bundle)],
            analysis.monthlyReturns.map {
                [String($0.year), String($0.month), signedPct($0.strategyReturn) ?? "—",
                 signedPct($0.benchmarkReturn) ?? "—", signedPct($0.excess) ?? "—",
                 String($0.bars), $0.partial ? String(localized: "是", bundle: bundle) : String(localized: "否", bundle: bundle)]
            })
        if let latest = zip(analysis.rolling.dates, analysis.rolling.sharpe).reversed()
            .first(where: { $0.1?.isFinite == true && QB.date($0.0) != nil }) {
            add(String(localized: "滚动 6 个月", bundle: bundle), [date, String(localized: "滚动夏普", bundle: bundle)],
                [[barTime(latest.0), num(latest.1) ?? "—"]], chart: .rolling)
        }

        metrics(String(localized: "风险与超额", bundle: bundle), [
            row(String(localized: "信息比率 (IR)", bundle: bundle), num(analysis.relative.informationRatio)),
            row(String(localized: "年化跟踪误差", bundle: bundle), pct(analysis.relative.trackingError)),
            row(String(localized: "超额年化", bundle: bundle), signedPct(analysis.relative.activeReturnAnnual)),
            row(String(localized: "最长水下时长", bundle: bundle), analysis.underwater.maxDurationBars.map { count in
                switch style {
                case .date:
                    count == 1 ? String(localized: "1 个交易日", bundle: bundle)
                        : String(localized: "\(count) 个交易日", bundle: bundle)
                case .intraday:
                    count == 1 ? String(localized: "1 根 K 线", bundle: bundle)
                        : String(localized: "\(count) 根 K 线", bundle: bundle)
                }
            }),
            row(String(localized: "月度胜率", bundle: bundle),
                RunAnalytics.monthlyWinRate(analysis.monthlyReturns).map { QB.pct($0, digits: 1) })
        ])

        add(String(localized: "成本敏感度", bundle: bundle),
            [String(localized: "成本", bundle: bundle), cagr, sharpe,
             String(localized: "样本外年化", bundle: bundle), String(localized: "样本外夏普", bundle: bundle)],
            run.costSensitivity.map {
                [QB.num($0.totalBps, digits: 0) + " bp", QB.signedPct($0.fullCagr), QB.num($0.fullSharpe),
                 QB.signedPct($0.oosCagr), QB.num($0.oosSharpe)]
            })
        add(String(localized: "逐年收益", bundle: bundle), [year, strategy, benchmark, excess, drawdown],
            run.yearlyReturns.map {
                [String($0.year), QB.signedPct($0.strategyReturn), QB.signedPct($0.benchmarkReturn),
                 QB.signedPct($0.excessReturn), QB.pct($0.maxDd)]
            })
        if let dsr = data.dsr {
            metrics(String(localized: "防过拟合 DSR", bundle: bundle), [
                row(String(localized: "有效 DSR", bundle: bundle), num(dsr.effectiveDsr)),
                row(String(localized: "同族 DSR", bundle: bundle), num(dsr.family.dsr)),
                row(String(localized: "全局 DSR", bundle: bundle), num(dsr.global.dsr)),
                row(String(localized: "同族试错次数", bundle: bundle), dsr.family.nTrials > 0 ? String(dsr.family.nTrials) : nil),
                row(String(localized: "全局试错次数", bundle: bundle), dsr.global.nTrials > 0 ? String(dsr.global.nTrials) : nil),
                row(String(localized: "同族夏普阈值", bundle: bundle), dsr.family.dsr.flatMap { _ in num(dsr.family.srZero, digits: 4) }),
                row(String(localized: "全局夏普阈值", bundle: bundle), dsr.global.dsr.flatMap { _ in num(dsr.global.srZero, digits: 4) }),
                row(String(localized: "原因", bundle: bundle), dsr.reason ?? dsr.family.reason ?? dsr.global.reason)
            ])
        }
        if let execution = run.execution, !equityOnly {
            let fill: String
            switch execution.fillPrice {
            case "next_open": fill = String(localized: "开盘价", bundle: bundle)
            case "next_close": fill = String(localized: "收盘价", bundle: bundle)
            case "vwap_next": fill = String(localized: "均价", bundle: bundle)
            default: fill = execution.fillPrice
            }
            func bps(_ value: Double) -> String? { num(value).map { $0 + " bp" } }
            metrics(String(localized: "执行假设", bundle: bundle), [
                row(String(localized: "成交价格", bundle: bundle), fill),
                row(String(localized: "信号延迟", bundle: bundle), String(execution.signalLagBars)),
                row(String(localized: "佣金", bundle: bundle), bps(execution.commissionBps)),
                row(String(localized: "滑点", bundle: bundle), bps(execution.slippageBps)),
                row(String(localized: "价差", bundle: bundle), bps(execution.spreadBps)),
                row(String(localized: "现金利率", bundle: bundle), pct(execution.cashRateAnnual))
            ])
        }
        sections = content
    }

    func html(images: [ChartSnapshot.Kind: Data]) -> String {
        let heading = Self.htmlEscape(title)
        let body = sections.map { section in
            let title = Self.htmlEscape(section.title)
            let image = section.chart.flatMap { images[$0] }.map {
                """
                <figure><img alt="\(title)" src="data:image/png;base64,\($0.base64EncodedString())"></figure>
                """
            } ?? ""
            return "<section><h2>\(title)</h2>\(image)\(Self.htmlTable(section.table))</section>"
        }.joined(separator: "\n")
        return """
        <!doctype html>
        <html lang="\(Self.htmlEscape(language))">
        <head>
        <meta charset="utf-8">
        <meta name="viewport" content="width=device-width,initial-scale=1">
        <title>\(heading)</title>
        <style>
        :root { color-scheme: light; }
        body { color: #1e293b; background: white; font: 15px/1.55 system-ui, sans-serif;
               max-width: 58rem; padding: 0 1.25rem; margin: 2rem auto; overflow-wrap: anywhere; }
        h1, h2 { line-height: 1.2; break-after: avoid; }
        section { margin-top: 2rem; }
        table { border-collapse: collapse; width: 100%; font-variant-numeric: tabular-nums; }
        th, td { border-bottom: 1px solid #dbe3ed; text-align: start; padding: .35rem .55rem; }
        th { background: #f1f5f9; }
        tr, figure { break-inside: avoid; }
        figure { margin: 0 0 .75rem; }
        img { display: block; width: 100%; height: auto; }
        @media print { body { margin: 0; max-width: none; padding: 0; color: black; } }
        </style>
        </head>
        <body>
        <header><h1>\(heading)</h1>\(Self.htmlTable(metadata))</header>
        \(body)
        </body>
        </html>
        """
    }

    func markdown() -> String {
        let body = sections.map {
            "## \(Self.markdownEscape($0.title))\n\n\(Self.markdownTable($0.table))"
        }.joined(separator: "\n\n")
        return "# \(Self.markdownEscape(title))\n\n\(Self.markdownTable(metadata))\n\n\(body)\n"
    }

    private static func htmlTable(_ table: Table) -> String {
        let headers = table.headers.map { "<th scope=\"col\">\(htmlEscape($0))</th>" }.joined()
        let rows = table.rows.map { row in
            "<tr>" + row.map { "<td>\(htmlEscape($0))</td>" }.joined() + "</tr>"
        }.joined(separator: "\n")
        return "<table><thead><tr>\(headers)</tr></thead><tbody>\n\(rows)\n</tbody></table>"
    }

    private static func htmlEscape(_ text: String) -> String {
        text.replacingOccurrences(of: "&", with: "&amp;")
            .replacingOccurrences(of: "<", with: "&lt;")
            .replacingOccurrences(of: ">", with: "&gt;")
            .replacingOccurrences(of: "\"", with: "&quot;")
            .replacingOccurrences(of: "'", with: "&#39;")
            .replacingOccurrences(of: "://", with: "&#58;//")
    }

    private static func markdownTable(_ table: Table) -> String {
        func line(_ cells: [String]) -> String { "| " + cells.joined(separator: " | ") + " |" }
        return ([line(table.headers.map(markdownEscape)),
                 line(Array(repeating: "---", count: table.headers.count))] +
                table.rows.map { line($0.map(markdownEscape)) }).joined(separator: "\n")
    }

    private static func markdownEscape(_ text: String) -> String {
        htmlEscape(text).replacingOccurrences(of: "\\", with: "&#92;")
            .replacingOccurrences(of: "|", with: "&#124;")
            .replacingOccurrences(of: "`", with: "&#96;")
            .replacingOccurrences(of: "*", with: "&#42;")
            .replacingOccurrences(of: "_", with: "&#95;")
            .replacingOccurrences(of: "[", with: "&#91;")
            .replacingOccurrences(of: "]", with: "&#93;")
            .replacingOccurrences(of: "~", with: "&#126;")
            .replacingOccurrences(of: "(?<!&)#", with: "&#35;", options: .regularExpression)
            .split(whereSeparator: \.isNewline).joined(separator: " ")
    }
}

extension StrategyExport {
    struct CSVFiles {
        let equity: Data
        let trades: Data
        let monthly: Data
    }

    static func csv(_ data: StrategyExportData) -> CSVFiles {
        func number(_ value: Double?) -> String { value.map { String($0) } ?? "" }
        let equity = csv(
            header: "date,equity,benchmark_equity,drawdown,daily_return,gross_exposure,net_exposure",
            rows: data.equity.lazy.map {
                [$0.date, number($0.equity), number($0.benchmarkEquity), number($0.drawdown), number($0.dailyReturn),
                 number($0.grossExposure), number($0.netExposure)]
            })
        let trades = csv(
            header: "id,run_id,date,symbol,side,price,weight_before,weight_after,weight_delta,realized_pnl_pct,holding_days,reason,quantity,partial",
            rows: data.trades.lazy.map {
                [$0.id, $0.runId, $0.date, $0.symbol, $0.side, number($0.price), number($0.weightBefore),
                 number($0.weightAfter), number($0.weightDelta), number($0.realizedPnlPct), $0.holdingDays.map(String.init) ?? "",
                 $0.reason, number($0.quantity), $0.partial.map(String.init) ?? ""]
            })
        let monthly = csv(
            header: "year,month,return,benchmark_return,excess,bars,partial",
            rows: data.analytics.monthlyReturns.lazy.map {
                [String($0.year), String($0.month), number($0.strategyReturn), number($0.benchmarkReturn),
                 number($0.excess), String($0.bars), String($0.partial)]
            })
        return CSVFiles(equity: equity, trades: trades, monthly: monthly)
    }

    private static func csv(header: String, rows: some Sequence<[String]>) -> Data {
        var data = Data((header + "\r\n").utf8)
        for row in rows {
            let fields = row.map { value in
                guard value.utf8.contains(where: { $0 == 34 || $0 == 44 || $0 == 10 || $0 == 13 }) else { return value }
                return "\"" + value.replacingOccurrences(of: "\"", with: "\"\"") + "\""
            }
            data.append(contentsOf: (fields.joined(separator: ",") + "\r\n").utf8)
        }
        return data
    }
}
