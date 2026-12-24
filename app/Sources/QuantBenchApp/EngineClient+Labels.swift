import Foundation

extension EngineClient {
    func fetchLabels() async throws -> [ResearchLabel] {
        struct Envelope: Decodable {
            let labels: [ResearchLabel]
        }
        let result: Envelope = try await getQuery("/api/v1/labels", [
            URLQueryItem(name: "include_archived", value: "true"),
        ])
        return result.labels
    }

    func setLabels(kind: LabelKind, id: String, tags: [String]?, archived: Bool?) async throws -> ResearchLabel {
        struct Patch: Encodable {
            let tags: [String]?
            let archived: Bool?
        }

        let allowed = CharacterSet.urlPathAllowed.subtracting(CharacterSet(charactersIn: "/%"))
        guard !id.isEmpty, var segment = id.addingPercentEncoding(withAllowedCharacters: allowed),
              var components = URLComponents(url: baseURL.appendingPathComponent("/api/v1/labels"),
                                             resolvingAgainstBaseURL: false) else { throw URLError(.badURL) }
        if segment == "." || segment == ".." {
            segment = segment.replacingOccurrences(of: ".", with: "%2E")
        }
        components.percentEncodedPath += "/\(kind.rawValue)/\(segment)"
        guard let url = components.url else { throw URLError(.badURL) }
        var payload = URLRequest(url: url)
        payload.httpMethod = "PATCH"
        payload.setValue("application/json", forHTTPHeaderField: "Content-Type")
        payload.httpBody = try JSONEncoder().encode(Patch(tags: tags, archived: archived))
        return try await request(payload)
    }
}
