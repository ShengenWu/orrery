import Foundation
import Synchronization
import Testing
@testable import QuantBenchApp

@MainActor
@Suite(.serialized)
struct ResearchSettingsTests {
    @Test func fetchesAndDecodesHypothesisList() async throws {
        let engine = makeClient()
        let hypotheses = try await engine.fetchHypotheses()
        let record = try #require(ResearchFixtureProtocol.captured.withLock { $0 })
        #expect(record.method == "GET")
        #expect(record.path == "/api/v1/hypotheses")
        #expect(record.actor == nil)
        #expect(hypotheses.count == 2)
        let first = try #require(hypotheses.first)
        #expect(first.id == "study/2024")
        #expect(first.title == "[Study] Daily reversal")
        #expect(first.statement == "Returns reverse after large moves")
        #expect(first.family == "reversal")
        #expect(first.status == .active)
        #expect(first.oosBudget == 4)
        #expect(first.oosUsed == 2)
        #expect(first.createdBy == "agent")
        #expect(first.createdAt == "2026-12-01T00:00:00Z")
        #expect(hypotheses.last?.status == .archived)
    }

    @Test(arguments: [
        (Hypothesis.Status.draft, true),
        (.active, true),
        (.supported, true),
        (.rejected, true),
        (.archived, false)
    ])
    func grantButtonVisibility(status: Hypothesis.Status, visible: Bool) {
        #expect(ResearchSettings.showsGrantButton(for: status) == visible)
    }

    @Test func grantUsesOnlyTheRequiredFieldsAndNoActorHeader() async throws {
        let engine = makeClient()
        let draft = OOSGrantDraft(delta: 3, reason: "  More holdout evidence  \n")
        try await engine.grantOOS(hypothesisId: "study/2024", delta: draft.delta, reason: draft.trimmedReason)
        let record = try #require(ResearchFixtureProtocol.captured.withLock { $0 })
        #expect(record.method == "POST")
        #expect(record.path == "/api/v1/hypotheses/study%2F2024/oos-grants")
        #expect(record.contentType == "application/json")
        #expect(record.actor == nil)
        let body = try #require(record.body)
        let json = try #require(JSONSerialization.jsonObject(with: body) as? [String: Any])
        #expect(Set(json.keys) == ["delta", "reason", "granted_by"])
        #expect(json["delta"] as? Int == 3)
        #expect(json["reason"] as? String == "More holdout evidence")
        #expect(json["granted_by"] as? String == "app")
    }

    @Test(arguments: [(0, false), (1, true), (10, true), (11, false)])
    func requiresNonblankReasonAndDeltaWithinStepperBounds(delta: Int, valid: Bool) {
        var draft = OOSGrantDraft(delta: delta, reason: " \n\t")
        #expect(!draft.canSubmit(currentBudget: 7))
        draft.reason = "  Additional checks  "
        #expect(draft.trimmedReason == "Additional checks")
        #expect(draft.canSubmit(currentBudget: 7) == valid)
        #expect(draft.budget(after: 7) == (valid ? UInt64(7 + delta) : nil))
        #expect(!draft.canSubmit(currentBudget: UInt64.max))
        #expect(OOSGrantDraft().delta == 1)
    }

    @Test(arguments: [(403, "样本外额度需要人工批准"), (404, "hypothesis not found")])
    func showsEngineErrorInsideApproval(status: Int, detail: String) async {
        let engine = makeClient()
        do {
            try await engine.grantOOS(hypothesisId: String(status), delta: 1, reason: "Check")
            Issue.record("Expected HTTP \(status)")
        } catch {
            #expect((error as NSError).code == status)
            #expect(OOSGrantDraft.errorMessage(error) == "\(status) · \(detail)")
        }
    }

    @Test func requiresCreatedStatusForGrant() async {
        let engine = makeClient()
        await #expect(throws: URLError(.badServerResponse)) {
            try await engine.grantOOS(hypothesisId: "200", delta: 1, reason: "Check")
        }
    }

    private func makeClient() -> EngineClient {
        let configuration = URLSessionConfiguration.ephemeral
        configuration.protocolClasses = [ResearchFixtureProtocol.self]
        let url = URL(string: "https://research-fixture.invalid")!
        let engine = EngineClient(configuration: configuration)
        engine.connect(to: url)
        return engine
    }
}

private final class ResearchFixtureProtocol: URLProtocol {
    struct Captured: Sendable {
        let method: String?
        let path: String
        let contentType: String?
        let actor: String?
        let body: Data?
    }

    static let captured = Mutex<Captured?>(nil)
    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func stopLoading() {}

    override func startLoading() {
        guard let url = request.url, let components = URLComponents(url: url, resolvingAgainstBaseURL: false) else {
            client?.urlProtocol(self, didFailWithError: URLError(.badURL))
            return
        }
        Self.captured.withLock {
            $0 = Captured(method: request.httpMethod, path: components.percentEncodedPath,
                          contentType: request.value(forHTTPHeaderField: "Content-Type"),
                          actor: request.value(forHTTPHeaderField: "x-qb-actor"), body: requestBody())
        }
        let status: Int
        let body: String
        switch components.percentEncodedPath {
        case "/api/v1/hypotheses":
            status = 200
            body = """
            [{"id":"study/2024","title":"[Study] Daily reversal","statement":"Returns reverse after large moves",
              "family":"reversal","status":"active","oos_budget":4,"oos_used":2,"created_by":"agent",
              "created_at":"2026-12-01T00:00:00Z"},
             {"id":"legacy","title":"Legacy","statement":"Original setup","family":"legacy",
              "status":"archived","oos_budget":1,"oos_used":0,"created_by":"human",
              "created_at":"2026-11-01T00:00:00Z"}]
            """
        case "/api/v1/hypotheses/study%2F2024/oos-grants":
            status = 201
            body = """
            {"id":"grant_1","hypothesis_id":"study/2024","delta":3,"reason":"More holdout evidence",
             "granted_by":"app","created_at":"2026-12-02T00:00:00Z","new_budget":7}
            """
        case "/api/v1/hypotheses/403/oos-grants":
            status = 403
            body = #"{"error":"样本外额度需要人工批准"}"#
        case "/api/v1/hypotheses/200/oos-grants":
            status = 200
            body = "{}"
        default:
            status = 404
            body = #"{"error":"hypothesis not found"}"#
        }
        let response = HTTPURLResponse(url: url, statusCode: status, httpVersion: nil, headerFields: nil)!
        client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
        client?.urlProtocol(self, didLoad: Data(body.utf8))
        client?.urlProtocolDidFinishLoading(self)
    }

    private func requestBody() -> Data? {
        if let data = request.httpBody { return data }
        guard let stream = request.httpBodyStream else { return nil }
        stream.open()
        defer { stream.close() }
        var data = Data()
        var buffer = [UInt8](repeating: 0, count: 1024)
        while true {
            let count = stream.read(&buffer, maxLength: buffer.count)
            guard count >= 0 else { return nil }
            if count == 0 { return data }
            data.append(contentsOf: buffer.prefix(count))
        }
    }
}
