import Foundation

final class EngineClient {
    var baseURL: URL
    private let session: URLSession
    private var wsTask: URLSessionWebSocketTask?

    init(baseURLString: String = "http://127.0.0.1:17321") {
        self.baseURL = URL(string: baseURLString)!
        let config = URLSessionConfiguration.default
        config.timeoutIntervalForRequest = 30
        self.session = URLSession(configuration: config)
    }

    func fetchWorkspace() async throws -> WorkspaceInfo {
        try await get("/api/v1/workspace")
    }

    func fetchFactors() async throws -> [FactorSpec] {
        try await get("/api/v1/factors")
    }

    func registerFactor(_ spec: FactorSpec) async throws -> FactorSpec {
        try await post("/api/v1/factors", body: spec)
    }

    /// nil universe / source / window mean: workspace default universe, the market's primary source, all dates.
    func evaluateFactor(id: String, universeId: String?, sourceId: String?, window: [String]?, forwardDays: Int = 5, quantiles: Int = 5) async throws -> FactorEvaluation {
        struct Req: Encodable {
            let universe_id: String?
            let source_id: String?
            let window: [String]?
            let forward_days: Int
            let quantiles: Int
        }
        return try await post("/api/v1/factors/\(id)/evaluate", body: Req(universe_id: universeId, source_id: sourceId, window: window, forward_days: forwardDays, quantiles: quantiles))
    }

    func factorCorrelation(ids: [String], universeId: String?, sourceId: String?, window: [String]?, forwardDays: Int = 5) async throws -> FactorCorrelation {
        struct Req: Encodable {
            let factor_ids: [String]
            let universe_id: String?
            let source_id: String?
            let window: [String]?
            let forward_days: Int
        }
        return try await post("/api/v1/factors/correlation", body: Req(factor_ids: ids, universe_id: universeId, source_id: sourceId, window: window, forward_days: forwardDays))
    }

    func fetchSources(probe: Bool = true) async throws -> [SourceInfo] {
        try await getQuery("/api/v1/sources", [URLQueryItem(name: "probe", value: probe ? "true" : "false")])
    }

    func searchInstruments(sourceId: String, query: String, limit: Int = 20) async throws -> [InstrumentInfo] {
        try await getQuery("/api/v1/sources/\(sourceId)/instruments", [
            URLQueryItem(name: "q", value: query),
            URLQueryItem(name: "limit", value: String(limit))
        ])
    }

    func validateSource(id: String) async throws -> ValidationReport {
        struct Empty: Encodable {}
        return try await post("/api/v1/sources/\(id)/validate", body: Empty())
    }

    /// Registers a source; the engine runs a sample check and rolls back on failure (the report says why).
    func registerSource(_ body: [String: Any]) async throws -> ValidationReport {
        var req = URLRequest(url: baseURL.appendingPathComponent("/api/v1/sources"))
        req.httpMethod = "POST"
        req.setValue("application/json", forHTTPHeaderField: "Content-Type")
        req.httpBody = try JSONSerialization.data(withJSONObject: body)
        let (data, resp) = try await session.data(for: req)
        if let http = resp as? HTTPURLResponse, http.statusCode == 422 || (200..<300).contains(http.statusCode) {
            return try JSONDecoder().decode(ValidationReport.self, from: data)
        }
        try validate(resp: resp, data: data)
        return try JSONDecoder().decode(ValidationReport.self, from: data)
    }

    func registerUniverse(_ body: [String: Any]) async throws -> UniverseInfo {
        let data = try JSONSerialization.data(withJSONObject: body)
        return try await postRaw("/api/v1/universes", data: data)
    }

    func fetchRuns() async throws -> [BacktestRunSummary] {
        try await get("/api/v1/runs")
    }

    func runBacktest(payload: [String: Any]) async throws -> BacktestRunSummary {
        let data = try JSONSerialization.data(withJSONObject: payload)
        return try await postRaw("/api/v1/runs", data: data)
    }

