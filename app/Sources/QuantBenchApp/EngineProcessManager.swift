import Darwin
import Foundation
import os

enum EngineMode {
    case external, reused, managed
}

struct EngineConnection {
    let baseURL: URL
    let mode: EngineMode
}

struct EngineStartError: Error {
    let message: String
}

@MainActor
final class EngineProcessManager {
    private nonisolated static var home: URL { FileManager.default.homeDirectoryForCurrentUser }
    private nonisolated static var support: URL {
        home.appendingPathComponent("Library/Application Support/quant-bench", isDirectory: true)
    }

    nonisolated static var stableSymlinkURL: URL { support.appendingPathComponent("bin/qb") }
    nonisolated static var logURL: URL { home.appendingPathComponent("Library/Logs/QuantBench/engine.log") }
    nonisolated static var defaultWorkspaceURL: URL {
        support.appendingPathComponent("workspaces/default", isDirectory: true)
    }

    private var managedProcess: Process?
    private var stdinPipe: Pipe?
    private var managedConnection: EngineConnection?
    private var startup: CheckedContinuation<Result<EngineConnection, EngineStartError>, Never>?
    private var startupTimer: Task<Void, Never>?
    private var isStarting = false
    private var isStopping = false
    var onManagedExit: ((Int32) -> Void)?

    private nonisolated static func isExecutableFile(_ url: URL) -> Bool {
        let fm = FileManager.default
        var isDirectory: ObjCBool = false
        return fm.fileExists(atPath: url.path, isDirectory: &isDirectory)
            && !isDirectory.boolValue && fm.isExecutableFile(atPath: url.path)
    }

    nonisolated static func resolveQbBinary() -> URL? {
        if let bundled = Bundle.main.executableURL?.deletingLastPathComponent().appendingPathComponent("qb"),
           isExecutableFile(bundled) {
            return bundled
        }
        #if DEBUG
        if let path = ProcessInfo.processInfo.environment["QB_BIN"] {
            let candidate = URL(fileURLWithPath: path)
            if isExecutableFile(candidate) { return candidate }
        }

        let roots = [Bundle.main.bundleURL, URL(fileURLWithPath: CommandLine.arguments[0])]
        for root in roots {
            var directory = root
            for _ in 0..<7 {
                directory.deleteLastPathComponent()
                for config in ["release", "debug"] {
                    let candidate = directory.appendingPathComponent("engine/target/\(config)/qb")
                    if isExecutableFile(candidate) { return candidate }
                }
            }
        }
        return [
            home.appendingPathComponent(".cargo/bin/qb"),
            home.appendingPathComponent(".local/bin/qb"),
            URL(fileURLWithPath: "/opt/homebrew/bin/qb"),
            URL(fileURLWithPath: "/usr/local/bin/qb")
        ].first(where: isExecutableFile)
        #else
        return nil
        #endif
    }

    nonisolated static func syncStableQbSymlink() -> String {
        guard let target = resolveQbBinary() else { return mcpQbCommandPath() }
        let fm = FileManager.default
        let link = stableSymlinkURL
        if (try? fm.destinationOfSymbolicLink(atPath: link.path)) == target.path { return link.path }
        let directory = link.deletingLastPathComponent()
        let temporary = directory.appendingPathComponent(".qb.tmp-\(UUID().uuidString)")
        do {
            try fm.createDirectory(at: directory, withIntermediateDirectories: true)
            try fm.createSymbolicLink(atPath: temporary.path, withDestinationPath: target.path)
            defer { try? fm.removeItem(at: temporary) }
            return rename(temporary.path, link.path) == 0 ? link.path : target.path
        } catch {
            return target.path
        }
    }

    nonisolated static func mcpQbCommandPath() -> String {
        let link = stableSymlinkURL
        if isExecutableFile(link) { return link.path }
        return resolveQbBinary()?.path ?? "qb"
    }

    func startIfNeeded(workspace: URL, explicitURL: URL?) async -> Result<EngineConnection, EngineStartError> {
        if let explicitURL { return .success(EngineConnection(baseURL: explicitURL, mode: .external)) }
        guard !isStopping, !isStarting else {
            return .failure(EngineStartError(message: "引擎启动已取消"))
        }
        if let managedConnection, managedProcess?.isRunning == true { return .success(managedConnection) }

        isStarting = true
        defer { isStarting = false }
        let reusableURL = await Self.findRunningEngine(workspace: workspace)
        guard !isStopping, !Task.isCancelled else {
            return .failure(EngineStartError(message: "引擎启动已取消"))
        }
        if let reusableURL { return .success(EngineConnection(baseURL: reusableURL, mode: .reused)) }
        guard let binary = Self.resolveQbBinary() else {
            return .failure(EngineStartError(message: "未找到内置引擎"))
        }
        return await launch(binary: binary, workspace: workspace)
    }

    func stopManagedEngine() {
        isStopping = true
        finishStartup(.failure(EngineStartError(message: "引擎启动已取消")))
        stopChild()
    }

