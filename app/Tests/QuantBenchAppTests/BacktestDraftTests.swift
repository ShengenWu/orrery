import Foundation
import Testing
@testable import QuantBenchApp

struct BacktestDraftTests {
    @Test func inheritsEveryRuleOfTheParentRun() throws {
        let spec = try decode("""
        {"id":"parent","name":"Parent","hypothesis":"kept",
         "signals":[{"factor_id":"a","weight":0.7,"transform":"rank"},{"factor_id":"b","weight":-0.3}],
         "portfolio":{"direction":"long_short","selection":{"type":"top_n","n":12},"filters":["close > 5"],
           "weighting":"equal","rebalance":"monthly_first","max_position_weight":0.1,"allow_leverage":true,
           "exit":[{"type":"stop_loss","pct":0.08}]},
         "execution_overrides":{"slippage_bps":8,"commission_bps":2,"constraints":{"lot_size":100}}}
        """)
        var draft = BacktestDraft(run: run(spec), factorIds: ["mom_20_vol_adj"])
        #expect(draft.signals.map(\.factorId) == ["a", "b"] && draft.weight(of: "a") == 0.7)
        #expect(draft.topN == 12 && draft.weighting == "equal" && draft.rebalance == "monthly_first")
        #expect(draft.maxPositionWeight == 0.1 && draft.slippage == 8)

        let same = draft.strategy()
        #expect(same["parent_run_id"] == .string("run-1") && same["id"] == .string("parent"))
        #expect(same["hypothesis"] == .string("kept"))
        #expect(same["signals"]?.array == spec.json["signals"]?.array)
        #expect(same["portfolio"] == spec.json["portfolio"])
        #expect(same["execution_overrides"]?.object?["constraints"] == .object(["lot_size": .integer(100)]))
        #expect(same["execution_overrides"]?.object?["slippage_bps"]?.double == 8)

        draft.topN = 20
        draft.setWeight(nil, for: "b")
        draft.setWeight(1, for: "c")
        draft.slippage = nil
        let changed = draft.strategy()
        #expect(changed["signals"]?.array?.compactMap { $0.object?["factor_id"]?.string } == ["a", "c"])
        #expect(changed["signals"]?.array?.first?.object?["transform"] == .string("rank"))
        #expect(changed["portfolio"]?.object?["selection"]?.object?["n"] == .integer(20))
        #expect(changed["portfolio"]?.object?["exit"] == spec.json["portfolio"]?.object?["exit"])
        #expect(changed["execution_overrides"]?.object?["slippage_bps"] == nil)
        #expect(changed["execution_overrides"]?.object?["commission_bps"] == .integer(2))
    }

    @Test func startsFromDefaultsWithoutAnInheritableRun() throws {
        let subprocess = try decode("""
        {"id":"script","name":"Script","signals":[],"portfolio":{},"subprocess":{"command":["python3"]}}
        """)
        for source in [nil, run(subprocess)] {
            let draft = BacktestDraft(run: source, factorIds: ["x", "donchian_80_pos", "mom_20_vol_adj"])
            let strategy = draft.strategy()
            #expect(strategy["parent_run_id"] == nil && strategy["subprocess"] == nil)
            #expect(draft.signals.map(\.factorId) == ["mom_20_vol_adj", "donchian_80_pos"])
            #expect(strategy["portfolio"] == .object([
                "direction": .string("long_only"), "selection": .object(["type": .string("top_n"), "n": .integer(5)]),
                "weighting": .string("inv_vol20d"), "rebalance": .string("weekly_mon"),
                "max_position_weight": .number(0.35), "allow_leverage": .bool(false),
            ]))
            #expect(strategy["execution_overrides"] == .object([:]))
        }
        #expect(!BacktestDraft(run: nil, factorIds: []).isComplete)
    }

    @Test func executionShowsOverridesOnTopOfTheMarketPreset() {
        let preset = ExecutionConfig(signalLagBars: 1, fillPrice: "next_open", commissionBps: 1, slippageBps: 5,
                                     spreadBps: 2, cashRateAnnual: nil, account: nil, constraints: nil)
        #expect(preset.applying([:]) == preset)
        let resolved = preset.applying(["commission_bps": .integer(3), "fill_price": .string("next_close")])
        #expect(resolved.commissionBps == 3 && resolved.fillPrice == "next_close" && resolved.spreadBps == 2)
    }

    private func decode(_ json: String) throws -> StrategySpecSummary {
        try JSONDecoder().decode(StrategySpecSummary.self, from: Data(json.utf8))
    }

    private func run(_ spec: StrategySpecSummary) -> BacktestRunSummary {
        let metrics = PerformanceMetrics(totalReturn: 0, cagr: 0, annualVol: 0, sharpe: 0, sortino: 0,
                                         maxDd: 0, calmar: 0, turnoverAnnual: 0, winRate: 0, tradeCount: 0)
        return BacktestRunSummary(
            runId: "run-1", strategyId: spec.id, strategyName: spec.name, universeId: nil, sourceId: nil,
            timeframe: nil, window: nil, benchmark: nil, execution: nil, parentRunId: nil, sweepId: nil,
            purpose: nil, hypothesisId: nil, changeNote: "", createdAt: "", createdBy: "test",
            verdict: "unreviewed", verdictReason: "",
            snoopingGuard: SnoopingGuard(oosWindow: [], oosAccessCount: 0, isTrulyUnseen: true, complianceWarnings: []),
            metrics: RunMetricsBundle(full: metrics, inSample: metrics, outOfSample: metrics,
                                      benchmarkFull: metrics, benchmarkOos: metrics),
            costSensitivity: [], yearlyReturns: [], spec: spec, origin: nil
        )
    }
}
