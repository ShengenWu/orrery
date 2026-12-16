import SwiftUI

struct ContentView: View {
    @EnvironmentObject var appState: AppState
    @State private var showInspector = true

    var body: some View {
        NavigationSplitView {
            List(SidebarTab.allCases, selection: $appState.selectedTab) { tab in
                Label(tab.title, systemImage: tab.systemImage)
                    .tag(tab)
            }
            .listStyle(.sidebar)
            .safeAreaInset(edge: .bottom) {
                agentStatusPill
                    .padding(12)
            }
            .navigationSplitViewColumnWidth(min: 190, ideal: 215, max: 250)
        } detail: {
            VStack(spacing: 0) {
                if let banner = appState.statusBanner {
                    HStack(spacing: 8) {
                        Image(systemName: "sparkles")
                            .foregroundStyle(.cyan)
                        Text(banner)
                            .font(.callout)
                            .lineLimit(1)
                        Spacer()
                        Button("关闭") { appState.statusBanner = nil }
                            .buttonStyle(.borderless)
                            .font(.caption)
                    }
                    .padding(.horizontal, 14)
                    .padding(.vertical, 8)
                    .background(.ultraThinMaterial)
                }

                Group {
                    switch appState.selectedTab {
                    case .overview:
                        OverviewView()
                    case .factors:
                        FactorsView()
                    case .strategies:
                        StrategiesView()
                    case .chart:
                        ChartReplayView()
                    case .lineage:
                        LineageView()
                    }
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            }
            .inspector(isPresented: $showInspector) {
                InspectorPanel()
                    .inspectorColumnWidth(min: 260, ideal: 300, max: 360)
            }
        }
        .toolbar {
            ToolbarItemGroup(placement: .navigation) {
                if let ws = appState.workspace {
                    Text(ws.name)
                        .font(.headline)
                    Picker("Dataset", selection: $appState.selectedDatasetId) {
                        ForEach(ws.datasets) { ds in
                            Text("\(ds.id) (\(ds.symbolCount))").tag(ds.id)
                        }
                    }
                    .frame(width: 170)
                }
            }
            ToolbarItemGroup(placement: .primaryAction) {
                if let run = appState.selectedRun {
                    oosGuardBadge(run.snoopingGuard)
                }
                Button {
                    Task { await appState.refreshAll() }
                } label: {
                    Label("Refresh", systemImage: "arrow.clockwise")
                }
                Button {
                    showInspector.toggle()
                } label: {
                    Label("Inspector", systemImage: "sidebar.right")
                }
            }
        }
        .onChange(of: appState.selectedTab) { _, _ in
            Task { await appState.syncUiContext() }
        }
    }

    private var agentStatusPill: some View {
        HStack(spacing: 8) {
            Circle()
                .fill(appState.isAgentLive ? Color.green : Color.orange)
                .frame(width: 8, height: 8)
            VStack(alignment: .leading, spacing: 1) {
                Text(appState.isAgentLive ? "Agent WS Live" : "Engine Offline")
                    .font(.caption.weight(.semibold))
                Text(appState.allowAgentControl ? "UI 控制已开启" : "UI 控制已锁定")
                    .font(.caption2)
                    .foregroundStyle(.secondary)
            }
            Spacer()
            Toggle("", isOn: $appState.allowAgentControl)
                .toggleStyle(.switch)
                .controlSize(.mini)
                .labelsHidden()
        }
        .qbGlassCard(cornerRadius: 12)
    }

    private func oosGuardBadge(_ guardInfo: SnoopingGuard) -> some View {
        HStack(spacing: 4) {
            Image(systemName: guardInfo.isTrulyUnseen ? "checkmark.shield" : "exclamationmark.triangle.fill")
                .foregroundStyle(guardInfo.isTrulyUnseen ? .green : .orange)
            Text("OOS ×\(guardInfo.oosAccessCount)")
                .font(.caption.monospacedDigit())
        }
        .padding(.horizontal, 8)
        .padding(.vertical, 4)
        .background(.ultraThinMaterial, in: Capsule())
        .help("该样本外窗口已被查询 \(guardInfo.oosAccessCount) 次")
    }
}

struct InspectorPanel: View {
    @EnvironmentObject var appState: AppState

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 14) {
                if let run = appState.selectedRun {
                    VStack(alignment: .leading, spacing: 8) {
                        Text("当前策略摘要")
                            .font(.headline)
                        Text(run.strategyName)
                            .font(.subheadline.weight(.medium))
                        Text(run.runId)
                            .font(.caption.monospaced())
                            .foregroundStyle(.secondary)

                        Divider()
                        metricRow("Full CAGR", pct(run.metrics.full.cagr))
                        metricRow("Full Sharpe", String(format: "%.2f", run.metrics.full.sharpe))
                        metricRow("Full MaxDD", pct(run.metrics.full.maxDd))
                        Divider()
                        metricRow("OOS CAGR", pct(run.metrics.outOfSample.cagr))
                        metricRow("Bench OOS", pct(run.metrics.benchmarkOos.cagr))
                        metricRow("OOS Sharpe", String(format: "%.2f", run.metrics.outOfSample.sharpe))
                        metricRow("OOS Trades", "\(run.metrics.outOfSample.tradeCount)")
                    }
                    .qbGlassCard()

                    if !run.costSensitivity.isEmpty {
                        VStack(alignment: .leading, spacing: 6) {
                            Text("成本敏感性 (OOS)")
                                .font(.headline)
                            ForEach(run.costSensitivity) { pt in
                                HStack {
                                    Text("\(Int(pt.totalBps)) bps")
                                        .font(.caption.monospacedDigit())
                                        .foregroundStyle(.secondary)
                                    Spacer()
                                    Text(pct(pt.oosCagr))
                                        .font(.caption.monospacedDigit())
                                    Text("SR \(String(format: "%.2f", pt.oosSharpe))")
                                        .font(.caption.monospacedDigit())
                                        .foregroundStyle(.secondary)
                                }
                            }
                        }
                        .qbGlassCard()
                    }
                }

                if let bundle = appState.chartBundle, !bundle.annotations.isEmpty {
                    VStack(alignment: .leading, spacing: 8) {
                        Text("Agent 批注 (\(bundle.symbol))")
                            .font(.headline)
                        ForEach(bundle.annotations) { ann in
                            VStack(alignment: .leading, spacing: 3) {
                                HStack {
                                    Text(ann.title).font(.caption.weight(.semibold))
                                    Spacer()
                                    Text(ann.time).font(.caption2.monospaced()).foregroundStyle(.secondary)
                                }
                                Text(ann.body).font(.caption).foregroundStyle(.secondary)
                            }
                            .padding(8)
                            .background(.white.opacity(0.04), in: RoundedRectangle(cornerRadius: 8))
                        }
                    }
                    .qbGlassCard()
                }

                if !appState.recentAgentLog.isEmpty {
                    VStack(alignment: .leading, spacing: 6) {
                        Text("Agent 实时事件")
                            .font(.headline)
                        ForEach(appState.recentAgentLog.prefix(6), id: \.self) { line in
                            Text("• \(line)")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                    }
                    .qbGlassCard()
                }
            }
            .padding(12)
        }
    }

    private func metricRow(_ label: String, _ value: String) -> some View {
        HStack {
            Text(label).font(.caption).foregroundStyle(.secondary)
            Spacer()
            Text(value).font(.caption.monospacedDigit().weight(.medium))
        }
    }

    private func pct(_ v: Double) -> String {
        String(format: "%.2f%%", v * 100.0)
    }
}
