import Testing
@testable import QuantBenchApp

struct ExecutionConfigTests {
    @Test(arguments: [
        ("vwap_next", 1, "次根均价"),
        ("vwap_next", 3, "滞后 3 根均价"),
        ("next_open", 1, "次根开盘"),
        ("next_close", 1, "次根收盘"),
        ("next_open", 3, "滞后 3 根开盘"),
        ("next_close", 3, "滞后 3 根收盘"),
        ("next_open", 0, "滞后 0 根开盘"),
        ("next_close", 0, "滞后 0 根收盘")
    ])
    func usesBarTimingAndKeepsFrictionCost(_ price: String, _ lag: Int, _ timing: String) {
        let config = ExecutionConfig(
            signalLagBars: lag, fillPrice: price, commissionBps: 2, slippageBps: 6,
            spreadBps: 1, cashRateAnnual: nil, account: nil, constraints: nil
        )
        #expect(config.summaryLabel == "\(timing)，摩擦 9 bp")
    }
}
