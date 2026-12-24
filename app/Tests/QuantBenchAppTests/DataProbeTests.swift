import AppKit
import SwiftUI
import Synchronization
import Testing
@testable import QuantBenchApp

@MainActor
@Suite(.serialized)
struct DataProbeTests {
    @Test func decodesCompleteE5ResponseWithNulls() throws {
        let probe = try ProbeResult.decode(Data(Self.response.utf8))
        #expect(probe.path == "/private/tmp/f3-fixture")
        #expect(probe.kind == "directory")
        #expect(probe.format == "csv")
        #expect(probe.fileCount == 2)
        #expect(probe.totalBytes == 481)
        #expect(probe.inspectedFiles == ["prices.csv", "more.csv"])
        #expect(probe.layoutGuess == "long")
        #expect(probe.standardReady)
        #expect(probe.missingRequired.isEmpty && probe.suggestedMapping.isEmpty)
        #expect(probe.columns.first == ProbeResult.Column(name: "ts", type: "date", arrowType: nil,
                                                          nullRatio: 0, roleGuess: "ts", reason: nil))
        #expect(probe.columns.last?.reason == "type is not a standard extension field")
        #expect(probe.columns.last?.nullRatio == 0.2)
        #expect(probe.columns.first { $0.roleGuess == "extra_numeric" }?.name == "pe_ttm")
        #expect(probe.time == ProbeResult.Time(column: "ts", min: "2024-01-02", max: "2024-01-06",
                                              frequencyGuess: "1d"))
        #expect(probe.symbols == ProbeResult.Symbols(column: "symbol", distinctInSample: 2, examples: ["A", "B"]))
        #expect(probe.sample.columns == probe.columns.map(\.name))
        #expect(probe.sample.rows.count == 5)
        #expect(probe.sample.rows[1].last == "")
        #expect(probe.warnings == ["more.csv: column names differ from prices.csv"])

        let missing = try ProbeResult.decode(Self.fixture([
            "standard_ready": false,
            "layout_guess": "unknown",
            "missing_required": ["ts", "open"],
            "suggested_mapping": ["ts": "trade_date"],
            "time": ["column": NSNull(), "min": NSNull(), "max": NSNull(), "frequency_guess": NSNull()],
            "symbols": ["column": NSNull(), "distinct_in_sample": 0, "examples": []]
        ]))
        #expect(missing.time == ProbeResult.Time(column: nil, min: nil, max: nil, frequencyGuess: nil))
        #expect(missing.symbols == ProbeResult.Symbols(column: nil, distinctInSample: 0, examples: []))
        #expect(missing.missingRequired == ["ts", "open"])
        #expect(missing.suggestedMapping == ["ts": "trade_date"])
    }

    @Test func rejectsLateDropResolutionAndProbeResults() throws {
        let original = try ProbeResult.decode(Data(Self.response.utf8))
        let replacement = try ProbeResult.decode(Self.fixture([
            "path": "/private/tmp/f3-new",
            "time": ["column": "ts", "min": NSNull(), "max": NSNull(), "frequency_guess": "15m"]
        ]))
        let error = ProbeRequestError(code: "unreadable_file", message: "prices.csv")
        var wizard = ProbeWizard()
        let dropped = wizard.begin()
        let firstRequest = wizard.begin()
        #expect(!wizard.isCurrent(dropped))
        wizard.finish(firstRequest, with: .failure(error))
        wizard.finish(dropped, with: .success(original))
        #expect(wizard.state == .failed(code: error.code, message: error.message))

        let oldRequest = wizard.begin()
        let newRequest = wizard.begin()
        wizard.finish(oldRequest, with: .failure(error))
        #expect(wizard.state == .probing(newRequest))
        wizard.finish(newRequest, with: .success(replacement))
        wizard.form.name = "New Sources"
        #expect(wizard.form.frequency == "15m")
        wizard.finish(oldRequest, with: .success(original))
        #expect(wizard.state == .ready(replacement))
        #expect(wizard.form.frequency == "15m")
        #expect(wizard.registrationBody == nil)
        wizard.form.frequency = "4h"
        #expect(wizard.registrationBody?["path"] == replacement.path)
        #expect(wizard.registrationBody?["id"] == "new_sources")
        #expect(wizard.registrationBody?["frequency"] == "4h")
        _ = wizard.begin()
        #expect(wizard.form.name.isEmpty)
        #expect(wizard.form.frequency == nil)
        #expect(wizard.registrationBody == nil)
    }

    @Test func buildsRegistrationFromReadyDirectoryAndEditedForm() throws {
        let probe = try ProbeResult.decode(Data(Self.response.utf8))
        var form = ProbeRegistrationForm(name: "  Café Prices  ", market: "HK", frequency: "4h", adjustment: "raw")
        #expect(RegistrationBody.make(probe, form) == [
            "id": "cafe_prices", "name": "Café Prices", "path": "/private/tmp/f3-fixture", "adapter": "standard",
            "layout": "long", "market": "HK", "frequency": "4h", "timezone": "Asia/Hong_Kong",
            "currency": "HKD", "adjustment": "raw"
        ])
        form.name = "中国日线"
        #expect(RegistrationBody.make(probe, form)?["id"] == "zhong_guo_ri_xian")
        form.name = " \n "
        #expect(RegistrationBody.make(probe, form) == nil)
    }

    @Test func unreadyDirectoryCannotRegister() async throws {
        let probe = try ProbeResult.decode(Self.fixture([
            "standard_ready": false,
            "missing_required": ["ts"],
            "suggested_mapping": ["ts": "date"]
        ]))
        var wizard = ProbeWizard()
        let token = wizard.begin()
        wizard.finish(token, with: .success(probe))
        wizard.form.name = "Valid Name"
        #expect(RegistrationBody.make(probe, wizard.form) == nil)
        await wizard.register { _ in Issue.record("An unready directory must not submit a registration") }
    }

    @Test(arguments: ["15m", "1w", nil] as [String?])
    func unsupportedOrUnknownFrequencyRequiresAnExplicitChoice(_ guess: String?) async throws {
        let probe = try ProbeResult.decode(Self.fixture([
            "time": ["column": "ts", "min": NSNull(), "max": NSNull(),
                     "frequency_guess": guess.map { $0 as Any } ?? NSNull()]
        ]))
        var wizard = ProbeWizard()
        let token = wizard.begin()
        wizard.finish(token, with: .success(probe))
        wizard.form.name = "Valid Name"
        #expect(wizard.form.frequency == guess)
        #expect(RegistrationBody.make(probe, wizard.form) == nil)
        await wizard.register { _ in Issue.record("An unsupported or unknown frequency must not submit a registration") }

        for frequency in ["1m", "5m", "1h", "4h", "1d"] {
            wizard.form.frequency = frequency
            #expect(wizard.registrationBody?["frequency"] == frequency)
        }
        _ = wizard.begin()
        #expect(wizard.form.frequency == nil)
    }

    @Test func readyFileNeverRegistersUntilDirectoryIsSelectedAndProbed() async throws {
        ProbeHTTPFixture.requests.withLock { $0.removeAll() }
        let configuration = URLSessionConfiguration.ephemeral
        configuration.protocolClasses = [ProbeHTTPFixture.self]
        let client = EngineClient(configuration: configuration)
        client.connect(to: URL(string: "https://probe-fixture.invalid")!)

        var wizard = ProbeWizard()
        let filePath = "/tmp/f3-fixture/prices.csv"
        let directoryPath = "/tmp/f3-fixture"
        let fileToken = wizard.begin()
        let file = try await client.probeSource(path: filePath)
        #expect(file.standardReady && file.kind == "file")
        wizard.finish(fileToken, with: .success(file))
        wizard.form.name = "File Prices"
        #expect(wizard.registrationBody == nil)
        try await wizard.register { _ = try await client.registerSource($0) }
        #expect(ProbeHTTPFixture.requests.withLock { $0.map(\.route) } == ["/api/v1/sources/probe"])

        let directoryToken = wizard.begin()
        #expect(wizard.registrationBody == nil)
        let directory = try await client.probeSource(path: directoryPath)
        wizard.finish(directoryToken, with: .success(directory))
        wizard.form.name = "Directory Prices"
        wizard.finish(fileToken, with: .success(file))
        #expect(wizard.form.frequency == "15m")
        #expect(wizard.registrationBody == nil)
        wizard.form.frequency = "5m"
        try await wizard.register { _ = try await client.registerSource($0) }

        let requests = ProbeHTTPFixture.requests.withLock { $0 }
        #expect(requests.map(\.route) == ["/api/v1/sources/probe", "/api/v1/sources/probe", "/api/v1/sources"])
        #expect(requests.allSatisfy { $0.method == "POST" && $0.actor == nil })
        #expect(requests.map(\.path) == [filePath, directoryPath, directory.path])
        #expect(requests.map(\.sampleRows) == [5, 5, nil])
        #expect(requests.last?.id == "directory_prices")
        #expect(requests.last?.frequency == "5m")
    }

    @Test func localizesEveryE5ErrorCode() throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let catalog = try CompiledCatalog(in: directory.url)
        let codes = [
            "probe_requires_human", "invalid_probe_request", "invalid_sample_rows", "path_not_absolute",
            "path_not_found", "permission_denied", "unsupported_file", "no_data_files",
            "unreadable_file", "too_many_files", "probe_timeout",
        ]
        for language in ["en", "zh-Hans", "zh-Hant"] {
            let bundle = try catalog.bundle(for: language)
            let texts = codes.map { ProbeErrorText.message(for: $0, in: bundle) }
            #expect(Set(texts).count == codes.count)
            #expect(!texts.contains(ProbeErrorText.message(for: "unknown", in: bundle)))
            if language == "en" {
                #expect(texts.first == "Select data in the app to inspect it.")
                #expect(texts.last == "Inspection timed out. Choose a folder with fewer files or try again.")
            }
        }
    }

    @Test func widePreviewClipsGridAndKeepsTheTrailingColumnReachable() async throws {
        let columns = (0..<64).map { "long_column_heading_\($0)" }
        let sample = ProbeResult.Sample(columns: columns, rows: Array(repeating: columns, count: 5))
        let frame = NSRect(x: -10_000, y: -10_000, width: 520, height: 217)
        let view = DataProbePreview(sample: sample, bundle: .main)
            .frame(width: frame.width, height: frame.height, alignment: .top)
        let controller = NSHostingController(rootView: view)
        let app = NSApplication.shared
        let window = NSWindow(contentRect: frame, styleMask: .borderless, backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        controller.sizingOptions = []
        window.contentViewController = controller
        window.setFrame(frame, display: false)
        defer {
            #expect(!window.isVisible && !window.isKeyWindow && !app.isActive)
            window.contentViewController = nil
            window.close()
        }
        #expect(NSScreen.screens.allSatisfy { !$0.frame.intersects(window.frame) })
        #expect(!window.isVisible && !window.isKeyWindow && !app.isActive)

        let deadline = ContinuousClock.now + .seconds(5)
        repeat {
            controller.view.superview?.layoutSubtreeIfNeeded()
            controller.view.layoutSubtreeIfNeeded()
            if scrollViews(in: controller.view).first?.documentView?.bounds.width ?? 0 > frame.width { break }
            try await Task.sleep(for: .milliseconds(20))
        } while ContinuousClock.now < deadline
        let scroll = try #require(scrollViews(in: controller.view).first { $0.documentView != nil })
        let viewport = controller.view.convert(scroll.contentView.bounds, from: scroll.contentView)
        let grid = try #require(scroll.documentView?.bounds)
        print("64-column preview viewport \(viewport), document \(grid)")
        #expect(viewport.minX >= 0 && viewport.maxX <= frame.width)
        #expect(viewport.width > 0 && grid.width == CGFloat(64 * 104))
        let last = grid.maxX
        scroll.contentView.scroll(to: NSPoint(x: last - scroll.contentView.bounds.width, y: 0))
        scroll.reflectScrolledClipView(scroll.contentView)
        #expect(scroll.contentView.bounds.origin.x > 0)
        #expect(abs(scroll.contentView.bounds.maxX - last) <= 1)
    }

    private func scrollViews(in view: NSView) -> [NSScrollView] {
        if let scroll = view as? NSScrollView { return [scroll] }
        return view.subviews.flatMap { scrollViews(in: $0) }
    }

    nonisolated fileprivate static func fixture(_ fields: [String: Any]) throws -> Data {
        var object = try #require(JSONSerialization.jsonObject(with: Data(response.utf8)) as? [String: Any])
        for (key, value) in fields { object[key] = value }
        return try JSONSerialization.data(withJSONObject: object)
    }

    nonisolated fileprivate static let response = """
    {
      "path": "/private/tmp/f3-fixture",
      "kind": "directory",
      "format": "csv",
      "file_count": 2,
      "total_bytes": 481,
      "inspected_files": ["prices.csv", "more.csv"],
      "layout_guess": "long",
      "columns": [
        {"name":"ts","type":"date","arrow_type":null,"null_ratio":0.0,"role_guess":"ts","reason":null},
        {"name":"symbol","type":"category","arrow_type":null,"null_ratio":0.0,"role_guess":"symbol","reason":null},
        {"name":"open","type":"numeric","arrow_type":null,"null_ratio":0.0,"role_guess":"open","reason":null},
        {"name":"high","type":"numeric","arrow_type":null,"null_ratio":0.0,"role_guess":"high","reason":null},
        {"name":"low","type":"numeric","arrow_type":null,"null_ratio":0.0,"role_guess":"low","reason":null},
        {"name":"close","type":"numeric","arrow_type":null,"null_ratio":0.0,"role_guess":"close","reason":null},
        {"name":"volume","type":"numeric","arrow_type":null,"null_ratio":0.0,"role_guess":"volume","reason":null},
        {"name":"pe_ttm","type":"numeric","arrow_type":null,"null_ratio":0.0,"role_guess":"extra_numeric","reason":null},
        {"name":"note","type":"text","arrow_type":null,"null_ratio":0.2,"role_guess":"ignored","reason":"type is not a standard extension field"}
      ],
      "standard_ready": true,
      "missing_required": [],
      "suggested_mapping": {},
      "time": {"column":"ts","min":"2024-01-02","max":"2024-01-06","frequency_guess":"1d"},
      "symbols": {"column":"symbol","distinct_in_sample":2,"examples":["A","B"]},
      "sample": {"columns":["ts","symbol","open","high","low","close","volume","pe_ttm","note"],"rows":[
        ["2024-01-02","A","10","12","9","11","5000","16.5","row a"],
        ["2024-01-03","B","20","23","18","21","4000","19.1",""],
        ["2024-01-04","A","11","13","10","12","4500","16.8","row c"],
        ["2024-01-05","B","22","26","21","25","4100","20.5","row d"],
        ["2024-01-06","B","24","27","22","26","4300","20.9","row e"]
      ]},
      "warnings": ["more.csv: column names differ from prices.csv"]
    }
    """
}

