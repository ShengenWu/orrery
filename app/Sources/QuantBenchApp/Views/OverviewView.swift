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
                }
                .padding(.top, 120)
            }
        }
    }

    // MARK: Header

    private func header(_ run: BacktestRunSummary) -> some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack(alignment: .firstTextBaseline, spacing: 12) {
                Text(run.strategyName)
                    .font(.largeTitle.weight(.semibold))
                    .lineLimit(1)
                    .textSelection(.enabled)
                Spacer()
                Button {
                    appState.selectedTab = .chart
                } label: {
                    Label("K 线", systemImage: "chart.bar.xaxis")
                }
            }
            HStack(spacing: 8) {
                if run.universeId != nil { FactTag(text: appState.universeName(run.universeId)) }
                if run.sourceId != nil { FactTag(text: appState.sourceName(run.sourceId)) }
                if let w = run.window {
                    FactTag(text: "样本内 \(span(w.inSample))")
                    FactTag(text: "样本外 \(span(w.outOfSample))")
                } else if run.snoopingGuard.oosWindow.count == 2 {
                    FactTag(text: "样本外 \(span(run.snoopingGuard.oosWindow))")
                }
                if let origin = run.origin {
                    FactTag(text: origin.kind == "equity" ? "导入 · 净值" : "导入 · 目标仓位")
                        .help(origin.report ?? origin.path)
                }
                Spacer()
                Text(run.runId)
                    .font(.caption.monospaced())
                    .foregroundStyle(.tertiary)
                    .textSelection(.enabled)
            }
        }
    }

    private func span(_ w: [String]) -> String {
        w.count == 2 ? "\(w[0]) – \(w[1])" : w.joined(separator: " – ")
    }

    private func keyNumbers(_ run: BacktestRunSummary) -> some View {
        let oos = run.metrics.outOfSample
        let benchOos = run.metrics.benchmarkOos
        let excess = oos.cagr - benchOos.cagr
        let bench = run.benchmark.flatMap { $0.isEmpty ? nil : $0 }.map { $0.split(separator: ":").last.map(String.init) ?? $0 } ?? "基准"
        let equityOnly = run.origin?.kind == "equity"
        let views: String = run.origin != nil ? "—" : "\(run.snoopingGuard.oosAccessCount)"

        return LazyVGrid(columns: [GridItem(.adaptive(minimum: 150), spacing: 10)], spacing: 10) {
            MetricTile(label: "样本外年化", value: QB.signedPct(oos.cagr), color: QB.signColor(oos.cagr))
            MetricTile(label: "\(bench) 同期", value: QB.signedPct(benchOos.cagr))
            MetricTile(label: "超额", value: QB.signedPct(excess), color: QB.signColor(excess))
            MetricTile(label: "全区间年化", value: QB.signedPct(run.metrics.full.cagr))
            MetricTile(label: "样本外夏普", value: QB.num(oos.sharpe))
            MetricTile(label: "样本外索提诺", value: QB.num(oos.sortino))
            MetricTile(label: "样本外卡玛", value: QB.num(oos.calmar))
            MetricTile(label: "样本外年化波动", value: QB.pct(oos.annualVol, digits: 1))
            MetricTile(label: "最大回撤", value: QB.pct(run.metrics.full.maxDd), color: QB.loss)
            MetricTile(label: "胜率", value: equityOnly ? "—" : QB.pct(run.metrics.full.winRate, digits: 1))
            MetricTile(label: "交易次数", value: equityOnly ? "—" : "\(run.metrics.full.tradeCount)")
            MetricTile(label: "样本外查看次数", value: views)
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
        Grid(horizontalSpacing: 14, verticalSpacing: 14) {
            GridRow {
                Panel(title: "回撤") {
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
                    .frame(height: 120)
                }
                .gridCellColumns(2)
            }

            GridRow {
                Panel(title: "成本 → 样本外年化") {
                    if run.costSensitivity.isEmpty {
                        Text("—")
                            .font(.title3)
                            .foregroundStyle(.secondary)
                    } else {
                        costTable(run)
                    }
                }
                .frame(maxHeight: .infinity, alignment: .top)

                Panel(title: "逐年超额") {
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
