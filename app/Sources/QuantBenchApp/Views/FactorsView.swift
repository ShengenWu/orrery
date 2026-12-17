import Charts
import SwiftUI

struct FactorsView: View {
    @EnvironmentObject var appState: AppState
    @State private var showNewSheet = false
    @State private var newId = ""
    @State private var newName = ""
    @State private var newExpr = "cs_zscore(ts_ret(close, 10))"
    @State private var newCategory = "momentum"
    @State private var errorMsg: String?

    private let quantilePalette: [Color] = [
        Color.secondary.opacity(0.55),
        Color.blue.opacity(0.65),
        Color.cyan.opacity(0.80),
        Color.teal,
        Color.mint
    ]

    var body: some View {
        ZStack(alignment: .bottomTrailing) {
            HSplitView {
                ScrollView {
                    VStack(spacing: 8) {
                        ForEach(appState.factors) { factor in
                            let isSel = factor.id == appState.selectedFactorId
                            VStack(alignment: .leading, spacing: 5) {
                                HStack {
                                    Text(factor.name).font(.subheadline.weight(.semibold))
                                    Spacer()
                                    Text(factor.category.uppercased())
                                        .font(.caption2.weight(.semibold))
                                        .foregroundStyle(.secondary)
                                        .padding(.horizontal, 7)
                                        .padding(.vertical, 2)
                                        .background(.primary.opacity(0.07), in: Capsule())
                                }
                                Text(factor.id).font(.caption2.monospaced()).foregroundStyle(.secondary)
                                if let expr = factor.source.expression {
                                    Text(expr)
                                        .font(.caption2.monospaced())
                                        .foregroundStyle(Color.cyan)
                                        .lineLimit(2)
                                }
                            }
                            .padding(12)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .background(
                                RoundedRectangle(cornerRadius: 14, style: .continuous)
                                    .fill(isSel ? Color.cyan.opacity(0.16) : Color.primary.opacity(0.04))
                            )
                            .overlay(
                                RoundedRectangle(cornerRadius: 14, style: .continuous)
                                    .strokeBorder(isSel ? Color.cyan.opacity(0.45) : Color.primary.opacity(0.05), lineWidth: 1)
                            )
                            .contentShape(Rectangle())
                            .onTapGesture {
                                Task { await appState.evaluateSelectedFactor(factorId: factor.id) }
                            }
                        }
                    }
                    .padding(14)
                }
                .frame(minWidth: 270, idealWidth: 320, maxWidth: 380)

                ScrollView {
                    if let ev = appState.factorEval {
                        VStack(alignment: .leading, spacing: 16) {
                            HStack(alignment: .firstTextBaseline, spacing: 16) {
                                Text(String(format: "%+.4f", ev.meanRankIc))
                                    .font(.system(size: 42, weight: .light, design: .rounded))
                                    .monospacedDigit()
                                    .foregroundStyle(ev.meanRankIc >= 0 ? Color.mint : Color.red)
                                VStack(alignment: .leading, spacing: 3) {
                                    Text("MEAN RANK IC · \(ev.forwardDays)D FORWARD")
                                        .font(.caption2.weight(.semibold))
                                        .tracking(0.7)
                                        .foregroundStyle(.secondary)
                                    HStack(spacing: 14) {
                                        Text("ICIR \(String(format: "%.2f", ev.rankIcir))").font(.callout.monospacedDigit())
                                        Text("胜率 \(String(format: "%.1f%%", ev.icPositiveRatio * 100))").font(.callout.monospacedDigit()).foregroundStyle(.secondary)
                                        Text("多空 \(String(format: "%+.2f%%", ev.longShortCagr * 100))").font(.callout.monospacedDigit()).foregroundStyle(ev.longShortCagr >= 0 ? .mint : .red)
                                    }
                                }
                            }
                            .padding(.top, 4)

                            WeatherBentoCard(title: "Quantile Cumulative Equity", systemImage: "chart.xyaxis.line", trailing: "Q1 → Q5") {
                                Chart {
                                    ForEach(ev.quantileCurves) { curve in
                                        let step = max(1, curve.points.count / 260)
                                        let pts = stride(from: 0, to: curve.points.count, by: step).map { curve.points[$0] }
                                        let color = quantilePalette[min(max(0, curve.quantile - 1), quantilePalette.count - 1)]
                                        ForEach(pts) { pt in
                                            LineMark(
                                                x: .value("Date", pt.date),
                                                y: .value("Equity", pt.value)
                                            )
                                            .foregroundStyle(by: .value("Quantile", curve.label))
                                            .lineStyle(StrokeStyle(lineWidth: curve.quantile == 5 ? 2.4 : 1.4))
                                        }
                                        .foregroundStyle(color)
                                    }
                                }
                                .chartForegroundStyleScale([
                                    "Q1": quantilePalette[0],
                                    "Q2": quantilePalette[1],
                                    "Q3": quantilePalette[2],
                                    "Q4": quantilePalette[3],
                                    "Q5": quantilePalette[4]
                                ])
                                .chartXAxis(.hidden)
                                .frame(height: 250)
                            }

                            WeatherBentoCard(title: "Quantile Annualized Return (CAGR)", systemImage: "chart.bar", trailing: "Monotonicity") {
                                Chart {
                                    ForEach(Array(ev.quantileCagr.enumerated()), id: \.offset) { idx, cagr in
                                        BarMark(
                                            x: .value("Quantile", "Q\(idx + 1)"),
                                            y: .value("CAGR", cagr * 100)
                                        )
                                        .cornerRadius(6)
                                        .foregroundStyle(quantilePalette[min(idx, quantilePalette.count - 1)])
                                    }
                                }
                                .frame(height: 150)
                            }
                        }
                        .padding(22)
                        .padding(.bottom, 70)
                    } else {
                        ContentUnavailableView("选择一个因子查看 IC 与分层净值", systemImage: "function")
                            .padding(.top, 80)
                    }
                }
            }

            GlassEffectContainer {
                Button {
                    showNewSheet = true
                } label: {
                    Label("新建 DSL 因子", systemImage: "plus")
                        .font(.callout.weight(.semibold))
                        .padding(.horizontal, 6)
                        .padding(.vertical, 4)
                }
                .buttonStyle(.glassProminent)
            }
            .padding(20)
        }
        .sheet(isPresented: $showNewSheet) {
            VStack(alignment: .leading, spacing: 12) {
                Text("注册新 DSL 因子").font(.headline)
                TextField("Factor ID (e.g. mom_10)", text: $newId)
                TextField("Display Name", text: $newName)
                TextField("Category", text: $newCategory)
                TextField("DSL Expression", text: $newExpr)
                    .font(.body.monospaced())
                if let errorMsg {
                    Text(errorMsg).font(.caption).foregroundStyle(.red)
                }
                HStack {
                    Spacer()
                    Button("取消") { showNewSheet = false }
                        .buttonStyle(.glass)
                    Button("注册并评估") {
                        Task {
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
                                showNewSheet = false
                                errorMsg = nil
                                await appState.refreshAll()
                                await appState.evaluateSelectedFactor(factorId: spec.id)
                            } catch {
                                errorMsg = error.localizedDescription
                            }
                        }
                    }
                    .buttonStyle(.glassProminent)
                    .disabled(newId.isEmpty || newExpr.isEmpty)
                }
            }
            .padding(20)
            .frame(width: 460)
        }
    }
}
