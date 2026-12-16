import Foundation

struct WorkspaceInfo: Codable, Hashable {
    let name: String
    let rootDir: String
    let baseCurrency: String
    let defaultBenchmark: String
    let datasets: [DatasetInfo]

    enum CodingKeys: String, CodingKey {
        case name
        case rootDir = "root_dir"
        case baseCurrency = "base_currency"
        case defaultBenchmark = "default_benchmark"
        case datasets
    }
}

struct DatasetInfo: Codable, Identifiable, Hashable {
    let id: String
    let name: String
    let frequency: String
    let symbolCount: Int
    let symbols: [String]
    let dateRange: [String]
    let priceAdjusted: Bool
    let hasDividends: Bool

    enum CodingKeys: String, CodingKey {
        case id, name, frequency, symbols
        case symbolCount = "symbol_count"
        case dateRange = "date_range"
        case priceAdjusted = "price_adjusted"
        case hasDividends = "has_dividends"
    }
}

struct FactorSource: Codable, Hashable {
    let type: String
    let expression: String?
    let path: String?
}

struct FactorSpec: Codable, Identifiable, Hashable {
    let id: String
    let name: String
    let version: String
    let category: String
    let source: FactorSource
    let tags: [String]
    let description: String
    let createdBy: String

    enum CodingKeys: String, CodingKey {
        case id, name, version, category, source, tags, description
        case createdBy = "created_by"
    }
}

struct DateValuePoint: Codable, Identifiable, Hashable {
    var id: String { date }
    let date: String
    let value: Double
}

struct QuantileCurve: Codable, Identifiable, Hashable {
    var id: Int { quantile }
    let quantile: Int
    let label: String
    let points: [DateValuePoint]
}

struct FactorEvaluation: Codable, Hashable {
    let factorId: String
    let datasetId: String
    let forwardDays: Int
    let meanIc: Double
    let stdIc: Double
    let icir: Double
    let meanRankIc: Double
    let rankIcir: Double
    let icPositiveRatio: Double
    let avgDailyTurnover: Double
    let quantileCagr: [Double]
    let longShortCagr: Double
    let icSeries: [DateValuePoint]
    let quantileCurves: [QuantileCurve]

    enum CodingKeys: String, CodingKey {
        case factorId = "factor_id"
        case datasetId = "dataset_id"
        case forwardDays = "forward_days"
        case meanIc = "mean_ic"
        case stdIc = "std_ic"
        case icir
        case meanRankIc = "mean_rank_ic"
        case rankIcir = "rank_icir"
        case icPositiveRatio = "ic_positive_ratio"
        case avgDailyTurnover = "avg_daily_turnover"
        case quantileCagr = "quantile_cagr"
        case longShortCagr = "long_short_cagr"
        case icSeries = "ic_series"
        case quantileCurves = "quantile_curves"
    }
}

struct PerformanceMetrics: Codable, Hashable {
    let totalReturn: Double
    let cagr: Double
    let annualVol: Double
    let sharpe: Double
    let sortino: Double
    let maxDd: Double
    let calmar: Double
    let turnoverAnnual: Double
    let winRate: Double
    let tradeCount: Int

    enum CodingKeys: String, CodingKey {
        case totalReturn = "total_return"
        case cagr
        case annualVol = "annual_vol"
        case sharpe, sortino
        case maxDd = "max_dd"
        case calmar
        case turnoverAnnual = "turnover_annual"
        case winRate = "win_rate"
        case tradeCount = "trade_count"
    }
}

struct RunMetricsBundle: Codable, Hashable {
    let full: PerformanceMetrics
    let inSample: PerformanceMetrics
    let outOfSample: PerformanceMetrics
    let benchmarkFull: PerformanceMetrics
    let benchmarkOos: PerformanceMetrics

    enum CodingKeys: String, CodingKey {
        case full
        case inSample = "in_sample"
        case outOfSample = "out_of_sample"
        case benchmarkFull = "benchmark_full"
        case benchmarkOos = "benchmark_oos"
    }
}

struct SnoopingGuard: Codable, Hashable {
    let oosWindow: [String]
    let oosAccessCount: UInt64
    let isTrulyUnseen: Bool
    let complianceWarnings: [String]

    enum CodingKeys: String, CodingKey {
        case oosWindow = "oos_window"
        case oosAccessCount = "oos_access_count"
        case isTrulyUnseen = "is_truly_unseen"
        case complianceWarnings = "compliance_warnings"
    }
}

struct CostSensitivityPoint: Codable, Identifiable, Hashable {
    var id: Double { totalBps }
    let totalBps: Double
    let fullCagr: Double
    let fullSharpe: Double
    let oosCagr: Double
    let oosSharpe: Double

    enum CodingKeys: String, CodingKey {
        case totalBps = "total_bps"
        case fullCagr = "full_cagr"
        case fullSharpe = "full_sharpe"
        case oosCagr = "oos_cagr"
        case oosSharpe = "oos_sharpe"
    }
}

struct YearlyReturnRow: Codable, Identifiable, Hashable {
    var id: Int { year }
    let year: Int
    let strategyReturn: Double
    let benchmarkReturn: Double
    let excessReturn: Double
    let maxDd: Double

    enum CodingKeys: String, CodingKey {
        case year
        case strategyReturn = "strategy_return"
        case benchmarkReturn = "benchmark_return"
        case excessReturn = "excess_return"
        case maxDd = "max_dd"
    }
}

