import Foundation
import Synchronization
import Testing
@testable import QuantBenchApp

@MainActor
@Suite(.serialized)
struct EngineClientHelperTests {
    private struct Payload: Codable, Equatable { let value: String }

    private func client() -> EngineClient {
        let configuration = URLSessionConfiguration.ephemeral
        configuration.protocolClasses = [HelperProtocol.self]
        let client = EngineClient(configuration: configuration)
        client.connect(to: URL(string: "https://helper.invalid")!)
        return client
    }

    @Test func helpersAreAccessibleAndShareHeadersAndDecoding() async throws {
        let client = client()
        let body = Payload(value: "updated")
        let get: Payload = try await client.get("/get")
        let query: Payload = try await client.getQuery("/query", [URLQueryItem(name: "q", value: "a b")])
        let post: Payload = try await client.post("/post", body: body)
        let patch: Payload = try await client.patch("/patch", body: body)
        let deleted: Payload = try await client.delete("/delete")
        try await client.delete("/empty")
        let direct: Payload = try await client.request(URLRequest(url: URL(string: "https://helper.invalid/direct")!))
        let status: Int = try await client.request(URLRequest(url: URL(string: "https://helper.invalid/direct")!)) { _, response in
            (response as! HTTPURLResponse).statusCode
        }
        #expect([get, query, post, patch, deleted, direct].allSatisfy { $0 == Payload(value: "response") })
        #expect(status == 200)
        let records = HelperProtocol.records.withLock { $0 }
        #expect(records.map(\.method) == ["GET", "GET", "POST", "PATCH", "DELETE", "DELETE", "GET", "GET"])
        #expect(records[1].query == "q=a%20b")
        #expect(records.allSatisfy { $0.actor == nil })
        #expect(records[2].contentType == "application/json")
        #expect(records[3].contentType == records[2].contentType)
        #expect(try JSONDecoder().decode(Payload.self, from: #require(records[3].body)) == body)
        #expect(records[4].contentType == records[0].contentType)
        #expect(records[4].body == nil)
    }

    @Test func patchAndDeleteDecodeErrors() async throws {
        let client = client()
        for method in ["patch", "delete", "empty-delete"] {
            do {
                switch method {
                case "patch": let _: Payload = try await client.patch("/error", body: Payload(value: "x"))
                case "delete": let _: Payload = try await client.delete("/error")
                default: try await client.delete("/error")
                }
                Issue.record("Expected an HTTP error for \(method)")
            } catch {
                #expect((error as NSError).domain == "QuantBenchEngine")
                #expect((error as NSError).code == 403)
                #expect(error.localizedDescription == "fixture denied")
            }
        }
    }

    @Test func cancellationInvalidatesInFlightHelpers() async throws {
        let client = client()
        HelperProtocol.started.withLock { $0 = false }
        let task = Task { let _: Payload = try await client.patch("/hold", body: Payload(value: "x")) }
        for _ in 0..<200 {
            if HelperProtocol.started.withLock({ $0 }) { break }
            try await Task.sleep(for: .milliseconds(10))
        }
        #expect(HelperProtocol.started.withLock { $0 })
        await client.cancelInFlightRequests()
        await #expect(throws: CancellationError.self) { try await task.value }
        await #expect(throws: CancellationError.self) { let _: Payload = try await client.delete("/delete") }
    }
}

private final class HelperProtocol: URLProtocol {
    struct Record: Sendable {
        let method: String
        let query: String?
        let actor: String?
        let contentType: String?
        let body: Data?
    }
    static let records = Mutex<[Record]>([])
    static let started = Mutex(false)
    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func stopLoading() {}
    override func startLoading() {
        guard let url = request.url else { return }
        let components = URLComponents(url: url, resolvingAgainstBaseURL: false)!
        if components.path == "/get" { Self.records.withLock { $0.removeAll() } }
        Self.records.withLock { $0.append(Record(method: request.httpMethod ?? "GET", query: components.percentEncodedQuery, actor: request.value(forHTTPHeaderField: "x-qb-actor"), contentType: request.value(forHTTPHeaderField: "Content-Type"), body: readBody())) }
        if components.path == "/hold" { Self.started.withLock { $0 = true }; return }
        let status = components.path == "/error" ? 403 : (components.path == "/empty" ? 204 : 200)
        let body = status == 403 ? #"{"error":"fixture denied"}"# : #"{"value":"response"}"#
        client?.urlProtocol(self, didReceive: HTTPURLResponse(url: url, statusCode: status, httpVersion: nil, headerFields: nil)!, cacheStoragePolicy: .notAllowed)
        if status != 204 { client?.urlProtocol(self, didLoad: Data(body.utf8)) }
        client?.urlProtocolDidFinishLoading(self)
    }
    private func readBody() -> Data? {
        if let body = request.httpBody { return body }
        guard let stream = request.httpBodyStream else { return nil }
        stream.open()
        defer { stream.close() }
        var data = Data()
        var buffer = [UInt8](repeating: 0, count: 1024)
        while true {
            let count = stream.read(&buffer, maxLength: buffer.count)
            guard count > 0 else { return count == 0 ? data : nil }
            data.append(contentsOf: buffer.prefix(count))
        }
    }
}
