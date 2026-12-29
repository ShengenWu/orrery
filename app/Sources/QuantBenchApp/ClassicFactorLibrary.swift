import Foundation
import Observation

enum FactorPageSection: Hashable {
    case mine, classic
}

struct ClassicFactor: Decodable, Identifiable {
    enum Library: String, Decodable, CaseIterable, Identifiable {
        case alpha101, alpha158, alpha191

        var id: Self { self }
        var title: String {
            switch self {
            case .alpha101: return "Alpha101"
            case .alpha158: return "Alpha158"
            case .alpha191: return "Alpha191"
            }
        }
    }

    enum Status: String, Decodable {
        case supported, unsupported
    }

    struct Explanation: Decodable {
        let zh: String
        let zhHant: String
        let en: String

        enum CodingKeys: String, CodingKey {
            case zh, zhHant = "zh_hant", en
        }

        func text(in locale: Locale) -> String {
            let language = locale.language
            guard language.languageCode?.identifier == "zh" else { return en }
            return language.maximalIdentifier.hasPrefix("zh-Hant") ? zhHant : zh
        }
    }

    let catalogId: String
    let library: Library
    let name: String
    let formula: String
    let expression: String?
    let explanation: Explanation
    let fields: [String]
    let citation: String
    let status: Status
    let reason: String?

    var id: String { "classic.\(library.rawValue).\(catalogId)" }
    var isSupported: Bool { status == .supported }

    /// The engine states reasons in English. Reasons it composes from a fixed prefix read in the App's language.
    func unsupportedReason(bundle: Bundle) -> String {
        guard let reason else { return String(localized: "暂不支持", bundle: bundle) }
        func remainder(after prefix: String) -> String? {
            guard let range = reason.range(of: prefix), !reason.contains(";") else { return nil }
            return String(reason[range.upperBound...])
        }
        if let fields = remainder(after: "does not provide the required daily fields: ") {
            return String(localized: "数据源缺少日线字段：\(fields)", bundle: bundle)
        }
        if let data = remainder(after: "Unbound source mapping: ") {
            return String(localized: "缺少数据：\(data)", bundle: bundle)
        }
        if let behavior = remainder(after: "Required operator behavior: ") {
            return String(localized: "缺少算子：\(behavior)", bundle: bundle)
        }
        if reason.hasPrefix("Pointwise verification failed") {
            return String(localized: "逐点复核与原始定义不一致", bundle: bundle)
        }
        return reason
    }

    enum CodingKeys: String, CodingKey {
        case catalogId = "id", formula = "formula_original"
        case library, name, expression, explanation, fields, citation, status, reason
    }
}

extension EngineClient {
    func fetchClassicFactors(sourceId: String?) async throws -> [ClassicFactor] {
        try await getQuery("/api/v1/classic-factors", sourceId.map { [.init(name: "source_id", value: $0)] } ?? [])
    }

    func adoptClassicFactor(_ factor: ClassicFactor) async throws -> FactorSpec {
        struct Empty: Encodable {}
        let url = baseURL.appending(path: "api/v1/classic-factors")
            .appending(component: factor.library.rawValue).appending(component: factor.catalogId)
            .appending(component: "adopt")
        var req = URLRequest(url: url)
        req.httpMethod = "POST"
        req.setValue("application/json", forHTTPHeaderField: "Content-Type")
        req.httpBody = try JSONEncoder().encode(Empty())
        return try await request(req)
    }
}

@MainActor
@Observable
final class ClassicFactorLibrary {
    struct CatalogScope: Hashable {
        let workspaceGeneration: UInt64
        let dataRevision: UInt64
        let sourceId: String?
    }

    var universeId: String?
    var sourceId: String?
    var window = EvalWindow.all
    /// Raised to fetch the catalog again after an error.
    var catalogRetry = 0
    private(set) var selectedId: String?
    private(set) var loadingCatalog: CatalogScope?
    private(set) var evaluationError: String?
    private(set) var adoptionError: String?
    private(set) var adoptingIds: Set<String> = []
    private var catalog: (scope: CatalogScope, entries: [ClassicFactor])?
    private var failedCatalog: (scope: CatalogScope, message: String)?
    private var results: [FactorEvaluationKey: FactorHorizonBatch] = [:]
    private var activeEvaluation: FactorEvaluationKey?
    private var evaluationGeneration = 0

    func universe(in appState: AppState) -> UniverseInfo? {
        appState.workspace?.universe(universeId) ?? appState.effectiveEvalUniverse
    }

    func sources(in appState: AppState) -> [SourceInfo] {
        appState.sources(forMarket: universe(in: appState)?.market).filter { $0.frequency == "1d" }
    }

