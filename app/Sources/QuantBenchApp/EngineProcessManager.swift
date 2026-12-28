import Darwin
import Foundation

enum EngineMode {
    case external, reused, managed
}

struct EngineConnection {
    let baseURL: URL
    let mode: EngineMode
}

struct EngineStartError: Error {
    let message: String
    let conflict: EngineConflict?

    init(message: String, conflict: EngineConflict? = nil) {
        self.message = message
        self.conflict = conflict
    }
}

struct DaemonRecord: Decodable, Equatable, Sendable {
    let port: UInt16
    let pid: pid_t
    let workspace: String
    let version: String?
}

struct EngineConflict: Equatable, Sendable {
    let workspace: URL
    let record: DaemonRecord

    var message: String {
        let version = record.version.flatMap { $0.isEmpty ? nil : $0 } ?? String(localized: "未知/旧版")
        return String(localized: "这个工作区已经有另一个版本的引擎在运行（pid \(String(record.pid))，版本 \(version)）")
    }
}

@MainActor
final class EngineProcessManager {
    private nonisolated static var home: URL { FileManager.default.homeDirectoryForCurrentUser }
    nonisolated static var support: URL {
        home.appendingPathComponent("Library/Application Support/quant-bench", isDirectory: true)
    }

    nonisolated static var stableSymlinkURL: URL { support.appendingPathComponent("bin/qb") }
    nonisolated static var logURL: URL { home.appendingPathComponent("Library/Logs/QuantBench/engine.log") }
    nonisolated static var workspacesRoot: URL { support.appendingPathComponent("workspaces", isDirectory: true) }
    nonisolated static var defaultWorkspaceURL: URL {
        workspacesRoot.appendingPathComponent("default", isDirectory: true)
    }

    private let binaryURL: URL?
    let engineLogURL: URL
    private let symlinkURL: URL
    let isTranslocated: Bool
    private var managedProcess: ManagedEngineChild?
    private var managedWorkspace: URL?
    private var managedConnection: EngineConnection?
    private var startup: CheckedContinuation<Result<EngineConnection, EngineStartError>, Never>?
    private var startupTimer: Task<Void, Never>?
    private var startupFailure: EngineStartError?
    private var isStarting = false
    private var isSwitching = false
    private var isStopping = false
    private var isShuttingDown = false
    var onManagedExit: ((Int32) -> Void)?

    init(binaryURL: URL? = nil, logURL: URL = EngineProcessManager.logURL,
         symlinkURL: URL = EngineProcessManager.stableSymlinkURL, bundleURL: URL = Bundle.main.bundleURL) {
        self.binaryURL = binaryURL
        self.engineLogURL = logURL
        self.symlinkURL = symlinkURL
        isTranslocated = Self.isTranslocated(bundleURL)
    }

    nonisolated static func isTranslocated(_ url: URL) -> Bool {
        canonical(url).path.contains("/AppTranslocation/")
    }

    private var resolvedBinary: URL? { binaryURL ?? Self.resolveQbBinary() }
    var resolvedQbBinary: URL? { resolvedBinary }
    var managedEnginePID: pid_t? { managedProcess?.pid }

    // Bind control to this child so a delayed Keychain read cannot target a new workspace.
    func alpacaSender() -> ((Data) async -> Bool)? {
        guard let child = managedProcess, managedConnection != nil else { return nil }
        return { [weak child] frame in await child?.send(frame) ?? false }
    }

    enum WorkspaceTrustAction: Sendable {
        case trust(expectedSha256: String?)
        case untrust
    }

    func runWorkspaceTrust(_ action: WorkspaceTrustAction, workspacePath: String) async -> (exitCode: Int32, stderr: String) {
        guard let binary = resolvedQbBinary else { return (1, Self.missingBinary.message) }
        let arguments: [String]
        switch action {
        case .trust(let sha256):
            arguments = ["workspace", "trust", "--workspace", workspacePath, "--yes", "--expect-sha256", sha256 ?? "none"]
        case .untrust:
            arguments = ["workspace", "untrust", "--workspace", workspacePath]
        }
        return await Task.detached(priority: .userInitiated) {
            let process = Process()
            let errors = Pipe()
            process.executableURL = binary
            process.arguments = arguments
            process.standardInput = FileHandle.nullDevice
            process.standardOutput = FileHandle.nullDevice
            process.standardError = errors
            do {
                try process.run()
                let stderr = errors.fileHandleForReading.readDataToEndOfFile()
                process.waitUntilExit()
                return (process.terminationStatus, String(decoding: stderr, as: UTF8.self))
            } catch {
                return (1, error.localizedDescription)
            }
        }.value
    }

