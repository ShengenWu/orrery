import Foundation

extension EngineClient {
    func fetchRunAnalytics(runId: String) async throws -> RunAnalytics {
        let url = baseURL.appending(path: "api/v1/runs").appending(component: runId)
            .appending(component: "analytics").appending(queryItems: [.init(name: "segment", value: "full")])
        return try await request(URLRequest(url: url))
    }
}