    func defaultSource(in appState: AppState) -> String? {
        let sources = sources(in: appState)
        let primary = appState.primarySource(forMarket: universe(in: appState)?.market)
        return sources.first { $0.id == primary }?.id ?? sources.first?.id
    }

    func catalogScope(in appState: AppState) -> CatalogScope {
        let source = sources(in: appState).first { $0.id == sourceId }?.id ?? defaultSource(in: appState)
        return .init(workspaceGeneration: appState.workspaceGeneration,
                     dataRevision: appState.dataRevision, sourceId: source)
    }

    func entries(for scope: CatalogScope) -> [ClassicFactor] {
        catalog?.scope == scope ? catalog?.entries ?? [] : []
    }

    func selected(in scope: CatalogScope) -> ClassicFactor? {
        entries(for: scope).first { $0.id == selectedId }
    }

    func catalogError(for scope: CatalogScope) -> String? {
        failedCatalog?.scope == scope ? failedCatalog?.message : nil
    }

    func load(_ scope: CatalogScope, client: EngineClient) async {
        guard !Task.isCancelled, catalog?.scope != scope else { return }
        loadingCatalog = scope
        failedCatalog = nil
        defer {
            if !Task.isCancelled, loadingCatalog == scope { loadingCatalog = nil }
        }
        do {
            let entries = try await client.fetchClassicFactors(sourceId: scope.sourceId)
            guard !Task.isCancelled, loadingCatalog == scope else { return }
            catalog = (scope, entries)
        } catch {
            guard !Task.isCancelled, loadingCatalog == scope else { return }
            failedCatalog = (scope, error.localizedDescription)
        }
    }

    func select(_ id: String?) {
        guard id != selectedId else { return }
        selectedId = id
        adoptionError = nil
        abandonPendingEvaluation()
    }

    func invalidateResults() {
        abandonPendingEvaluation()
        results = [:]
    }

    func abandonPendingEvaluation() {
        evaluationGeneration += 1
        activeEvaluation = nil
        evaluationError = nil
    }

    func result(for key: FactorEvaluationKey) -> FactorHorizonBatch? {
        results[key]
    }

    func evaluate(_ factor: ClassicFactor, key: FactorEvaluationKey, appState: AppState) async {
        guard factor.isSupported, factor.id == selectedId, key.factorId == factor.id,
              appState.factorPageSection == .classic, appState.selectedTab == .factors,
              appState.isCurrentGeneration(key.scope.workspaceGeneration),
              activeEvaluation != key, results[key] == nil else { return }
        let scope = key.scope
        abandonPendingEvaluation()
        let generation = evaluationGeneration
        activeEvaluation = key
        defer {
            if evaluationGeneration == generation { activeEvaluation = nil }
        }
        do {
            // The standard horizons endpoint accepts catalog IDs before adoption.
            let result = try await appState.client.evaluateFactorHorizons(
                id: factor.id, universeId: scope.universeId, sourceId: scope.sourceId,
                window: scope.window, primaryHorizon: key.forwardDays, quantiles: key.quantiles
            )
            guard isCurrentEvaluation(generation, scope: scope, appState: appState) else { return }
            results[key] = result
        } catch {
            guard !Task.isCancelled, isCurrentEvaluation(generation, scope: scope, appState: appState) else { return }
            evaluationError = error.localizedDescription
        }
    }

    private func isCurrentEvaluation(_ generation: Int, scope: FactorEvaluationScope, appState: AppState) -> Bool {
        evaluationGeneration == generation && appState.factorPageSection == .classic
            && appState.selectedTab == .factors && appState.dataRevision == scope.dataRevision
            && appState.isCurrentGeneration(scope.workspaceGeneration)
    }

    func adopt(_ factor: ClassicFactor, appState: AppState) async {
        let generation = appState.workspaceGeneration
        guard factor.isSupported, factor.id == selectedId, appState.factorPageSection == .classic,
              appState.selectedTab == .factors, appState.isCurrentGeneration(generation),
              !appState.factors.contains(where: { $0.id == factor.id }),
              adoptingIds.insert(factor.id).inserted else { return }
        adoptionError = nil
        let selection = evaluationGeneration
        defer { adoptingIds.remove(factor.id) }
        do {
            let adopted = try await appState.client.adoptClassicFactor(factor)
            guard appState.isCurrentGeneration(generation) else { return }
            appState.applyClassicAdoption(adopted)
        } catch {
            guard appState.isCurrentGeneration(generation), appState.factorPageSection == .classic,
                  evaluationGeneration == selection, selectedId == factor.id else { return }
            adoptionError = error.localizedDescription
        }
    }
}