    func syncStableQbSymlink() {
        guard !isTranslocated, let target = resolvedBinary else { return }
        _ = Self.syncStableQbSymlink(target: target, link: symlinkURL)
    }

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
        guard !isTranslocated(Bundle.main.bundleURL) else { return mcpQbCommandPath() }
        guard let target = resolveQbBinary() else { return mcpQbCommandPath() }
        return syncStableQbSymlink(target: target, link: stableSymlinkURL)
    }

    private nonisolated static func syncStableQbSymlink(target: URL, link: URL) -> String {
        guard !isTranslocated(target) else { return target.path }
        let fm = FileManager.default
        // Read the link itself so even a dangling translocation from a previous launch is replaced.
        let destination = try? fm.destinationOfSymbolicLink(atPath: link.path)
        if destination == target.path { return link.path }
        if destination == nil, fm.fileExists(atPath: link.path) { return target.path }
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

    func startIfNeeded(workspace: URL, explicitURL: URL?, allowReuse: Bool = true,
                       initIfMissing: Bool = true) async -> Result<EngineConnection, EngineStartError> {
        if let explicitURL { return .success(EngineConnection(baseURL: explicitURL, mode: .external)) }
        guard !isShuttingDown, !isStopping, !isStarting, !isSwitching else { return .failure(Self.cancelled) }
        let workspace = Self.canonical(workspace)
        if let managedConnection, managedProcess?.isRunning == true {
            guard managedWorkspace == workspace else {
                return .failure(EngineStartError(message: String(localized: "已有托管工作区，请使用切换工作区")))
            }
            return .success(managedConnection)
        }

        isStarting = true
        defer { isStarting = false }
        // A disconnected child may still be releasing its group and workspace lock.
        await stopManagedEngineAsync()
        guard !isShuttingDown, !isStopping, !Task.isCancelled else { return .failure(Self.cancelled) }
        if let running = await Self.findRunningEngine(workspace: workspace, binary: resolvedBinary) {
            guard !isShuttingDown, !isStopping, !Task.isCancelled else { return .failure(Self.cancelled) }
            if !allowReuse, case .success = running { return .failure(Self.inUse) }
            return running
        }
        guard !isShuttingDown, !isStopping, !Task.isCancelled else { return .failure(Self.cancelled) }
        if let error = preflightSwitch(to: workspace, initIfMissing: initIfMissing) { return .failure(error) }
        guard let binary = resolvedBinary else { return .failure(Self.missingBinary) }
        return await launch(binary: binary, workspace: workspace, initIfMissing: initIfMissing)
    }

    func preflightSwitch(to workspace: URL, initIfMissing: Bool = false) -> EngineStartError? {
        let workspace = Self.canonical(workspace)
        let config = workspace.appendingPathComponent("quant-bench.toml")
        guard RecentWorkspacesStore.isValidWorkspace(at: workspace) else {
            if initIfMissing, !FileManager.default.fileExists(atPath: config.path) { return nil }
            return EngineStartError(message: String(localized: "工作区目录或 quant-bench.toml 不存在"))
        }
        if managedWorkspace == workspace, managedProcess?.isRunning == true, managedConnection != nil {
            return nil
        }
        let lock: URL
        do {
            lock = try Self.stateDirectory(in: workspace).appendingPathComponent("state.lock")
        } catch {
            return EngineStartError(message: String(localized: "无法读取工作区配置：\(config.path)"))
        }
        let fd = open(lock.path, O_RDONLY | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK)
        guard fd >= 0 else {
            if errno == ENOENT { return nil }
            return EngineStartError(message: String(localized: "无法读取工作区锁：\(lock.path)"))
        }
        defer { close(fd) }
        var info = stat()
        guard fstat(fd, &info) == 0, (info.st_mode & S_IFMT) == S_IFREG else {
            return EngineStartError(message: String(localized: "工作区锁必须是普通文件：\(lock.path)"))
        }
        guard flock(fd, LOCK_EX | LOCK_NB) == 0 else {
            if errno == EWOULDBLOCK || errno == EAGAIN { return Self.inUse }
            return EngineStartError(message: String(localized: "无法检查工作区锁：\(lock.path)"))
        }
        flock(fd, LOCK_UN)
        return nil
    }

    func switchWorkspace(to workspace: URL, initIfMissing: Bool = false,
                         willStop: @MainActor () async -> Void = {}) async -> Result<EngineConnection, EngineStartError> {
        guard !isShuttingDown, !isStopping, !isSwitching, !Task.isCancelled else {
            return .failure(Self.cancelled)
        }
        let workspace = Self.canonical(workspace)
        if managedWorkspace == workspace, managedProcess?.isRunning == true, let managedConnection {
            return .success(managedConnection)
        }
        guard !isStarting else {
            return .failure(EngineStartError(message: String(localized: "引擎正在启动，请稍后重试")))
        }
        guard let binary = resolvedBinary else { return .failure(Self.missingBinary) }
        isSwitching = true
        defer { isSwitching = false }
        // Resolve conflicts before tearing down the current workspace or taking its UI offline.
        let running = await Self.findRunningEngine(workspace: workspace, binary: binary)
        if case .failure(let error) = running { return .failure(error) }
        if running == nil, let error = preflightSwitch(to: workspace, initIfMissing: initIfMissing) {
            return .failure(error)
        }
        guard !isShuttingDown, !Task.isCancelled else { return .failure(Self.cancelled) }
        await willStop()
        await stopManagedEngineAsync()
        guard !isShuttingDown, !Task.isCancelled else { return .failure(Self.cancelled) }
        if let running { return running }
        // The engine acquires the lock atomically. It can lose a race after preflight.
        return await launch(binary: binary, workspace: workspace, initIfMissing: initIfMissing)
    }

    func stopManagedEngineAsync() async {
        guard let child = managedProcess else { return }
        isStopping = true
        finishStartup(.failure(Self.cancelled))
        child.stop()
        await child.waitForExit()
        if managedProcess === child {
            clearManagedProcess()
            isStopping = isShuttingDown
        }
    }

    func stopManagedEngine() {
        isShuttingDown = true
        isStopping = true
        finishStartup(.failure(Self.cancelled))
        if let child = managedProcess {
            child.stop()
            child.waitForExitSynchronously()
        }
        clearManagedProcess()
    }

    private static let cancelled = EngineStartError(message: String(localized: "引擎启动已取消"))
    private static let inUse = EngineStartError(message: String(localized: "该工作区已被其他 Orrery 引擎打开"))
    private static let missingBinary = EngineStartError(message: String(localized: "未找到内置引擎"))

    nonisolated static func canonical(_ workspace: URL) -> URL {
        workspace.resolvingSymlinksInPath().standardizedFileURL
    }

    private func launch(binary: URL, workspace: URL, initIfMissing: Bool)
        async -> Result<EngineConnection, EngineStartError> {
        let log: FileHandle
        do {
            log = try Self.openStartupLog(at: engineLogURL)
        } catch {
            return .failure(EngineStartError(message: String(localized: "无法写入引擎日志：\(error.localizedDescription)")))
        }
        return await withCheckedContinuation { continuation in
            defer { try? log.close() }
            startup = continuation
            let id = UUID()
            do {
                var arguments = ["serve", "--workspace", workspace.path, "--exit-on-stdin-eof", "--alpaca-stdin"]
                if initIfMissing { arguments.append("--init-if-missing") }
                managedProcess = try ManagedEngineChild(
                    id: id, binary: binary, arguments: arguments, logFD: log.fileDescriptor,
                    onHandshake: { [weak self] result in
                        Task { @MainActor in self?.receivedHandshake(result, from: id) }
                    },
                    onExit: { [weak self] status in
                        Task { @MainActor in self?.didExit(id, status: status) }
                    }
                )
                managedWorkspace = workspace
            } catch {
                finishStartup(.failure(EngineStartError(message: String(localized: "无法启动内置引擎：\(error.localizedDescription)"))))
                return
            }
            startupTimer = Task { [weak self] in
                do { try await Task.sleep(for: .seconds(15)) } catch { return }
                self?.failStartup(String(localized: "引擎启动超时"), from: id)
            }
        }
    }

    private func receivedHandshake(_ result: Result<UInt16, EngineStartError>, from id: UUID) {
        guard let child = managedProcess, child.id == id, startup != nil,
              startupFailure == nil, !isStopping else { return }
        switch result {
        case .success(let port):
            guard child.isRunning else { return }
            let connection = EngineConnection(baseURL: Self.loopbackURL(port), mode: .managed)
            managedConnection = connection
            finishStartup(.success(connection))
        case .failure(let error):
            failStartup(error.message, from: id)
        }
    }

    private func failStartup(_ message: String, from id: UUID) {
        guard let child = managedProcess, child.id == id, startup != nil, startupFailure == nil else { return }
        startupFailure = EngineStartError(message: message)
        child.stop()
    }

    private func finishStartup(_ result: Result<EngineConnection, EngineStartError>) {
        startupTimer?.cancel()
        startupTimer = nil
        startup?.resume(returning: result)
        startup = nil
        startupFailure = nil
    }

    private func didExit(_ id: UUID, status: Int32) {
        guard managedProcess?.id == id, !isStopping else { return }
        let shouldNotify = startup == nil
        if startup != nil {
            let line = Self.lastLogLine(at: engineLogURL)
            let message = startupFailure?.message ?? String(localized: "引擎提前退出（退出码 \(Int(status))）")
            let reason: String
            if let line, line.contains("is in use by another "), line.contains("process; stop `qb serve` first") {
                reason = "\(Self.inUse.message)：\(line)"
            } else {
                reason = line.map { "\(message)：\($0)" } ?? message
            }
            finishStartup(.failure(EngineStartError(message: reason)))
        }
        clearManagedProcess()
        if shouldNotify { onManagedExit?(status) }
    }

    private func clearManagedProcess() {
        managedProcess = nil
        managedWorkspace = nil
        managedConnection = nil
    }

    private nonisolated static func openStartupLog(at url: URL) throws -> FileHandle {
        let fm = FileManager.default
        try fm.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
        let fd = open(url.path, O_WRONLY | O_CREAT | O_APPEND | O_CLOEXEC, 0o600)
        guard fd >= 0 else { throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO) }
        let handle = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
        let separator = "\n=== \(ISO8601DateFormatter().string(from: Date())) QuantBench ===\n"
        try handle.write(contentsOf: Data(separator.utf8))
        return handle
    }

    private nonisolated static func lastLogLine(at url: URL) -> String? {
        guard let log = try? FileHandle(forReadingFrom: url) else { return nil }
        defer { try? log.close() }
        guard let size = try? log.seekToEnd(),
              (try? log.seek(toOffset: size - min(size, 8192))) != nil,
              let data = try? log.readToEnd() else { return nil }
        let line = String(decoding: data, as: UTF8.self).split(whereSeparator: \.isNewline)
            .reversed().lazy.map { $0.trimmingCharacters(in: .whitespaces) }.first { !$0.isEmpty }
        guard let line, !line.hasPrefix("===") else { return nil }
        return String(line.prefix(240))
    }

    private nonisolated static func loopbackURL(_ port: UInt16) -> URL {
        URL(string: "http://127.0.0.1:\(port)")!
    }

    private struct WorkspaceProbe: Decodable { let root_dir: String }

    private final class NoRedirect: NSObject, URLSessionTaskDelegate {
        func urlSession(_ session: URLSession, task: URLSessionTask,
                        willPerformHTTPRedirection response: HTTPURLResponse, newRequest request: URLRequest,
                        completionHandler: @escaping (URLRequest?) -> Void) {
            completionHandler(nil)
        }
    }

    private nonisolated static func daemon(in workspace: URL) -> DaemonRecord? {
        guard let directory = try? stateDirectory(in: workspace),
              let data = try? Data(contentsOf: directory.appendingPathComponent("daemon.json")),
              let record = try? JSONDecoder().decode(DaemonRecord.self, from: data),
              record.port > 0, record.pid > 1, record.workspace.hasPrefix("/"),
              canonical(URL(fileURLWithPath: record.workspace)).path == canonical(workspace).path else { return nil }
        return record
    }

    private nonisolated static func binaryVersion(_ binary: URL) async -> String? {
        await Task.detached(priority: .userInitiated) {
            let process = Process()
            let output = Pipe()
            process.executableURL = binary
            process.arguments = ["--version"]
            process.standardInput = FileHandle.nullDevice
            process.standardOutput = output
            process.standardError = FileHandle.nullDevice
            do { try process.run() } catch { return nil }
            let data = output.fileHandleForReading.readDataToEndOfFile()
            process.waitUntilExit()
            guard process.terminationStatus == 0, var version = String(data: data, encoding: .utf8) else { return nil }
            if version.last?.isNewline == true { version.removeLast() }
            return version.isEmpty ? nil : version
        }.value
    }

    nonisolated static func findRunningEngine(
        workspace: URL, binary: URL?, probe: (URL) async -> URL? = probeWorkspace
    ) async -> Result<EngineConnection, EngineStartError>? {
        guard let record = daemon(in: workspace) else { return nil }
        let base = loopbackURL(record.port)
        guard let root = await probe(base), canonical(root).path == canonical(workspace).path else { return nil }
        guard let binary, let version = await binaryVersion(binary) else {
            return .failure(EngineStartError(message: String(localized: "无法核实内置引擎版本，未连接到已有引擎")))
        }
        guard daemon(in: workspace) == record else {
            return .failure(EngineStartError(message: String(localized: "工作区引擎已变化，请重新打开工作区")))
        }
        guard record.version == version else {
            let conflict = EngineConflict(workspace: canonical(workspace), record: record)
            return .failure(EngineStartError(message: conflict.message, conflict: conflict))
        }
        return .success(EngineConnection(baseURL: base, mode: .reused))
    }

    private nonisolated static func probeWorkspace(_ base: URL) async -> URL? {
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
              info.root_dir.hasPrefix("/") else { return nil }
        return URL(fileURLWithPath: info.root_dir)
    }

    // Only called by the explicit banner action. A workspace file alone never authorizes a signal.
    nonisolated static func stopConflictingEngine(
        _ conflict: EngineConflict, probe: (URL) async -> URL? = probeWorkspace,
        inspect: (pid_t) -> EngineProcessIdentity? = EngineProcessIdentity.read,
        signal: (pid_t, Int32) -> Int32 = Darwin.kill
    ) async -> Bool {
        let record = conflict.record
        guard record.pid > 1, record.pid != getpid(),
              daemon(in: conflict.workspace) == record,
              let root = await probe(loopbackURL(record.port)), canonical(root).path == conflict.workspace.path,
              daemon(in: conflict.workspace) == record, !Task.isCancelled,
              let process = inspect(record.pid), process.serves(conflict.workspace) else { return false }
        return signal(record.pid, SIGTERM) == 0
    }

    private nonisolated static func stateDirectory(in workspace: URL) throws -> URL {
        let path = try WorkspaceTOML.read(at: workspace).stateDir ?? ".quant-bench"
        if path.hasPrefix("/") { return URL(fileURLWithPath: path, isDirectory: true) }
        if path.isEmpty { return workspace }
        return workspace.appendingPathComponent(path, isDirectory: true)
    }
}

