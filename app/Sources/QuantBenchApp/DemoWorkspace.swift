import Darwin
import Foundation

enum DemoWorkspace {
    enum CopyError: LocalizedError {
        case occupied(URL)
        case invalidBundle

        var errorDescription: String? {
            switch self {
            case let .occupied(url): return String(localized: "路径已被占用：\(url.path)")
            case .invalidBundle: return String(localized: "应用包中的示例工作区无效")
            }
        }
    }

    static func bundledURL(in bundle: Bundle = .main) -> URL? {
        guard let url = bundle.url(forResource: "demo-workspace", withExtension: nil),
              (try? isWorkspace(url)) == true else { return nil }
        return url
    }

    static func prepare(destinationRoot: URL, bundledDemoURL: URL) throws -> URL {
        let files = FileManager.default
        let root = destinationRoot.standardizedFileURL
        try createRoot(root, using: files)
        let destination = root.appendingPathComponent("demo", isDirectory: true)
        if try entryMode(at: destination) != nil {
            guard try isWorkspace(destination) else { throw CopyError.occupied(destination) }
            return destination
        }

        guard try isWorkspace(bundledDemoURL) else { throw CopyError.invalidBundle }
        let staging = root.appendingPathComponent(".demo.tmp-\(UUID().uuidString)", isDirectory: true)
        try files.createDirectory(at: staging, withIntermediateDirectories: false, attributes: [.posixPermissions: 0o700])
        defer { try? files.removeItem(at: staging) }
        try copyContents(from: bundledDemoURL, to: staging, using: files)

        if renamex_np(staging.path, destination.path, UInt32(RENAME_EXCL)) == 0 { return destination }
        let renameError = posixError()
        guard renameError.code == .EEXIST else { throw renameError }
        guard try isWorkspace(destination) else { throw CopyError.occupied(destination) }
        return destination
    }

    static func marker(in workspace: URL) -> URL {
        workspace.appendingPathComponent(".quant-bench/demo-seeded")
    }

    @MainActor
    static func seed(client: EngineClient, workspace: URL) async throws {
        let session = URLSession(configuration: .ephemeral)
        defer { session.invalidateAndCancel() }
        try await seed(client: client, workspace: workspace, datasetSession: session)
    }