    func previewBacktest(
        payload: [String: Any],
        sessionId: String? = nil,
        generation: UInt64? = nil
    ) async throws -> BacktestPreview {
        let data = try JSONSerialization.data(withJSONObject: payload)
        var headers: [String: String] = [:]
        if let sessionId, let generation {
            headers = ["X-QB-Preview-Session": sessionId, "X-QB-Preview-Gen": String(generation)]
        }
        return try await postRaw("/api/v1/runs/preview", data: data, headers: headers)
    }

    func fetchEquityCurve(runId: String) async throws -> [EquityPoint] {
        try await get("/api/v1/runs/\(runId)/equity")
    }

    func fetchRunSymbols(runId: String, sortBy: String = "pnl", limit: Int? = nil) async throws -> [RunSymbolSummary] {
        var items = [URLQueryItem(name: "sort_by", value: sortBy)]
        if let limit { items.append(URLQueryItem(name: "limit", value: String(limit))) }
        return try await getQuery("/api/v1/runs/\(runId)/symbols", items)
    }

    func fetchTrades(runId: String, symbol: String? = nil, limit: Int = 5000, offset: Int = 0) async throws -> [TradeRecord] {
        try await fetchTradesPage(runId: runId, symbol: symbol, limit: limit, offset: offset).trades
    }

    func fetchTradesPage(
        runId: String,
        symbol: String? = nil,
        limit: Int = 5000,
        offset: Int = 0
    ) async throws -> (trades: [TradeRecord], total: Int) {
        var comps = URLComponents(url: baseURL.appendingPathComponent("/api/v1/runs/\(runId)/trades"), resolvingAgainstBaseURL: false)!
        var items = [
            URLQueryItem(name: "limit", value: String(limit)),
            URLQueryItem(name: "offset", value: String(offset))
        ]
        if let symbol { items.append(URLQueryItem(name: "symbol", value: symbol)) }
        comps.queryItems = items
        let (data, resp) = try await session.data(from: comps.url!)
        try validate(resp: resp, data: data)
        let trades = try await decodeOffMain([TradeRecord].self, from: data)
        let total = (resp as? HTTPURLResponse)?.value(forHTTPHeaderField: "X-Total-Count").flatMap(Int.init)
        return (trades, total ?? trades.count)
    }

    func updateVerdict(runId: String, verdict: String, reason: String = "") async throws -> BacktestRunSummary {
        struct Req: Encodable {
            let verdict: String
            let reason: String
        }
        var req = URLRequest(url: baseURL.appendingPathComponent("/api/v1/runs/\(runId)/verdict"))
        req.httpMethod = "PATCH"
        req.setValue("application/json", forHTTPHeaderField: "Content-Type")
        req.httpBody = try JSONEncoder().encode(Req(verdict: verdict, reason: reason))
        let (data, resp) = try await session.data(for: req)
        try validate(resp: resp, data: data)
        return try JSONDecoder().decode(BacktestRunSummary.self, from: data)
    }

    func fetchChartBundle(instrumentId: String, sourceId: String?, universeId: String?, runId: String?, factorId: String?) async throws -> ChartBundle {
        var items: [URLQueryItem] = []
        if let sourceId { items.append(URLQueryItem(name: "source", value: sourceId)) }
        if let universeId { items.append(URLQueryItem(name: "universe", value: universeId)) }
        if let runId { items.append(URLQueryItem(name: "run_id", value: runId)) }
        if let factorId { items.append(URLQueryItem(name: "factor_id", value: factorId)) }
        return try await getQuery("/api/v1/chart/\(instrumentId)", items)
    }

    func pushUiContext(_ ctx: UiContext) async {
        let _: UiContext? = try? await post("/api/v1/ui/context", body: ctx)
    }

