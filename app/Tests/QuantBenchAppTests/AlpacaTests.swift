import AppKit
import SwiftUI
import Testing
@testable import QuantBenchApp

private actor MemoryVault: AlpacaVault {
    private var entries: [String: AlpacaKeys] = [:]
    private var locked = false
    func lock(_ value: Bool) { locked = value }
    func read(_ account: String) throws -> AlpacaKeys? {
        if locked { throw CocoaError(.fileReadNoPermission) }
        return entries[account]
    }
    func store(_ keys: AlpacaKeys?, account: String) throws {
        if locked { throw CocoaError(.fileWriteNoPermission) }
        entries[account] = keys
    }
    func matches(_ account: String, _ keys: AlpacaKeys?) -> Bool {
        entries[account]?.key_id == keys?.key_id && entries[account]?.secret_key == keys?.secret_key
    }
}

private final class AlpacaRequests: URLProtocol {
    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func stopLoading() {}
    override func startLoading() {
        let url = request.url!
        let state = url.host!.components(separatedBy: ".")[0]
        let data: Data
        var code = 200
        switch (request.httpMethod, url.path) {
        case ("GET", "/api/v1/alpaca/curated"):
            data = Data(#"[{"name":"热门美股 50","symbols":["TEST","EXAMPLE"]},{"name":"全球大类资产 ETF","symbols":["FUND"]}]"#.utf8)
        case ("GET", "/api/v1/alpaca/status"):
            let job = AlpacaTests.status(state)
            let settings = try! JSONSerialization.jsonObject(with: JSONEncoder().encode(job.settings))
            data = try! JSONSerialization.data(withJSONObject: [[
                "source_id": job.id, "settings": settings, "state": job.state,
                "last_success": job.last_success as Any, "successful_symbols": 2, "error": job.error as Any
            ]])
        case ("DELETE", "/api/v1/sources/feed"):
            if state == "reject" { code = 409 }
            data = Data("{}".utf8)
        default:
            code = 404
            data = Data()
        }
        client?.urlProtocol(self, didReceive: HTTPURLResponse(url: url, statusCode: code, httpVersion: nil,
                                                              headerFields: nil)!, cacheStoragePolicy: .notAllowed)
        client?.urlProtocol(self, didLoad: data)
        client?.urlProtocolDidFinishLoading(self)
    }
}

@MainActor
private final class Harness {
    let vault = MemoryVault()
    let preferences = InMemoryTestPreferences()
    let client: EngineClient
    var ops: [String] = []
    var accept = true
    let workspace: URL
    let keys = AlpacaKeys(key_id: UUID().uuidString, secret_key: UUID().uuidString)
    var account: String { AlpacaKeychain.namespace(workspace) + "feed" }

    init(_ workspace: URL) {
        self.workspace = workspace
        let configuration = URLSessionConfiguration.ephemeral
        configuration.protocolClasses = [AlpacaRequests.self]
        client = EngineClient(configuration: configuration)
        state("ready")
    }

    func state(_ name: String) { client.connect(to: URL(string: "https://\(name).invalid")!) }

    func session() -> AlpacaSession {
        AlpacaSession(client: client, workspace: workspace, preferences: preferences, vault: vault) { [weak self] data in
            guard let self, data.last == 10, data.count <= 4096,
                  let object = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
                  let op = object["op"] as? String, object["source_id"] as? String == "feed" else { return false }
            if op == "connect" && (object["key_id"] == nil || object["secret_key"] == nil) { return false }
            self.ops.append(op)
            return self.accept
        }
    }
}

@MainActor
struct AlpacaTests {
    nonisolated static func status(_ state: String) -> AlpacaStatus {
        AlpacaStatus(source_id: "feed", settings: AlpacaSettings(since: "2023-01-01"),
                     state: state == "auth" ? "failed" : state,
                     last_success: "2026-12-24T22:35:00.124Z",
                     error: state == "auth" ? "authentication" : nil, successful_symbols: 2)
    }

