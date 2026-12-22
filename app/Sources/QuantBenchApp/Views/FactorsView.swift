import AppKit
import Charts
import SwiftUI

/// 因子: what the factor is (定义, independent of data) above how it did on one dataset (表现).
struct FactorsView: View {
    @EnvironmentObject var appState: AppState
    @AppStorage("priceColorMode") private var priceColorRaw: String = PriceColorMode.greenUp.rawValue
    @State private var scopeWidth: CGFloat = 0
    @State private var cachedPositiveIc: [MonthIc] = []
    @State private var cachedNegativeIc: [MonthIc] = []
    @State private var cachedQuantileSeries: [Int: QuantileSeries] = [:]

    private struct QuantileSeries {
        let label: String
        let points: [QuantilePoint]
    }

    private struct QuantilePoint {
        let date: Date
        let value: Double
    }

    /// Sequential palette: Q1 (lowest factor value) faint → Q5 (highest) strong.
    static let quantileColors: [Color] = (0..<5).map { i in
        Color.accentColor.opacity(0.25 + Double(i) * 0.1875)
    }
    static let detailHorizontalPadding: CGFloat = 32
    static let singleRowScopeMinimumWidth: CGFloat = 620

    var body: some View {
        ResizableSidebar(.factors) {
            List(selection: Binding(
                get: { listSelection },
                set: { select($0) }
            )) {
                ForEach(FactorCategory.groups(appState.factors)) { group in
                    Section {
                        ForEach(group.factors) { factor in
                            FactorRow(
                                factor: factor,
                                isComparing: comparing,
                                isIncludedInCompare: comparing
                                    ? appState.compareFactorIds.contains(factor.id)
                                    : appState.selectedFactorId == factor.id,
                                canToggleCompare: comparing || appState.selectedFactorId != factor.id
                            ) { [appState, id = factor.id] in
                                appState.toggleCompareFactor(id)
                            }
                            .equatable()
                            .tag(factor.id)
                        }
                    } header: {
                        Text(verbatim: FactorCategory.name(group.tag))
                    }
                }
            }
            .listStyle(.sidebar)
            .scrollContentBackground(.hidden)
        } detail: {
            ScrollView {
                if comparing {
                    VStack(alignment: .leading, spacing: 24) {
                        scopeControls
                        FactorCompareView()
                    }
                    .anchorPreference(key: PageBoundsKey.self, value: .bounds) { [.detailBody: $0] }
                    .padding(.horizontal, Self.detailHorizontalPadding)
                    .padding(.vertical, 28)
                    .frame(maxWidth: 1000, alignment: .leading)
                    .frame(maxWidth: .infinity)
                } else if let factor = selectedFactor {
                    VStack(alignment: .leading, spacing: 24) {
                        FactorDefinition(factor: factor)
                        Divider()
                        performance(factor)
                    }
                    .anchorPreference(key: PageBoundsKey.self, value: .bounds) { [.detailBody: $0] }
                    .padding(.horizontal, Self.detailHorizontalPadding)
                    .padding(.vertical, 28)
                    .frame(maxWidth: 1000, alignment: .leading)
                    .frame(maxWidth: .infinity)
                } else {
                    ContentUnavailableView("选择一个因子", systemImage: "function")
                        .padding(.top, 120)
                }
            }
            .frame(maxWidth: .infinity)
            .overlay {
                if !comparing, let factor = selectedFactor, let startedAt = appState.factorEvaluationStartedAt {
                    evaluationProgress(factor, startedAt: startedAt)
                        .id(startedAt)
                        .allowsHitTesting(false)
                }
            }
        }
        .sheet(isPresented: $appState.showNewFactor) {
            NewFactorSheet(isPresented: $appState.showNewFactor)
        }
        .onAppear {
            refreshCachedEval()
            let generation = appState.workspaceGeneration
            Task {
                guard appState.isCurrentGeneration(generation) else { return }
                await appState.warmSelectedFactorIfNeeded()
            }
        }
        .onChange(of: appState.factorEval) { _, _ in refreshCachedEval() }
        .onChange(of: appState.effectiveEvalUniverse?.id) { _, _ in
            Task { await appState.syncUiContext() }
        }
        .onChange(of: appState.selectedFactorId) { _, _ in
            Task { await appState.syncUiContext() }
        }
    }

