import SwiftUI

/// 因子: the workspace's own factors, or the classic catalog.
struct FactorsSidebar: View {
    @EnvironmentObject private var appState: AppState
    let classicLibrary: ClassicFactorLibrary
    @State private var query = ""
    @State private var tag: String?
    @State private var classicQuery = ""
    @State private var classicTag: String?
    @AppStorage("factorSidebarFolds") private var folds = SidebarFolds()
    @Environment(\.factorPageBundle) private var bundle

    var body: some View {
        if appState.factorPageSection == .classic {
            let scope = classicLibrary.catalogScope(in: appState)
            ClassicCatalogSidebar(
                entries: classicLibrary.entries(for: scope),
                selection: Binding(get: { classicLibrary.selectedId }, set: classicLibrary.select),
                query: $classicQuery,
                tag: $classicTag,
                folds: $folds,
                error: classicLibrary.catalogError(for: scope),
                isLoading: classicLibrary.loadingCatalog == scope,
                retry: { classicLibrary.catalogRetry += 1 }
            )
        } else {
            mine
        }
    }

    private var mine: some View {
        let filtered = SidebarFilter.apply(appState.factors, appState.labels, query: query, tag: tag)
        let isFiltering = !query.isEmpty || tag != nil
        return VStack(spacing: 0) {
            List(selection: Binding(
                get: { listSelection },
                set: { select($0) }
            )) {
                ForEach(FactorCategory.groups(filtered.visible)) { group in
                    SidebarGroup(id: "mine/\(group.tag)", title: FactorCategory.name(group.tag), items: group.factors,
                                 selected: listSelection, isFiltering: isFiltering, folds: $folds) { factor in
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
                }
            }
            .listStyle(.sidebar)
            .anchorPreference(key: LabelSidebarBounds.self, value: .bounds) { [.list: $0] }
            .safeAreaBar(edge: .top, spacing: 0) {
                LabelSidebarFilter(query: $query, selection: $tag,
                                   items: appState.factors, labels: appState.labels, bundle: bundle)
            }
            LabelSidebarArchive(items: filtered.archived, select: { select([$0.id]) }) { factor in
                FactorRow(factor: factor, canToggleCompare: false)
            }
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
            appState.evaluateFactorSoon(id)
        }
    }
}

extension AppState {
    func evaluateFactorSoon(_ id: String) {
        let generation = workspaceGeneration
        Task {
            guard isCurrentGeneration(generation), selectedFactorId == id else { return }
            await evaluateSelectedFactor(factorId: id)
        }
    }
}