    @Test func authenticationRefillAutoManualAndIsolation() async throws {
        let root = try TemporaryTestDirectory()
        defer { root.remove() }
        let h = Harness(root.url)
        let session = h.session()
        await session.loadLists()
        #expect(session.lists.flatMap(\.symbols) == ["TEST", "EXAMPLE", "FUND"])
        h.state("auth")
        let settings = Self.status("auth").settings
        try await session.register(id: "feed", keys: h.keys, settings: settings, auto: true)
        #expect(session.jobs.first?.invalidKey == true)
        let replacement = AlpacaKeys(key_id: UUID().uuidString, secret_key: UUID().uuidString)
        h.state("running")
        try await session.register(id: "feed", keys: replacement, settings: settings, auto: true)
        let replaced = await h.vault.matches(h.account, replacement)
        #expect(replaced)
        await session.update("feed", auto: false)
        await session.poll()
        #expect(h.ops == ["connect", "connect"])
        h.state("ready")
        await session.poll()
        #expect(h.ops.last == "disconnect")
        #expect(session.jobs.first?.updated?.count == 5)
        await session.update("feed")
        await session.poll()
        #expect(h.ops.suffix(2) == ["connect", "disconnect"])
        await session.update("feed", auto: true)
        await session.update("feed")
        #expect(h.ops.suffix(2) == ["connect", "refresh"])
        let domain = String(describing: h.preferences.persistentDomain(forName: "fixture"))
        let safe = [h.keys, replacement].allSatisfy { !domain.contains($0.key_id) && !domain.contains($0.secret_key) }
        #expect(safe)
        let other = AlpacaKeychain.namespace(root.url.appendingPathComponent("other")) + "feed"
        try await h.vault.store(h.keys, account: other)
        try await h.vault.store(h.keys, account: h.account + "2")
        h.state("reject")
        await #expect(throws: AlpacaSession.Problem.control) { try await session.delete("feed") }
        let retained = await h.vault.matches(h.account, replacement)
        #expect(retained)
        h.state("ready")
        try await session.delete("feed")
        await session.poll()
        #expect(session.jobs.isEmpty && session.automatic.isEmpty)
        let deleted = await h.vault.matches(h.account, nil)
        let isolated = await h.vault.matches(other, h.keys)
        let sibling = await h.vault.matches(h.account + "2", h.keys)
        #expect(deleted && isolated && sibling)
    }

