import SwiftUI
import Foundation

struct WorkspaceInfo: Codable, Hashable {
    let name: String
    let rootDir: String
    let baseCurrency: String
    let defaultUniverse: String?
    let registryPath: String
    let sources: [SourceInfo]
    let universes: [UniverseInfo]
    let markets: [MarketInfo]

    enum CodingKeys: String, CodingKey {
        case name, sources, universes, markets
        case rootDir = "root_dir"
        case baseCurrency = "base_currency"
        case defaultUniverse = "default_universe"
        case registryPath = "registry_path"
    }

    func universe(_ id: String?) -> UniverseInfo? {
        guard let id else { return nil }
        return universes.first(where: { $0.id == id })
    }

    func source(_ id: String?) -> SourceInfo? {
        guard let id else { return nil }
        return sources.first(where: { $0.id == id })
    }

    func market(_ m: String?) -> MarketInfo? {
        markets.first(where: { $0.market == m })
    }
}

struct Coverage: Codable, Hashable {
    let symbols: Int
    let dateRange: [String]

    enum CodingKeys: String, CodingKey {
        case symbols
        case dateRange = "date_range"
    }
}

/// A registered data source: raw data read in place through an adapter.
struct SourceInfo: Codable, Identifiable, Hashable {
    let id: String
    let name: String
    let market: String
    let frequency: String
    let timezone: String
    let currency: String
    let adjustment: String
    let path: String
    let adapter: String
    let fields: [String]
    let naturalOrder: String?
    let memberships: [String]
    let coverage: Coverage?
    let error: String?

    enum CodingKeys: String, CodingKey {
        case id, name, market, frequency, timezone, currency, adjustment, path, adapter, fields, memberships, coverage, error
        case naturalOrder = "natural_order"
    }

    var adjustmentLabel: String {
        switch adjustment {
        case "raw": return "不复权"
        case "split": return "拆股调整"
        case "total_return": return "全收益"
        default: return adjustment
        }
    }
}

struct UniverseInfo: Codable, Identifiable, Hashable {
    let id: String
    let name: String
    let market: String
    let kind: String
    let source: String?
    let membership: String?
    let symbols: [String]

    var kindLabel: String {
        switch kind {
        case "static": return "固定列表"
        case "membership": return "时点成分"
        case "all": return "全部标的"
        default: return kind
        }
    }
}

struct ExecutionConfig: Codable, Hashable {
    let signalLagBars: Int
    let fillPrice: String
    let commissionBps: Double
    let slippageBps: Double
    let spreadBps: Double

    enum CodingKeys: String, CodingKey {
        case signalLagBars = "signal_lag_bars"
        case fillPrice = "fill_price"
        case commissionBps = "commission_bps"
        case slippageBps = "slippage_bps"
        case spreadBps = "spread_bps"
    }
}

struct MarketInfo: Codable, Hashable {
    let market: String
    let primarySource: String?
    let defaultBenchmark: String
    let execution: ExecutionConfig

    enum CodingKeys: String, CodingKey {
        case market, execution
        case primarySource = "primary_source"
        case defaultBenchmark = "default_benchmark"
    }
}

struct InstrumentInfo: Codable, Identifiable, Hashable {
    let id: String
    let sourceId: String
    let start: String
    let end: String
    let name: String?
    let kind: String?

    enum CodingKeys: String, CodingKey {
        case id, start, end, name, kind
        case sourceId = "source_id"
    }
}

struct SampleRead: Codable, Hashable {
    let what: String
    let rows: Int
    let millis: Int
}

/// Result of checking a source end to end (registration or 重新校验).
struct ValidationReport: Codable, Hashable {
    let sourceId: String
    let ok: Bool
    let instruments: Int
    let samples: [SampleRead]
    let errors: [String]
    let warnings: [String]

    enum CodingKeys: String, CodingKey {
        case ok, instruments, samples, errors, warnings
        case sourceId = "source_id"
    }
}

struct RunWindow: Codable, Hashable {
    let inSample: [String]
    let outOfSample: [String]

    enum CodingKeys: String, CodingKey {
        case inSample = "in_sample"
        case outOfSample = "out_of_sample"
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
    /// Derived by the engine for DSL factors: fields the expression reads.
    var requires: [String]? = nil
    /// `time_series` (any single instrument) or `cross_sectional` (needs a universe).
    var scope: String? = nil

    enum CodingKeys: String, CodingKey {
        case id, name, version, category, source, tags, description, requires, scope
        case createdBy = "created_by"
    }

    var isCrossSectional: Bool { scope != "time_series" }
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

struct ReadCacheStats: Codable, Hashable {
    let path: String
    let files: Int
    let bytes: Int64
    let maxBytes: Int64

    enum CodingKeys: String, CodingKey {
        case path, files, bytes
        case maxBytes = "max_bytes"
    }
}

struct FactorCorrelation: Codable, Hashable {
    let factorIds: [String]
    let universeId: String
    let sourceId: String
    let window: [String]
    let forwardDays: Int
    let sampleDates: Int
    let valueCorr: [[Double?]]
    let icCorr: [[Double?]]
    let meanRankIc: [Double]

