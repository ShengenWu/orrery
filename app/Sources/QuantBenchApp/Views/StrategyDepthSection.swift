import SwiftUI

struct StrategyDepthSection: View {
    @EnvironmentObject private var appState: AppState
    let run: BacktestRunSummary
    let isPreview: Bool
    let priceColorMode: PriceColorMode

    var body: some View {
        if !isPreview, !appState.isWorkspaceHandoff, !run.runId.isEmpty,
           appState.selectedRun?.runId == run.runId {
            SavedStrategyDepth(
                run: run, workspaceGeneration: appState.workspaceGeneration, priceColorMode: priceColorMode
            )
            .id(run.runId)
            .id(appState.workspaceGeneration)
        }
    }
}

private struct SavedStrategyDepth: View {
    @EnvironmentObject private var appState: AppState
    let run: BacktestRunSummary
    let workspaceGeneration: UInt64
    let priceColorMode: PriceColorMode

    @State private var state = AnalyticsState.loading

    private enum AnalyticsState {
        case loading, loaded(RunAnalytics), failed
    }

    var body: some View {
        let barTimeStyle = QB.BarTimeStyle(timeframe: run.timeframe, timezone: appState.sourceTimezone(run.sourceId))
        VStack(alignment: .leading, spacing: 14) {
            StrategyExposurePanel(points: appState.equityCurves[run.runId] ?? [], barTimeStyle: barTimeStyle)
                .equatable()

            switch state {
            case .loading:
                Panel(title: String(localized: "月度收益")) {
                    ProgressView()
                        .controlSize(.small)
                        .frame(maxWidth: .infinity, minHeight: 52)
                }
            case .loaded(let analytics) where analytics.hasInsufficientBars:
                Text("数据不足").foregroundStyle(.secondary)
            case .loaded(let analytics):
                StrategyAnalyticsPanels(analytics: analytics, barTimeStyle: barTimeStyle, priceColorMode: priceColorMode)
            case .failed:
                Text("无法加载策略分析").foregroundStyle(.secondary)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .task(id: run.runId) {
            guard isCurrentRun else { return }
            do {
                let analytics = try await appState.client.fetchRunAnalytics(runId: run.runId)
                guard isCurrentRun else { return }
                state = analytics.runId == run.runId && analytics.segment == "full" ? .loaded(analytics) : .failed
            } catch {
                guard isCurrentRun else { return }
                state = .failed
            }
        }
    }

    private var isCurrentRun: Bool {
        appState.isCurrentGeneration(workspaceGeneration) && !appState.isWorkspaceHandoff
            && appState.selectedRun?.runId == run.runId
    }
}

struct StrategyExposurePanel: View, Equatable {
    let points: [EquityPoint]
    let barTimeStyle: QB.BarTimeStyle

    private static let grossColor = Color(nsColor: .systemBlue)
    private static let netColor = Color(nsColor: .systemCyan)

    var body: some View {
        let chart = Self.chart(points: points, barTimeStyle: barTimeStyle)
        let title = String(localized: "组合仓位与净敞口")
        Panel(title: title) {
            LegendItem(label: String(localized: "总仓位"), color: Self.grossColor)
            if !chart.lines.isEmpty {
                LegendItem(label: String(localized: "净敞口"), color: Self.netColor)
            }
        } content: {
            NativeChart(model: chart, title: title)
                .equatable()
                .frame(height: 148)
        }
    }

    static func chart(points: [EquityPoint], barTimeStyle: QB.BarTimeStyle) -> NativeChartModel {
        let dated = points.compactMap { point in
            QB.date(point.date).map { (date: $0, point: point) }
        }
        let gross = dated.map { NativeChartModel.Point(date: $0.date, value: $0.point.grossExposure) }
        let net = dated.map { NativeChartModel.Point(date: $0.date, value: $0.point.netExposure ?? .nan) }
        let lines: [NativeChartModel.Line] = net.contains(where: \.isFinite)
            ? [.init(points: net, color: netColor, width: 1.6)] : []
        return NativeChartModel(lines: lines, area: .init(points: gross, color: grossColor.opacity(0.18)),
                                yAxis: .percent(digits: 0), timeAxisGranularity: barTimeStyle, includesZero: true)
    }
}

struct StrategyAnalyticsPanels: View {
    let analytics: RunAnalytics
    let barTimeStyle: QB.BarTimeStyle
    let priceColorMode: PriceColorMode

    @State private var metric = RollingMetric.sharpe

    private enum RollingMetric {
        case sharpe, excess
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Panel(title: String(localized: "月度收益")) {
                MonthlyReturnsTable(model: MonthlyReturnsTableModel(months: analytics.monthlyReturns),
                                    priceColorMode: priceColorMode)
            }

            HStack(alignment: .top, spacing: 14) {
                rollingPanel
                riskPanel
            }
        }
    }

    private var rollingPanel: some View {
        let title = String(localized: "滚动 6 个月")
        let rolling = analytics.rolling
        let values = metric == .sharpe ? rolling.sharpe : rolling.excessReturn
        let series = zip(rolling.dates, values).compactMap { day, value in
            QB.date(day).map { NativeChartModel.Point(date: $0, value: value ?? .nan) }
        }
        let color = metric == .sharpe ? priceColorMode.gainColor : QB.strategy
        let chart = NativeChartModel(lines: [.init(points: series, color: color, width: 1.6)],
                                     rule: .init(y: 0, dash: [3, 3]),
                                     yAxis: metric == .sharpe ? .fixed2 : .percent(digits: 0),
                                     timeAxisGranularity: barTimeStyle, includesZero: true)
        return Panel(title: title) {
            Picker(selection: $metric) {
                Text("滚动夏普").tag(RollingMetric.sharpe)
                Text("超额").tag(RollingMetric.excess)
            } label: {
                Text(verbatim: title)
            }
            .labelsHidden()
            .pickerStyle(.segmented)
            .controlSize(.small)
        } content: {
            Group {
                if chart.xDomain != nil {
                    NativeChart(model: chart, title: title).equatable()
                } else {
                    Text("—").foregroundStyle(.secondary).frame(maxWidth: .infinity)
                }
            }
            .frame(height: 132)
        }
    }

    private var riskPanel: some View {
        let relative = analytics.relative
        let duration = analytics.underwater.maxDurationBars.map { count in
            switch barTimeStyle {
            case .date:
                count == 1 ? String(localized: "1 个交易日") : String(localized: "\(count) 个交易日")
            case .intraday:
                count == 1 ? String(localized: "1 根 K 线") : String(localized: "\(count) 根 K 线")
            }
        }
        let winRate = RunAnalytics.monthlyWinRate(analytics.monthlyReturns)
        return Panel(title: String(localized: "风险与超额")) {
            VStack(spacing: 0) {
                riskRow(String(localized: "信息比率 (IR)"), relative.informationRatio.map { QB.num($0) })
                Divider()
                riskRow(String(localized: "年化跟踪误差"), relative.trackingError.map { QB.pct($0) })
                Divider()
                riskRow(String(localized: "最长水下时长"), duration)
                Divider()
                riskRow(String(localized: "月度胜率"), winRate.map { QB.pct($0, digits: 1) })
            }
            .frame(height: 132)
        }
    }

    private func riskRow(_ label: String, _ value: String?) -> some View {
        HStack(spacing: 8) {
            Text(verbatim: label)
                .foregroundStyle(.secondary)
            Spacer(minLength: 0)
            Text(verbatim: value ?? "—")
                .monospacedDigit()
                .layoutPriority(1)
        }
        .font(.callout)
        .lineLimit(1)
        .minimumScaleFactor(0.7)
        .frame(maxHeight: .infinity)
        .accessibilityElement(children: .combine)
    }
}