/// Keep argv boundaries, including spaces in workspace paths. Never match a substring of ps output.
struct EngineProcessIdentity {
    let executable: String
    let arguments: [String]
    let directory: URL?

    func serves(_ workspace: URL) -> Bool {
        guard URL(fileURLWithPath: executable).lastPathComponent == "qb", arguments.count >= 3,
              URL(fileURLWithPath: arguments[0]).lastPathComponent == "qb", arguments[1] == "serve" else {
            return false
        }
        var path: String?
        var args = arguments.dropFirst(2).makeIterator()
        while let arg = args.next() {
            if arg == "--" { return false }
            if arg == "--workspace" {
                guard path == nil, let value = args.next(), !value.hasPrefix("-") else { return false }
                path = value
            } else if arg.hasPrefix("--workspace=") {
                guard path == nil else { return false }
                path = String(arg.dropFirst("--workspace=".count))
            }
        }
        guard let path, !path.isEmpty, path.hasPrefix("/") || directory != nil else { return false }
        let target = URL(fileURLWithPath: path, isDirectory: true, relativeTo: directory)
        return EngineProcessManager.canonical(target).path == EngineProcessManager.canonical(workspace).path
    }

    static func read(_ pid: pid_t) -> Self? {
        func startTime() -> timeval? {
            var info = proc_bsdinfo()
            let size = Int32(MemoryLayout<proc_bsdinfo>.size)
            guard proc_pidinfo(pid, PROC_PIDTBSDINFO, 0, &info, size) == size,
                  info.pbi_uid == geteuid() else { return nil }
            return timeval(tv_sec: Int(info.pbi_start_tvsec), tv_usec: Int32(info.pbi_start_tvusec))
        }
        guard let start = startTime() else { return nil }
        var path = [UInt8](repeating: 0, count: 4096)
        var mib = [CTL_KERN, KERN_PROCARGS2, pid]
        var size = Int(sysconf(_SC_ARG_MAX))
        guard size > 0 else { return nil }
        var bytes = [UInt8](repeating: 0, count: size)
        guard proc_pidpath(pid, &path, UInt32(path.count)) > 0,
              let executable = String(bytes: path.prefix { $0 != 0 }, encoding: .utf8),
              sysctl(&mib, 3, &bytes, &size, nil, 0) == 0,
              let arguments = decodeArguments(bytes.prefix(size)) else { return nil }
        var paths = proc_vnodepathinfo()
        let length = Int32(MemoryLayout<proc_vnodepathinfo>.size)
        var directory: URL?
        if proc_pidinfo(pid, PROC_PIDVNODEPATHINFO, 0, &paths, length) == length {
            var cwd = [UInt8](repeating: 0, count: Int(MAXPATHLEN))
            memcpy(&cwd, &paths.pvi_cdir.vip_path, cwd.count)
            if let value = String(bytes: cwd.prefix { $0 != 0 }, encoding: .utf8), value.hasPrefix("/") {
                directory = URL(fileURLWithPath: value, isDirectory: true)
            }
        }
        guard let end = startTime(), start.tv_sec == end.tv_sec, start.tv_usec == end.tv_usec else { return nil }
        return Self(executable: executable, arguments: arguments, directory: directory)
    }

