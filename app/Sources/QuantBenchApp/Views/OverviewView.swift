import Charts
import SwiftUI

/// Equity point with a parsed date, so Swift Charts gets a real time axis
/// (plotting date *strings* made the axis categorical and scrambled the curve).
private struct DatedEquity: Identifiable {
    let id: Int
    let date: Date
    let label: String
    let equity: Double
    let benchmark: Double
    let drawdown: Double
}

struct OverviewView: View {
    @EnvironmentObject var appState: AppState
    @State private var hovered: DatedEquity?

    var body: some View {
        ScrollView {
            if let run = appState.selectedRun {
                VStack(alignment: .leading, spacing: 20) {
                    header(run)
                    keyNumbers(run)

                    if let raw = appState.equityCurves[run.runId], !raw.isEmpty {
                        let pts = Self.dated(raw, maxPoints: 600)
                        equityPanel(run: run, points: pts)
                        detailGrid(run: run, points: pts)
                    } else {
                        ProgressView().frame(maxWidth: .infinity).padding(40)
                    }
                }
                .padding(24)
                .frame(maxWidth: 1200, alignment: .leading)
                .frame(maxWidth: .infinity)
            } else {
                ContentUnavailableView {
                    Label("还没有回测结果", systemImage: "play.rectangle")
                } description: {
                    Text("在“回测”页组合因子运行一次回测，或让 Agent 通过 MCP 提交策略。")
                } actions: {
                    Button("前往回测") { appState.selectedTab = .strategies }
                        .buttonStyle(.borderedProminent)
                }
                .padding(.top, 120)
            }
        }
    }

    // MARK: Header

    private func header(_ run: BacktestRunSummary) -> some View {
        HStack(alignment: .center, spacing: 14) {
            Menu {
                ForEach(appState.runs) { r in
                    Button("\(r.strategyName)（样本外年化 \(QB.signedPct(r.metrics.outOfSample.cagr))）") {
                        appState.selectedRunId = r.runId
                        Task {
                            await appState.loadEquity(runId: r.runId)
                            await appState.loadChart()
                        }
                    }
                }
            } label: {
                Text(run.strategyName)
                    .font(.title2.weight(.semibold))
            }
            .menuStyle(.button)
            .buttonStyle(.plain)
            .fixedSize()
            .help("切换策略")

            VerdictLabel(verdict: run.verdict)

            Text(runScope(run))
                .font(.callout)
                .foregroundStyle(.secondary)
                .lineLimit(1)

            if let origin = run.origin {
                Text(run.originLabel)
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .help(origin.explanation + "\n来源：" + (origin.report ?? origin.path))
            }

            Spacer()

            Button {
                appState.selectedTab = .chart
            } label: {
                Label("在 K 线中查看", systemImage: "chart.bar.xaxis")
            }
        }
    }

    /// 「标的池 · 数据源」: what this run was bound to.
    private func runScope(_ run: BacktestRunSummary) -> String {
        guard run.universeId != nil || run.sourceId != nil else { return "" }
        return "\(appState.universeName(run.universeId)) · \(appState.sourceName(run.sourceId))"
    }

    private func keyNumbers(_ run: BacktestRunSummary) -> some View {
        let oos = run.metrics.outOfSample
        let benchOos = run.metrics.benchmarkOos
        let excess = oos.cagr - benchOos.cagr
        let bench = run.benchmark.flatMap { $0.isEmpty ? nil : $0 } ?? "基准"
        let guardInfo = run.snoopingGuard
        let equityOnly = run.origin?.kind == "equity"

        return VStack(alignment: .leading, spacing: 16) {
            VStack(alignment: .leading, spacing: 4) {
                Text("样本外年化收益")
                    .font(.callout)
                    .foregroundStyle(.secondary)
                HStack(alignment: .firstTextBaseline, spacing: 14) {
                    Text(QB.signedPct(oos.cagr))
                        .font(.system(size: 44, weight: .semibold))
                        .monospacedDigit()
                    Text("\(bench) 同期 \(QB.signedPct(benchOos.cagr))，超额 ")
                        .foregroundStyle(.secondary)
                    + Text(QB.signedPct(excess))
                        .foregroundStyle(QB.signColor(excess))
                        .fontWeight(.semibold)
                }
                .font(.title3.monospacedDigit())
            }

            HStack(alignment: .top, spacing: 32) {
                Stat(label: "全区间年化", value: QB.signedPct(run.metrics.full.cagr))
                Stat(label: "样本外夏普", value: QB.num(oos.sharpe))
                Stat(label: "最大回撤", value: QB.pct(run.metrics.full.maxDd), color: QB.loss)
                Stat(label: "胜率", value: equityOnly ? "—" : QB.pct(run.metrics.full.winRate, digits: 1))
                Stat(label: "交易次数", value: equityOnly ? "—" : "\(run.metrics.full.tradeCount)",
                     help: equityOnly ? "只导入了净值，没有交易记录" : nil)
                if run.origin != nil {
                    Stat(label: "样本外已查看", value: "未知", color: QB.caution,
                         help: "这是外部导入的结果，导入前样本外窗口被看过多少次无从得知，结论需要更保守")
                } else {
                    Stat(
                        label: "样本外已查看",
                        value: "\(guardInfo.oosAccessCount) 次",
                        color: guardInfo.isTrulyUnseen ? .primary : QB.caution,
                        help: guardInfo.isTrulyUnseen
                            ? "样本外窗口尚未被反复查看，结果可信度较高"
                            : "样本外窗口已被查看 \(guardInfo.oosAccessCount) 次，多次查看后再调参有过拟合风险"
                    )
                }
            }
        }
    }