    func connectEvents(onEvent: @escaping @Sendable (Data) -> Void, onStatus: @escaping @Sendable (Bool) -> Void) {
        disconnectEvents()
        var comps = URLComponents(url: baseURL, resolvingAgainstBaseURL: false)!
        comps.scheme = baseURL.scheme == "https" ? "wss" : "ws"
        comps.path = "/ws/events"
        guard let wsURL = comps.url else { return }
        let task = session.webSocketTask(with: wsURL)
        self.wsTask = task
        task.resume()
        onStatus(true)
        receiveLoop(task: task, onEvent: onEvent, onStatus: onStatus)
    }

    func disconnectEvents() {
        wsTask?.cancel(with: .goingAway, reason: nil)
        wsTask = nil
    }

    private func receiveLoop(
        task: URLSessionWebSocketTask,
        onEvent: @escaping @Sendable (Data) -> Void,
        onStatus: @escaping @Sendable (Bool) -> Void
    ) {
        task.receive { [weak self] result in
            switch result {
            case .success(let message):
                switch message {
                case .string(let txt):
                    if let d = txt.data(using: .utf8) { onEvent(d) }
                case .data(let d):
                    onEvent(d)
                @unknown default:
                    break
                }
                self?.receiveLoop(task: task, onEvent: onEvent, onStatus: onStatus)
            case .failure:
                onStatus(false)
            }
        }
    }

    private func getQuery<T: Decodable>(_ path: String, _ items: [URLQueryItem]) async throws -> T {
        var comps = URLComponents(url: baseURL.appendingPathComponent(path), resolvingAgainstBaseURL: false)!
        if !items.isEmpty { comps.queryItems = items }
        let (data, resp) = try await session.data(from: comps.url!)
        try validate(resp: resp, data: data)
        return try await decodeOffMain(T.self, from: data)
    }

    private func get<T: Decodable>(_ path: String) async throws -> T {
        let url = baseURL.appendingPathComponent(path)
        let (data, resp) = try await session.data(from: url)
        try validate(resp: resp, data: data)
        return try await decodeOffMain(T.self, from: data)
    }

    private func post<Req: Encodable, Res: Decodable>(_ path: String, body: Req) async throws -> Res {
        let data = try JSONEncoder().encode(body)
        return try await postRaw(path, data: data)
    }

    private func postRaw<Res: Decodable>(_ path: String, data: Data, headers: [String: String] = [:]) async throws -> Res {
        var req = URLRequest(url: baseURL.appendingPathComponent(path))
        req.httpMethod = "POST"
        req.setValue("application/json", forHTTPHeaderField: "Content-Type")
        for (name, value) in headers { req.setValue(value, forHTTPHeaderField: name) }
        req.httpBody = data
        let (respData, resp) = try await session.data(for: req)
        try validate(resp: resp, data: respData)
        return try await decodeOffMain(Res.self, from: respData)
    }

    private func decodeOffMain<T: Decodable>(_ type: T.Type, from data: Data) async throws -> T {
        try await Task.detached(priority: .userInitiated) {
            try JSONDecoder().decode(T.self, from: data)
        }.value
    }

    func readCacheStats() async throws -> ReadCacheStats {
        try await get("/api/v1/cache")
    }

    func clearReadCache() async throws -> ReadCacheStats {
        var req = URLRequest(url: baseURL.appendingPathComponent("/api/v1/cache"))
        req.httpMethod = "DELETE"
        let (data, resp) = try await session.data(for: req)
        try validate(resp: resp, data: data)
        return try JSONDecoder().decode(ReadCacheStats.self, from: data)
    }

    private func validate(resp: URLResponse, data: Data) throws {
        if let http = resp as? HTTPURLResponse, !(200..<300).contains(http.statusCode) {
            // The engine answers {"error": "..."}: show that sentence, not the raw JSON.
            let message = (try? JSONSerialization.jsonObject(with: data) as? [String: Any])?["error"] as? String
                ?? String(data: data, encoding: .utf8) ?? ""
            throw NSError(domain: "QuantBenchEngine", code: http.statusCode, userInfo: [NSLocalizedDescriptionKey: message])
        }
    }
}