    // Darwin KERN_PROCARGS2: native argc, executable path, NUL padding, argv, then environment.
    static func decodeArguments(_ bytes: ArraySlice<UInt8>) -> [String]? {
        let header = MemoryLayout<Int32>.size
        guard bytes.count > header else { return nil }
        let count = bytes.prefix(header).reversed().reduce(0) { ($0 << 8) | Int($1) }
        var rest = bytes.dropFirst(header).drop { $0 != 0 }.drop { $0 == 0 }
        guard count > 0, count <= rest.count else { return nil }
        var arguments: [String] = []
        for _ in 0..<count {
            guard let end = rest.firstIndex(of: 0),
                  let arg = String(bytes: rest[..<end], encoding: .utf8) else { return nil }
            arguments.append(arg)
            rest = rest[(end + 1)...]
        }
        return arguments
    }
}

private final class ManagedEngineChild: @unchecked Sendable {
    let id: UUID
    let pid: pid_t
    private let queue = DispatchQueue(label: "QuantBench.EngineChild", qos: .utility)
    private let stopped = DispatchGroup()
    private let inputFD: Int32
    private let outputFD: Int32
    private let onHandshake: @Sendable (Result<UInt16, EngineStartError>) -> Void
    private let onExit: @Sendable (Int32) -> Void
    private var outputSource: DispatchSourceRead?
    private var exitSource: DispatchSourceProcess?
    private var stopTimer: DispatchSourceTimer?
    private var stopDeadline: DispatchTime?
    private var sentKill = false
    private var handshake: Data? = Data()
    private var finished = false