struct BacktestRunSummary: Codable, Identifiable, Hashable {
    var id: String { runId }
    let runId: String
    let strategyId: String
    let strategyName: String
    let datasetId: String
    let parentRunId: String?
    let changeNote: String
    let createdAt: String
    let createdBy: String
    let verdict: String
    let verdictReason: String
    let snoopingGuard: SnoopingGuard
    let metrics: RunMetricsBundle
    let costSensitivity: [CostSensitivityPoint]
    let yearlyReturns: [YearlyReturnRow]

    enum CodingKeys: String, CodingKey {
        case runId = "run_id"
        case strategyId = "strategy_id"
        case strategyName = "strategy_name"
        case datasetId = "dataset_id"
        case parentRunId = "parent_run_id"
        case changeNote = "change_note"
        case createdAt = "created_at"
        case createdBy = "created_by"
        case verdict
        case verdictReason = "verdict_reason"
        case snoopingGuard = "snooping_guard"
        case metrics
        case costSensitivity = "cost_sensitivity"
        case yearlyReturns = "yearly_returns"
    }
}

struct EquityPoint: Codable, Identifiable, Hashable {
    var id: String { date }
    let date: String
    let equity: Double
    let drawdown: Double
    let benchmarkEquity: Double
    let benchmarkDrawdown: Double
    let dailyReturn: Double
    let grossExposure: Double

    enum CodingKeys: String, CodingKey {
        case date, equity, drawdown
        case benchmarkEquity = "benchmark_equity"
        case benchmarkDrawdown = "benchmark_drawdown"
        case dailyReturn = "daily_return"
        case grossExposure = "gross_exposure"
    }
}

struct TradeRecord: Codable, Identifiable, Hashable {
    let id: String
    let runId: String
    let date: String
    let symbol: String
    let side: String
    let price: Double
    let weightBefore: Double
    let weightAfter: Double
    let weightDelta: Double
    let realizedPnlPct: Double?
    let holdingDays: Int?
    let reason: String

    enum CodingKeys: String, CodingKey {
        case id, date, symbol, side, price, reason
        case runId = "run_id"
        case weightBefore = "weight_before"
        case weightAfter = "weight_after"
        case weightDelta = "weight_delta"
        case realizedPnlPct = "realized_pnl_pct"
        case holdingDays = "holding_days"
    }
}

struct OhlcvBar: Codable, Hashable {
    let time: String
    let open: Double
    let high: Double
    let low: Double
    let close: Double
    let volume: Double
    let dividend: Double
}

struct ChartAnnotation: Codable, Identifiable, Hashable {
    let id: String
    let runId: String?
    let symbol: String
    let time: String
    let author: String
    let severity: String
    let title: String
    let body: String
    let createdAt: String

    enum CodingKeys: String, CodingKey {
        case id, symbol, time, author, severity, title, body
        case runId = "run_id"
        case createdAt = "created_at"
    }
}

struct SubSeries: Codable, Identifiable, Hashable {
    let id: String
    let name: String
    let points: [DateValuePoint]
}

struct ChartBundle: Codable, Hashable {
    let datasetId: String
    let symbol: String
    let runId: String?
    let candles: [OhlcvBar]
    let trades: [TradeRecord]
    let annotations: [ChartAnnotation]
    let overlays: [SubSeries]
    let subSeries: [SubSeries]

    enum CodingKeys: String, CodingKey {
        case symbol, candles, trades, annotations, overlays
        case datasetId = "dataset_id"
        case runId = "run_id"
        case subSeries = "sub_series"
    }
}

struct UiContext: Codable, Hashable {
    var activeTab: String
    var activeDatasetId: String?
    var activeRunId: String?
    var activeFactorId: String?
    var symbol: String?
    var visibleRange: [String]?
    var brushedRange: [String]?
    var selectedTradeId: String?
    var updatedAt: String = ""

    enum CodingKeys: String, CodingKey {
        case symbol
        case activeTab = "active_tab"
        case activeDatasetId = "active_dataset_id"
        case activeRunId = "active_run_id"
        case activeFactorId = "active_factor_id"
        case visibleRange = "visible_range"
        case brushedRange = "brushed_range"
        case selectedTradeId = "selected_trade_id"
        case updatedAt = "updated_at"
    }
}

struct UiFocusCommand: Codable, Hashable {
    let tab: String?
    let datasetId: String?
    let runId: String?
    let factorId: String?
    let symbol: String?
    let visibleRange: [String]?
    let highlightTradeId: String?
    let message: String?

    enum CodingKeys: String, CodingKey {
        case tab, symbol, message
        case datasetId = "dataset_id"
        case runId = "run_id"
        case factorId = "factor_id"
        case visibleRange = "visible_range"
        case highlightTradeId = "highlight_trade_id"
    }
}

enum SidebarTab: String, CaseIterable, Identifiable {
    case overview = "overview"
    case factors = "factors"
    case strategies = "strategies"
    case chart = "chart"
    case lineage = "lineage"

    var id: String { rawValue }

    var title: String {
        switch self {
        case .overview: return "Overview"
        case .factors: return "Factors"
        case .strategies: return "Strategies"
        case .chart: return "Chart & Replay"
        case .lineage: return "Lineage"
        }
    }

    var systemImage: String {
        switch self {
        case .overview: return "gauge.with.dots.needle.33percent"
        case .factors: return "function"
        case .strategies: return "chart.line.uptrend.xyaxis"
        case .chart: return "chart.bar.xaxis"
        case .lineage: return "point.3.connected.trianglepath.dotted"
        }
    }
}
