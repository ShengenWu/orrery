import SwiftUI
import Foundation

struct Hypothesis: Codable, Identifiable {
    enum Status: String, Codable {
        case draft, active, supported, rejected, archived

        var label: String {
            switch self {
            case .draft: return String(localized: "草稿")
            case .active: return String(localized: "活跃")
            case .supported: return String(localized: "获支持")
            case .rejected: return String(localized: "已否决")
            case .archived: return String(localized: "已归档")
            }
        }
    }

    let id: String
    let title: String
    let statement: String
    let family: String
    let status: Status
    let oosBudget: UInt64
    let oosUsed: UInt64
    let createdBy: String
    let createdAt: String

    enum CodingKeys: String, CodingKey {
        case id, title, statement, family, status
        case oosBudget = "oos_budget"
        case oosUsed = "oos_used"
        case createdBy = "created_by"
        case createdAt = "created_at"
    }
}

struct WorkspaceInfo: Codable, Hashable {
    let name: String
    let rootDir: String
    let baseCurrency: String
    let defaultUniverse: String?
    let registryPath: String
    var sources: [SourceInfo]
    let universes: [UniverseInfo]
    let markets: [MarketInfo]
    var trust: WorkspaceTrustInfo? = nil

    enum CodingKeys: String, CodingKey {
        case name, sources, universes, markets, trust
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

enum WorkspaceTrustReason: String, Codable, Hashable {
    case neverTrusted = "never_trusted"
    case registryChanged = "registry_changed"
}

struct CustomAdapterCommand: Codable, Hashable, Identifiable {
    let sourceId: String
    let adapterPath: String
    let argv: [String]
    let dataPath: String

    var id: String { sourceId }

    enum CodingKeys: String, CodingKey {
        case argv
        case sourceId = "source_id"
        case adapterPath = "adapter_path"
        case dataPath = "data_path"
    }
}

struct WorkspaceTrustInfo: Codable, Hashable {
    let trusted: Bool
    let hasLocalRegistry: Bool
    let registrySha256: String?
    let reason: WorkspaceTrustReason?
    let customAdapters: [CustomAdapterCommand]

    var statusLabel: String {
        if trusted { return String(localized: "已信任") }
        return reason == .registryChanged ? String(localized: "注册表已变更") : String(localized: "未信任")
    }

    enum CodingKeys: String, CodingKey {
        case trusted, reason
        case hasLocalRegistry = "has_local_registry"
        case registrySha256 = "registry_sha256"
        case customAdapters = "custom_adapters"
    }

