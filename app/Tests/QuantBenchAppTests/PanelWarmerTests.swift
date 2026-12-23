import Foundation
import os
import Testing
@testable import QuantBenchApp

@MainActor
struct PanelWarmerTests {
    @Test func onlyLatestScopePostsAndServerFailureIsSilent() async throws {
        let configuration = URLSessionConfiguration.ephemeral
        configuration.protocolClasses = [WarmFixtureProtocol.self]
        let warmer = PanelWarmer(configuration: configuration)
        let baseURL = try #require(URL(string: "https://panel-fixture.invalid"))
        let window = ["2024-01-01", "2024-06-30"]
        let clock = ContinuousClock()

        func submit(_ index: Int) -> Task<Void, Never> {
            Task {
                await warmer.warm(.init(workspaceGeneration: 1, dataRevision: 0,
                                        universeId: "universe-\(index)", sourceId: "source-\(index)",
                                        window: window), at: baseURL)
            }
        }

        WarmFixtureProtocol.requests.withLock { $0.removeAll() }
        var pending = submit(1)
        for index in 2...3 {
            try await Task.sleep(for: .milliseconds(50))
            pending.cancel()
            await pending.value
            pending = submit(index)
        }
        let submittedAt = clock.now
        await pending.value

        let requests = WarmFixtureProtocol.requests.withLock { $0 }
        #expect(submittedAt.duration(to: clock.now) >= .milliseconds(500))
        #expect(requests.count == 1)
        let request = try #require(requests.last)
        #expect(request.method == "POST")
        #expect(request.url == baseURL.appending(path: "/api/v1/panel/warm"))
        #expect(request.contentType == "application/json")
        let payload = try JSONDecoder().decode(Payload.self, from: request.body)
        #expect(payload.universe_id == "universe-3")
        #expect(payload.source_id == "source-3")
        #expect(payload.window == window)
    }

    private struct Payload: Decodable {
        let universe_id: String
        let source_id: String
        let window: [String]
    }
}

private final class WarmFixtureProtocol: URLProtocol {
    struct RecordedRequest {
        let method: String?
        let url: URL?
        let contentType: String?
        let body: Data
    }

    static let requests = OSAllocatedUnfairLock(initialState: [RecordedRequest]())

    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }

    override func startLoading() {
        let body: Data
        if let stream = request.httpBodyStream {
            stream.open()
            defer { stream.close() }
            var bytes = [UInt8](repeating: 0, count: 256)
            var data = Data()
            var count = stream.read(&bytes, maxLength: bytes.count)
            while count > 0 {
                data.append(contentsOf: bytes.prefix(count))
                count = stream.read(&bytes, maxLength: bytes.count)
            }
            body = data
        } else {
            body = request.httpBody ?? Data()
        }
        let recorded = RecordedRequest(method: request.httpMethod, url: request.url,
                                       contentType: request.value(forHTTPHeaderField: "Content-Type"), body: body)
        Self.requests.withLock { $0.append(recorded) }
        let response = HTTPURLResponse(url: request.url!, statusCode: 500, httpVersion: nil, headerFields: nil)!
        client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
        client?.urlProtocolDidFinishLoading(self)
    }

    override func stopLoading() {}
}