    init(id: UUID, binary: URL, arguments: [String], logFD: Int32,
         onHandshake: @escaping @Sendable (Result<UInt16, EngineStartError>) -> Void,
         onExit: @escaping @Sendable (Int32) -> Void) throws {
        self.id = id
        self.onHandshake = onHandshake
        self.onExit = onExit
        let input = try Self.makePipe()
        let output: (read: Int32, write: Int32)
        do {
            output = try Self.makePipe()
        } catch {
            close(input.read)
            close(input.write)
            throw error
        }
        defer {
            close(input.read)
            close(output.write)
        }
        do {
            try Self.check(fcntl(output.read, F_SETFL, O_NONBLOCK) == 0 ? 0 : errno)
            try Self.check(fcntl(input.write, F_SETNOSIGPIPE, 1) == 0 ? 0 : errno)
            try Self.check(fcntl(input.write, F_SETFL, O_NONBLOCK) == 0 ? 0 : errno)
            pid = try Self.spawn(binary: binary, arguments: arguments, input: input.read,
                                 output: output.write, log: logFD)
        } catch {
            close(input.write)
            close(output.read)
            throw error
        }
        inputFD = input.write
        outputFD = output.read
        stopped.enter()

        let reader = DispatchSource.makeReadSource(fileDescriptor: output.read, queue: queue)
        reader.setEventHandler { [weak self] in self?.drainOutput() }
        stopped.enter()
        reader.setCancelHandler { [stopped] in
            close(output.read)
            stopped.leave()
        }
        outputSource = reader
        let process = DispatchSource.makeProcessSource(identifier: pid, eventMask: .exit, queue: queue)
        process.setEventHandler { [weak self] in self?.beginStopping() }
        exitSource = process
        reader.activate()
        process.activate()
        // An immediate failure can exit before the process source registers with the kernel.
        queue.async { [self] in
            if leaderState().exited { beginStopping() }
        }
    }

