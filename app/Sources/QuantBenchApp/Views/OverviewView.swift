import Charts
import SwiftUI

struct OverviewView: View {
    @EnvironmentObject var appState: AppState
    @State private var hoveredPoint: EquityPoint?

    private let gridColumns = [
        GridItem(.flexible(), spacing: 14),
        GridItem(.flexible(), spacing: 14)
    ]

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 20) {
                if let run = appState.selectedRun {
                    heroHeader(run)

                    if let points = appState.equityCurves[run.runId], !points.isEmpty {
                        heroEquityBento(run: run, points: points)
                        bentoMetricsGrid(run: run, points: points)
                    }
                } else {
                    VStack(spacing: 14) {
                        Image(systemName: "sparkles.rectangle.stack")
                            .font(.system(size: 44, weight: .ultraLight))
                            .foregroundStyle(.secondary)
                        Text("尚无策略回测记录")
                            .font(.title2.weight(.medium))
                        Text("前往 Strategies 组合因子一键运行 Rust 引擎，或让 Agent 通过 MCP 提交策略。")
                            .font(.callout)
                            .foregroundStyle(.secondary)
                        Button {
                            appState.selectedTab = .strategies
                        } label: {
                            Label("前往 Strategies 运行回测", systemImage: "play.fill")
                                .padding(.horizontal, 8)
                                .padding(.vertical, 4)
                        }
                        .buttonStyle(.glassProminent)
                        .padding(.top, 6)
                    }
                    .frame(maxWidth: .infinity)
                    .padding(.vertical, 120)
                }
            }
            .padding(.horizontal, 26)
            .padding(.top, 18)
            .padding(.bottom, 32)
        }
    }

    private func heroHeader(_ run: BacktestRunSummary) -> some View {
        let oosCagr = run.metrics.outOfSample.cagr
        let benchCagr = run.metrics.benchmarkOos.cagr
        let excess = oosCagr - benchCagr

        return VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 10) {
                Menu {
                    ForEach(appState.runs) { r in
                        Button {
                            appState.selectedRunId = r.runId
                            Task {
                                await appState.loadEquity(runId: r.runId)
                                await appState.loadChart()
                            }
                        } label: {
                            Text("\(r.strategyName) · OOS \(pct(r.metrics.outOfSample.cagr))")
                        }
                    }
                } label: {
                    HStack(spacing: 6) {
                        Text(run.strategyName)
                            .font(.title3.weight(.semibold))
                        Image(systemName: "chevron.down")
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(.secondary)
                    }
                }
                .menuStyle(.borderlessButton)

                Text(run.verdict.replacingOccurrences(of: "_", with: " ").uppercased())
                    .font(.caption2.weight(.bold))
                    .tracking(0.6)
                    .padding(.horizontal, 9)
                    .padding(.vertical, 3)
                    .background(verdictColor(run.verdict).opacity(0.20), in: Capsule())
                    .foregroundStyle(verdictColor(run.verdict))

                Spacer()

                Button {
                    appState.selectedTab = .chart
                } label: {
                    Label("K 线复盘", systemImage: "chart.bar.xaxis")
                        .font(.callout.weight(.medium))
                }
                .buttonStyle(.glass)
            }

            HStack(alignment: .firstTextBaseline, spacing: 16) {
                Text(signedPct(oosCagr))
                    .font(.system(size: 52, weight: .light, design: .rounded))
                    .monospacedDigit()
                    .foregroundStyle(oosCagr >= 0 ? Color.primary : Color.red)

                VStack(alignment: .leading, spacing: 4) {
                    Text("OUT-OF-SAMPLE CAGR")
                        .font(.caption2.weight(.semibold))
                        .tracking(0.8)
                        .foregroundStyle(.secondary)
                    HStack(spacing: 8) {
                        Text("vs \(appState.workspace?.defaultBenchmark ?? "SPY") \(signedPct(excess))")
                            .font(.callout.monospacedDigit().weight(.semibold))
                            .foregroundStyle(excess >= 0 ? Color.mint : Color.orange)
                        Text("·")
                            .foregroundStyle(.tertiary)
                        Text("Bench \(pct(benchCagr))")
                            .font(.callout.monospacedDigit())
                            .foregroundStyle(.secondary)
                    }
                }
            }

            HStack(spacing: 18) {
                inlineStat("Full CAGR", pct(run.metrics.full.cagr))
                inlineStat("OOS Sharpe", String(format: "%.2f", run.metrics.outOfSample.sharpe))
                inlineStat("Max Drawdown", pct(run.metrics.full.maxDd))
                inlineStat("Win Rate", pct(run.metrics.full.winRate))
                inlineStat("Trades", "\(run.metrics.full.tradeCount)")
            }
            .padding(.top, 2)
        }
        .padding(.bottom, 4)
    }

    private func heroEquityBento(run: BacktestRunSummary, points: [EquityPoint]) -> some View {
        let sampled = stride(from: 0, to: points.count, by: max(1, points.count / 360)).map { points[$0] }
        let oosStart = run.snoopingGuard.oosWindow.first ?? ""
        let oosMarkerDate = sampled.first(where: { $0.date >= oosStart })?.date
        let activePt = hoveredPoint ?? sampled.last

        return WeatherBentoCard(
            title: "Cumulative Equity · IS / OOS",
            systemImage: "waveform.path.ecg",
            trailing: activePt.map { "\($0.date)   Strategy \(String(format: "%.2fx", $0.equity))   Bench \(String(format: "%.2fx", $0.benchmarkEquity))" }
        ) {
            Chart {
                if let oosDate = oosMarkerDate {
                    RuleMark(x: .value("OOS", oosDate))
                        .foregroundStyle(.secondary.opacity(0.45))
                        .lineStyle(StrokeStyle(lineWidth: 1, dash: [4, 4]))
                        .annotation(position: .top, alignment: .leading) {
                            Text("OOS")
                                .font(.caption2.weight(.bold))
                                .foregroundStyle(.secondary)
                                .padding(.horizontal, 6)
                                .padding(.vertical, 2)
                                .background(.ultraThinMaterial, in: Capsule())
                        }
                }

                ForEach(sampled) { pt in
                    AreaMark(
                        x: .value("Date", pt.date),
                        y: .value("Strategy", pt.equity)
                    )
                    .interpolationMethod(.catmullRom)
                    .foregroundStyle(
                        LinearGradient(
                            colors: [Color.cyan.opacity(0.28), Color.cyan.opacity(0.0)],
                            startPoint: .top,
                            endPoint: .bottom
                        )
                    )

                    LineMark(
                        x: .value("Date", pt.date),
                        y: .value("Strategy", pt.equity)
                    )
                    .interpolationMethod(.catmullRom)
                    .foregroundStyle(Color.cyan)
                    .lineStyle(StrokeStyle(lineWidth: 2.2))

                    LineMark(
                        x: .value("Date", pt.date),
                        y: .value("Benchmark", pt.benchmarkEquity)
                    )
                    .foregroundStyle(Color.secondary.opacity(0.65))
                    .lineStyle(StrokeStyle(lineWidth: 1.4, dash: [4, 3]))
                }

                if let hp = hoveredPoint {
                    RuleMark(x: .value("Hover", hp.date))
                        .foregroundStyle(.primary.opacity(0.28))
                    PointMark(x: .value("Hover", hp.date), y: .value("Strategy", hp.equity))
                        .foregroundStyle(Color.cyan)
                        .symbolSize(48)
                }
            }
            .chartXAxis(.hidden)
            .chartYAxis {
                AxisMarks(position: .trailing) { _ in
                    AxisGridLine(stroke: StrokeStyle(lineWidth: 0.5)).foregroundStyle(.primary.opacity(0.08))
                    AxisValueLabel().font(.caption2.monospacedDigit()).foregroundStyle(.secondary)
                }
            }
            .chartOverlay { proxy in
                GeometryReader { _ in
                    Rectangle()
                        .fill(.clear)
                        .contentShape(Rectangle())
                        .onContinuousHover { phase in
                            switch phase {
                            case .active(let loc):
                                if let dateStr: String = proxy.value(atX: loc.x),
                                   let hit = sampled.first(where: { $0.date == dateStr }) {
                                    hoveredPoint = hit
                                }
                            case .ended:
                                hoveredPoint = nil
                            }
                        }
                }
            }
            .frame(height: 270)
        }
    }

    private func bentoMetricsGrid(run: BacktestRunSummary, points: [EquityPoint]) -> some View {
        let sampled = stride(from: 0, to: points.count, by: max(1, points.count / 240)).map { points[$0] }
        let sharpeNorm = (run.metrics.outOfSample.sharpe + 0.5) / 3.0

        return LazyVGrid(columns: gridColumns, spacing: 14) {
            // 1. Risk-Adjusted Gauge (Apple Weather UV/AQI style)
            WeatherBentoCard(title: "Risk-Adjusted Quality", systemImage: "dial.medium", trailing: "OOS") {
                VStack(alignment: .leading, spacing: 12) {
                    HStack(alignment: .firstTextBaseline, spacing: 8) {
                        Text(String(format: "%.2f", run.metrics.outOfSample.sharpe))
                            .font(.system(size: 34, weight: .light, design: .rounded))
                            .monospacedDigit()
                        Text("Sharpe")
                            .font(.callout)
                            .foregroundStyle(.secondary)
                    }
                    WeatherRangeGauge(
                        value: sharpeNorm,
                        gradient: [.red, .orange, .yellow, .mint, .cyan]
                    )
                    HStack {
                        miniPair("Sortino", String(format: "%.2f", run.metrics.outOfSample.sortino))
                        Spacer()
                        miniPair("Calmar", String(format: "%.2f", run.metrics.outOfSample.calmar))
                        Spacer()
                        miniPair("Vol", pct(run.metrics.outOfSample.annualVol))
                    }
                }
            }

            // 2. Drawdown Profile (Apple Weather Precipitation style)
            WeatherBentoCard(title: "Drawdown Profile", systemImage: "arrow.down.right", trailing: "Full") {
                VStack(alignment: .leading, spacing: 10) {
                    HStack(alignment: .firstTextBaseline, spacing: 8) {
                        Text(pct(run.metrics.full.maxDd))
                            .font(.system(size: 34, weight: .light, design: .rounded))
                            .monospacedDigit()
                            .foregroundStyle(Color(red: 0.98, green: 0.44, blue: 0.42))
                        Text("OOS \(pct(run.metrics.outOfSample.maxDd))")
                            .font(.caption.monospacedDigit())
                            .foregroundStyle(.secondary)
                    }
                    Chart {
                        ForEach(sampled) { pt in
                            AreaMark(
                                x: .value("Date", pt.date),
                                y: .value("DD", pt.drawdown * 100)
                            )
                            .foregroundStyle(
                                LinearGradient(
                                    colors: [Color.red.opacity(0.35), Color.red.opacity(0.03)],
                                    startPoint: .bottom,
                                    endPoint: .top
                                )
                            )
                            LineMark(
                                x: .value("Date", pt.date),
                                y: .value("DD", pt.drawdown * 100)
                            )
                            .foregroundStyle(Color(red: 0.98, green: 0.44, blue: 0.42))
                            .lineStyle(StrokeStyle(lineWidth: 1.5))
                        }
                    }
                    .chartXAxis(.hidden)
                    .chartYAxis(.hidden)
                    .frame(height: 68)
                }
            }

            // 3. Cost Sensitivity
            WeatherBentoCard(title: "Friction Sensitivity", systemImage: "slider.horizontal.below.rectangle", trailing: "OOS CAGR") {
                VStack(alignment: .leading, spacing: 9) {
                    let maxAbs = max(0.05, run.costSensitivity.map { abs($0.oosCagr) }.max() ?? 0.1)
                    ForEach(run.costSensitivity) { pt in
                        HStack(spacing: 10) {
                            Text("\(Int(pt.totalBps)) bp")
                                .font(.caption.monospacedDigit())
                                .foregroundStyle(.secondary)
                                .frame(width: 42, alignment: .leading)
                            GeometryReader { geo in
                                let frac = min(1.0, max(0.04, abs(pt.oosCagr) / maxAbs))
                                Capsule()
                                    .fill(pt.oosCagr >= 0 ? Color.cyan.opacity(0.75) : Color.red.opacity(0.75))
                                    .frame(width: geo.size.width * frac, height: 6)
                                    .frame(maxHeight: .infinity, alignment: .center)
                            }
                            .frame(height: 14)
                            Text(pct(pt.oosCagr))
                                .font(.caption.monospacedDigit().weight(.medium))
                                .frame(width: 56, alignment: .trailing)
                            Text("SR \(String(format: "%.2f", pt.oosSharpe))")
                                .font(.caption2.monospacedDigit())
                                .foregroundStyle(.secondary)
                                .frame(width: 48, alignment: .trailing)
                        }
                    }
                }
            }

            // 4. Yearly Excess Bars
            WeatherBentoCard(title: "Yearly Excess vs Benchmark", systemImage: "calendar", trailing: "Recent") {
                let recent = Array(run.yearlyReturns.suffix(7))
                Chart {
                    RuleMark(y: .value("Zero", 0))
                        .foregroundStyle(.secondary.opacity(0.35))
                    ForEach(recent) { row in
                        BarMark(
                            x: .value("Year", String(row.year)),
                            y: .value("Excess", row.excessReturn * 100)
                        )
                        .cornerRadius(4)
                        .foregroundStyle(row.excessReturn >= 0 ? Color.mint : Color(red: 0.98, green: 0.44, blue: 0.42))
                    }
                }
                .chartYAxis {
                    AxisMarks(position: .trailing) { _ in
                        AxisValueLabel().font(.caption2.monospacedDigit()).foregroundStyle(.secondary)
                    }
                }
                .frame(height: 112)
            }
        }
    }

    private func inlineStat(_ label: String, _ value: String) -> some View {
        HStack(spacing: 5) {
            Text(label).font(.caption).foregroundStyle(.secondary)
            Text(value).font(.caption.monospacedDigit().weight(.semibold))
        }
    }

    private func miniPair(_ label: String, _ value: String) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(label).font(.caption2).foregroundStyle(.secondary)
            Text(value).font(.callout.monospacedDigit().weight(.medium))
        }
    }

    private func verdictColor(_ verdict: String) -> Color {
        switch verdict {
        case "supported": return .mint
        case "unsupported": return Color(red: 0.98, green: 0.44, blue: 0.42)
        case "insufficient_evidence": return .orange
        default: return .cyan
        }
    }

    private func pct(_ v: Double) -> String {
        String(format: "%.2f%%", v * 100.0)
    }

    private func signedPct(_ v: Double) -> String {
        String(format: "%+.2f%%", v * 100.0)
    }
}
