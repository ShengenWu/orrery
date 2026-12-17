import Charts
import SwiftUI

struct FactorsView: View {
    @EnvironmentObject var appState: AppState
    @State private var showNewSheet = false

    /// Sequential palette: Q1 (lowest factor value) faint → Q5 (highest) strong.
    static let quantileColors: [Color] = (0..<5).map { i in
        Color.accentColor.opacity(0.25 + Double(i) * 0.1875)
    }

    var body: some View {
        HStack(spacing: 0) {
            List(selection: Binding(
                get: { appState.selectedFactorId },
                set: { id in
                    if let id { Task { await appState.evaluateSelectedFactor(factorId: id) } }
                }
            )) {
                ForEach(appState.factors) { factor in
                    FactorRow(factor: factor).tag(factor.id)
                }
            }
            .listStyle(.inset)
            .frame(width: 300)

            Divider()

            ScrollView {
                if let ev = appState.factorEval {
                    detail(ev)
                        .padding(24)
                } else {
                    ContentUnavailableView("选择左侧因子查看评估结果", systemImage: "function")
                        .padding(.top, 120)
                }
            }
            .frame(maxWidth: .infinity)
        }
        .toolbar {
            ToolbarItem {
                Button {
                    showNewSheet = true
                } label: {
                    Label("新建因子", systemImage: "plus")
                }
                .help("用 DSL 表达式注册新因子")
            }
        }
        .sheet(isPresented: $showNewSheet) {
            NewFactorSheet(isPresented: $showNewSheet)
        }
    }

    private func detail(_ ev: FactorEvaluation) -> some View {
        let factor = appState.factors.first(where: { $0.id == ev.factorId })
        return VStack(alignment: .leading, spacing: 20) {
            VStack(alignment: .leading, spacing: 4) {
                Text(factor?.name ?? ev.factorId)
                    .font(.title2.weight(.semibold))
                if let expr = factor?.source.expression {
                    Text(expr)
                        .font(.callout.monospaced())
                        .foregroundStyle(.secondary)
                        .textSelection(.enabled)
                }
            }

            HStack(alignment: .top, spacing: 32) {
                Stat(label: "Rank IC 均值", value: String(format: "%+.4f", ev.meanRankIc), color: QB.signColor(ev.meanRankIc),
                     help: "因子值与未来 \(ev.forwardDays) 日收益的秩相关系数均值")
                Stat(label: "Rank ICIR", value: QB.num(ev.rankIcir), help: "IC 均值 ÷ IC 标准差，衡量稳定性")
                Stat(label: "IC 为正占比", value: QB.pct(ev.icPositiveRatio, digits: 1))
                Stat(label: "多空年化", value: QB.signedPct(ev.longShortCagr), color: QB.signColor(ev.longShortCagr),
                     help: "做多最高分组、做空最低分组的年化收益")
                Stat(label: "日均换手", value: QB.pct(ev.avgDailyTurnover, digits: 1))
            }

            Panel(title: "分组净值", detail: "按因子值从低到高分为 5 组，预测期 \(ev.forwardDays) 日") {
                HStack(spacing: 12) {
                    ForEach(0..<5, id: \.self) { i in
                        LegendItem(label: "Q\(i + 1)", color: Self.quantileColors[i])
                    }
                }
            } content: {
                quantileChart(ev)
            }

            Panel(title: "各组年化收益", detail: "理想情况应从 Q1 到 Q5 单调递增") {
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
                .frame(height: 170)
            }
        }
        .frame(maxWidth: 1000, alignment: .leading)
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
        }
        .padding(.vertical, 4)
        .help(factor.source.expression ?? factor.description)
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
            description: "Created in quant-bench UI",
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