    private var comparing: Bool { appState.compareFactorIds.count >= 2 }

    private var listSelection: Set<String> {
        if comparing { return Set(appState.compareFactorIds) }
        return appState.selectedFactorId.map { [$0] } ?? []
    }

    /// One factor: its evaluation. Several (⌘/⇧-click): their correlation.
    private func select(_ ids: Set<String>) {
        // Keep list order so matrices read the same as the list.
        let ordered = FactorCategory.groups(appState.factors).flatMap(\.factors).map(\.id).filter(ids.contains)
        if ordered.count >= 2 {
            if ordered == appState.compareFactorIds { return }
            appState.compareFactorIds = ordered
            Task { await appState.correlateFactors(ordered) }
        } else if let id = ordered.first {
            let wasComparing = !appState.compareFactorIds.isEmpty
            if !appState.compareFactorIds.isEmpty { appState.compareFactorIds = [] }
            if appState.factorCorr != nil { appState.factorCorr = nil }
            if appState.factorCorrError != nil { appState.factorCorrError = nil }
            if id == appState.selectedFactorId && !wasComparing
                && appState.displayedFactorEvaluation?.key == appState.selectedFactorEvaluationKey
                && appState.factorEval != nil && appState.factorEvalError == nil { return }
            if appState.selectedFactorId != id { appState.selectedFactorId = id }
            evaluate(id)
        }
    }

    private var selectedFactor: FactorSpec? {
        guard let id = appState.selectedFactorId else { return nil }
        return appState.factors.first(where: { $0.id == id })
    }

    // MARK: 表现

    private func performance(_ factor: FactorSpec) -> some View {
        let isLoading = appState.isEvaluating
        return VStack(alignment: .leading, spacing: 16) {
            scopeControls

            if let err = appState.factorEvalError {
                Label(err, systemImage: "exclamationmark.triangle")
                    .foregroundStyle(QB.statusError)
                    .textSelection(.enabled)
                Button("重新评估") { evaluate(factor.id) }
            }
            if let display = appState.displayedFactorEvaluation {
                let isPrevious = display.key != appState.selectedFactorEvaluationKey
                VStack(alignment: .leading, spacing: 16) {
                    if isPrevious && !isLoading {
                        Text("正在显示：\(display.factorName) · \(display.universeName) · \(display.window.label)")
                            .font(.callout)
                            .foregroundStyle(.secondary)
                    }
                    keyNumbers(display.result)
                    charts(display.result)
                }
                .opacity(isLoading ? 0.15 : (isPrevious ? 0.5 : 1))
                .blur(radius: isLoading ? 2 : 0)
                .allowsHitTesting(!isLoading)
                .accessibilityHidden(isLoading)
            }
        }
    }

    private func evaluationProgress(_ factor: FactorSpec, startedAt: ContinuousClock.Instant) -> some View {
        VStack(spacing: 10) {
            ProgressView()
            TimelineView(.periodic(from: .now, by: 1)) { _ in
                let elapsed = startedAt.duration(to: .now)
                let name = appState.universeName(appState.effectiveEvalUniverse?.id)
                VStack(spacing: 5) {
                    if elapsed >= .seconds(1) {
                        Text("正在评估 \(factor.name) · \(name)… 已等待 \(elapsed.components.seconds) 秒")
                    } else {
                        Text("正在评估 \(factor.name) · \(name)…")
                    }
                    if elapsed > .seconds(3) {
                        Text("首次计算需要读取全部行情，之后再打开会快很多")
                    }
                }
                .font(.callout)
                .foregroundStyle(.secondary)
                .multilineTextAlignment(.center)
            }
        }
        .padding(16)
        .background(.regularMaterial, in: RoundedRectangle(cornerRadius: 12))
        .padding(.horizontal, Self.detailHorizontalPadding)
    }

