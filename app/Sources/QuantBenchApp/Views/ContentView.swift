import SwiftUI

struct ContentView: View {
    @EnvironmentObject var appState: AppState
    @State private var columnVisibility: NavigationSplitViewVisibility = .all
    @State private var showInspector = false
    @State private var expandAgentPill = false
    @Namespace private var agentNamespace

    private var atmosphericMood: AtmosphericBackground.Mood {
        guard let run = appState.selectedRun else { return .neutral }
        let excess = run.metrics.outOfSample.cagr - run.metrics.benchmarkOos.cagr
        if excess >= 0.0 { return .positive }
        if run.metrics.outOfSample.cagr < 0 { return .negative }
        return .neutral
    }

    var body: some View {
        NavigationSplitView(columnVisibility: $columnVisibility) {
            List(SidebarTab.allCases, selection: $appState.selectedTab) { tab in
                HStack {
                    Label(tab.title, systemImage: tab.systemImage)
                    Spacer()
                    if let badge = sidebarBadge(for: tab) {
                        Text(badge)
                            .font(.caption2.monospacedDigit().weight(.medium))
                            .foregroundStyle(.secondary)
                            .padding(.horizontal, 6)
                            .padding(.vertical, 2)
                            .background(.primary.opacity(0.08), in: Capsule())
                    }
                }
                .tag(tab)
            }
            .listStyle(.sidebar)
            .safeAreaInset(edge: .bottom) {
                agentStatusMorphingControl
                    .padding(.horizontal, 12)
                    .padding(.bottom, 12)
            }
            .navigationSplitViewColumnWidth(min: 205, ideal: 225, max: 260)
        } detail: {
            ZStack(alignment: .top) {
                AtmosphericBackground(accentMood: atmosphericMood)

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
                    .inspectorColumnWidth(min: 270, ideal: 310, max: 360)
            }
        }
        .navigationSplitViewStyle(.balanced)
        .toolbar {
            ToolbarItem(placement: .navigation) {
                if let ws = appState.workspace {
                    Menu {
                        ForEach(ws.datasets) { ds in
                            Button {
                                appState.selectedDatasetId = ds.id
                                Task { await appState.refreshAll() }
                            } label: {
                                Text("\(ds.id) · \(ds.symbolCount) symbols")
                            }
                        }
                    } label: {
                        HStack(spacing: 6) {
                            Text(ws.name)
                                .font(.headline)
                            Text("·")
                                .foregroundStyle(.tertiary)
                            Text(appState.selectedDatasetId)
                                .font(.subheadline)
                                .foregroundStyle(.secondary)
                        }
                    }
                    .menuStyle(.borderlessButton)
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
                    withAnimation(.snappy) { showInspector.toggle() }
                } label: {
                    Label("详情", systemImage: showInspector ? "info.circle.fill" : "info.circle")
                }
                SettingsLink {
                    Label("设置", systemImage: "gearshape")
                }
            }
        }
        .onChange(of: appState.selectedTab) { _, _ in
            Task { await appState.syncUiContext() }
        }
    }

    private func sidebarBadge(for tab: SidebarTab) -> String? {
        switch tab {
        case .factors:
            return appState.factors.isEmpty ? nil : "\(appState.factors.count)"
        case .strategies, .lineage:
            return appState.runs.isEmpty ? nil : "\(appState.runs.count)"
        case .chart:
            return appState.currentDataset.map { "\($0.symbolCount)" }
        case .overview:
            return nil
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
            .padding(.horizontal, 8)
            .help("该样本外窗口已被查询 \(guardInfo.oosAccessCount) 次")
    }
}

struct InspectorPanel: View {
    @EnvironmentObject var appState: AppState

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 14) {
                if let run = appState.selectedRun {
                    WeatherBentoCard(title: "Strategy Summary", systemImage: "doc.text") {
                        VStack(alignment: .leading, spacing: 6) {
                            Text(run.strategyName).font(.subheadline.weight(.semibold))
                            Text(run.runId).font(.caption2.monospaced()).foregroundStyle(.secondary)
                            Divider().padding(.vertical, 4)
                            metricRow("Full CAGR", pct(run.metrics.full.cagr))
                            metricRow("Full Sharpe", String(format: "%.2f", run.metrics.full.sharpe))
                            metricRow("Full MaxDD", pct(run.metrics.full.maxDd))
                            metricRow("Annual Vol", pct(run.metrics.full.annualVol))
                            metricRow("Turnover", String(format: "%.2f×", run.metrics.full.turnoverAnnual))
                        }
                    }
                }

                if let bundle = appState.chartBundle, !bundle.annotations.isEmpty {
                    WeatherBentoCard(title: "Agent Annotations", systemImage: "sparkles", trailing: bundle.symbol) {
                        VStack(alignment: .leading, spacing: 8) {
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
                                .background(.primary.opacity(0.05), in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                            }
                        }
                    }
                }

                if !appState.recentAgentLog.isEmpty {
                    WeatherBentoCard(title: "Agent Activity", systemImage: "bolt.horizontal") {
                        VStack(alignment: .leading, spacing: 6) {
                            ForEach(appState.recentAgentLog.prefix(6), id: \.self) { line in
                                Text("• \(line)")
                                    .font(.caption)
                                    .foregroundStyle(.secondary)
                            }
                        }
                    }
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
