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

    var body: some View {
        ZStack(alignment: .bottomTrailing) {
            HSplitView {
                List(appState.factors, selection: $appState.selectedFactorId) { factor in
                    VStack(alignment: .leading, spacing: 4) {
                        HStack {
                            Text(factor.name).font(.headline)
                            Spacer()
                            Text(factor.category)
                                .font(.caption2)
                                .padding(.horizontal, 6)
                                .padding(.vertical, 2)
                                .background(.primary.opacity(0.07), in: Capsule())
                        }
                        Text(factor.id).font(.caption.monospaced()).foregroundStyle(.secondary)
                        if let expr = factor.source.expression {
                            Text(expr)
                                .font(.caption2.monospaced())
                                .foregroundStyle(.tint)
                                .lineLimit(2)
                        }
                    }
                    .padding(.vertical, 4)
                    .tag(factor.id)
                }
                .frame(minWidth: 280, idealWidth: 340)
                .onChange(of: appState.selectedFactorId) { _, fid in
                    if let fid {
                        Task { await appState.evaluateSelectedFactor(factorId: fid) }
                    }
                }

                ScrollView {
                    if let ev = appState.factorEval {
                        VStack(alignment: .leading, spacing: 14) {
                            HStack(spacing: 12) {
                                statBox("RankIC", String(format: "%.4f", ev.meanRankIc))
                                statBox("RankICIR", String(format: "%.2f", ev.rankIcir))
                                statBox("IC 胜率", String(format: "%.1f%%", ev.icPositiveRatio * 100))
                                statBox("多空年化", String(format: "%.2f%%", ev.longShortCagr * 100))
                                statBox("日均换手", String(format: "%.1f%%", ev.avgDailyTurnover * 100))
                            }

                            VStack(alignment: .leading, spacing: 8) {
                                Text("5 分位累计净值 (Q1 → Q5)")
                                    .font(.headline)
                                Chart {
                                    ForEach(ev.quantileCurves) { curve in
                                        let step = max(1, curve.points.count / 250)
                                        let pts = stride(from: 0, to: curve.points.count, by: step).map { curve.points[$0] }
                                        ForEach(pts) { pt in
                                            LineMark(
                                                x: .value("Date", pt.date),
                                                y: .value("Equity", pt.value)
                                            )
                                            .foregroundStyle(by: .value("Quantile", curve.label))
                                        }
                                    }
                                }
                                .chartXAxis(.hidden)
                                .frame(height: 250)
                            }
                            .qbContentCard()

                            VStack(alignment: .leading, spacing: 8) {
                                Text("分位年化收益 (CAGR)")
                                    .font(.headline)
                                Chart {
                                    ForEach(Array(ev.quantileCagr.enumerated()), id: \.offset) { idx, cagr in
                                        BarMark(
                                            x: .value("Quantile", "Q\(idx + 1)"),
                                            y: .value("CAGR", cagr * 100)
                                        )
                                        .foregroundStyle(cagr >= 0 ? Color.teal : Color.red)
                                    }
                                }
                                .frame(height: 150)
                            }
                            .qbContentCard()
                        }
                        .padding(18)
                        .padding(.bottom, 64)
                    } else {
                        ContentUnavailableView("选择一个因子查看 IC 与分层净值", systemImage: "function")
                            .padding(.top, 60)
                    }
                }
            }

            // Floating Liquid Glass primary action button over scrollable content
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

    private func statBox(_ label: String, _ val: String) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(label).font(.caption).foregroundStyle(.secondary)
            Text(val).font(.headline.monospacedDigit())
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .qbContentCard(cornerRadius: 12)
    }
}
