import Testing
@testable import QuantBenchApp

@Suite struct TradeFormattingTests {
    @Test(arguments: [
        ("entry_rank", "排序入选"), ("entry_rule", "规则入场"), ("buffer_keep", "缓冲持有"),
        ("rebalance_exit", "调仓离场"), ("rule_exit", "规则离场"), ("stop", "止损触发"),
        ("limit", "限价触发"), ("scale_add", "加仓"), ("scale_reduce", "减仓"),
        ("overlay", "敞口调节"), ("budget", "预算约束"), ("drift", "漂移调仓"),
        ("liquidation", "保证金强平"), ("subprocess", "子进程策略")
    ])
    func knownReason(_ code: String, _ label: String) {
        #expect(QB.formatTradeReason(code) == label)
    }

    @Test func reasonSuffixAndFallback() {
        #expect(QB.formatTradeReason("stop:0") == "止损触发 #0")
        #expect(QB.formatTradeReason("limit:12") == "限价触发 #12")
        #expect(QB.formatTradeReason("stop:") == "stop:")
        #expect(QB.formatTradeReason("stop:manual") == "stop:manual")
        #expect(QB.formatTradeReason("future:2") == "future:2")
        #expect(QB.formatTradeReason("future_reason") == "future_reason")
        #expect(QB.formatTradeReason(nil) == "—")
        #expect(QB.formatTradeReason("") == "—")
    }

    @Test(arguments: [
        ("buy", 0.0, 0.25, "开多"), ("sell", 0.25, 0.0, "平多"),
        ("sell", 0.0, -0.25, "开空"), ("buy", -0.25, 0.0, "平空"),
        ("buy", 0.25, 0.5, "加多"), ("sell", 0.5, 0.25, "减多"),
        ("sell", -0.25, -0.5, "加空"), ("buy", -0.5, -0.25, "减空"),
        ("buy", -0.25, 0.25, "买"), ("sell", 0.25, -0.25, "卖"),
        ("buy", -1e-13, 0.25, "开多"), ("sell", 0.25, -1e-13, "平多"),
        ("buy", -1e-12, 0.25, "买"), ("sell", 0.25, -1e-12, "卖"),
        ("buy", 0.0, 1e-13, "—"), ("sell", 0.0, 0.0, "—"),
        ("buy", 0.5, 0.25, "—"), ("sell", -0.5, -0.25, "—"),
        ("unknown", 0.0, 0.0, "—")
    ])
    func direction(_ side: String, _ before: Double, _ after: Double, _ label: String) {
        #expect(QB.tradeDirection(trade(side: side, before: before, after: after)) == label)
    }

    @Test func onlyTruePartialAppendsMarker() {
        #expect(QB.tradeDirection(trade(side: "sell", before: 0.5, after: 0.25, partial: true)) == "减多 · 部分成交")
        #expect(QB.tradeDirection(trade(side: "sell", before: 0.5, after: -0.25, partial: true)) == "卖 · 部分成交")
        #expect(QB.tradeDirection(trade(side: "sell", before: 0.5, after: 0.25, partial: false)) == "减多")
    }

    private func trade(side: String, before: Double, after: Double, partial: Bool? = nil) -> TradeRecord {
        TradeRecord(id: "trade", runId: "run", date: "2025-01-02", symbol: "US:SPY", side: side,
                    price: 100, weightBefore: before, weightAfter: after, weightDelta: after - before,
                    realizedPnlPct: nil, holdingDays: nil, reason: "entry_rank", quantity: nil, partial: partial)
    }
}