    /// 标的池 · 数据源 · 时间窗. Changing any of them re-evaluates.
    private var scopeControls: some View {
        let universe = appState.effectiveEvalUniverse
        let sources = appState.sources(forMarket: universe?.market)
        let primary = appState.defaultEvalSourceId
        let universePicker = Picker("标的池", selection: Binding(
            get: { universe?.id },
            set: { appState.evalUniverseId = $0; appState.evalSourceId = nil; reevaluate() }
        )) {
            ForEach(appState.workspace?.universes ?? []) { u in Text(verbatim: u.name).tag(Optional(u.id)) }
        }
        .fixedSize()
        let sourcePicker = Picker("数据源", selection: Binding(
            get: { appState.evalSourceId },
            set: { appState.evalSourceId = $0; reevaluate() }
        )) {
            Text(verbatim: appState.sourceName(primary)).tag(String?.none)
            ForEach(sources.filter { $0.id != primary }) { s in Text(verbatim: s.name).tag(Optional(s.id)) }
        }
        .fixedSize()
        let windowPicker = Picker("时间窗", selection: Binding(
            get: { appState.evalWindow },
            set: { appState.evalWindow = $0; reevaluate() }
        )) {
            ForEach(EvalWindow.allCases) { Text($0.label).tag($0) }
        }
        .pickerStyle(.segmented)
        .fixedSize()
        let isLoading = comparing && appState.isCorrelating
        // User-defined names can outgrow either row. Keep both menus reachable within its width.
        let menus = ScrollView(.horizontal) {
            HStack(spacing: 16) {
                universePicker
                sourcePicker
            }
        }

        return Group {
            if scopeWidth >= Self.singleRowScopeMinimumWidth {
                HStack(spacing: 16) {
                    menus
                    windowPicker
                    if isLoading { ProgressView().controlSize(.small) }
                }
            } else {
                VStack(alignment: .leading, spacing: 8) {
                    menus
                    HStack(spacing: 16) {
                        windowPicker
                        Spacer()
                        if isLoading { ProgressView().controlSize(.small) }
                    }
                }
            }
        }
        .onGeometryChange(for: CGFloat.self) { $0.size.width } action: { scopeWidth = $0 }
    }

    private func reevaluate() {
        if comparing {
            let ids = appState.compareFactorIds
            Task { await appState.correlateFactors(ids) }
            return
        }
        guard let fid = appState.selectedFactorId else { return }
        evaluate(fid)
    }

    private func evaluate(_ id: String) {
        let generation = appState.workspaceGeneration
        Task {
            guard appState.isCurrentGeneration(generation), appState.selectedFactorId == id else { return }
            await appState.evaluateSelectedFactor(factorId: id)
        }
    }

    private func keyNumbers(_ ev: FactorEvaluation) -> some View {
        LazyVGrid(columns: [GridItem(.adaptive(minimum: 130), spacing: 10)], spacing: 10) {
            MetricTile(label: "Rank IC", value: String(format: "%+.3f", ev.meanRankIc), color: QB.signColor(ev.meanRankIc))
            MetricTile(label: "Rank ICIR", value: String(format: "%.2f", ev.rankIcir))
            MetricTile(label: "IC > 0", value: QB.pct(ev.icPositiveRatio, digits: 0))
            MetricTile(label: String(localized: "多空年化"), value: QB.signedPct(ev.longShortCagr, digits: 1), color: QB.signColor(ev.longShortCagr))
            MetricTile(label: String(localized: "日均换手"), value: QB.pct(ev.avgDailyTurnover, digits: 1))
            MetricTile(label: String(localized: "预测期"), value: String(localized: "\(ev.forwardDays) 日"))
        }
    }