    var isRunning: Bool {
        queue.sync { !finished && stopDeadline == nil && !leaderState().exited }
    }

    func stop() {
        queue.async { [self] in beginStopping() }
    }

    func waitForExit() async {
        await withCheckedContinuation { continuation in
            stopped.notify(queue: .global(qos: .utility)) { continuation.resume() }
        }
    }

    func waitForExitSynchronously() {
        stopped.wait()
    }

    private func beginStopping() {
        guard !finished, stopDeadline == nil else { return }
        stopDeadline = .now() + .seconds(5)
        endControls()
        close(inputFD)
        signalGroup(SIGTERM)
        let timer = DispatchSource.makeTimerSource(queue: queue)
        timer.schedule(deadline: .now(), repeating: .milliseconds(25), leeway: .milliseconds(5))
        timer.setEventHandler { [weak self] in self?.checkStopped() }
        stopTimer = timer
        timer.activate()
    }

    private func signalGroup(_ signal: Int32) {
        // posix_spawn created this group. Keep its leader waitable until the last signal.
        if pid > 0, !finished, leaderState().owned { _ = kill(-pid, signal) }
    }

    private func leaderState() -> (owned: Bool, exited: Bool) {
        var info = siginfo_t()
        while waitid(P_PID, id_t(pid), &info, WEXITED | WNOHANG | WNOWAIT) == -1 {
            if errno != EINTR { return (false, errno == ECHILD) }
        }
        return (true, info.si_pid == pid)
    }

