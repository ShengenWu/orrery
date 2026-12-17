import Charts
import SwiftUI

/// 因子: what the factor is (定义, independent of data) above how it did on one dataset (表现).
struct FactorsView: View {
    @EnvironmentObject var appState: AppState

    /// Sequential palette: Q1 (lowest factor value) faint → Q5 (highest) strong.
    static let quantileColors: [Color] = (0..<5).map { i in
        Color.accentColor.opacity(0.25 + Double(i) * 0.1875)
    }

    var body: some View {
        HStack(spacing: 0) {
            List(selection: Binding(
                get: { listSelection },
                set: { select($0) }
            )) {
                Section {
                    ForEach(appState.factors) { factor in
                        FactorRow(factor: factor).tag(factor.id)
                    }
                } header: {
                    Text("\(appState.factors.count) 个因子")
                }
            }
            .listStyle(.sidebar)
            .scrollContentBackground(.hidden)
            .frame(width: 280)

            Divider()

            ScrollView {
                if comparing {
                    VStack(alignment: .leading, spacing: 24) {
                        scopeControls
                        FactorCompareView()
                    }
                    .padding(.horizontal, 32)
                    .padding(.vertical, 28)
                    .frame(maxWidth: 1000, alignment: .leading)
                    .frame(maxWidth: .infinity)
                } else if let factor = selectedFactor {
                    VStack(alignment: .leading, spacing: 24) {
                        FactorDefinition(factor: factor)
                        Divider()
                        performance(factor)
                    }
                    .padding(.horizontal, 32)
                    .padding(.vertical, 28)
                    .frame(maxWidth: 1000, alignment: .leading)
                    .frame(maxWidth: .infinity)
                } else {
                    ContentUnavailableView("选择一个因子", systemImage: "function")
                        .padding(.top, 120)
                }
            }
            .frame(maxWidth: .infinity)
        }
        .sheet(isPresented: $appState.showNewFactor) {
            NewFactorSheet(isPresented: $appState.showNewFactor)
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
        let ordered = appState.factors.map(\.id).filter(ids.contains)
        if ordered.count >= 2 {
            Task { await appState.correlateFactors(ordered) }
        } else if let id = ordered.first {
            appState.compareFactorIds = []
            appState.factorCorr = nil
            Task { await appState.evaluateSelectedFactor(factorId: id) }
        }
    }

    private var selectedFactor: FactorSpec? {
        guard let id = appState.selectedFactorId else { return nil }
        return appState.factors.first(where: { $0.id == id })
    }

    // MARK: 表现

    private func performance(_ factor: FactorSpec) -> some View {
        VStack(alignment: .leading, spacing: 16) {
            scopeControls

            if let err = appState.factorEvalError {
                Label(err, systemImage: "exclamationmark.triangle")
                    .foregroundStyle(QB.loss)
                    .textSelection(.enabled)
            } else if let ev = appState.factorEval, ev.factorId == factor.id {
                Group {
                    keyNumbers(ev)
                    charts(ev)
                }
                .opacity(appState.isEvaluating ? 0.5 : 1)
            } else {
                ProgressView()
                    .frame(maxWidth: .infinity)
                    .padding(.vertical, 60)
            }
        }
    }

    /// 标的池 · 数据源 · 时间窗. Changing any of them re-evaluates.
    private var scopeControls: some View {
        let universe = appState.effectiveEvalUniverse
        let sources = appState.sources(forMarket: universe?.market)
        let primary = appState.primarySource(forMarket: universe?.market)
        return HStack(spacing: 16) {
            Picker("标的池", selection: Binding(
                get: { universe?.id },
                set: { appState.evalUniverseId = $0; appState.evalSourceId = nil; reevaluate() }
            )) {
                ForEach(appState.workspace?.universes ?? []) { u in Text(u.name).tag(Optional(u.id)) }
            }
            .fixedSize()
            Picker("数据源", selection: Binding(
                get: { appState.evalSourceId },
                set: { appState.evalSourceId = $0; reevaluate() }
            )) {
                Text(appState.sourceName(primary)).tag(String?.none)
                ForEach(sources.filter { $0.id != primary }) { s in Text(s.name).tag(Optional(s.id)) }
            }
            .fixedSize()
            Picker("时间窗", selection: Binding(
                get: { appState.evalWindow },
                set: { appState.evalWindow = $0; reevaluate() }
            )) {
                ForEach(EvalWindow.allCases) { Text($0.rawValue).tag($0) }
            }
            .pickerStyle(.segmented)
            .fixedSize()
            Spacer()
            if appState.isEvaluating || appState.isCorrelating { ProgressView().controlSize(.small) }
        }
    }

    private func reevaluate() {
        if comparing {
            let ids = appState.compareFactorIds
            Task { await appState.correlateFactors(ids) }
            return
        }
        guard let fid = appState.selectedFactorId else { return }
        Task { await appState.evaluateSelectedFactor(factorId: fid) }
    }

    private func keyNumbers(_ ev: FactorEvaluation) -> some View {
        LazyVGrid(columns: [GridItem(.adaptive(minimum: 130), spacing: 10)], spacing: 10) {
            MetricTile(label: "Rank IC", value: String(format: "%+.3f", ev.meanRankIc), color: QB.signColor(ev.meanRankIc))
            MetricTile(label: "Rank ICIR", value: String(format: "%.2f", ev.rankIcir))
            MetricTile(label: "IC > 0", value: QB.pct(ev.icPositiveRatio, digits: 0))
            MetricTile(label: "多空年化", value: QB.signedPct(ev.longShortCagr, digits: 1), color: QB.signColor(ev.longShortCagr))
            MetricTile(label: "日均换手", value: QB.pct(ev.avgDailyTurnover, digits: 1))
            MetricTile(label: "预测期", value: "\(ev.forwardDays) 日")
        }
    }

    private func charts(_ ev: FactorEvaluation) -> some View {
        VStack(alignment: .leading, spacing: 14) {
            ChartCard(title: "分组净值") {
                HStack(spacing: 12) {
                    ForEach(0..<5, id: \.self) { i in
                        LegendItem(label: "Q\(i + 1)", color: Self.quantileColors[i])
                    }
                }
            } content: {
                quantileChart(ev)
            }

            HStack(alignment: .top, spacing: 14) {
                ChartCard(title: "月度 Rank IC") {
                    EmptyView()
                } content: {
                    icChart(ev)
                }
                ChartCard(title: "分组年化") {
                    EmptyView()
                } content: {
                    quantileBars(ev)
                }
            }
        }
    }

    private func quantileBars(_ ev: FactorEvaluation) -> some View {
        Chart(Array(ev.quantileCagr.enumerated()), id: \.offset) { idx, cagr in
            BarMark(x: .value("分组", "Q\(idx + 1)"), y: .value("年化", cagr))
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

    private struct MonthIc: Identifiable {
        let id: String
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
            return MonthIc(id: k, date: d, value: g.0 / Double(g.1))
        }
    }

    private func icChart(_ ev: FactorEvaluation) -> some View {
        Chart {
            ForEach(monthlyIc(ev)) { m in
                BarMark(x: .value("月份", m.date, unit: .month), y: .value("IC", m.value))
                    .foregroundStyle(m.value >= 0 ? QB.gain : QB.loss)
            }
            RuleMark(y: .value("均值", ev.meanRankIc))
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

    private func quantileChart(_ ev: FactorEvaluation) -> some View {
        Chart {
            ForEach(ev.quantileCurves) { curve in
                let step = max(1, curve.points.count / 300)
                ForEach(Array(stride(from: 0, to: curve.points.count, by: step)), id: \.self) { i in
                    let p = curve.points[i]
                    if let d = QB.date(p.date) {
                        LineMark(
                            x: .value("日期", d),
                            y: .value("净值", p.value),
                            series: .value("分组", curve.label)
                        )
                        .foregroundStyle(Self.quantileColors[min(max(curve.quantile - 1, 0), 4)])
                        .lineStyle(StrokeStyle(lineWidth: curve.quantile == 5 || curve.quantile == 1 ? 2 : 1.2))
                    }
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

private struct FactorRow: View {
    let factor: FactorSpec

    var body: some View {
        VStack(alignment: .leading, spacing: 3) {
            HStack(alignment: .firstTextBaseline) {
                Text(factor.name)
                    .font(.body.weight(.medium))
                    .lineLimit(1)
                Spacer()
                Text(Self.categoryName(factor.category))
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            Text(factor.id)
                .font(.caption.monospaced())
                .foregroundStyle(.secondary)
                .lineLimit(1)
        }
        .padding(.vertical, 4)
    }

    static func categoryName(_ c: String) -> String {
        switch c.lowercased() {
        case "momentum": return "动量"
        case "trend": return "趋势"
        case "volatility": return "波动率"
        case "value": return "价值"
        case "quality": return "质量"
        case "reversal", "mean_reversion": return "反转"
        case "volume", "liquidity": return "量能"
        default: return c
        }
    }
}

private struct NewFactorSheet: View {
    @EnvironmentObject var appState: AppState
    @Binding var isPresented: Bool
    @State private var newId = ""
    @State private var newName = ""
    @State private var newExpr = "cs_zscore(ts_ret(close, 10))"
    @State private var newCategory = "momentum"
    @State private var errorMsg: String?
    @State private var isSaving = false

    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            Text("新建因子").font(.title3.weight(.semibold))
            Form {
                TextField("ID", text: $newId, prompt: Text("例如 mom_10"))
                TextField("名称", text: $newName, prompt: Text("可选，默认同 ID"))
                TextField("类别", text: $newCategory)
                TextField("DSL 表达式", text: $newExpr)
                    .font(.body.monospaced())
            }
            .formStyle(.columns)

            if let errorMsg {
                Text(errorMsg).font(.callout).foregroundStyle(QB.loss)
            }

            HStack {
                Spacer()
                Button("取消") { isPresented = false }
                    .keyboardShortcut(.cancelAction)
                Button(isSaving ? "注册中…" : "注册并评估") { Task { await save() } }
                    .keyboardShortcut(.defaultAction)
                    .disabled(newId.isEmpty || newExpr.isEmpty || isSaving)
            }
        }
        .padding(20)
        .frame(width: 460)
    }

    private func save() async {
        isSaving = true
        defer { isSaving = false }
        let spec = FactorSpec(
            id: newId.trimmingCharacters(in: .whitespaces),
            name: newName.isEmpty ? newId : newName,
            version: "1.0.0",
            category: newCategory,
            source: FactorSource(type: "dsl", expression: newExpr, path: nil),
            tags: ["ui"],
            description: "",
            createdBy: "human:ui"
        )
        do {
            _ = try await appState.client.registerFactor(spec)
            isPresented = false
            errorMsg = nil
            await appState.refreshAll()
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
                Text(factor.name)
                    .font(.largeTitle.weight(.semibold))
                    .textSelection(.enabled)
                Text(FactorRow.categoryName(factor.category))
                    .font(.callout.weight(.medium))
                    .foregroundStyle(Color.accentColor)
                    .padding(.horizontal, 9)
                    .padding(.vertical, 3)
                    .background(Color.accentColor.opacity(0.14), in: Capsule())
                Spacer()
                Text(factor.id)
                    .font(.callout.monospaced())
                    .foregroundStyle(.secondary)
                    .textSelection(.enabled)
            }

            if let expr = factor.source.expression {
                Text(expr)
                    .font(.system(.title3, design: .monospaced))
                    .lineSpacing(4)
                    .textSelection(.enabled)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(16)
                    .background(.fill.quinary, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
            } else if let path = factor.source.path {
                Text(path)
                    .font(.body.monospaced())
                    .textSelection(.enabled)
                    .padding(16)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(.fill.quinary, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
            }

            HStack(spacing: 8) {
                FactTag(text: factor.isCrossSectional ? "截面" : "时序")
                ForEach(factor.requires ?? [], id: \.self) { field in
                    FactTag(text: field, mono: true)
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