    private func charts(_ ev: FactorEvaluation) -> some View {
        VStack(alignment: .leading, spacing: 14) {
            ChartCard(title: String(localized: "分组净值")) {
                HStack(spacing: 12) {
                    ForEach(0..<5, id: \.self) { i in
                        LegendItem(label: "Q\(i + 1)", color: Self.quantileColors[i])
                    }
                }
            } content: {
                quantileChart
            }

            HStack(alignment: .top, spacing: 14) {
                ChartCard(title: String(localized: "月度 Rank IC")) {
                    EmptyView()
                } content: {
                    icChart(ev)
                }
                ChartCard(title: String(localized: "分组年化")) {
                    EmptyView()
                } content: {
                    quantileBars(ev)
                }
            }
        }
    }

    private func quantileBars(_ ev: FactorEvaluation) -> some View {
        let groupAxis = String(localized: "分组")
        let annualizedAxis = String(localized: "年化")
        return Chart(Array(ev.quantileCagr.enumerated()), id: \.offset) { idx, cagr in
            BarMark(x: .value(groupAxis, "Q\(idx + 1)"), y: .value(annualizedAxis, cagr))
                .foregroundStyle(Self.quantileColors[min(idx, 4)])
                .cornerRadius(3)
                .annotation(position: cagr >= 0 ? .top : .bottom) {
                    Text(QB.pct(cagr, digits: 1))
                        .font(.caption.monospacedDigit())
                        .foregroundStyle(.secondary)
                }
        }
        .chartYAxis {
            AxisMarks(position: .trailing, values: .automatic(desiredCount: 4)) { v in
                AxisGridLine().foregroundStyle(.primary.opacity(0.06))
                AxisValueLabel {
                    if let d = v.as(Double.self) { Text(QB.pct(d, digits: 0)) }
                }
            }
        }
        .frame(height: 180)
    }

    private struct MonthIc {
        let date: Date
        let value: Double
    }

    private func monthlyIc(_ ev: FactorEvaluation) -> [MonthIc] {
        var groups: [String: (Double, Int)] = [:]
        for p in ev.icSeries where p.value.isFinite {
            let key = String(p.date.prefix(7))
            let g = groups[key] ?? (0, 0)
            groups[key] = (g.0 + p.value, g.1 + 1)
        }
        return groups.keys.sorted().compactMap { k in
            guard let d = QB.date(k + "-01"), let g = groups[k], g.1 > 0 else { return nil }
            return MonthIc(date: d, value: g.0 / Double(g.1))
        }
    }

    private func refreshCachedEval() {
        guard let ev = appState.factorEval else {
            cachedPositiveIc = []
            cachedNegativeIc = []
            cachedQuantileSeries = [:]
            return
        }
        let monthly = monthlyIc(ev)
        cachedPositiveIc = monthly.filter { $0.value >= 0 }
        cachedNegativeIc = monthly.filter { $0.value < 0 }

        var series: [Int: QuantileSeries] = [:]
        for curve in ev.quantileCurves {
            let step = max(1, curve.points.count / 260)
            var points: [QuantilePoint] = []
            for i in stride(from: 0, to: curve.points.count, by: step) {
                let p = curve.points[i]
                if let d = QB.date(p.date) {
                    points.append(QuantilePoint(date: d, value: p.value))
                }
            }
            if let last = curve.points.last, (curve.points.count - 1) % step != 0, let d = QB.date(last.date) {
                points.append(QuantilePoint(date: d, value: last.value))
            }
            series[curve.quantile] = QuantileSeries(label: curve.label, points: points)
        }
        cachedQuantileSeries = series
    }

