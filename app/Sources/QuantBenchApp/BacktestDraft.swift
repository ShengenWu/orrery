import Foundation

/// The editable half of a new backtest. Every rule the form cannot edit stays in `base` and is sent unchanged.
struct BacktestDraft {
    struct Signal: Identifiable, Equatable {
        var id: String { factorId }
        let factorId: String
        var weight: Double
    }

    let base: StrategySpecSummary
    let parentRunId: String?
    var name: String
    var signals: [Signal]
    var topN: Int
    var shortTopN: Int
    var weighting: String
    var maxPositionWeight: Double
    var rebalance: String
    var rebalanceBar: Int
    /// `nil` follows the market preset.
    var slippage: Double?

    /// Imported runs and subprocess strategies cannot be rebuilt from a spec, so a new run starts from the defaults.
    static func canInherit(_ run: BacktestRunSummary) -> Bool {
        run.origin == nil && run.spec != nil && run.spec?.json["subprocess"]?.isPresent != true
    }

    init(run: BacktestRunSummary?, factorIds: [String]) {
        if let run, Self.canInherit(run), let spec = run.spec {
            self.init(spec: spec, name: run.strategyName, parentRunId: run.runId)
        } else {
            let preferred = ["mom_20_vol_adj", "donchian_80_pos"].filter(factorIds.contains)
            let ids = preferred.isEmpty ? Array(factorIds.prefix(1)) : preferred
            self.init(spec: Self.defaults(factorIds: ids), name: String(localized: "Interactive Combo"), parentRunId: nil)
        }
    }

    private init(spec: StrategySpecSummary, name: String, parentRunId: String?) {
        base = spec
        self.parentRunId = parentRunId
        self.name = name
        signals = spec.signals.map { Signal(factorId: $0.factorId, weight: $0.weight) }
        topN = spec.longTopN ?? 5
        shortTopN = spec.shortTopN ?? 5
        weighting = spec.portfolio.weighting ?? "equal"
        maxPositionWeight = spec.portfolio.maxPositionWeight ?? 1
        rebalance = spec.portfolio.rebalance ?? "daily"
        let schedule = spec.portfolio.rebalanceConfig?.schedule
        rebalanceBar = schedule?.n ?? schedule?.nthBar ?? 1
        slippage = spec.executionOverrides["slippage_bps"]?.double
    }

    private static func defaults(factorIds: [String]) -> StrategySpecSummary {
        let portfolio: [String: JSONValue] = [
            "direction": .string("long_only"),
            "selection": .object(["type": .string("top_n"), "n": .integer(5)]),
            "weighting": .string("inv_vol20d"),
            "rebalance": .string("weekly_mon"),
            "max_position_weight": .number(0.35),
            "allow_leverage": .bool(false),
        ]
        return StrategySpecSummary(id: "interactive_combo", name: "Interactive Combo",
                                   signals: factorIds.map { SignalWeight(factorId: $0, weight: 1) },
                                   portfolio: PortfolioConfigSpec(
                                       direction: "long_only",
                                       selection: SelectionRuleSpec(type: "top_n", n: 5, pct: nil, minScore: nil,
                                                                    entryN: nil, keepN: nil),
                                       filters: nil, weighting: "inv_vol20d", rebalance: "weekly_mon", rebalanceConfig: nil,
                                       maxPositionWeight: 0.35, allowLeverage: false
                                   ), portfolioJSON: portfolio)
    }

    /// A default draft always edits signals, including in a workspace that has no factors yet.
    var canEditSignals: Bool { parentRunId == nil || base.canEditSignals }

    var isComplete: Bool {
        !name.trimmingCharacters(in: .whitespaces).isEmpty
            && (!canEditSignals || signals.contains { abs($0.weight) > 1e-6 })
    }

    func weight(of factorId: String) -> Double? {
        signals.first { $0.factorId == factorId }?.weight
    }