    private func launch(binary: URL, workspace: URL) async -> Result<EngineConnection, EngineStartError> {
        let log: FileHandle
        do {
            log = try Self.openStartupLog()
        } catch {
            return .failure(EngineStartError(message: "无法写入引擎日志：\(error.localizedDescription)"))
        }
        return await withCheckedContinuation { continuation in
            defer { try? log.close() }
            startup = continuation
            let process = Process()
            let input = Pipe()
            let output = Pipe()
            process.executableURL = binary
            process.arguments = ["serve", "--workspace", workspace.path, "--init-if-missing", "--exit-on-stdin-eof"]
            process.standardInput = input
            process.standardOutput = output
            process.standardError = log

            let identity = ObjectIdentifier(process)
            process.terminationHandler = { [weak self] exited in
                let status = exited.terminationStatus
                Task { @MainActor in
                    self?.didExit(identity, status: status)
                }
            }
            Self.readHandshake(from: output.fileHandleForReading) { [weak self] result in
                Task { @MainActor in
                    guard let self, let child = self.managedProcess, ObjectIdentifier(child) == identity else { return }
                    switch result {
                    case .success(let port):
                        guard child.isRunning else { return }
                        let connection = EngineConnection(baseURL: Self.loopbackURL(port), mode: .managed)
                        self.managedConnection = connection
                        self.finishStartup(.success(connection))
                    case .failure(let error):
                        self.finishStartup(.failure(error))
                        self.stopChildAsync()
                    }
                }
            }
            do {
                try process.run()
            } catch {
                output.fileHandleForReading.readabilityHandler = nil
                finishStartup(.failure(EngineStartError(message: "无法启动内置引擎：\(error.localizedDescription)")))
                return
            }
            managedProcess = process
            stdinPipe = input
            startupTimer = Task { [weak self] in
                do {
                    try await Task.sleep(for: .seconds(15))
                } catch {
                    return
                }
                guard let self else { return }
                self.finishStartup(.failure(EngineStartError(message: "引擎启动超时")))
                self.stopChildAsync()
            }
        }
    }

    private func finishStartup(_ result: Result<EngineConnection, EngineStartError>) {
        startupTimer?.cancel()
        startupTimer = nil
        startup?.resume(returning: result)
        startup = nil
    }

    private func didExit(_ identity: ObjectIdentifier, status: Int32) {
        guard let managedProcess, ObjectIdentifier(managedProcess) == identity else { return }
        let shouldNotify = startup == nil && !isStopping
        if startup != nil {
            let reason = Self.lastLogLine() ?? "引擎提前退出（退出码 \(status)）"
            finishStartup(.failure(EngineStartError(message: reason)))
        }
        try? stdinPipe?.fileHandleForWriting.close()
        stdinPipe = nil
        self.managedProcess = nil
        managedConnection = nil
        if shouldNotify { onManagedExit?(status) }
    }

    private func stopChild() {
        guard let process = managedProcess else { return }
        try? stdinPipe?.fileHandleForWriting.close()
        if process.isRunning { process.terminate() }
        Self.waitForChildExit(process)
        managedProcess = nil
        stdinPipe = nil
        managedConnection = nil
    }

    private func stopChildAsync() {
        let process = managedProcess
        let input = stdinPipe
        managedProcess = nil
        stdinPipe = nil
        managedConnection = nil
        try? input?.fileHandleForWriting.close()
        guard let process else { return }
        if process.isRunning { process.terminate() }
        DispatchQueue.global(qos: .utility).async {
            Self.waitForChildExit(process)
        }
    }

    private nonisolated static func waitForChildExit(_ process: Process) {
        let deadline = DispatchTime.now() + .seconds(5)
        while process.isRunning && DispatchTime.now() < deadline {
            Thread.sleep(forTimeInterval: 0.01)
        }
        if process.isRunning { kill(process.processIdentifier, SIGKILL) }
        process.waitUntilExit()
    }