    private func icChart(_ ev: FactorEvaluation) -> some View {
        let monthAxis = String(localized: "月份")
        let meanAxis = String(localized: "均值")
        return Chart {
            BarPlot(cachedPositiveIc, x: .value(monthAxis, \.date, unit: .month), y: .value("IC", \.value))
                .foregroundStyle(QB.gain)
            BarPlot(cachedNegativeIc, x: .value(monthAxis, \.date, unit: .month), y: .value("IC", \.value))
                .foregroundStyle(QB.loss)
            RuleMark(y: .value(meanAxis, ev.meanRankIc))
                .foregroundStyle(.secondary)
                .lineStyle(StrokeStyle(lineWidth: 1, dash: [4, 3]))
        }
        .chartXAxis {
            AxisMarks(values: .stride(by: .year, count: 2)) { _ in
                AxisGridLine().foregroundStyle(.primary.opacity(0.06))
                AxisValueLabel(format: .dateTime.year())
            }
        }
        .chartYAxis {
            AxisMarks(position: .trailing, values: .automatic(desiredCount: 4)) { v in
                AxisGridLine().foregroundStyle(.primary.opacity(0.06))
                AxisValueLabel {
                    if let d = v.as(Double.self) { Text(String(format: "%.2f", d)) }
                }
            }
        }
        .frame(height: 180)
    }

