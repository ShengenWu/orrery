import Foundation
import os

struct RecentWorkspace: Codable, Identifiable, Equatable {
    var id: String { path }
    let path: String
    let name: String
    let lastOpenedAt: Date
    let bookmarkData: Data?

    var url: URL {
        if let bookmarkData, RecentWorkspacesStore.isSandboxed() {
            var stale = false
            if let resolved = try? URL(resolvingBookmarkData: bookmarkData,
                                       options: [.withSecurityScope, .withoutUI, .withoutMounting],
                                       relativeTo: nil, bookmarkDataIsStale: &stale) {
                return resolved
            }
        }
        return URL(fileURLWithPath: path, isDirectory: true)
    }
}

struct RecentWorkspacesStore {
    private static let logger = Logger(subsystem: "QuantBench", category: "RecentWorkspaces")
    private static let limit = 10
    private let fileURL: URL

    init(fileURL: URL = EngineProcessManager.support.appendingPathComponent("recent-workspaces.json")) {
        self.fileURL = fileURL
    }

    static func isSandboxed(environment: [String: String] = ProcessInfo.processInfo.environment) -> Bool {
        environment["APP_SANDBOX_CONTAINER_ID"] != nil
    }

    static func isValidWorkspace(at url: URL) -> Bool {
        guard url.isFileURL else { return false }
        var isDirectory: ObjCBool = false
        guard FileManager.default.fileExists(atPath: url.path, isDirectory: &isDirectory),
              isDirectory.boolValue else { return false }
        let config = url.appendingPathComponent("quant-bench.toml").resolvingSymlinksInPath()
        return (try? config.resourceValues(forKeys: [.isRegularFileKey]).isRegularFile) == true
    }

    func load() -> [RecentWorkspace] {
        let decoder = JSONDecoder()
        decoder.dateDecodingStrategy = .iso8601
        do {
            let data = try Data(contentsOf: fileURL)
            return Self.sorted(try decoder.decode([RecentWorkspace].self, from: data))
        } catch {
            if (error as NSError).code != NSFileReadNoSuchFileError {
                Self.logger.warning("Unable to read recent workspaces: \(error.localizedDescription, privacy: .private)")
            }
            return []
        }
    }

    @discardableResult
    func recordOpened(_ url: URL, name: String? = nil, now: Date = Date(), replacing oldPath: String? = nil)
        -> [RecentWorkspace] {
        let path = url.standardizedFileURL.path
        var entries = load()
        let previous = entries.first { $0.path == path || $0.path == oldPath }
        let bookmark: Data? = Self.isSandboxed()
            ? (try? url.bookmarkData(options: .withSecurityScope, includingResourceValuesForKeys: nil, relativeTo: nil))
                ?? previous?.bookmarkData
            : nil
        let configName = (try? WorkspaceTOML.read(at: url))?.name
        let entry = RecentWorkspace(path: path, name: name ?? configName ?? url.lastPathComponent,
                                    lastOpenedAt: now, bookmarkData: bookmark)
        entries.removeAll { $0.path == path || $0.path == oldPath }
        entries.insert(entry, at: 0)
        return save(Self.sorted(entries))
    }

    @discardableResult
    func remove(path: String) -> [RecentWorkspace] {
        let normalized = URL(fileURLWithPath: path).standardizedFileURL.path
        let entries = load()
        let updated = entries.filter { $0.path != normalized }
        return updated == entries ? entries : save(updated)
    }

    func validateAll() -> [String: Bool] {
        var validity: [String: Bool] = [:]
        for entry in load() {
            let url = entry.url
            let scoped = Self.isSandboxed() && url.startAccessingSecurityScopedResource()
            defer { if scoped { url.stopAccessingSecurityScopedResource() } }
            validity[entry.path] = Self.isValidWorkspace(at: url)
        }
        return validity
    }

    private static func sorted(_ entries: [RecentWorkspace]) -> [RecentWorkspace] {
        var seen = Set<String>()
        return Array(entries.sorted { $0.lastOpenedAt > $1.lastOpenedAt }
            .filter { seen.insert($0.path).inserted }.prefix(limit))
    }

    private func save(_ entries: [RecentWorkspace]) -> [RecentWorkspace] {
        let encoder = JSONEncoder()
        encoder.dateEncodingStrategy = .iso8601
        do {
            try FileManager.default.createDirectory(at: fileURL.deletingLastPathComponent(),
                                                    withIntermediateDirectories: true)
            try encoder.encode(entries).write(to: fileURL, options: .atomic)
            return entries
        } catch {
            Self.logger.warning("Unable to save recent workspaces: \(error.localizedDescription, privacy: .private)")
            return load()
        }
    }
}

/// Reads the two scalar fields the app needs. The engine validates the workspace configuration.
struct WorkspaceTOML {
    private(set) var name: String?
    private(set) var stateDir: String?

    static func read(at workspace: URL) throws -> Self {
        let url = workspace.appendingPathComponent("quant-bench.toml")
        let text = try String(contentsOf: url, encoding: .utf8)
        var reader = Reader(input: Array(text.unicodeScalars))
        return try reader.read()
    }

    private enum Invalid: Error { case syntax }

