import Foundation

@MainActor
final class PanelWarmer {
    private struct Payload: Encodable {
        let universe_id: String?
        let source_id: String
        let window: [String]?
    }

    private let session: URLSession

    init(configuration: URLSessionConfiguration = .ephemeral) {
        session = URLSession(configuration: configuration)
    }

    deinit {
        session.invalidateAndCancel()
    }

    func warm(_ scope: FactorEvaluationScope, at baseURL: URL) async {
        do {
            try await Task.sleep(for: .milliseconds(500))
            try Task.checkCancellation()
            var request = URLRequest(url: baseURL.appending(path: "/api/v1/panel/warm"))
            request.httpMethod = "POST"
            request.setValue("application/json", forHTTPHeaderField: "Content-Type")
            request.httpBody = try JSONEncoder().encode(
                Payload(universe_id: scope.universeId, source_id: scope.sourceId, window: scope.window)
            )
            _ = try await session.data(for: request)
        } catch {
            // Warming is best effort, including during a scope or workspace change.
        }
    }
}