    private func checkStopped() {
        guard let stopDeadline, !finished else { return }
        if !sentKill, DispatchTime.now() >= stopDeadline {
            signalGroup(SIGKILL)
            sentKill = true
        }
        let leader = leaderState()
        guard leader.exited else { return }
        let liveMembers = leader.owned ? Self.groupHasLiveMembers(pid) : false
        guard liveMembers == false || (sentKill && liveMembers == nil) else { return }

        var status: Int32 = 0
        var reaped: pid_t
        repeat { reaped = waitpid(pid, &status, 0) } while reaped == -1 && errno == EINTR
        finished = true
        stopTimer?.cancel()
        exitSource?.cancel()
        outputSource?.cancel()
        let signal = status & 0x7f
        let exitStatus = reaped == pid ? (signal == 0 ? (status >> 8) & 0xff : signal) : -1
        stopped.leave()
        stopped.notify(queue: queue) { [onExit] in onExit(exitStatus) }
    }

    private static func groupHasLiveMembers(_ group: pid_t) -> Bool? {
        var mib = [CTL_KERN, KERN_PROC, KERN_PROC_PGRP, group]
        var size = 0
        guard sysctl(&mib, u_int(mib.count), nil, &size, nil, 0) == 0 else { return nil }
        guard size != 0 else { return false }
        let stride = MemoryLayout<kinfo_proc>.stride
        var members = [kinfo_proc](repeating: kinfo_proc(), count: size / stride + 8)
        size = members.count * stride
        let result = members.withUnsafeMutableBytes { buffer in
            sysctl(&mib, u_int(mib.count), buffer.baseAddress, &size, nil, 0)
        }
        guard result == 0 else { return nil }
        return members.prefix(size / stride).contains { Int32($0.kp_proc.p_stat) != SZOMB }
    }

    private func drainOutput() {
        var chunk = [UInt8](repeating: 0, count: 4096)
        // Bound each drain so noisy descendants cannot starve the stop timer.
        for _ in 0..<4 {
            let count = read(outputFD, &chunk, chunk.count)
            if count == 0 {
                outputSource?.cancel()
                return
            }
            if count < 0 {
                if errno == EINTR { continue }
                if errno != EAGAIN && errno != EWOULDBLOCK { outputSource?.cancel() }
                return
            }
            if handshake != nil {
                if let result = parseHandshake(chunk.prefix(count)) { onHandshake(result) }
            } else {
                consumeReplies(chunk.prefix(count))
            }
        }
    }

    // The protocol has no request IDs. Serialize writes and retire a timed-out
    // channel permanently so a late reply cannot acknowledge a different command.
    private var controls: [(Data, CheckedContinuation<Bool, Never>)] = []
    private var reply = Data()
    private var deadline: DispatchWorkItem?
    private var retired = false

    func send(_ frame: Data) async -> Bool {
        guard frame.count <= 4096, frame.last == 10 else { return false }
        return await withCheckedContinuation { continuation in
            queue.async { [self] in
                guard !retired, handshake == nil else { continuation.resume(returning: false); return }
                controls.append((frame, continuation))
                if controls.count == 1 { writeNext() }
            }
        }
    }

    private func writeNext() {
        guard let (frame, _) = controls.first else { return }
        let written = frame.withUnsafeBytes { Darwin.write(inputFD, $0.baseAddress, $0.count) }
        guard written == frame.count else { endControls(); return }
        let timeout = DispatchWorkItem { [weak self] in self?.endControls() }
        deadline = timeout
        queue.asyncAfter(deadline: .now() + 5, execute: timeout)
    }

    private func consumeReplies(_ bytes: ArraySlice<UInt8>) {
        struct Ack: Decodable { let event: String; let ok: Bool }
        for byte in bytes where !controls.isEmpty {
            if byte != 10 {
                guard reply.count < 4096 else { endControls(); return }
                reply.append(byte)
                continue
            }
            defer { reply.removeAll(keepingCapacity: true) }
            guard let ack = try? JSONDecoder().decode(Ack.self, from: reply),
                  ack.event == "alpaca_control" else { continue }
            deadline?.cancel()
            controls.removeFirst().1.resume(returning: ack.ok)
            writeNext()
        }
    }