    // MARK: Equity

    private func equityPanel(run: BacktestRunSummary, points: [DatedEquity]) -> some View {
        let oosStart = run.snoopingGuard.oosWindow.first.flatMap(QB.date)
        let lastDate = points.last?.date
        let shown = hovered ?? points.last

        return Panel(
            title: "净值曲线",
            detail: shown.map { "\($0.label)  策略 \(QB.num($0.equity))  基准 \(QB.num($0.benchmark))" }
        ) {
            HStack(spacing: 14) {
                LegendItem(label: "策略", color: QB.strategy)
                LegendItem(label: "基准", color: QB.benchmark, dashed: true)
                if oosStart != nil {
                    HStack(spacing: 5) {
                        RoundedRectangle(cornerRadius: 2).fill(.primary.opacity(0.10)).frame(width: 12, height: 10)
                        Text("样本外区间").font(.caption).foregroundStyle(.secondary)
                    }
                }
            }
        } content: {
            Chart {
                if let oosStart, let lastDate {
                    RectangleMark(
                        xStart: .value("开始", oosStart),
                        xEnd: .value("结束", lastDate)
                    )
                    .foregroundStyle(.primary.opacity(0.06))
                }

                ForEach(points) { p in
                    LineMark(x: .value("日期", p.date), y: .value("净值", p.benchmark), series: .value("系列", "基准"))
                        .foregroundStyle(QB.benchmark.opacity(0.7))
                        .lineStyle(StrokeStyle(lineWidth: 1.2, dash: [4, 3]))
                }

                ForEach(points) { p in
                    LineMark(x: .value("日期", p.date), y: .value("净值", p.equity), series: .value("系列", "策略"))
                        .foregroundStyle(QB.strategy)
                        .lineStyle(StrokeStyle(lineWidth: 2))
                }

                if let h = hovered {
                    RuleMark(x: .value("日期", h.date))
                        .foregroundStyle(.primary.opacity(0.25))
                    PointMark(x: .value("日期", h.date), y: .value("净值", h.equity))
                        .foregroundStyle(QB.strategy)
                        .symbolSize(40)
                }
            }
            .chartXAxis {
                AxisMarks(values: .stride(by: .year)) { _ in
                    AxisGridLine().foregroundStyle(.primary.opacity(0.06))
                    AxisValueLabel(format: .dateTime.year())
                }
            }
            .chartYAxis {
                AxisMarks(position: .trailing) { v in
                    AxisGridLine().foregroundStyle(.primary.opacity(0.06))
                    AxisValueLabel {
                        if let d = v.as(Double.self) { Text(String(format: "%.1f×", d)) }
                    }
                }
            }
            .chartOverlay { proxy in
                Rectangle().fill(.clear).contentShape(Rectangle())
                    .onContinuousHover { phase in
                        switch phase {
                        case .active(let loc):
                            if let d: Date = proxy.value(atX: loc.x) {
                                hovered = Self.nearest(points, to: d)
                            }
                        case .ended:
                            hovered = nil
                        }
                    }
            }
            .frame(height: 280)
        }
    }

    // MARK: Detail grid