    @MainActor
    static func seed(client: EngineClient, workspace: URL, datasetSession: URLSession,
                     isCurrent: () -> Bool = { true }) async throws {
        let marker = marker(in: workspace)
        guard try entryMode(at: marker) == nil else { return }
        let directory = marker.deletingLastPathComponent()
        try createRoot(directory.standardizedFileURL, using: .default)
        let lock = open(directory.appendingPathComponent("demo-seed.lock").path, O_CREAT | O_NOFOLLOW | O_RDWR, 0o600)
        guard lock >= 0 else { throw posixError() }
        defer { close(lock) }
        guard flock(lock, LOCK_EX | LOCK_NB) == 0 else { throw posixError() }
        guard try entryMode(at: marker) == nil else { return }

        // The dataset upload has a separate transport. Pin it to this connection and
        // revalidate before using the shared EngineClient or publishing the marker.
        let base = client.baseURL
        func checkConnection() throws {
            guard isCurrent(), client.isReady, client.baseURL == base else { throw CancellationError() }
            try Task.checkCancellation()
        }
        try checkConnection()

        let datasetURL = base.appendingPathComponent("api/v1/datasets")
        struct Dataset: Decodable { let id: String }
        let datasets = try JSONDecoder().decode([Dataset].self, from: await response(
            for: URLRequest(url: datasetURL), session: datasetSession
        ))
        try checkConnection()
        if !datasets.contains(where: { $0.id == "demo_sector" }) {
            var endpoint = URLComponents(url: datasetURL, resolvingAgainstBaseURL: false)!
            endpoint.queryItems = [URLQueryItem(name: "id", value: "demo_sector"),
                                   URLQueryItem(name: "source", value: "demo_us_daily")]
            var request = URLRequest(url: endpoint.url!)
            request.httpMethod = "POST"
            request.setValue("application/vnd.apache.arrow.stream", forHTTPHeaderField: "Content-Type")
            request.httpBody = try Data(contentsOf: workspace.appendingPathComponent("data/demo_sector.arrow"))
            _ = try await response(for: request, session: datasetSession)
            try checkConnection()
        }

        let specs = workspace.appendingPathComponent("specs", isDirectory: true)
        struct BundledFactor: Decodable {
            let id: String
            let name: String
            let description: String
            let source: FactorSource

            var specification: FactorSpec {
                FactorSpec(id: id, name: name, version: "1.0.0", category: "custom",
                           source: source, tags: [], description: description, createdBy: "user")
            }
        }
        let factors = try JSONDecoder().decode([BundledFactor].self, from: Data(contentsOf: specs.appendingPathComponent("factors.json")))
        var registered = Set(try await client.fetchFactors().map(\.id))
        try checkConnection()
        for factor in factors where registered.insert(factor.id).inserted {
            _ = try await client.registerFactor(factor.specification)
            try checkConnection()
        }

        let runs = try await client.fetchRuns()
        try checkConnection()
        let seedNote = "Orrery demo seed v1"
        for file in ["01_rank_multifactor.json", "02_rule_turtle_4h.json"] {
            let data = try Data(contentsOf: specs.appendingPathComponent(file))
            guard var payload = try JSONSerialization.jsonObject(with: data) as? [String: Any],
                  var strategy = payload["strategy"] as? [String: Any],
                  let id = strategy["id"] as? String else { throw CopyError.invalidBundle }
            if runs.contains(where: { $0.strategyId == id && $0.changeNote == seedNote }) { continue }
            strategy["change_note"] = seedNote
            payload["strategy"] = strategy
            _ = try await client.runBacktest(payload: payload)
            try checkConnection()
        }

        // Atomic write stages the bytes beside the marker and renames only after all requests finish.
        try Data(#"{"version":1}"#.utf8).write(to: marker, options: .atomic)
    }

    private static func response(for request: URLRequest, session: URLSession) async throws -> Data {
        let (data, response) = try await session.data(for: request)
        guard let http = response as? HTTPURLResponse else { throw URLError(.badServerResponse) }
        guard (200..<300).contains(http.statusCode) else {
            let body = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
            throw NSError(domain: "QuantBenchEngine", code: http.statusCode,
                          userInfo: [NSLocalizedDescriptionKey: body?["error"] as? String ?? HTTPURLResponse.localizedString(forStatusCode: http.statusCode)])
        }
        return data
    }

    private static func createRoot(_ root: URL, using files: FileManager) throws {
        var parent = URL(fileURLWithPath: "/", isDirectory: true)
        for (index, component) in root.pathComponents.dropFirst().enumerated() {
            // macOS provides these two aliases for its private temporary directories.
            if index == 0 && (component == "tmp" || component == "var") {
                parent = URL(fileURLWithPath: "/private/\(component)", isDirectory: true)
            } else {
                parent.appendPathComponent(component, isDirectory: true)
            }
            if try entryMode(at: parent) == nil {
                do {
                    try files.createDirectory(at: parent, withIntermediateDirectories: false)
                } catch let error as CocoaError where error.code == .fileWriteFileExists {
                    // Another copy may have created the directory in the meantime.
                }
            }
            guard try entryMode(at: parent).map({ $0 & S_IFMT }) == S_IFDIR else {
                throw CopyError.occupied(parent)
            }
        }
    }

    private static func copyContents(from source: URL, to target: URL, using files: FileManager) throws {
        for child in try files.contentsOfDirectory(at: source, includingPropertiesForKeys: nil) {
            let copy = target.appendingPathComponent(child.lastPathComponent)
            guard let mode = try entryMode(at: child) else { throw CopyError.invalidBundle }
            switch mode & S_IFMT {
            case S_IFDIR:
                try files.createDirectory(at: copy, withIntermediateDirectories: false, attributes: [.posixPermissions: 0o700])
                try copyContents(from: child, to: copy, using: files)
            case S_IFREG:
                try files.copyItem(at: child, to: copy)
                guard fchmodat(AT_FDCWD, copy.path, mode & 0o777 | S_IWUSR, AT_SYMLINK_NOFOLLOW) == 0 else {
                    throw posixError()
                }
            default:
                throw CopyError.invalidBundle
            }
        }
    }

    private static func isWorkspace(_ url: URL) throws -> Bool {
        guard try entryMode(at: url).map({ $0 & S_IFMT }) == S_IFDIR else { return false }
        return try entryMode(at: url.appendingPathComponent("quant-bench.toml")).map { $0 & S_IFMT } == S_IFREG
    }

    private static func entryMode(at url: URL) throws -> mode_t? {
        var info = stat()
        if lstat(url.path, &info) == 0 { return info.st_mode }
        let error = posixError()
        if error.code == .ENOENT { return nil }
        throw error
    }

    private static func posixError() -> POSIXError {
        POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO)
    }
}


extension AppState {
    var isDemoWorkspace: Bool {
        let root = EngineProcessManager.canonical(EngineProcessManager.workspacesRoot)
        let demo = root.appendingPathComponent("demo", isDirectory: true)
        return !isExternalEngine && EngineProcessManager.canonical(workspaceURL) == demo
    }

    var isSeedingDemoWorkspace: Bool { demoSeedInProgress == workspaceGeneration }

    func seedDemoWorkspace(automatically: Bool = false) {
        let generation = workspaceGeneration
        let epoch = demoSeedConnectionEpoch
        let destination = EngineProcessManager.canonical(workspaceURL)
        guard isDemoWorkspace, isConnected, initialLoadDone, !isWorkspaceHandoff,
              !isSeedingDemoWorkspace, !automatically || demoSeedAttempt != generation,
              !FileManager.default.fileExists(atPath: DemoWorkspace.marker(in: destination).path),
              let rootDir = workspace?.rootDir,
              EngineProcessManager.canonical(URL(fileURLWithPath: rootDir, isDirectory: true)) == destination else { return }
        demoSeedAttempt = generation
        demoSeedInProgress = generation
        demoSeedTask = Task {
            let session = URLSession(configuration: .ephemeral)
            defer {
                session.invalidateAndCancel()
                if demoSeedInProgress == generation {
                    demoSeedInProgress = nil
                    demoSeedTask = nil
                }
            }
            let isCurrent = {
                self.workspaceGeneration == generation && self.demoSeedConnectionEpoch == epoch
                    && self.isConnected && !self.isWorkspaceHandoff
            }
            do {
                try await DemoWorkspace.seed(client: client, workspace: destination, datasetSession: session, isCurrent: isCurrent)
                if isCurrent() { await refreshAll() }
            } catch {
                if isCurrent() {
                    statusBanner = String(localized: "示例准备失败：\(error.localizedDescription)")
                }
            }
        }
    }
}