    @Test func lockedVaultAndRejectedControlFailClosed() async throws {
        let root = try TemporaryTestDirectory()
        defer { root.remove() }
        let h = Harness(root.url)
        let session = h.session()
        let settings = Self.status("ready").settings
        await h.vault.lock(true)
        await #expect(throws: AlpacaSession.Problem.keychain) {
            try await session.register(id: "feed", keys: h.keys, settings: settings, auto: true)
        }
        #expect(h.ops.isEmpty)
        await h.vault.lock(false)
        h.accept = false
        await #expect(throws: AlpacaSession.Problem.control) {
            try await session.register(id: "feed", keys: h.keys, settings: settings, auto: true)
        }
        let rolledBack = await h.vault.matches(h.account, nil)
        #expect(rolledBack)
        h.accept = true
        try await session.register(id: "feed", keys: h.keys, settings: settings, auto: true)
        h.state("needs_credentials")
        session.stop()
        let next = h.session()
        await next.poll()
        await next.poll()
        #expect(h.ops == ["connect", "connect", "connect"])
        await h.vault.lock(true)
        await #expect(throws: AlpacaSession.Problem.cleanup) { try await next.delete("feed") }
        await h.vault.lock(false)
        try await next.clearKeys("feed")
        let removed = await h.vault.matches(h.account, nil)
        #expect(removed)
    }

    @Test func pipeSurvivesWindowCloseAndRepeatedStart() async throws {
        let root = try TemporaryTestDirectory()
        defer { root.remove() }
        let binary = root.url.appendingPathComponent("qb")
        try #"""
        #!/bin/sh
        case " $* " in *" --alpaca-stdin "*) ;; *) exit 1 ;; esac
        printf '%s\n' '{"event":"listening","port":19872}'
        while IFS= read -r line; do
          case "$line" in *key_id*secret_key*|*secret_key*key_id*) ok=true ;; *) ok=false ;; esac
          printf '{"event":"alpaca_'
          printf 'control","ok":%s}\n' "$ok"
        done
        """#.write(to: binary, atomically: true, encoding: .utf8)
        try FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: binary.path)
        let log = root.url.appendingPathComponent("engine.log")
        let manager = EngineProcessManager(binaryURL: binary, logURL: log)
        defer { manager.stopManagedEngine() }
        _ = try await manager.startIfNeeded(workspace: root.url, explicitURL: nil).get()
        let pid = try #require(manager.managedEnginePID)
        let send = try #require(manager.alpacaSender())
        let h = Harness(root.url)
        let session = AlpacaSession(client: h.client, workspace: root.url, preferences: h.preferences,
                                    vault: h.vault, send: send)
        try await session.register(id: "feed", keys: h.keys, settings: Self.status("ready").settings, auto: true)
        #expect(!AppDelegate().applicationShouldTerminateAfterLastWindowClosed(NSApplication.shared))
        _ = try await manager.startIfNeeded(workspace: root.url, explicitURL: nil).get()
        #expect(manager.managedEnginePID == pid)
        let rejected = await send(Data("{}\n".utf8))
        #expect(!rejected)
        try await session.register(id: "feed", keys: h.keys, settings: Self.status("ready").settings, auto: true)
        let output = try String(contentsOf: log, encoding: .utf8)
        let safe = !output.contains(h.keys.key_id) && !output.contains(h.keys.secret_key)
        #expect(safe)
        manager.stopManagedEngine()
        let closed = await send(Data("{}\n".utf8))
        #expect(!closed && manager.managedEnginePID == nil)
    }

    @Test func dropOnlyLocalFileURLs() {
        let csv = URL(fileURLWithPath: "/synthetic/data.csv")
        let parquet = URL(fileURLWithPath: "/synthetic/data.parquet")
        #expect(SourceFileDrop.url(csv as NSURL) == csv)
        #expect(SourceFileDrop.url(parquet.dataRepresentation as NSData) == parquet)
        #expect(SourceFileDrop.url(URL(string: "https://example.invalid/file.csv")! as NSURL) == nil)
    }
}

extension AlpacaTests {
    @Test func offscreenOnboarding() async throws {
        let root = try TemporaryTestDirectory()
        defer { root.remove() }
        let catalog = try CompiledCatalog(in: root.url)
        let h = Harness(root.url)
        let session = h.session()
        let state = AppState(preferences: h.preferences, client: h.client, defaultWorkspaceURL: root.url,
                             environment: [:], detectMCPStatuses: { [] })
        state.alpaca = session
        state.dataCreateTab = .source
        try await session.register(id: "feed", keys: h.keys, settings: Self.status("ready").settings, auto: true)
        await session.loadLists()
        let output = ProcessInfo.processInfo.environment["ORRERY_ALPACA_SCREENSHOTS"]
        for lang in ["zh-Hans", "en"] {
            let bundle = try catalog.bundle(for: lang)
            for scheme in [ColorScheme.light, .dark] {
                let base = lang + (scheme == .light ? "-light-" : "-dark-")
                func render(_ content: some View, _ name: String, _ width: CGFloat, _ height: CGFloat) async throws {
                    var bounds: [String: CGRect] = [:]
                    let view = content.frame(width: width, height: height)
                        .background(Color(nsColor: .windowBackgroundColor))
                        .environmentObject(state)
                        .environment(\.locale, Locale(identifier: lang))
                        .environment(\.colorScheme, scheme)
                        .modifier(LayoutProbeObserver { _, frames in bounds = frames })
                    let controller = NSHostingController(rootView: view)
                    let frame = CGRect(x: -10000, y: -10000, width: width, height: height)
                    let window = NSWindow(contentRect: frame, styleMask: .borderless, backing: .buffered, defer: false)
                    let key = NSApp.keyWindow
                    window.isReleasedWhenClosed = false
                    window.appearance = NSAppearance(named: scheme == .dark ? .darkAqua : .aqua)
                    window.contentViewController = controller
                    window.setFrame(frame, display: false)
                    defer {
                        #expect(!window.isVisible && !window.isKeyWindow && NSApp.keyWindow === key)
                        window.contentViewController = nil
                        window.close()
                    }
                    let host = controller.view
                    let statusLayout = name.hasPrefix("status")
                    let required = ["curated-list", "curated-symbols", "curated-notice", "curated-notice-text"]
                    // SwiftUI publishes anchor preferences asynchronously. On busy CI
                    // hosts a fixed delay can elapse before the first layout callback.
                    let deadline = ContinuousClock.now + .seconds(30)
                    repeat {
                        host.superview?.layoutSubtreeIfNeeded()
                        host.layoutSubtreeIfNeeded()
                        if statusLayout && required.allSatisfy({ bounds[$0] != nil }) { break }
                        try await Task.sleep(for: .milliseconds(statusLayout ? 30 : 100))
                    } while statusLayout && ContinuousClock.now < deadline
                    host.layoutSubtreeIfNeeded()
                    let bitmap = try #require(host.bitmapImageRepForCachingDisplay(in: host.bounds))
                    host.cacheDisplay(in: host.bounds, to: bitmap)
                    #expect(bitmap.size == frame.size)
                    if statusLayout {
                        let list = try #require(bounds["curated-list"])
                        let symbols = try #require(bounds["curated-symbols"])
                        let notice = try #require(bounds["curated-notice"])
                        let text = try #require(bounds["curated-notice-text"])
                        #expect(abs(list.minX - symbols.minX) < 0.5)
                        #expect(abs(text.minX - symbols.minX) < 0.5)
                        #expect(abs(notice.minX - list.minX) < 0.5)
                        #expect(abs(notice.width - list.width) < 0.5)
                        #expect(text.maxX <= list.maxX + 0.5 && text.maxY <= height)
                        #expect(text.height > 0 && text.height <= notice.height + 0.5)
                        if name == "status-wrap" { #expect(text.height > 22) }
                        print("Curated geometry \(base)\(name) list=\(list) symbols=\(symbols) notice=\(notice) text=\(text)")
                    }
                    if let output, name == "status-lists" {
                        let png = try #require(bitmap.representation(using: .png, properties: [:]))
                        try png.write(to: URL(fileURLWithPath: output).appendingPathComponent(base + name + ".png"))
                    }
                }
                for local in [false, true] {
                    let sheet = DataCreateSheet(tab: .constant(.source), localizationBundle: bundle,
                                                localFile: local, onClose: {})
                    try await render(sheet, local ? "file" : "setup", 560, 660)
                }
                let details = HStack(alignment: .top, spacing: 24) {
                    VStack(alignment: .leading, spacing: 14) {
                        Text("数据源", bundle: bundle).font(.title2.bold())
                        ForEach(["ready", "running", "auth"], id: \.self) { phase in
                            AlpacaCard(session: session, job: Self.status(phase), bundle: bundle,
                                       primary: phase == "ready", refill: {})
                                .padding(12)
                                .background(.primary.opacity(0.04), in: RoundedRectangle(cornerRadius: 10))
                                .overlay(RoundedRectangle(cornerRadius: 10).strokeBorder(
                                    phase == "ready" ? Color.accentColor : .secondary.opacity(0.2)))
                        }
                    }.frame(width: 268)
                    AlpacaFields(draft: .constant(AlpacaDraft()), session: session, replacing: nil,
                                 bundle: bundle, expanded: true)
                        .frame(width: 520)
                }.padding(20)
                try await render(details, "status-lists", 852, 640)
                let narrow = AlpacaFields(draft: .constant(AlpacaDraft()), session: session, replacing: nil,
                                          bundle: bundle, expanded: true)
                try await render(narrow, "status-wrap", 220, 960)
            }
        }
    }
}
