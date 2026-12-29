import Foundation

@MainActor
final class EngineClient {
    private(set) var baseURL: URL
    private(set) var isReady = false
    private let configuration: URLSessionConfiguration
    private var session: URLSession
    private var requests = DispatchGroup()
    private var requestGeneration: UInt64 = 0
    private var eventGeneration: UInt64 = 0
    private var wsTask: URLSessionWebSocketTask?
    private var eventReceiver: Task<Void, Never>?

    init(baseURLString: String = "http://127.0.0.1:17321",
         configuration: URLSessionConfiguration = .ephemeral) {
        baseURL = URL(string: baseURLString)!
        // The first read of a source can take minutes, and the engine finishes it after the App gives up.
        configuration.timeoutIntervalForRequest = 1800
        self.configuration = configuration
        session = URLSession(configuration: configuration)
    }

    func connect(to baseURL: URL) {
        self.baseURL = baseURL
        isReady = true
    }

    func cancelInFlightRequests() async {
        isReady = false
        requestGeneration &+= 1
        disconnectEvents()
        let previous = session
        let previousRequests = requests
        session = URLSession(configuration: configuration)
        requests = DispatchGroup()
        previous.invalidateAndCancel()
        await withCheckedContinuation { continuation in
            previousRequests.notify(queue: .main) { continuation.resume() }
        }
    }

    func fetchWorkspace() async throws -> WorkspaceInfo {
        try await get("/api/v1/workspace")
    }

    func fetchHypotheses() async throws -> [Hypothesis] {
        try await get("/api/v1/hypotheses")
    }