    private struct Reader {
        let input: [Unicode.Scalar]
        var index = 0
        var result = WorkspaceTOML()
        var next: Unicode.Scalar? { index < input.count ? input[index] : nil }

        mutating func consume(_ value: Unicode.Scalar) -> Bool {
            guard next == value else { return false }
            index += 1
            return true
        }

        mutating func require(_ value: Unicode.Scalar) throws {
            guard consume(value) else { throw Invalid.syntax }
        }

        mutating func skipSpace(multiline: Bool = false) {
            while let next {
                switch next {
                case " ", "\t", "\r": index += 1
                case "\n" where multiline: index += 1
                case "#" where multiline:
                    while let next = self.next, next != "\n" { index += 1 }
                default: return
                }
            }
        }

        mutating func read() throws -> WorkspaceTOML {
            var table: [String] = []
            skipSpace(multiline: true)
            while next != nil {
                if consume("[") {
                    let isArray = consume("[")
                    table = try key()
                    try require("]")
                    if isArray {
                        try require("]")
                        table.append("")
                    }
                } else {
                    try assignment(in: table)
                }
                skipSpace()
                guard next == nil || next == "\n" || next == "#" else { throw Invalid.syntax }
                skipSpace(multiline: true)
            }
            return result
        }

        mutating func key() throws -> [String] {
            var path: [String] = []
            repeat {
                skipSpace()
                if next == "\"" || next == "'" {
                    path.append(try string(allowMultiline: false))
                } else {
                    let start = index
                    while let next, ("a"..."z").contains(next) || ("A"..."Z").contains(next)
                        || ("0"..."9").contains(next) || next == "_" || next == "-" {
                        index += 1
                    }
                    guard index > start else { throw Invalid.syntax }
                    path.append(String(String.UnicodeScalarView(input[start..<index])))
                }
                skipSpace()
            } while consume(".")
            return path
        }

        mutating func assignment(in table: [String]) throws {
            let path = table + (try key())
            try require("=")
            skipSpace()
            switch path {
            case ["workspace", "name"]:
                guard result.name == nil else { throw Invalid.syntax }
                result.name = try string()
            case ["storage", "state_dir"]:
                guard result.stateDir == nil else { throw Invalid.syntax }
                result.stateDir = try string()
            default:
                try value(in: path)
            }
        }

        mutating func value(in path: [String]) throws {
            guard path.count <= 128 else { throw Invalid.syntax }
            if next == "\"" || next == "'" {
                _ = try string()
            } else if consume("{") {
                skipSpace()
                if consume("}") { return }
                repeat {
                    try assignment(in: path)
                    skipSpace()
                } while consume(",")
                try require("}")
            } else if consume("[") {
                skipSpace(multiline: true)
                while !consume("]") {
                    try value(in: path + [""])
                    skipSpace(multiline: true)
                    if !consume(",") {
                        try require("]")
                        break
                    }
                    skipSpace(multiline: true)
                }
            } else {
                let start = index
                while let next, !"\r\n,}]#".unicodeScalars.contains(next) { index += 1 }
                guard index > start else { throw Invalid.syntax }
            }
        }

        mutating func string(allowMultiline: Bool = true) throws -> String {
            guard let quote = next, quote == "\"" || quote == "'" else { throw Invalid.syntax }
            index += 1
            let marker = [quote, quote, quote]
            let multiline = allowMultiline && input[(index - 1)...].starts(with: marker)
            if multiline {
                index += 2
                _ = consume("\r")
                _ = consume("\n")
            }
            var output = String.UnicodeScalarView()
            while let char = next {
                if char == quote {
                    if !multiline {
                        index += 1
                        return String(output)
                    }
                    if input[index...].starts(with: marker) {
                        index += 3
                        for _ in 0..<2 where consume(quote) { output.append(quote) }
                        return String(output)
                    }
                }
                index += 1
                if char == "\\" && quote == "\"" {
                    if multiline, let next, [" ", "\t", "\r", "\n"].contains(next) {
                        skipSpace()
                        try require("\n")
                        while let next = self.next, [" ", "\t", "\r", "\n"].contains(next) { index += 1 }
                    } else {
                        output.append(try escape())
                    }
                } else if char == "\r" && multiline && consume("\n") {
                    output.append("\n")
                } else {
                    guard multiline || (char != "\n" && char != "\r") else { throw Invalid.syntax }
                    output.append(char)
                }
            }
            throw Invalid.syntax
        }

        mutating func escape() throws -> Unicode.Scalar {
            guard let char = next else { throw Invalid.syntax }
            index += 1
            switch char {
            case "\"", "\\": return char
            case "b": return "\u{8}"
            case "t": return "\t"
            case "n": return "\n"
            case "f": return "\u{c}"
            case "r": return "\r"
            case "u", "U":
                let end = index + (char == "u" ? 4 : 8)
                guard end <= input.count,
                      let code = UInt32(String(String.UnicodeScalarView(input[index..<end])), radix: 16),
                      let scalar = Unicode.Scalar(code), scalar != "\0" else { throw Invalid.syntax }
                index = end
                return scalar
            default: throw Invalid.syntax
            }
        }
    }
}