    init(from decoder: any Decoder) throws {
        let fields = try decoder.container(keyedBy: CodingKeys.self)
        trusted = try fields.decode(Bool.self, forKey: .trusted)
        hasLocalRegistry = try fields.decode(Bool.self, forKey: .hasLocalRegistry)
        registrySha256 = try fields.decodeIfPresent(String.self, forKey: .registrySha256)
        reason = try fields.decodeIfPresent(WorkspaceTrustReason.self, forKey: .reason)
        customAdapters = try fields.decodeIfPresent([CustomAdapterCommand].self, forKey: .customAdapters) ?? []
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

enum SourceStatus: String, Codable, Hashable {
    case active, conflict, unavailable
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
    let categoricalFields: [String]?
    let naturalOrder: String?
    let memberships: [String]
    let coverage: Coverage?
    let error: String?
    let status: SourceStatus
    let statusDetail: String?
    let conflictingFields: [String]

    enum CodingKeys: String, CodingKey {
        case id, name, market, frequency, timezone, currency, adjustment, path, adapter, fields, memberships, coverage, error
        case status
        case categoricalFields = "categorical_fields"
        case naturalOrder = "natural_order"
        case statusDetail = "status_detail"
        case conflictingFields = "conflicting_fields"
    }

    init(from decoder: Decoder) throws {
        let values = try decoder.container(keyedBy: CodingKeys.self)
        id = try values.decode(String.self, forKey: .id)
        name = try values.decode(String.self, forKey: .name)
        market = try values.decode(String.self, forKey: .market)
        frequency = try values.decode(String.self, forKey: .frequency)
        timezone = try values.decode(String.self, forKey: .timezone)
        currency = try values.decode(String.self, forKey: .currency)
        adjustment = try values.decode(String.self, forKey: .adjustment)
        path = try values.decode(String.self, forKey: .path)
        adapter = try values.decode(String.self, forKey: .adapter)
        fields = try values.decode([String].self, forKey: .fields)
        categoricalFields = try values.decodeIfPresent([String].self, forKey: .categoricalFields)
        naturalOrder = try values.decodeIfPresent(String.self, forKey: .naturalOrder)
        memberships = try values.decode([String].self, forKey: .memberships)
        coverage = try values.decodeIfPresent(Coverage.self, forKey: .coverage)
        error = try values.decodeIfPresent(String.self, forKey: .error)
        status = try values.decodeIfPresent(SourceStatus.self, forKey: .status) ?? .active
        statusDetail = try values.decodeIfPresent(String.self, forKey: .statusDetail)
        conflictingFields = try values.decodeIfPresent([String].self, forKey: .conflictingFields) ?? []
    }

    var isActive: Bool { status == .active }

    var adjustmentLabel: String {
        switch adjustment {
        case "raw": return String(localized: "不复权")
        case "split": return String(localized: "拆股调整")
        case "total_return": return String(localized: "全收益")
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
        case "static": return String(localized: "固定列表")
        case "membership": return String(localized: "时点成分")
        case "all": return String(localized: "全部标的")
        default: return kind
        }
    }
}

enum JSONValue: Codable, Hashable {
    case object([String: JSONValue])
    case array([JSONValue])
    case string(String)
    case integer(Int64)
    case unsignedInteger(UInt64)
    case number(Double)
    case bool(Bool)
    case null

    init(from decoder: Decoder) throws {
        let value = try decoder.singleValueContainer()
        if value.decodeNil() { self = .null }
        else if let item = try? value.decode(Bool.self) { self = .bool(item) }
        else if let item = try? value.decode(Int64.self) { self = .integer(item) }
        else if let item = try? value.decode(UInt64.self) { self = .unsignedInteger(item) }
        else if let item = try? value.decode(Double.self) { self = .number(item) }
        else if let item = try? value.decode(String.self) { self = .string(item) }
        else if let item = try? value.decode([JSONValue].self) { self = .array(item) }
        else { self = .object(try value.decode([String: JSONValue].self)) }
    }

    func encode(to encoder: Encoder) throws {
        var value = encoder.singleValueContainer()
        switch self {
        case .object(let item): try value.encode(item)
        case .array(let item): try value.encode(item)
        case .string(let item): try value.encode(item)
        case .integer(let item): try value.encode(item)
        case .unsignedInteger(let item): try value.encode(item)
        case .number(let item): try value.encode(item)
        case .bool(let item): try value.encode(item)
        case .null: try value.encodeNil()
        }
    }

    var object: [String: JSONValue]? {
        if case .object(let value) = self { return value }
        return nil
    }

    var array: [JSONValue]? {
        if case .array(let value) = self { return value }
        return nil
    }

    var string: String? {
        if case .string(let value) = self { return value }
        return nil
    }

    var double: Double? {
        switch self {
        case .integer(let value): return Double(value)
        case .unsignedInteger(let value): return Double(value)
        case .number(let value): return value
        default: return nil
        }
    }

    var positiveInt: Int? {
        guard case .integer(let value) = self, value > 0 else { return nil }
        return Int(exactly: value)
    }

    var isPresent: Bool {
        switch self {
        case .null: return false
        case .array(let values): return !values.isEmpty
        default: return true
        }
    }
}

typealias ExecutionOverrides = [String: JSONValue]

struct ExecutionConfig: Codable, Hashable {
    let signalLagBars: Int
    let fillPrice: String
    let commissionBps: Double
    let slippageBps: Double
    let spreadBps: Double
    let cashRateAnnual: Double?
    let account: JSONValue?
    let constraints: JSONValue?

    enum CodingKeys: String, CodingKey {
        case signalLagBars = "signal_lag_bars"
        case fillPrice = "fill_price"
        case commissionBps = "commission_bps"
        case slippageBps = "slippage_bps"
        case spreadBps = "spread_bps"
        case cashRateAnnual = "cash_rate_annual"
        case account, constraints
    }

    var totalCostBps: Double { commissionBps + slippageBps + spreadBps }

    var fillTimingLabel: String {
        if fillPrice == "vwap_next" {
            return signalLagBars == 1 ? String(localized: "次根均价") : String(localized: "滞后 \(signalLagBars) 根均价")
        }
        switch (signalLagBars, fillPrice == "next_close") {
        case (1, true): return String(localized: "次根收盘")
        case (1, false): return String(localized: "次根开盘")
        case (_, true): return String(localized: "滞后 \(signalLagBars) 根收盘")
        case (_, false): return String(localized: "滞后 \(signalLagBars) 根开盘")
        }
    }

    var summaryLabel: String {
        String(localized: "\(fillTimingLabel)，摩擦 \(QB.num(totalCostBps, digits: 0)) bp")
    }
}

struct SignalWeight: Codable, Hashable {
    let factorId: String
    let weight: Double

    enum CodingKeys: String, CodingKey {
        case factorId = "factor_id"
        case weight
    }
}

struct SelectionRuleSpec: Codable, Hashable {
    let type: String
    let n: Int?
    let pct: Double?
    let minScore: Double?
    let entryN: Int?
    let keepN: Int?

    enum CodingKeys: String, CodingKey {
        case type, n, pct
        case minScore = "min_score"
        case entryN = "entry_n"
        case keepN = "keep_n"
    }

    var label: String {
        switch type {
        case "top_n": return String(localized: "Top \(n ?? 0)")
        case "top_n_buffer": return String(localized: "Top \(entryN ?? 0)（留 \(keepN ?? 0)）")
        case "top_pct": return String(localized: "前 \(QB.pct(pct ?? 0, digits: 0))")
        case "threshold": return String(localized: "阈值 ≥ \(QB.num(minScore ?? 0))")
        default: return type
        }
    }
}

struct RebalanceScheduleSpec: Codable, Hashable {
    let type: String
    let n: Int?
    let period: String?
    let nthBar: Int?

    enum CodingKeys: String, CodingKey {
        case type, n, period
        case nthBar = "nth_bar"
    }

    var editableBarKey: String? {
        switch type {
        case "every_n_bars" where n != nil: return "n"
        case "calendar" where nthBar != nil: return "nth_bar"
        default: return nil
        }
    }
}

struct RebalanceConfigSpec: Codable, Hashable {
    let schedule: RebalanceScheduleSpec
    let driftTrigger: Double?
    let minTradeWeight: Double?

    enum CodingKeys: String, CodingKey {
        case schedule
        case driftTrigger = "drift_trigger"
        case minTradeWeight = "min_trade_weight"
    }
}

struct PortfolioConfigSpec: Codable, Hashable {
    let direction: String?
    let selection: SelectionRuleSpec?
    let filters: [String]?
    let weighting: String?
    let rebalance: String?
    let rebalanceConfig: RebalanceConfigSpec?
    let maxPositionWeight: Double?
    let allowLeverage: Bool?

    enum CodingKeys: String, CodingKey {
        case direction, selection, filters, weighting, rebalance
        case rebalanceConfig = "rebalance_config"
        case maxPositionWeight = "max_position_weight"
        case allowLeverage = "allow_leverage"
    }

    var weightingLabel: String {
        switch weighting {
        case "equal": return String(localized: "等权")
        case "inv_vol20d": return String(localized: "20日低波加权")
        case "signal_proportional": return String(localized: "信号强度加权")
        default: return weighting ?? "—"
        }
    }

    var rebalanceLabel: String {
        switch rebalance {
        case "daily": return String(localized: "每日调仓")
        case "weekly_mon": return String(localized: "每周一调仓")
        case "monthly_first": return String(localized: "每月首日调仓")
        default: return rebalance ?? "—"
        }
    }

    var directionLabel: String {
        guard let direction else { return "—" }
        return direction == "long_short" ? String(localized: "多空") : String(localized: "纯多头")
    }
}

struct StrategySpecSummary: Codable, Hashable {
    let specVersion: Int?
    let timeframe: String?
    let id: String
    let name: String
    let signals: [SignalWeight]
    let portfolio: PortfolioConfigSpec
    let json: [String: JSONValue]

    enum CodingKeys: String, CodingKey {
        case id, name, signals, portfolio, timeframe
        case specVersion = "spec_version"
    }

    init(from decoder: Decoder) throws {
        let fields = try decoder.container(keyedBy: CodingKeys.self)
        specVersion = try fields.decodeIfPresent(Int.self, forKey: .specVersion)
        timeframe = try fields.decodeIfPresent(String.self, forKey: .timeframe)
        id = try fields.decode(String.self, forKey: .id)
        name = try fields.decode(String.self, forKey: .name)
        signals = try fields.decodeIfPresent([SignalWeight].self, forKey: .signals) ?? []
        portfolio = try fields.decode(PortfolioConfigSpec.self, forKey: .portfolio)
        json = try decoder.singleValueContainer().decode([String: JSONValue].self)
    }

    func encode(to encoder: Encoder) throws {
        var value = encoder.singleValueContainer()
        try value.encode(json)
    }

    var executionOverrides: ExecutionOverrides { json["execution_overrides"]?.object ?? [:] }

    var rankSelection: [String: JSONValue]? {
        guard let selection = json["portfolio"]?.object?["select"]?.object,
              selection["type"]?.string == "rank" else { return nil }
        return selection
    }

    var readOnlySandboxTags: [String] {
        let fields = json["portfolio"]?.object ?? [:]
        var tags: [String] = []
        if specVersion == 2 { tags.append("V2") }
        if json["subprocess"]?.isPresent == true { tags.append(String(localized: "子进程（只读）")) }
        if fields["select"]?.object?["type"]?.string == "rule" { tags.append(String(localized: "规则选股（只读）")) }
        if fields["sizing"]?.isPresent == true { tags.append(String(localized: "仓位计算（只读）")) }
        if fields["budget"]?.isPresent == true { tags.append(String(localized: "预算（只读）")) }
        if fields["scale"]?.isPresent == true { tags.append(String(localized: "加减仓（只读）")) }
        if fields["exit"]?.isPresent == true { tags.append(String(localized: "离场（只读）")) }
        if fields["overlay"]?.isPresent == true { tags.append(String(localized: "敞口调节（只读）")) }
        if executionOverrides["account"]?.isPresent == true { tags.append(String(localized: "账户（只读）")) }
        if executionOverrides["constraints"]?.isPresent == true { tags.append(String(localized: "市场约束（只读）")) }
        return tags
    }

    func sandboxStrategy(
        name: String, parentRunId: String, changeNote: String, signals: [JSONValue]?,
        topN: Int, shortTopN: Int, weighting: String, rebalance: String, rebalanceBar: Int, slippage: Double
    ) -> [String: JSONValue] {
        var strategy = json
        var portfolio = json["portfolio"]?.object ?? [:]
        if var rank = rankSelection {
            for (side, n) in [("long", topN), ("short", shortTopN)] {
                if var rule = rank[side]?.object, rule["type"]?.string == "top_n" {
                    rule["n"] = .integer(Int64(n))
                    rank[side] = .object(rule)
                }
            }
            portfolio["select"] = .object(rank)
        } else if specVersion != 2 {
            if var selection = portfolio["selection"]?.object, selection["type"]?.string == "top_n" {
                selection["n"] = .integer(Int64(topN))
                portfolio["selection"] = .object(selection)
            }
            if self.portfolio.weighting != nil { portfolio["weighting"] = .string(weighting) }
        }
        if var config = portfolio["rebalance_config"]?.object, var schedule = config["schedule"]?.object {
            if let key = self.portfolio.rebalanceConfig?.schedule.editableBarKey {
                schedule[key] = .integer(Int64(rebalanceBar))
                config["schedule"] = .object(schedule)
                portfolio["rebalance_config"] = .object(config)
            }
        } else if specVersion != 2 && self.portfolio.rebalance != nil {
            portfolio["rebalance"] = .string(rebalance)
        }
        var overrides = executionOverrides
        overrides["slippage_bps"] = .number(slippage)
        strategy["execution_overrides"] = .object(overrides)
        strategy["portfolio"] = .object(portfolio)
        strategy["name"] = .string(name)
        strategy["parent_run_id"] = .string(parentRunId)
        strategy["change_note"] = .string(changeNote)
        strategy["created_by"] = .string("human:sandbox")
        if let signals { strategy["signals"] = .array(signals) }
        return strategy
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
    var expression: String? = nil
    var path: String? = nil
    var dateCol: String? = nil
    var symbolCol: String? = nil
    var valueCol: String? = nil

    enum CodingKeys: String, CodingKey {
        case type, expression, path
        case dateCol = "date_col"
        case symbolCol = "symbol_col"
        case valueCol = "value_col"
    }
}

struct FactorSpec: Codable, Identifiable, Hashable {
    let id: String
    let name: String
    let version: String
    let category: String?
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

    var categoryTag: String { category ?? "custom" }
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

struct RunDsr: Decodable {
    struct Estimate: Decodable {
        let nTrials: Int
        let srZero: Double
        let dsr: Double?
        let reason: String?

        enum CodingKeys: String, CodingKey {
            case nTrials = "n_trials", srZero = "sr_zero", dsr, reason
        }
    }

    let runId: String
    let segment: String
    let family: Estimate
    let global: Estimate
    let effectiveDsr: Double?
    let reason: String?

    enum CodingKeys: String, CodingKey {
        case runId = "run_id", segment, reason
        case family = "family_dsr", global = "global_dsr", effectiveDsr = "effective_dsr"
    }
}

struct BacktestRunSummary: Codable, Identifiable, Hashable {
    var id: String { runId }
    let runId: String
    let strategyId: String
    let strategyName: String
    let universeId: String?
    let sourceId: String?
    let timeframe: String?
    let window: RunWindow?
    let benchmark: String?
    let execution: ExecutionConfig?
    let parentRunId: String?
    let sweepId: String?
    let purpose: String?
    let hypothesisId: String?
    let changeNote: String
    let createdAt: String
    let createdBy: String
    let verdict: String
    let verdictReason: String
    let snoopingGuard: SnoopingGuard
    let metrics: RunMetricsBundle
    let costSensitivity: [CostSensitivityPoint]
    let yearlyReturns: [YearlyReturnRow]
    let spec: StrategySpecSummary?
    /// Set for runs imported from outside the engine.
    let origin: RunOrigin?
    struct Assumptions: Codable, Hashable {
        let known_limitations: [String]?
    }
    var executionAssumptions: Assumptions?

    enum CodingKeys: String, CodingKey {
        case runId = "run_id"
        case strategyId = "strategy_id"
        case strategyName = "strategy_name"
        case universeId = "universe_id"
        case sourceId = "source_id"
        case window, benchmark, execution, spec, timeframe
        case parentRunId = "parent_run_id"
        case sweepId = "sweep_id"
        case purpose
        case hypothesisId = "hypothesis_id"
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
        case executionAssumptions = "execution_assumptions"
    }
}

struct BacktestPreview: Codable, Hashable {
    let summary: BacktestRunSummary
    let equityCurve: [EquityPoint]

    enum CodingKeys: String, CodingKey {
        case summary
        case equityCurve = "equity_curve"
    }
}

struct RunOrigin: Codable, Hashable {
    let kind: String
    let path: String
    let report: String?

    var explanation: String {
        kind == "weights"
            ? String(localized: "外部研究的逐日目标仓位，由引擎在已注册数据源上按当前执行规则回放：净值、交易、成本敏感性都是引擎算的。")
            : String(localized: "外部研究只有净值序列，引擎只重算了指标；没有持仓，所以没有交易记录和成本敏感性。")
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
    let cash: Double?
    let marginUsed: Double?
    let netExposure: Double?

    enum CodingKeys: String, CodingKey {
        case date, equity, drawdown
        case benchmarkEquity = "benchmark_equity"
        case benchmarkDrawdown = "benchmark_drawdown"
        case dailyReturn = "daily_return"
        case grossExposure = "gross_exposure"
        case cash
        case marginUsed = "margin_used"
        case netExposure = "net_exposure"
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
    let quantity: Double?
    let partial: Bool?

    enum CodingKeys: String, CodingKey {
        case id, date, symbol, side, price, reason, quantity, partial
        case runId = "run_id"
        case weightBefore = "weight_before"
        case weightAfter = "weight_after"
        case weightDelta = "weight_delta"
        case realizedPnlPct = "realized_pnl_pct"
        case holdingDays = "holding_days"
    }
}

struct RunSymbolSummary: Codable, Identifiable, Hashable {
    let symbol: String
    let tradeCount: Int
    let closedCount: Int
    let winRate: Double?
    let cumRealizedPnl: Double?
    let endingWeight: Double

    var id: String { symbol }

    enum CodingKeys: String, CodingKey {
        case symbol
        case tradeCount = "trade_count"
        case closedCount = "closed_count"
        case winRate = "win_rate"
        case cumRealizedPnl = "cum_realized_pnl"
        case endingWeight = "ending_weight"
    }

    /// For rows fetched in PnL order, stable count sorting preserves the server's PnL and symbol tie-breaks.
    static func orderedByTradeCount(_ pnlOrderedRows: [Self]) -> [Self] {
        pnlOrderedRows.sorted { $0.tradeCount > $1.tradeCount }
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
    struct Point: Codable, Hashable {
        let date: String
        let value: Double?
    }

    let id: String
    let name: String
    let points: [Point]
}

struct ChartBundle: Codable, Hashable {
    let sourceId: String
    /// Daily and weekly candles use dates, native 4h uses RFC3339, and finer intraday uses UTC epoch seconds.
    var frequency: String = "1d"
    var timezone: String = "America/New_York"
    let symbol: String
    let runId: String?
    var candles: [OhlcvBar]
    var segmentBreak: SegmentBreak?
    var disputedRanges: [[String]]?
    let trades: [TradeRecord]
    var totalTrades: Int?
    let annotations: [ChartAnnotation]
    let overlays: [SubSeries]
    let subSeries: [SubSeries]

    init(segment: SegmentChart, symbol: String, timezone: String) {
        sourceId = segment.source
        frequency = segment.timeframe
        self.timezone = timezone
        self.symbol = symbol
        runId = nil
        candles = segment.candles
        disputedRanges = segment.disputed_ranges
        trades = []
        annotations = []
        overlays = []
        subSeries = segment.sub_series
    }

    var isIntraday: Bool { !frequency.isEmpty && frequency != "1d" && frequency != "1w" }

    enum CodingKeys: String, CodingKey {
        case symbol, candles, trades, annotations, overlays, frequency, timezone, segmentBreak, disputedRanges
        case sourceId = "source_id"
        case runId = "run_id"
        case totalTrades = "total_trades"
        case subSeries = "sub_series"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        sourceId = try c.decode(String.self, forKey: .sourceId)
        frequency = try c.decodeIfPresent(String.self, forKey: .frequency) ?? "1d"
        timezone = try c.decodeIfPresent(String.self, forKey: .timezone) ?? "America/New_York"
        symbol = try c.decode(String.self, forKey: .symbol)
        runId = try c.decodeIfPresent(String.self, forKey: .runId)
        segmentBreak = try c.decodeIfPresent(SegmentBreak.self, forKey: .segmentBreak)
        disputedRanges = try c.decodeIfPresent([[String]].self, forKey: .disputedRanges)
        candles = try c.decode([OhlcvBar].self, forKey: .candles)
        trades = try c.decode([TradeRecord].self, forKey: .trades)
        totalTrades = try c.decodeIfPresent(Int.self, forKey: .totalTrades)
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

/// The four primary workspaces at the top of the sidebar. Appearance and engine connection live in Settings.
enum SidebarTab: String, CaseIterable, Identifiable {
    case factors = "factors"
    case strategies = "strategies"
    case chart = "chart"
    case data = "data"

    var id: String { rawValue }

    /// Accepts the names older Agents and app versions used ("overview" / "lineage" were run views).
    init?(agentName: String) {
        switch agentName {
        case "overview", "lineage", "runs", "backtests": self = .strategies
        case "sources", "universes", "data": self = .data
        default: self.init(rawValue: agentName)
        }
    }

    var title: String {
        switch self {
        case .factors: return String(localized: "因子")
        case .strategies: return String(localized: "策略")
        case .chart: return String(localized: "K 线")
        case .data: return String(localized: "数据")
        }
    }

    var systemImage: String {
        switch self {
        case .factors: return "function"
        case .strategies: return "chart.line.uptrend.xyaxis"
        case .chart: return "chart.bar.xaxis"
        case .data: return "cylinder.split.1x2"
        }
    }

    var shortcut: KeyEquivalent {
        switch self {
        case .factors: return "1"
        case .strategies: return "2"
        case .chart: return "3"
        case .data: return "4"
        }
    }
}