    private func detailGrid(run: BacktestRunSummary, points: [DatedEquity]) -> some View {
        let oos = run.metrics.outOfSample
        return Grid(horizontalSpacing: 14, verticalSpacing: 14) {
            GridRow {
                Panel(title: "风险调整收益", detail: "样本外") {
                    HStack(spacing: 28) {
                        Stat(label: "夏普", value: QB.num(oos.sharpe), help: "每单位总波动的超额收益")
                        Stat(label: "索提诺", value: QB.num(oos.sortino), help: "只计下行波动的夏普")
                        Stat(label: "卡玛", value: QB.num(oos.calmar), help: "年化收益 ÷ 最大回撤")
                        Stat(label: "年化波动", value: QB.pct(oos.annualVol, digits: 1))
                    }
                    .frame(maxHeight: .infinity, alignment: .topLeading)
                }

                Panel(title: "回撤", detail: "全区间最深 \(QB.pct(run.metrics.full.maxDd))，样本外 \(QB.pct(oos.maxDd))") {
                    Chart(points) { p in
                        AreaMark(x: .value("日期", p.date), y: .value("回撤", p.drawdown))
                            .foregroundStyle(QB.loss.opacity(0.25))
                        LineMark(x: .value("日期", p.date), y: .value("回撤", p.drawdown))
                            .foregroundStyle(QB.loss)
                            .lineStyle(StrokeStyle(lineWidth: 1.2))
                    }
                    .chartXAxis(.hidden)
                    .chartYAxis {
                        AxisMarks(position: .trailing, values: .automatic(desiredCount: 3)) { v in
                            AxisGridLine().foregroundStyle(.primary.opacity(0.06))
                            AxisValueLabel {
                                if let d = v.as(Double.self) { Text(QB.pct(d, digits: 0)) }
                            }
                        }
                    }
                    .frame(height: 90)
                }
            }

            GridRow {
                Panel(title: "交易成本敏感性", detail: "每单边成本对应的样本外年化") {
                    if run.costSensitivity.isEmpty {
                        Text("只导入了净值，没有持仓，无法按不同成本重算。")
                            .font(.callout)
                            .foregroundStyle(.secondary)
                    } else {
                        costTable(run)
                    }
                }
                .frame(maxHeight: .infinity, alignment: .top)

                Panel(title: "逐年超额收益", detail: "相对基准") {
                    let rows = Array(run.yearlyReturns.suffix(8))
                    Chart(rows) { row in
                        BarMark(x: .value("年份", String(row.year)), y: .value("超额", row.excessReturn))
                            .foregroundStyle(QB.signColor(row.excessReturn))
                            .cornerRadius(3)
                    }
                    .chartYAxis {
                        AxisMarks(position: .trailing, values: .automatic(desiredCount: 4)) { v in
                            AxisGridLine().foregroundStyle(.primary.opacity(0.06))
                            AxisValueLabel {
                                if let d = v.as(Double.self) { Text(QB.pct(d, digits: 0)) }
                            }
                        }
                    }
                    .frame(height: 130)
                }
            }
        }
    }

    private func costTable(_ run: BacktestRunSummary) -> some View {
        let maxAbs = max(0.01, run.costSensitivity.map { abs($0.oosCagr) }.max() ?? 0.01)
        return Grid(alignment: .leading, horizontalSpacing: 12, verticalSpacing: 8) {
            GridRow {
                Text("成本").gridColumnAlignment(.leading)
                Text("")
                Text("年化").gridColumnAlignment(.trailing)
                Text("夏普").gridColumnAlignment(.trailing)
            }
            .font(.caption)
            .foregroundStyle(.secondary)

            ForEach(run.costSensitivity) { pt in
                GridRow {
                    Text("\(Int(pt.totalBps)) bp")
                        .foregroundStyle(.secondary)
                    GeometryReader { geo in
                        Capsule()
                            .fill(QB.signColor(pt.oosCagr).opacity(0.7))
                            .frame(width: max(3, geo.size.width * abs(pt.oosCagr) / maxAbs), height: 6)
                            .frame(maxHeight: .infinity)
                    }
                    .frame(height: 12)
                    Text(QB.signedPct(pt.oosCagr))
                        .foregroundStyle(QB.signColor(pt.oosCagr))
                    Text(QB.num(pt.oosSharpe))
                        .foregroundStyle(.secondary)
                }
                .font(.callout.monospacedDigit())
            }
        }
    }

    // MARK: Helpers

    private static func dated(_ raw: [EquityPoint], maxPoints: Int) -> [DatedEquity] {
        let step = max(1, raw.count / maxPoints)
        var out: [DatedEquity] = []
        out.reserveCapacity(raw.count / step + 1)
        var i = 0
        while i < raw.count {
            let p = raw[i]
            if let d = QB.date(p.date) {
                out.append(DatedEquity(id: i, date: d, label: p.date, equity: p.equity, benchmark: p.benchmarkEquity, drawdown: p.drawdown))
            }
            i += step
        }
        if let last = raw.last, out.last?.label != last.date, let d = QB.date(last.date) {
            out.append(DatedEquity(id: raw.count - 1, date: d, label: last.date, equity: last.equity, benchmark: last.benchmarkEquity, drawdown: last.drawdown))
        }
        return out
    }

    private static func nearest(_ pts: [DatedEquity], to d: Date) -> DatedEquity? {
        guard !pts.isEmpty else { return nil }
        var lo = 0, hi = pts.count - 1
        while lo < hi {
            let mid = (lo + hi) / 2
            if pts[mid].date < d { lo = mid + 1 } else { hi = mid }
        }
        if lo > 0, abs(pts[lo - 1].date.timeIntervalSince(d)) < abs(pts[lo].date.timeIntervalSince(d)) {
            return pts[lo - 1]
        }
        return pts[lo]
    }
}