    func grantOOS(hypothesisId: String, delta: Int, reason: String) async throws {
        struct Grant: Encodable {
            let delta: Int
            let reason: String
            let granted_by = "app"
        }

        let pathCharacters = CharacterSet.urlPathAllowed.subtracting(CharacterSet(charactersIn: "/%"))
        guard !hypothesisId.isEmpty,
              let segment = hypothesisId.addingPercentEncoding(withAllowedCharacters: pathCharacters),
              var components = URLComponents(url: baseURL.appendingPathComponent("/api/v1/hypotheses"),
                                             resolvingAgainstBaseURL: false) else { throw URLError(.badURL) }
        let encodedId = segment == "." || segment == ".." ? segment.replacingOccurrences(of: ".", with: "%2E") : segment
        components.percentEncodedPath += "/\(encodedId)/oos-grants"
        guard let url = components.url else { throw URLError(.badURL) }
        var req = URLRequest(url: url)
        req.httpMethod = "POST"
        req.setValue("application/json", forHTTPHeaderField: "Content-Type")
        req.httpBody = try JSONEncoder().encode(Grant(delta: delta, reason: reason))
        try await request(req) { data, response in
            try validate(resp: response, data: data)
            guard (response as? HTTPURLResponse)?.statusCode == 201 else { throw URLError(.badServerResponse) }
        }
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

    func reloadRegistry() async throws {
        struct Empty: Encodable {}
        struct Reload: Decodable { let ok: Bool }
        let _: Reload = try await post("/api/v1/registry/reload", body: Empty())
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
        return try await request(req) { data, response in
            if (response as? HTTPURLResponse)?.statusCode != 422 { try validate(resp: response, data: data) }
            return try JSONDecoder().decode(ValidationReport.self, from: data)
        }
    }

    func registerUniverse(_ body: [String: Any]) async throws -> UniverseInfo {
        let data = try JSONSerialization.data(withJSONObject: body)
        return try await postRaw("/api/v1/universes", data: data)
    }

    func fetchRunDsr(runId: String, segment: String = "full") async throws -> RunDsr {
        let url = baseURL.appending(path: "api/v1/runs").appending(component: runId)
            .appending(component: "dsr").appending(queryItems: [.init(name: "segment", value: segment)])
        return try await request(URLRequest(url: url))
    }

    func deleteSource(id: String) async throws {
        var req = URLRequest(url: baseURL.appending(path: "api/v1/sources").appending(component: id))
        req.httpMethod = "DELETE"
        try await request(req) { data, response in
            try validate(resp: response, data: data)
        }
    }

    func deleteUniverse(id: String) async throws {
        var req = URLRequest(url: baseURL.appending(path: "api/v1/universes").appending(component: id))
        req.httpMethod = "DELETE"
        try await request(req) { data, response in
            try validate(resp: response, data: data)
        }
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
        return try await request(URLRequest(url: comps.url!)) { data, response in
            try validate(resp: response, data: data)
            let trades = try await decodeOffMain([TradeRecord].self, from: data)
            let total = (response as? HTTPURLResponse)?.value(forHTTPHeaderField: "X-Total-Count").flatMap(Int.init)
            return (trades, total ?? trades.count)
        }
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
        return try await request(req)
    }

    func fetchChartBundle(instrumentId: String, sourceId: String?, universeId: String?, runId: String?, factorId: String?, timeframe: String? = nil) async throws -> ChartBundle {
        var items: [URLQueryItem] = []
        if let sourceId { items.append(URLQueryItem(name: "source", value: sourceId)) }
        if let universeId { items.append(URLQueryItem(name: "universe", value: universeId)) }
        if let runId { items.append(URLQueryItem(name: "run_id", value: runId)) }
        if let factorId { items.append(URLQueryItem(name: "factor_id", value: factorId)) }
        if let timeframe { items.append(URLQueryItem(name: "timeframe", value: timeframe)) }
        return try await getQuery("/api/v1/chart/\(instrumentId)", items)
    }

    func pushUiContext(_ ctx: UiContext) async {
        let _: UiContext? = try? await post("/api/v1/ui/context", body: ctx)
    }

    func connectEvents(onEvent: @escaping (Data) -> Void, onStatus: @escaping (Bool) -> Void) {
        disconnectEvents()
        guard isReady else { return }
        let generation = eventGeneration
        var comps = URLComponents(url: baseURL, resolvingAgainstBaseURL: false)!
        comps.scheme = baseURL.scheme == "https" ? "wss" : "ws"
        comps.path = "/ws/events"
        guard let wsURL = comps.url else { return }
        let task = session.webSocketTask(with: wsURL)
        wsTask = task
        task.resume()
        eventReceiver = Task { [weak self] in
            while !Task.isCancelled {
                do {
                    let message = try await task.receive()
                    guard self?.eventGeneration == generation, !Task.isCancelled else { return }
                    switch message {
                    case .string(let text): onEvent(Data(text.utf8))
                    case .data(let data): onEvent(data)
                    @unknown default: break
                    }
                } catch {
                    guard self?.eventGeneration == generation, !Task.isCancelled else { return }
                    onStatus(false)
                    return
                }
            }
        }
        onStatus(true)
    }

    func disconnectEvents() {
        eventGeneration &+= 1
        eventReceiver?.cancel()
        eventReceiver = nil
        wsTask?.cancel(with: .goingAway, reason: nil)
        wsTask = nil
    }

    func getQuery<T: Decodable>(_ path: String, _ items: [URLQueryItem]) async throws -> T {
        var comps = URLComponents(url: baseURL.appendingPathComponent(path), resolvingAgainstBaseURL: false)!
        if !items.isEmpty { comps.queryItems = items }
        return try await request(URLRequest(url: comps.url!))
    }

    func get<T: Decodable>(_ path: String) async throws -> T {
        let url = baseURL.appendingPathComponent(path)
        return try await request(URLRequest(url: url))
    }

    func post<Req: Encodable, Res: Decodable>(_ path: String, body: Req) async throws -> Res {
        let data = try JSONEncoder().encode(body)
        return try await postRaw(path, data: data)
    }

    func patch<Req: Encodable, Res: Decodable>(_ path: String, body: Req) async throws -> Res {
        var req = URLRequest(url: baseURL.appendingPathComponent(path))
        req.httpMethod = "PATCH"
        req.setValue("application/json", forHTTPHeaderField: "Content-Type")
        req.httpBody = try JSONEncoder().encode(body)
        return try await request(req)
    }

    func delete<Res: Decodable>(_ path: String) async throws -> Res {
        var req = URLRequest(url: baseURL.appendingPathComponent(path))
        req.httpMethod = "DELETE"
        return try await request(req)
    }

    func delete(_ path: String) async throws {
        var req = URLRequest(url: baseURL.appendingPathComponent(path))
        req.httpMethod = "DELETE"
        try await request(req) { data, response in
            try validate(resp: response, data: data)
        }
    }

    private func postRaw<Res: Decodable>(_ path: String, data: Data, headers: [String: String] = [:]) async throws -> Res {
        var req = URLRequest(url: baseURL.appendingPathComponent(path))
        req.httpMethod = "POST"
        req.setValue("application/json", forHTTPHeaderField: "Content-Type")
        for (name, value) in headers { req.setValue(value, forHTTPHeaderField: name) }
        req.httpBody = data
        return try await request(req)
    }

    func request<T: Decodable>(_ request: URLRequest) async throws -> T {
        try await self.request(request) { data, response in
            try validate(resp: response, data: data)
            return try await decodeOffMain(T.self, from: data)
        }
    }

    func request<T>(
        _ request: URLRequest, decode: (Data, URLResponse) async throws -> T
    ) async throws -> T {
        let generation = requestGeneration
        guard isReady, !Task.isCancelled else { throw CancellationError() }
        let pending = requests
        pending.enter()
        defer { pending.leave() }
        do {
            let (data, response) = try await session.data(for: request)
            guard requestGeneration == generation else { throw CancellationError() }
            let result = try await decode(data, response)
            guard requestGeneration == generation, !Task.isCancelled else { throw CancellationError() }
            return result
        } catch {
            guard requestGeneration == generation else { throw CancellationError() }
            throw error
        }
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
        return try await request(req)
    }

    private func validate(resp: URLResponse, data: Data) throws {
        if let http = resp as? HTTPURLResponse, !(200..<300).contains(http.statusCode) {
            let body = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
            let fallback = body?["error"] as? String ?? String(data: data, encoding: .utf8) ?? ""
            let params = body?["params"] as? [String: String]
            let code = body?["params"] == nil || params != nil ? body?["error_code"] as? String : nil
            let message = EngineErrorText.message(code: code, params: params, fallback: fallback)
            throw NSError(domain: "QuantBenchEngine", code: http.statusCode, userInfo: [NSLocalizedDescriptionKey: message])
        }
    }
}