private final class ProbeHTTPFixture: URLProtocol {
    struct Request: Sendable {
        let route: String
        let method: String?
        let actor: String?
        let path: String?
        let sampleRows: Int?
        let id: String?
        let frequency: String?
    }

    static let requests = Mutex<[Request]>([])
    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func stopLoading() {}

    override func startLoading() {
        do {
            let url = try #require(request.url)
            let body = try #require(JSONSerialization.jsonObject(with: readBody()) as? [String: Any])
            let path = try #require(body["path"] as? String)
            Self.requests.withLock {
                $0.append(Request(route: url.path, method: request.httpMethod,
                                  actor: request.value(forHTTPHeaderField: "x-qb-actor"),
                                  path: path, sampleRows: body["sample_rows"] as? Int, id: body["id"] as? String,
                                  frequency: body["frequency"] as? String))
            }
            let probing = url.path == "/api/v1/sources/probe"
            let data: Data
            if probing {
                data = path.hasSuffix(".csv")
                    ? try DataProbeTests.fixture(["path": "/private" + path, "kind": "file", "file_count": 1])
                    : try DataProbeTests.fixture([
                        "time": ["column": "ts", "min": NSNull(), "max": NSNull(), "frequency_guess": "15m"]
                    ])
            } else {
                data = Data(#"{"ok":true,"source_id":"fixture","instruments":2,"samples":[],"errors":[],"warnings":[]}"#.utf8)
            }
            let reply = try #require(HTTPURLResponse(url: url, statusCode: probing ? 200 : 201,
                                                     httpVersion: nil, headerFields: nil))
            client?.urlProtocol(self, didReceive: reply, cacheStoragePolicy: .notAllowed)
            client?.urlProtocol(self, didLoad: data)
            client?.urlProtocolDidFinishLoading(self)
        } catch {
            client?.urlProtocol(self, didFailWithError: error)
        }
    }

    private func readBody() throws -> Data {
        if let body = request.httpBody { return body }
        let stream = try #require(request.httpBodyStream)
        stream.open()
        defer { stream.close() }
        var data = Data()
        var buffer = [UInt8](repeating: 0, count: 1024)
        while true {
            let count = stream.read(&buffer, maxLength: buffer.count)
            if count < 0 { throw stream.streamError ?? URLError(.cannotDecodeRawData) }
            if count == 0 { return data }
            data.append(contentsOf: buffer.prefix(count))
        }
    }
}
