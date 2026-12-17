import Charts
import SwiftUI

struct OverviewView: View {
    @EnvironmentObject var appState: AppState

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 16) {
                HStack(spacing: 12) {
                    kpiCard("数据集", "\(appState.workspace?.datasets.count ?? 0)", sub: appState.currentDataset?.name ?? "未连接")
                    kpiCard("已注册因子", "\(appState.factors.count)", sub: "DSL + 外部信号")
                    kpiCard("历史回测", "\(appState.runs.count)", sub: "不可变谱系记录")
                    if let run = appState.selectedRun {
                        kpiCard("当前 OOS CAGR", String(format: "%.2f%%", run.metrics.outOfSample.cagr * 100), sub: "Bench \(String(format: "%.2f%%", run.metrics.benchmarkOos.cagr * 100))")
                    }
                }

                if let run = appState.selectedRun,
                   let points = appState.equityCurves[run.runId],
                   !points.isEmpty {
                    VStack(alignment: .leading, spacing: 10) {
                        HStack {
                            Text("净值曲线 vs 基准 (\(run.strategyName))")
                                .font(.headline)
                            Spacer()
                            Text("OOS: \(run.snoopingGuard.oosWindow.joined(separator: " → "))")
                                .font(.caption.monospaced())
                                .foregroundStyle(.secondary)
                        }
                        let sampled = stride(from: 0, to: points.count, by: max(1, points.count / 400)).map { points[$0] }
                        Chart {
                            ForEach(sampled) { pt in
                                LineMark(
                                    x: .value("Date", pt.date),
                                    y: .value("Strategy", pt.equity)
                                )
                                .foregroundStyle(by: .value("Series", "Strategy"))
                                .lineStyle(StrokeStyle(lineWidth: 2))

                                LineMark(
                                    x: .value("Date", pt.date),
                                    y: .value("Benchmark", pt.benchmarkEquity)
                                )
                                .foregroundStyle(by: .value("Series", "Benchmark"))
                                .lineStyle(StrokeStyle(lineWidth: 1.5, dash: [4, 3]))
                            }
                        }
                        .chartXAxis(.hidden)
                        .chartForegroundStyleScale([
                            "Strategy": Color.cyan,
                            "Benchmark": Color.secondary
                        ])
                        .frame(height: 260)
                    }
                    .qbContentCard()

                    VStack(alignment: .leading, spacing: 10) {
                        Text("回撤曲线 (Drawdown)")
                            .font(.headline)
                        let sampled = stride(from: 0, to: points.count, by: max(1, points.count / 400)).map { points[$0] }
                        Chart {
                            ForEach(sampled) { pt in
                                AreaMark(
                                    x: .value("Date", pt.date),
                                    y: .value("Drawdown", pt.drawdown * 100)
                                )
                                .foregroundStyle(Color.red.opacity(0.24))
                                LineMark(
                                    x: .value("Date", pt.date),
                                    y: .value("Drawdown", pt.drawdown * 100)
                                )
                                .foregroundStyle(Color.red)
                            }
                        }
                        .chartXAxis(.hidden)
                        .frame(height: 160)
                    }
                    .qbContentCard()
                } else {
                    ContentUnavailableView(
                        "尚无回测记录",
                        systemImage: "chart.line.uptrend.xyaxis",
                        description: Text("前往 Strategies 页面一键组合因子运行回测，或通过 Agent MCP 调用 run_backtest。")
                    )
                    .padding(.top, 40)
                }
            }
            .padding(20)
        }
    }

    private func kpiCard(_ title: String, _ value: String, sub: String) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            Text(title).font(.caption).foregroundStyle(.secondary)
            Text(value).font(.title2.bold().monospacedDigit())
            Text(sub).font(.caption2).foregroundStyle(.secondary).lineLimit(1)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .qbContentCard()
    }
}
