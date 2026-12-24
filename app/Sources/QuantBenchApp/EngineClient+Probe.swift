import Foundation

extension EngineClient {
    func probeSource(path: String) async throws -> ProbeResult {
        struct Body: Encodable {
            let path: String
            let sample_rows = 5
        }

        var request = URLRequest(url: baseURL.appending(path: "api/v1/sources/probe"))
        request.httpMethod = "POST"
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        request.httpBody = try JSONEncoder().encode(Body(path: path))
        return try await self.request(request) { data, response in
            guard let response = response as? HTTPURLResponse else { throw URLError(.badServerResponse) }
            guard (200..<300).contains(response.statusCode) else {
                throw (try? JSONDecoder().decode(ProbeRequestError.self, from: data))
                    ?? ProbeRequestError(code: "probe_failed", message: "")
            }
            return try await Task.detached(priority: .userInitiated) {
                try ProbeResult.decode(data)
            }.value
        }
    }
}