    enum CodingKeys: String, CodingKey {
        case factorIds = "factor_ids"
        case universeId = "universe_id"
        case sourceId = "source_id"
        case window
        case forwardDays = "forward_days"
        case sampleDates = "sample_dates"
        case valueCorr = "value_corr"
        case icCorr = "ic_corr"
        case meanRankIc = "mean_rank_ic"
    }
}

struct FactorEvaluation: Codable, Hashable {
    let factorId: String
    let universeId: String
    let sourceId: String
    let window: [String]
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
        case universeId = "universe_id"
        case sourceId = "source_id"
        case window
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
    let universeId: String?
    let sourceId: String?
    let window: RunWindow?
    let benchmark: String?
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
    /// Set for runs imported from outside the engine.
    let origin: RunOrigin?

    /// Second line under a run's name: where it came from.
    var originLabel: String {
        switch origin?.kind {
        case "weights": return "导入 · 引擎回放权重"
        case "equity": return "导入 · 仅净值"
        default: return createdBy
        }
    }

    enum CodingKeys: String, CodingKey {
        case runId = "run_id"
        case strategyId = "strategy_id"
        case strategyName = "strategy_name"
        case universeId = "universe_id"
        case sourceId = "source_id"
        case window, benchmark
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
        case origin
    }
}

struct RunOrigin: Codable, Hashable {
    let kind: String
    let path: String
    let report: String?

    var explanation: String {
        kind == "weights"
            ? "外部研究的逐日目标仓位，由引擎在已注册数据源上按当前执行规则回放：净值、交易、成本敏感性都是引擎算的。"
            : "外部研究只有净值序列，引擎只重算了指标；没有持仓，所以没有交易记录和成本敏感性。"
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
    let sourceId: String
    /// `1d`, or `1m` / `5m` / `1h` (candle time = UTC epoch seconds).
    var frequency: String = "1d"
    let symbol: String
    let runId: String?
    let candles: [OhlcvBar]
    let trades: [TradeRecord]
    let annotations: [ChartAnnotation]
    let overlays: [SubSeries]
    let subSeries: [SubSeries]

    var isIntraday: Bool { frequency != "1d" }

    enum CodingKeys: String, CodingKey {
        case symbol, candles, trades, annotations, overlays, frequency
        case sourceId = "source_id"
        case runId = "run_id"
        case subSeries = "sub_series"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        sourceId = try c.decode(String.self, forKey: .sourceId)
        frequency = try c.decodeIfPresent(String.self, forKey: .frequency) ?? "1d"
        symbol = try c.decode(String.self, forKey: .symbol)
        runId = try c.decodeIfPresent(String.self, forKey: .runId)
        candles = try c.decode([OhlcvBar].self, forKey: .candles)
        trades = try c.decode([TradeRecord].self, forKey: .trades)
        annotations = try c.decode([ChartAnnotation].self, forKey: .annotations)
        overlays = try c.decode([SubSeries].self, forKey: .overlays)
        subSeries = try c.decode([SubSeries].self, forKey: .subSeries)
    }
}

struct UiContext: Codable, Hashable {
    var activeTab: String
    var sourceId: String?
    var universeId: String?
    var activeRunId: String?
    var activeFactorId: String?
    var instrumentId: String?
    var visibleRange: [String]?
    var brushedRange: [String]?
    var selectedTradeId: String?
    var updatedAt: String = ""

    enum CodingKeys: String, CodingKey {
        case activeTab = "active_tab"
        case sourceId = "source_id"
        case universeId = "universe_id"
        case instrumentId = "instrument_id"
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
    let sourceId: String?
    let runId: String?
    let factorId: String?
    let instrumentId: String?
    let visibleRange: [String]?
    let highlightTradeId: String?
    let message: String?
    let compareFactorIds: [String]?
    let compareRunIds: [String]?

    enum CodingKeys: String, CodingKey {
        case tab, message
        case compareFactorIds = "compare_factor_ids"
        case compareRunIds = "compare_run_ids"
        case sourceId = "source_id"
        case instrumentId = "instrument_id"
        case runId = "run_id"
        case factorId = "factor_id"
        case visibleRange = "visible_range"
        case highlightTradeId = "highlight_trade_id"
    }
}

/// The three objects the app is about. Data, connection and Agent settings live in the Settings window.
enum SidebarTab: String, CaseIterable, Identifiable {
    case factors = "factors"
    case strategies = "strategies"
    case chart = "chart"

    var id: String { rawValue }

    /// Accepts the names older Agents and app versions used ("overview" / "lineage" were run views).
    init?(agentName: String) {
        switch agentName {
        case "overview", "lineage", "runs", "backtests": self = .strategies
        default: self.init(rawValue: agentName)
        }
    }

    var title: String {
        switch self {
        case .factors: return "因子"
        case .strategies: return "策略"
        case .chart: return "K 线"
        }
    }

    var systemImage: String {
        switch self {
        case .factors: return "function"
        case .strategies: return "chart.line.uptrend.xyaxis"
        case .chart: return "chart.bar.xaxis"
        }
    }

    var shortcut: KeyEquivalent {
        switch self {
        case .factors: return "1"
        case .strategies: return "2"
        case .chart: return "3"
        }
    }
}
