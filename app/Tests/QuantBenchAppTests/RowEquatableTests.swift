import Testing
@testable import QuantBenchApp

@MainActor
struct RowEquatableTests {
    @Test func factorRowsCompareIdentityPresentationAndSelection() {
        let row = FactorRow(factor: factor())
        #expect(row == FactorRow(factor: factor()))
        #expect(row != FactorRow(factor: factor(id: "value")))
        #expect(row != FactorRow(factor: factor(name: "Momentum v2")))
        #expect(row != FactorRow(factor: factor(category: "value")))
        #expect(row != FactorRow(factor: factor(), isComparing: true))
        #expect(row != FactorRow(factor: factor(), isIncludedInCompare: true))
        #expect(row != FactorRow(factor: factor(), canToggleCompare: false))
    }

    @Test func runRowsCompareIdentityPresentationAndSelection() {
        let row = RunRow(run: run(), subtitle: "Daily")
        #expect(row == RunRow(run: run(), subtitle: "Daily"))
        #expect(row != RunRow(run: run(), subtitle: "Weekly"))
        #expect(row != RunRow(run: run(), subtitle: "Daily", priceColorMode: .redUp))
        #expect(row != RunRow(run: run(name: "Value"), subtitle: "Daily"))
        #expect(row != RunRow(run: run(id: "run-2"), subtitle: "Daily"))
        #expect(row != RunRow(run: run(verdict: "supported"), subtitle: "Daily"))
        #expect(row != RunRow(run: run(cagr: 0.2), subtitle: "Daily"))
        #expect(row != RunRow(run: run(), subtitle: "Daily", isComparing: true))
        #expect(row != RunRow(run: run(), subtitle: "Daily", isIncludedInCompare: true))
        #expect(row != RunRow(run: run(), subtitle: "Daily", canToggleCompare: false))
    }

    @Test func compareCallbacksAreKeptAndDoNotAffectEquality() {
        var actions: [String] = []
        let factorRow = FactorRow(factor: factor()) { actions.append("factor") }
        let equivalentFactor = FactorRow(factor: factor()) { actions.append("equal factor") }
        let runRow = RunRow(run: run()) { actions.append("run") }
        let equivalentRun = RunRow(run: run()) { actions.append("equal run") }

        #expect(factorRow == equivalentFactor)
        #expect(runRow == equivalentRun)
        #expect(actions.isEmpty)
        factorRow.onToggleCompare()
        equivalentFactor.onToggleCompare()
        runRow.onToggleCompare()
        equivalentRun.onToggleCompare()
        #expect(actions == ["factor", "equal factor", "run", "equal run"])
    }

    private func factor(id: String = "momentum", name: String = "Momentum", category: String = "momentum") -> FactorSpec {
        FactorSpec(id: id, name: name, version: "1", category: category, source: FactorSource(type: "dsl"),
                   tags: [], description: "", createdBy: "test")
    }

    private func run(id: String = "run-1", name: String = "Momentum", verdict: String = "unreviewed",
                     cagr: Double = 0.1) -> BacktestRunSummary {
        let metrics = PerformanceMetrics(totalReturn: 0, cagr: cagr, annualVol: 0, sharpe: 0, sortino: 0,
                                         maxDd: 0, calmar: 0, turnoverAnnual: 0, winRate: 0, tradeCount: 0)
        return BacktestRunSummary(
            runId: id, strategyId: "momentum", strategyName: name, universeId: nil, sourceId: nil,
            timeframe: nil, window: nil, benchmark: nil, execution: nil, parentRunId: nil, sweepId: nil,
            purpose: nil, hypothesisId: nil, changeNote: "", createdAt: "", createdBy: "test",
            verdict: verdict, verdictReason: "",
            snoopingGuard: SnoopingGuard(oosWindow: [], oosAccessCount: 0, isTrulyUnseen: true, complianceWarnings: []),
            metrics: RunMetricsBundle(full: metrics, inSample: metrics, outOfSample: metrics,
                                      benchmarkFull: metrics, benchmarkOos: metrics),
            costSensitivity: [], yearlyReturns: [], spec: nil, origin: nil
        )
    }
}