    private var quantileChart: some View {
        let dateAxis = String(localized: "日期")
        let equityAxis = String(localized: "净值")
        let groupAxis = String(localized: "分组")
        return Chart {
            ForEach(1...5, id: \.self) { quantile in
                if let series = cachedQuantileSeries[quantile] {
                    LinePlot(series.points, x: .value(dateAxis, \.date), y: .value(equityAxis, \.value),
                             series: .value(groupAxis, series.label))
                        .foregroundStyle(Self.quantileColors[quantile - 1])
                        .lineStyle(StrokeStyle(lineWidth: quantile == 1 || quantile == 5 ? 2 : 1.2))
                }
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
        .frame(height: 260)
    }
}

struct FactorRow: View, Equatable {
    let factor: FactorSpec
    var isComparing: Bool = false
    var isIncludedInCompare: Bool = false
    var canToggleCompare: Bool = true
    var onToggleCompare: () -> Void = {}
    @State private var isHovered = false

    // The comparison action is bound to the factor ID for the lifetime of this page.
    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.factor.id == rhs.factor.id
            && lhs.factor.name == rhs.factor.name
            && lhs.factor.categoryTag == rhs.factor.categoryTag
            && lhs.isComparing == rhs.isComparing
            && lhs.isIncludedInCompare == rhs.isIncludedInCompare
            && lhs.canToggleCompare == rhs.canToggleCompare
    }

    var body: some View {
        HStack(alignment: .center, spacing: 8) {
            VStack(alignment: .leading, spacing: 3) {
                HStack(alignment: .firstTextBaseline) {
                    Text(verbatim: factor.name)
                        .font(.body.weight(.medium))
                        .lineLimit(1)
                    Spacer()
                    Text(verbatim: FactorCategory.name(factor.categoryTag))
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                Text(verbatim: factor.id)
                    .font(.caption.monospaced())
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
            }
            HoverCompareToggle(
                isIncluded: isComparing && isIncludedInCompare,
                isVisible: canToggleCompare && (isHovered || isComparing),
                action: onToggleCompare
            )
            .opacity(canToggleCompare ? 1 : 0)
            .allowsHitTesting(canToggleCompare)
            .accessibilityHidden(!canToggleCompare)
        }
        .padding(.vertical, 4)
        .contentShape(Rectangle())
        .onHover { isHovered = $0 }
    }

}

struct NewFactorSheet: View {
    enum SourceMode: String, CaseIterable, Identifiable {
        case dsl = "DSL 公式"
        case artifact = "外部文件"

        var label: String {
            switch self {
            case .dsl: return String(localized: "DSL 公式")
            case .artifact: return String(localized: "外部文件")
            }
        }
        var id: String { rawValue }
    }

    struct OperatorToken: Identifiable {
        var id: String { name }
        let name: String
        let snippet: String
        let usage: String
    }

    static let operators: [OperatorToken] = [
        OperatorToken(name: "cs_zscore", snippet: "cs_zscore()", usage: String(localized: "cs_zscore(x) — 截面标准化")),
        OperatorToken(name: "cs_rank", snippet: "cs_rank()", usage: String(localized: "cs_rank(x) — 截面分位排名 [0, 1]")),
        OperatorToken(name: "cs_demean", snippet: "cs_demean()", usage: String(localized: "cs_demean(x) — 截面去均值")),
        OperatorToken(name: "ts_ret", snippet: "ts_ret(close, 20)", usage: String(localized: "ts_ret(x, n) — n 期收益率")),
        OperatorToken(name: "ts_mean", snippet: "ts_mean(close, 20)", usage: String(localized: "ts_mean(x, n) — 滚动均值")),
        OperatorToken(name: "ts_ema", snippet: "ts_ema(close, 20)", usage: String(localized: "ts_ema(x, n) — 指数移动平均")),
        OperatorToken(name: "ts_std", snippet: "ts_std(ret, 20)", usage: String(localized: "ts_std(x, n) — 滚动标准差")),
        OperatorToken(name: "ts_max", snippet: "ts_max(high, 60)", usage: String(localized: "ts_max(x, n) — 滚动最大值")),
        OperatorToken(name: "ts_min", snippet: "ts_min(low, 60)", usage: String(localized: "ts_min(x, n) — 滚动最小值")),
        OperatorToken(name: "ts_rank", snippet: "ts_rank(close, 20)", usage: String(localized: "ts_rank(x, n) — 时序分位排名")),
        OperatorToken(name: "ts_corr", snippet: "ts_corr(close, volume, 20)", usage: String(localized: "ts_corr(x, y, n) — 滚动相关系数")),
        OperatorToken(name: "ts_delay", snippet: "ts_delay(close, 1)", usage: String(localized: "ts_delay(x, n) — 历史滞后 n 期")),
        OperatorToken(name: "where", snippet: "where(ret > 0, ret, 0)", usage: String(localized: "where(cond, a, b) — 条件分支")),
        OperatorToken(name: "clip", snippet: "clip(ret, -0.1, 0.1)", usage: String(localized: "clip(x, lo, hi) — 区间截断")),
        OperatorToken(name: "abs", snippet: "abs()", usage: String(localized: "abs(x) — 绝对值")),
        OperatorToken(name: "log", snippet: "log()", usage: String(localized: "log(x) — 自然对数")),
    ]

    @EnvironmentObject var appState: AppState
    @Binding var isPresented: Bool
    @State private var mode: SourceMode = .dsl
    @State private var newId = ""
    @State private var newName = ""
    @State private var newCategory = ""
    @State private var newExpr = "cs_zscore(ts_ret(close, 10))"
    @State private var filePath = ""
    @State private var dateCol = "date"
    @State private var symbolCol = "symbol"
    @State private var valueCol = "value"
    @State private var errorMsg: String?
    @State private var isSaving = false

    private var availableFields: [String] {
        var base = ["close", "ret", "adv20", "volume", "vwap", "open", "high", "low", "dividend"]
        let allSources = appState.sources.isEmpty ? (appState.workspace?.sources ?? []) : appState.sources
        let extras = Set(allSources.filter(\.isActive).flatMap(\.fields)).subtracting(DataView.barFields).sorted()
        base.append(contentsOf: extras)
        return base
    }

    private var canSubmit: Bool {
        guard !isSaving, !newId.trimmingCharacters(in: .whitespaces).isEmpty, categoryError == nil else { return false }
        switch mode {
        case .dsl: return !newExpr.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        case .artifact: return !filePath.trimmingCharacters(in: .whitespaces).isEmpty
        }
    }

    private var categoryError: String? {
        do {
            _ = try FactorCategory.validatedTag(newCategory)
            return nil
        } catch {
            return error.localizedDescription
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            HStack {
                Text("新建因子").font(.title3.weight(.semibold))
                Spacer()
                Picker("来源", selection: $mode) {
                    ForEach(SourceMode.allCases) { m in
                        Text(m.label).tag(m)
                    }
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                .fixedSize()
            }

            Form {
                TextField("ID", text: $newId, prompt: Text("例如 mom_10"))
                TextField("名称", text: $newName, prompt: Text("可选，默认同 ID"))
                VStack(alignment: .leading, spacing: 5) {
                    TextField("分类", text: $newCategory, prompt: Text("可选，默认自定义"), axis: .vertical)
                        .lineLimit(1)
                    ScrollView(.horizontal, showsIndicators: false) {
                        HStack(spacing: 5) {
                            ForEach(FactorCategory.presets, id: \.key) { preset in
                                Button {
                                    newCategory = preset.key
                                } label: {
                                    Text(preset.name)
                                        .font(.caption)
                                        .padding(.horizontal, 8)
                                        .padding(.vertical, 3)
                                        .background(.fill.quaternary, in: Capsule())
                                }
                                .buttonStyle(.plain)
                            }
                        }
                    }
                    if let categoryError {
                        Text(categoryError).font(.caption).foregroundStyle(QB.statusError)
                    }
                }

                if mode == .dsl {
                    TextField("表达式", text: $newExpr, axis: .vertical)
                        .lineLimit(2...5)
                        .font(.body.monospaced())
                } else {
                    HStack {
                        TextField("文件路径", text: $filePath, prompt: Text("Parquet 或 CSV 信号文件路径"))
                            .font(.callout.monospaced())
                        Button("选择…") {
                            if let p = pickFile() { filePath = p }
                        }
                    }
                    LabeledContent("列名映射") {
                        HStack(spacing: 8) {
                            TextField("日期", text: $dateCol).font(.callout.monospaced())
                            TextField("标的", text: $symbolCol).font(.callout.monospaced())
                            TextField("数值", text: $valueCol).font(.callout.monospaced())
                        }
                    }
                }
            }
            .formStyle(.columns)

            if mode == .dsl {
                VStack(alignment: .leading, spacing: 8) {
                    tokenStrip(title: String(localized: "字段"), items: availableFields.map { ($0, $0, String(localized: "字段 \($0)")) })
                    tokenStrip(title: String(localized: "算子"), items: Self.operators.map { ($0.name, $0.snippet, $0.usage) })
                }
            }

            if let errorMsg {
                Text(errorMsg)
                    .font(.callout)
                    .foregroundStyle(QB.statusError)
                    .textSelection(.enabled)
            }

            HStack {
                Spacer()
                Button("取消") { isPresented = false }
                    .keyboardShortcut(.cancelAction)
                Button(isSaving ? String(localized: "注册中…") : String(localized: "注册并评估")) { Task { await save() } }
                    .keyboardShortcut(.defaultAction)
                    .disabled(!canSubmit)
            }
        }
        .padding(20)
        .frame(width: 560)
        .task {
            if appState.sources.isEmpty {
                await appState.loadSources()
            }
        }
    }

    private func tokenStrip(title: String, items: [(String, String, String)]) -> some View {
        HStack(spacing: 8) {
            Text(title)
                .font(.caption)
                .foregroundStyle(.secondary)
                .frame(width: 30, alignment: .leading)
            ScrollView(.horizontal, showsIndicators: false) {
                HStack(spacing: 5) {
                    ForEach(items, id: \.0) { label, snippet, helpText in
                        Button {
                            insertToken(snippet)
                        } label: {
                            Text(label)
                                .font(.caption.monospaced())
                                .padding(.horizontal, 8)
                                .padding(.vertical, 3)
                                .background(.fill.quaternary, in: Capsule())
                        }
                        .buttonStyle(.plain)
                        .help(helpText)
                    }
                }
            }
        }
    }

    private func insertToken(_ snippet: String) {
        let trimmed = newExpr.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed.isEmpty {
            newExpr = snippet
        } else if newExpr.hasSuffix("(") || newExpr.hasSuffix(" ") || newExpr.hasSuffix(",") {
            newExpr += snippet
        } else {
            newExpr += " " + snippet
        }
    }

    private func pickFile() -> String? {
        let panel = NSOpenPanel()
        panel.canChooseFiles = true
        panel.canChooseDirectories = false
        panel.allowsMultipleSelection = false
        return panel.runModal() == .OK ? panel.url?.path : nil
    }

    private func save() async {
        guard canSubmit else { return }
        let category: String?
        do {
            category = try FactorCategory.validatedTag(newCategory)
        } catch {
            errorMsg = error.localizedDescription
            return
        }
        isSaving = true
        defer { isSaving = false }
        let trimmedId = newId.trimmingCharacters(in: .whitespaces)
        let src: FactorSource
        switch mode {
        case .dsl:
            src = FactorSource(type: "dsl", expression: newExpr)
        case .artifact:
            src = FactorSource(
                type: "artifact",
                path: filePath.trimmingCharacters(in: .whitespaces),
                dateCol: dateCol.isEmpty ? "date" : dateCol,
                symbolCol: symbolCol.isEmpty ? "symbol" : symbolCol,
                valueCol: valueCol.isEmpty ? "value" : valueCol
            )
        }
        let spec = FactorSpec(
            id: trimmedId,
            name: newName.isEmpty ? trimmedId : newName,
            version: "1.0.0",
            category: category,
            source: src,
            tags: ["ui"],
            description: "",
            createdBy: "human:ui"
        )
        let generation = appState.workspaceGeneration
        do {
            _ = try await appState.client.registerFactor(spec)
            guard appState.isCurrentGeneration(generation) else { return }
            appState.factorDataDidChange()
            isPresented = false
            errorMsg = nil
            await appState.refreshAll()
            guard appState.isCurrentGeneration(generation) else { return }
            await appState.evaluateSelectedFactor(factorId: spec.id)
        } catch {
            errorMsg = error.localizedDescription
        }
    }
}

// MARK: - 定义

/// What the factor is, as facts: name, formula, fields it reads, type.
private struct FactorDefinition: View {
    let factor: FactorSpec

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            HStack(alignment: .firstTextBaseline, spacing: 10) {
                Text(verbatim: factor.name)
                    .font(.largeTitle.weight(.semibold))
                    .textSelection(.enabled)
                Text(verbatim: FactorCategory.name(factor.categoryTag))
                    .font(.callout.weight(.medium))
                    .foregroundStyle(Color.accentColor)
                    .padding(.horizontal, 9)
                    .padding(.vertical, 3)
                    .background(Color.accentColor.opacity(0.14), in: Capsule())
                Spacer()
                Text(verbatim: factor.id)
                    .font(.callout.monospaced())
                    .foregroundStyle(.secondary)
                    .textSelection(.enabled)
            }

            if let expr = factor.source.expression {
                Text(verbatim: expr)
                    .font(.system(.title3, design: .monospaced))
                    .lineSpacing(4)
                    .textSelection(.enabled)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(16)
                    .background(.fill.quinary, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
            } else if let path = factor.source.path {
                Text(verbatim: path)
                    .font(.body.monospaced())
                    .textSelection(.enabled)
                    .padding(16)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(.fill.quinary, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
            }

            FlowLayout {
                FactTag(text: factor.isCrossSectional ? String(localized: "截面") : String(localized: "时序"))
                ForEach(factor.requires ?? [], id: \.self) { field in
                    FactTag(text: field, mono: true, truncates: true)
                }
            }
        }
    }
}

// MARK: - Building blocks

private struct ChartCard<Accessory: View, Content: View>: View {
    let title: String
    @ViewBuilder let accessory: () -> Accessory
    @ViewBuilder let content: () -> Content

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack(alignment: .firstTextBaseline, spacing: 8) {
                Text(title).font(.headline)
                Spacer(minLength: 8)
                accessory()
            }
            content()
        }
        .padding(16)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(.fill.quinary, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
    }
}