    private func endControls() {
        retired = true
        deadline?.cancel()
        for (_, continuation) in controls { continuation.resume(returning: false) }
        controls.removeAll()
    }

    private func parseHandshake(_ chunk: ArraySlice<UInt8>) -> Result<UInt16, EngineStartError>? {
        struct Handshake: Decodable {
            let event: String
            let port: UInt16
        }
        guard var line = handshake else { return nil }
        let newline = chunk.firstIndex(of: 0x0a)
        let bytes = chunk.prefix(upTo: newline ?? chunk.endIndex)
        let invalid = EngineStartError(message: String(localized: "引擎返回了无效的启动握手"))
        guard line.count + bytes.count <= 4096 else {
            handshake = nil
            return .failure(invalid)
        }
        line.append(contentsOf: bytes)
        guard newline != nil else {
            handshake = line
            return nil
        }
        handshake = nil
        guard let payload = try? JSONDecoder().decode(Handshake.self, from: line),
              payload.event == "listening", payload.port > 0 else { return .failure(invalid) }
        return .success(payload.port)
    }

    private static func check(_ result: Int32) throws {
        if result != 0 { throw POSIXError(POSIXErrorCode(rawValue: result) ?? .EIO) }
    }

    private static func moveAboveStdio(_ fd: Int32) throws -> Int32 {
        if fd > STDERR_FILENO {
            try check(fcntl(fd, F_SETFD, FD_CLOEXEC) == 0 ? 0 : errno)
            return fd
        }
        let moved = fcntl(fd, F_DUPFD_CLOEXEC, STDERR_FILENO + 1)
        try check(moved < 0 ? errno : 0)
        close(fd)
        return moved
    }

    private static func makePipe() throws -> (read: Int32, write: Int32) {
        var fds = [Int32](repeating: -1, count: 2)
        try check(pipe(&fds) == 0 ? 0 : errno)
        do {
            fds[0] = try moveAboveStdio(fds[0])
            fds[1] = try moveAboveStdio(fds[1])
            return (fds[0], fds[1])
        } catch {
            close(fds[0])
            close(fds[1])
            throw error
        }
    }

    private static func spawn(binary: URL, arguments: [String], input: Int32, output: Int32, log: Int32)
        throws -> pid_t {
        var attributes: posix_spawnattr_t?
        try check(posix_spawnattr_init(&attributes))
        defer { posix_spawnattr_destroy(&attributes) }
        var actions: posix_spawn_file_actions_t?
        try check(posix_spawn_file_actions_init(&actions))
        defer { posix_spawn_file_actions_destroy(&actions) }

        var defaults = sigset_t()
        sigemptyset(&defaults)
        sigaddset(&defaults, SIGTERM)
        sigaddset(&defaults, SIGINT)
        var mask = sigset_t()
        sigemptyset(&mask)
        let flags = POSIX_SPAWN_SETPGROUP | POSIX_SPAWN_CLOEXEC_DEFAULT | POSIX_SPAWN_SETSIGDEF | POSIX_SPAWN_SETSIGMASK
        try check(posix_spawnattr_setflags(&attributes, Int16(flags)))
        try check(posix_spawnattr_setpgroup(&attributes, 0))
        try check(posix_spawnattr_setsigdefault(&attributes, &defaults))
        try check(posix_spawnattr_setsigmask(&attributes, &mask))

        let logSource = log <= STDERR_FILENO ? fcntl(log, F_DUPFD_CLOEXEC, STDERR_FILENO + 1) : log
        try check(logSource < 0 ? errno : 0)
        defer { if logSource != log { close(logSource) } }
        try check(posix_spawn_file_actions_adddup2(&actions, input, STDIN_FILENO))
        try check(posix_spawn_file_actions_adddup2(&actions, output, STDOUT_FILENO))
        try check(posix_spawn_file_actions_adddup2(&actions, logSource, STDERR_FILENO))

        var argv = ([binary.path] + arguments).map { strdup($0) }
        defer { argv.forEach { free($0) } }
        guard argv.allSatisfy({ $0 != nil }) else { throw POSIXError(.ENOMEM) }
        argv.append(nil)
        var child: pid_t = 0
        try check(posix_spawn(&child, binary.path, &actions, &attributes, &argv, _NSGetEnviron().pointee))
        return child
    }
}