    mutating func setWeight(_ weight: Double?, for factorId: String) {
        guard let weight else {
            signals.removeAll { $0.factorId == factorId }
            return
        }
        if let index = signals.firstIndex(where: { $0.factorId == factorId }) {
            signals[index].weight = weight
        } else {
            signals.append(Signal(factorId: factorId, weight: weight))
        }
    }

    func strategy() -> [String: JSONValue] {
        var strategy = base.sandboxStrategy(
            name: name, parentRunId: parentRunId ?? "", changeNote: "Interactive UI run",
            signals: canEditSignals ? base.signalValues(signals.map { ($0.factorId, $0.weight) }) : nil,
            topN: topN, shortTopN: shortTopN, weighting: weighting,
            rebalance: rebalance, rebalanceBar: rebalanceBar, slippage: slippage ?? 0
        )
        if parentRunId == nil {
            strategy["parent_run_id"] = nil
            strategy["id"] = .string(name.lowercased().replacingOccurrences(of: " ", with: "_"))
        }
        if slippage == nil {
            var overrides = strategy["execution_overrides"]?.object ?? [:]
            overrides["slippage_bps"] = nil
            strategy["execution_overrides"] = .object(overrides)
        }
        if base.portfolio.maxPositionWeight != nil {
            var portfolio = strategy["portfolio"]?.object ?? [:]
            portfolio["max_position_weight"] = .number(maxPositionWeight)
            strategy["portfolio"] = .object(portfolio)
        }
        strategy["created_by"] = .string("human:ui")
        return strategy
    }
}

extension StrategySpecSummary {
    init(id: String, name: String, signals: [SignalWeight], portfolio: PortfolioConfigSpec,
         portfolioJSON: [String: JSONValue]) {
        specVersion = nil
        timeframe = nil
        self.id = id
        self.name = name
        self.signals = signals
        self.portfolio = portfolio
        json = ["id": .string(id), "name": .string(name), "portfolio": .object(portfolioJSON)]
    }

    var canEditSignals: Bool { rankSelection != nil || (specVersion != 2 && !signals.isEmpty) }

    var longTopN: Int? {
        if let long = rankSelection?["long"]?.object {
            return long["type"]?.string == "top_n" ? long["n"]?.positiveInt : nil
        }
        return portfolio.selection?.type == "top_n" ? portfolio.selection?.n : nil
    }

    var shortTopN: Int? {
        guard let short = rankSelection?["short"]?.object, short["type"]?.string == "top_n" else { return nil }
        return short["n"]?.positiveInt
    }

    /// Rewrites weights and keeps any other field the original signal carried.
    func signalValues(_ weights: [(factorId: String, weight: Double)]) -> [JSONValue] {
        let originals = json["signals"]?.array ?? []
        return weights.map { signal in
            var fields = originals.first { $0.object?["factor_id"]?.string == signal.factorId }?.object ?? [:]
            fields["factor_id"] = .string(signal.factorId)
            fields["weight"] = .number(signal.weight)
            return .object(fields)
        }
    }
}

extension ExecutionConfig {
    /// The market preset with a strategy's own overrides applied, as the engine resolves it.
    func applying(_ overrides: ExecutionOverrides) -> ExecutionConfig {
        ExecutionConfig(
            signalLagBars: overrides["signal_lag_bars"]?.double.map { Int($0) } ?? signalLagBars,
            fillPrice: overrides["fill_price"]?.string ?? fillPrice,
            commissionBps: overrides["commission_bps"]?.double ?? commissionBps,
            slippageBps: overrides["slippage_bps"]?.double ?? slippageBps,
            spreadBps: overrides["spread_bps"]?.double ?? spreadBps,
            cashRateAnnual: overrides["cash_rate_annual"]?.double ?? cashRateAnnual,
            account: overrides["account"] ?? account,
            constraints: overrides["constraints"] ?? constraints
        )
    }
}
