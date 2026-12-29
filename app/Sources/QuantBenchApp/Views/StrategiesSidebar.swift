import SwiftUI

/// 策略: every run, with sweep children on demand.
struct StrategiesSidebar: View {
    @EnvironmentObject private var appState: AppState
    @AppStorage("priceColorMode") private var priceColorRaw: String = PriceColorMode.greenUp.rawValue
    @State private var showSweepRuns = false
    @State private var sidebarQuery = ""
    @State private var sidebarTag: String?

    private var comparing: Bool { appState.compareRunIds.count >= 2 }

    private var sidebarRuns: [BacktestRunSummary] {
        appState.runs.filter { run in
            showSweepRuns || run.sweepId == nil || run.runId == appState.selectedRunId
                || appState.compareRunIds.contains(run.runId)
        }
    }

    /// One run: its detail. Several (⌘/⇧-click): side by side.
    private var selection: Binding<Set<String>> {
        Binding(
            get: {
                if comparing { return Set(appState.compareRunIds) }
                return appState.selectedRunId.map { [$0] } ?? []
            },
            set: { ids in
                let ordered = appState.runs.map(\.runId).filter(ids.contains)
                if ordered.count >= 2 {
                    if ordered == appState.compareRunIds { return }
                    appState.compareRunIds = ordered
                    Task { await appState.compareRuns(ordered) }
                    return
                }
                if !appState.compareRunIds.isEmpty { appState.compareRunIds = [] }
                guard let id = ordered.first, id != appState.selectedRunId else { return }
                appState.selectedRunId = id
                Task {
                    await appState.loadEquity(runId: id)
                    await appState.loadRunSymbols(runId: id)
                }
            }
        )
    }

    var body: some View {
        let priceColorMode = PriceColorMode(rawValue: priceColorRaw) ?? .greenUp
        let runs = sidebarRuns
        let filtered = SidebarFilter.apply(runs, appState.labels, query: sidebarQuery, tag: sidebarTag)
        return VStack(spacing: 0) {
            List(selection: selection) {
                ForEach(filtered.visible) { run in
                    RunRow(
                        run: run,
                        subtitle: runSubtitle(run),
                        priceColorMode: priceColorMode,
                        isComparing: comparing,
                        isIncludedInCompare: comparing
                            ? appState.compareRunIds.contains(run.runId)
                            : appState.selectedRunId == run.runId,
                        canToggleCompare: comparing || appState.selectedRunId != run.runId
                    ) { [appState, id = run.runId] in
                        appState.toggleCompareRun(id)
                    }
                    .equatable()
                    .tag(run.runId)
                }
            }
            .listStyle(.sidebar)
            .contextMenu(forSelectionType: String.self) { ids in
                if let id = ids.first {
                    Button("在 K 线中查看") { openChart(id) }
                }
            } primaryAction: { ids in
                if let id = ids.first { openChart(id) }
            }
            .anchorPreference(key: LabelSidebarBounds.self, value: .bounds) { [.list: $0] }
            .safeAreaBar(edge: .top, spacing: 0) {
                VStack(alignment: .leading, spacing: 0) {
                    LabelSidebarFilter(query: $sidebarQuery, selection: $sidebarTag,
                                       items: runs, labels: appState.labels)
                    if appState.runs.contains(where: { $0.sweepId != nil }) {
                        Toggle("显示扫描子运行", isOn: $showSweepRuns)
                            .controlSize(.small)
                            .padding(.horizontal, 14)
                            .padding(.vertical, 8)
                    }
                }
            }
            LabelSidebarArchive(items: filtered.archived, select: { selection.wrappedValue = [$0.runId] }) { run in
                RunRow(run: run, subtitle: runSubtitle(run), priceColorMode: priceColorMode, canToggleCompare: false)
            }
        }
    }

    private func openChart(_ runId: String) {
        if let run = appState.runs.first(where: { $0.runId == runId }) {
            Task {
                if appState.runSymbols[runId] == nil {
                    await appState.loadRunSymbols(runId: runId)
                }
                appState.openChartForRun(run)
            }
        }
    }

    private func runSubtitle(_ run: BacktestRunSummary) -> String {
        var parts: [String] = []
        if let uid = run.universeId, !uid.isEmpty {
            parts.append(appState.universeName(uid))
        }
        let note = run.changeNote.trimmingCharacters(in: .whitespaces)
        if !note.isEmpty && note != "Interactive UI run" {
            parts.append(note)
        } else if let p = run.spec?.portfolio {
            parts.append(contentsOf: [p.selection?.label ?? "—", p.rebalanceLabel])
        } else if run.origin != nil {
            parts.append(String(localized: "导入"))
        }
        return parts.joined(separator: String(localized: "，"))
    }
}
