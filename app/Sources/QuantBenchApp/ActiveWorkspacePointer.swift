import Darwin
import Foundation
import OSLog

struct ActiveWorkspacePointer {
    private struct Record: Encodable {
        let version = 1
        let workspace: String?
        let engine_url: String?
    }

    let url: URL

    init(environment: [String: String] = ProcessInfo.processInfo.environment) {
        if let path = environment["QB_ACTIVE_WORKSPACE_FILE"], !path.isEmpty {
            url = URL(fileURLWithPath: path)
        } else if let path = ProcessInfo.processInfo.environment["QB_ACTIVE_WORKSPACE_FILE"], !path.isEmpty {
            url = URL(fileURLWithPath: path)
        } else {
            url = EngineProcessManager.support.appendingPathComponent("active-workspace.json")
        }
    }

    func publish(workspace: URL, externalEngine: URL?) {
        do {
            try write(workspace: workspace, externalEngine: externalEngine)
        } catch {
            Logger(subsystem: "QuantBenchApp", category: "MCP")
                .error("Could not publish active workspace pointer: \(error.localizedDescription)")
        }
    }

    func write(workspace: URL, externalEngine: URL?) throws {
        let record = Record(workspace: externalEngine == nil ? EngineProcessManager.canonical(workspace).path : nil,
                            engine_url: externalEngine?.absoluteString)
        let directory = url.deletingLastPathComponent()
        let temporary = directory.appendingPathComponent(".active-workspace-\(UUID().uuidString).tmp")
        let fileManager = FileManager.default
        try fileManager.createDirectory(at: directory, withIntermediateDirectories: true)
        defer { try? fileManager.removeItem(at: temporary) }
        try JSONEncoder().encode(record).write(to: temporary, options: .withoutOverwriting)
        let file = try FileHandle(forWritingTo: temporary)
        defer { try? file.close() }
        guard fsync(file.fileDescriptor) == 0 else {
            throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO)
        }
        guard rename(temporary.path, url.path) == 0 else {
            throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO)
        }
    }
}