    private nonisolated static func openStartupLog() throws -> FileHandle {
        let url = logURL
        let fm = FileManager.default
        try fm.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
        let fd = open(url.path, O_WRONLY | O_CREAT | O_APPEND | O_CLOEXEC, 0o600)
        guard fd >= 0 else { throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO) }
        let handle = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
        let separator = "\n=== \(ISO8601DateFormatter().string(from: Date())) QuantBench ===\n"
        try handle.write(contentsOf: Data(separator.utf8))
        return handle
    }

    private nonisolated static func lastLogLine() -> String? {
        guard let log = try? FileHandle(forReadingFrom: logURL) else { return nil }
        defer { try? log.close() }
        guard let size = try? log.seekToEnd(),
              (try? log.seek(toOffset: size - min(size, 8192))) != nil,
              let data = try? log.readToEnd() else { return nil }
        let line = String(decoding: data, as: UTF8.self).split(whereSeparator: \.isNewline)
            .reversed().lazy.map { $0.trimmingCharacters(in: .whitespaces) }.first { !$0.isEmpty }
        guard let line, !line.hasPrefix("===") else { return nil }
        return String(line.prefix(240))
    }

    private nonisolated static func readHandshake(
        from handle: FileHandle,
        completion: @escaping @Sendable (Result<UInt16, EngineStartError>) -> Void
    ) {
        struct Handshake: Decodable {
            let event: String
            let port: UInt16
        }

        let pending = OSAllocatedUnfairLock<Data?>(initialState: Data())
        handle.readabilityHandler = { handle in
            let chunk = handle.availableData
            guard !chunk.isEmpty else {
                handle.readabilityHandler = nil
                return
            }
            // Keep draining the pipe after the first line without buffering more output.
            let result = pending.withLock { buffer -> Result<UInt16, EngineStartError>? in
                guard var line = buffer else { return nil }
                let newline = chunk.firstIndex(of: 0x0a)
                let bytes = chunk.prefix(upTo: newline ?? chunk.endIndex)
                let invalid = EngineStartError(message: "引擎返回了无效的启动握手")
                guard line.count + bytes.count <= 4096 else {
                    buffer = nil
                    return .failure(invalid)
                }
                line.append(bytes)
                guard newline != nil else {
                    buffer = line
                    return nil
                }
                buffer = nil
                guard let handshake = try? JSONDecoder().decode(Handshake.self, from: line),
                      handshake.event == "listening", handshake.port > 0 else { return .failure(invalid) }
                return .success(handshake.port)
            }
            if let result { completion(result) }
        }
    }

    private nonisolated static func loopbackURL(_ port: UInt16) -> URL {
        URL(string: "http://127.0.0.1:\(port)")!
    }

    private struct DaemonRecord: Decodable { let port: UInt16 }
    private struct WorkspaceProbe: Decodable { let root_dir: String }

    private final class NoRedirect: NSObject, URLSessionTaskDelegate {
        func urlSession(_ session: URLSession, task: URLSessionTask,
                        willPerformHTTPRedirection response: HTTPURLResponse, newRequest request: URLRequest,
                        completionHandler: @escaping (URLRequest?) -> Void) {
            completionHandler(nil)
        }
    }

    private nonisolated static func findRunningEngine(workspace: URL) async -> URL? {
        let metadata = stateDirectory(in: workspace).appendingPathComponent("daemon.json")
        guard let data = try? Data(contentsOf: metadata),
              let record = try? JSONDecoder().decode(DaemonRecord.self, from: data),
              record.port > 0 else { return nil }

        let base = loopbackURL(record.port)
        let config = URLSessionConfiguration.ephemeral
        config.connectionProxyDictionary = [:]
        config.timeoutIntervalForRequest = 0.5
        config.timeoutIntervalForResource = 0.5
        let session = URLSession(configuration: config, delegate: NoRedirect(), delegateQueue: nil)
        defer { session.invalidateAndCancel() }
        let request = URLRequest(url: base.appendingPathComponent("api/v1/workspace"), timeoutInterval: 0.5)
        guard let (body, response) = try? await session.data(for: request),
              let http = response as? HTTPURLResponse, (200..<300).contains(http.statusCode),
              let info = try? JSONDecoder().decode(WorkspaceProbe.self, from: body),
              URL(fileURLWithPath: info.root_dir).resolvingSymlinksInPath().standardizedFileURL.path
                == workspace.resolvingSymlinksInPath().standardizedFileURL.path else { return nil }
        return base
    }

    private nonisolated static func stateDirectory(in workspace: URL) -> URL {
        let fallback = workspace.appendingPathComponent(".quant-bench", isDirectory: true)
        let config = workspace.appendingPathComponent("quant-bench.toml")
        guard let contents = try? String(contentsOf: config, encoding: .utf8) else { return fallback }
        let header = #/^\[\s*(?:storage|"storage"|'storage')\s*\]\s*(?:#.*)?$/#
        let setting = #/^(?:state_dir|"state_dir"|'state_dir')\s*=\s*("(?:[^"\\]|\\.)*"|'[^']*')\s*(?:#.*)?$/#
        var inStorage = false
        for raw in contents.split(whereSeparator: \.isNewline) {
            let line = raw.trimmingCharacters(in: .whitespaces)
            if line.hasPrefix("[") {
                inStorage = line.wholeMatch(of: header) != nil
                continue
            }
            guard inStorage, let match = line.wholeMatch(of: setting) else { continue }
            let literal = match.1
            let value = literal.hasPrefix("'")
                ? String(literal.dropFirst().dropLast())
                : try? JSONDecoder().decode(String.self, from: Data(literal.utf8))
            guard let value else { return fallback }
            if value.hasPrefix("/") { return URL(fileURLWithPath: value, isDirectory: true) }
            if value.isEmpty { return workspace }
            return workspace.appendingPathComponent(value, isDirectory: true)
        }
        return fallback
    }
}
