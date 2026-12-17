import SwiftUI

struct ContentView: View {
    @EnvironmentObject var appState: AppState
    @State private var showInspector = true
    @State private var expandAgentPill = false
    @Namespace private var agentNamespace

    var body: some View {
        NavigationSplitView {
            List(SidebarTab.allCases, selection: $appState.selectedTab) { tab in
                Label(tab.title, systemImage: tab.systemImage)
                    .tag(tab)
            }
            .listStyle(.sidebar)
            .safeAreaInset(edge: .bottom) {
                agentStatusMorphingControl
                    .padding(.horizontal, 12)
                    .padding(.bottom, 12)
            }
            .navigationSplitViewColumnWidth(min: 200, ideal: 220, max: 260)
        } detail: {
            ZStack(alignment: .top) {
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

                if let banner = appState.statusBanner {
                    GlassEffectContainer {
                        HStack(spacing: 10) {
                            Image(systemName: "sparkles")
                                .foregroundStyle(.tint)
                            Text(banner)
                                .font(.callout)
                                .lineLimit(1)
                            Button {
                                withAnimation(.bouncy) { appState.statusBanner = nil }
                            } label: {
                                Image(systemName: "xmark")
                                    .font(.caption.weight(.semibold))
                            }
                            .buttonStyle(.glass)
                            .buttonBorderShape(.circle)
                        }
                        .padding(.horizontal, 14)
                        .padding(.vertical, 8)
                        .glassEffect(.regular, in: .capsule)
                    }
                    .padding(.top, 12)
                    .transition(.scale.combined(with: .opacity))
                }
            }
            .inspector(isPresented: $showInspector) {
                InspectorPanel()
                    .inspectorColumnWidth(min: 260, ideal: 300, max: 360)
            }
        }
        .toolbar {
            ToolbarItemGroup(placement: .navigation) {
                if let ws = appState.workspace {
                    Picker("Dataset", selection: $appState.selectedDatasetId) {
                        ForEach(ws.datasets) { ds in
                            Text("\(ws.name) · \(ds.id) (\(ds.symbolCount))").tag(ds.id)
                        }
                    }
                    .frame(minWidth: 190)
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

    private var agentStatusMorphingControl: some View {
        GlassEffectContainer(spacing: 12) {
            VStack(alignment: .leading, spacing: 8) {
                if expandAgentPill {
                    VStack(alignment: .leading, spacing: 8) {
                        Toggle("允许 Agent 控制视口", isOn: $appState.allowAgentControl)
                            .toggleStyle(.switch)
                            .controlSize(.small)
                            .font(.caption)
                        if let latest = appState.recentAgentLog.first {
                            Text(latest)
                                .font(.caption2)
                                .foregroundStyle(.secondary)
                                .lineLimit(2)
                        } else {
                            Text("等待 MCP / Agent 指令…")
                                .font(.caption2)
                                .foregroundStyle(.secondary)
                        }
                    }
                    .padding(12)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .glassEffect(.regular, in: .rect(cornerRadius: 16))
                    .glassEffectID("agentDetails", in: agentNamespace)
                }

                Button {
                    withAnimation(.bouncy) {
                        expandAgentPill.toggle()
                    }
                } label: {
                    HStack(spacing: 8) {
                        Circle()
                            .fill(appState.isAgentLive ? Color.green : Color.orange)
                            .frame(width: 8, height: 8)
                        Text(appState.isAgentLive ? "Agent Live" : "Engine Offline")
                            .font(.caption.weight(.semibold))
                        Spacer()
                        Image(systemName: expandAgentPill ? "chevron.down" : "chevron.up")
                            .font(.caption2.weight(.semibold))
                            .foregroundStyle(.secondary)
                    }
                    .padding(.horizontal, 12)
                    .padding(.vertical, 8)
                    .frame(maxWidth: .infinity)
                }
                .buttonStyle(.plain)
                .glassEffect(
                    appState.isAgentLive ? .regular.tint(.green.opacity(0.14)) : .regular,
                    in: .capsule
                )
                .glassEffectID("agentPill", in: agentNamespace)
            }
        }
    }

    private func oosGuardBadge(_ guardInfo: SnoopingGuard) -> some View {
        Label("OOS ×\(guardInfo.oosAccessCount)", systemImage: guardInfo.isTrulyUnseen ? "checkmark.shield" : "exclamationmark.triangle.fill")
            .font(.caption.monospacedDigit().weight(.medium))
            .foregroundStyle(guardInfo.isTrulyUnseen ? .green : .orange)
            .padding(.horizontal, 10)
            .padding(.vertical, 4)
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
                    .qbContentCard()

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
                        .qbContentCard()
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
                            .padding(10)
                            .background(.primary.opacity(0.04), in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                        }
                    }
                    .qbContentCard()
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
                    .qbContentCard()
                }
            }
            .padding(14)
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
