import Foundation

/// Supported Coding Agents whose local MCP configuration `quant-bench` inspects and can configure in one click.
enum CodingAgentKind: String, CaseIterable, Identifiable {
    case claudeCode = "claude_code"
    case codex = "codex"
    case zcode = "zcode"
    case antigravity = "antigravity"
    case cursor = "cursor"

    var id: String { rawValue }

    var displayName: String {
        switch self {
        case .claudeCode: return "Claude Code"
        case .codex: return "Codex"
        case .zcode: return "ZCode"
        case .antigravity: return "Antigravity"
        case .cursor: return "Cursor"
        }
    }

    /// Primary user-level MCP configuration file written when installing.
    var primaryConfigURL: URL {
        let home = FileManager.default.homeDirectoryForCurrentUser
        switch self {
        case .claudeCode:
            return home.appendingPathComponent(".claude.json")
        case .codex:
            return home.appendingPathComponent(".codex/config.toml")
        case .zcode:
            return home.appendingPathComponent(".zcode/cli/config.json")
        case .antigravity:
            return home.appendingPathComponent(".gemini/config/mcp_config.json")
        case .cursor:
            return home.appendingPathComponent(".cursor/mcp.json")
        }
    }

    /// Additional config files checked during read-only detection.
    var alternateConfigURLs: [URL] {
        let home = FileManager.default.homeDirectoryForCurrentUser
        switch self {
        case .zcode:
            return [home.appendingPathComponent(".agents/mcp.json")]
        case .antigravity:
            return [home.appendingPathComponent(".gemini/antigravity/mcp_config.json")]
        default:
            return []
        }
    }

    /// Whether this Coding Agent appears to be installed on the user's Mac.
    var isAgentInstalled: Bool {
        let fm = FileManager.default
        let home = fm.homeDirectoryForCurrentUser
        let markers: [String]
        switch self {
        case .claudeCode:
            markers = [
                home.appendingPathComponent(".claude.json").path,
                home.appendingPathComponent(".claude").path,
                home.appendingPathComponent(".local/bin/claude").path,
                "/opt/homebrew/bin/claude",
                "/usr/local/bin/claude"
            ]
        case .codex:
            markers = [
                home.appendingPathComponent(".codex").path,
                "/opt/homebrew/bin/codex",
                "/usr/local/bin/codex"
            ]
        case .zcode:
            markers = [
                home.appendingPathComponent(".zcode").path,
                "/Applications/ZCode.app",
                home.appendingPathComponent("Applications/ZCode.app").path
            ]
        case .antigravity:
            markers = [
                home.appendingPathComponent(".gemini/antigravity").path,
                home.appendingPathComponent(".gemini/config").path,
                home.appendingPathComponent(".local/bin/agy").path,
                "/Applications/Antigravity.app"
            ]
        case .cursor:
            markers = [
                home.appendingPathComponent(".cursor").path,
                "/Applications/Cursor.app",
                "/usr/local/bin/cursor"
            ]
        }
        return markers.contains { fm.fileExists(atPath: $0) }
    }
}

struct AgentMCPStatus: Identifiable, Equatable {
    var id: CodingAgentKind { kind }
    let kind: CodingAgentKind
    let isAgentInstalled: Bool
    let isMCPConfigured: Bool
    let configPath: String
}

enum AgentMCPManager {
    static let serverKey = "quant-bench"

    /// Resolve an absolute path to the `qb` executable so GUI-spawned Coding Agents never hit PATH issues.
    static func resolveQbBinary() -> String {
        let fm = FileManager.default
        if let envBin = ProcessInfo.processInfo.environment["QB_BIN"], !envBin.isEmpty, fm.isExecutableFile(atPath: envBin) {
            return envBin
        }

        // Walk ancestors from the app bundle / executable to find `<repo>/engine/target/{release,debug}/qb`.
        let roots = [Bundle.main.bundleURL, URL(fileURLWithPath: CommandLine.arguments.first ?? "")]
        for start in roots {
            var dir = start
            for _ in 0..<7 {
                dir = dir.deletingLastPathComponent()
                let rel = dir.appendingPathComponent("engine/target/release/qb").path
                if fm.isExecutableFile(atPath: rel) { return rel }
                let dbg = dir.appendingPathComponent("engine/target/debug/qb").path
                if fm.isExecutableFile(atPath: dbg) { return dbg }
            }
        }

        let home = fm.homeDirectoryForCurrentUser
        let candidates = [
            home.appendingPathComponent(".cargo/bin/qb").path,
            home.appendingPathComponent(".local/bin/qb").path,
            "/opt/homebrew/bin/qb",
            "/usr/local/bin/qb"
        ]
        if let hit = candidates.first(where: { fm.isExecutableFile(atPath: $0) }) {
            return hit
        }
        return "qb"
    }

    /// Scan all supported Coding Agents on disk (installed ones sorted first).
    static func detectAll() -> [AgentMCPStatus] {
        CodingAgentKind.allCases
            .map { kind in
                AgentMCPStatus(
                    kind: kind,
                    isAgentInstalled: kind.isAgentInstalled,
                    isMCPConfigured: isConfigured(kind),
                    configPath: kind.primaryConfigURL.path
                )
            }
            .sorted { a, b in
                if a.isMCPConfigured != b.isMCPConfigured { return a.isMCPConfigured && !b.isMCPConfigured }
                if a.isAgentInstalled != b.isAgentInstalled { return a.isAgentInstalled && !b.isAgentInstalled }
                return false
            }
    }

    static func isConfigured(_ kind: CodingAgentKind) -> Bool {
        let urls = [kind.primaryConfigURL] + kind.alternateConfigURLs
        for url in urls {
            guard let raw = try? String(contentsOf: url, encoding: .utf8) else { continue }
            let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
            guard !trimmed.isEmpty else { continue }
            if kind == .codex {
                if tomlHasQuantBench(trimmed) { return true }
            } else if let data = trimmed.data(using: .utf8),
                      let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any] {
                if jsonHasQuantBench(obj, kind: kind, url: url) { return true }
            }
        }
        return false
    }

    /// Write `quant-bench` MCP configuration into the chosen Coding Agent's config file, preserving all other entries.
    static func install(_ kind: CodingAgentKind, engineURL: String) throws {
        let qbPath = resolveQbBinary()
        let args = ["mcp", "--engine-url", engineURL]
        let url = kind.primaryConfigURL
        let fm = FileManager.default
        try fm.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)

        if kind == .codex {
            let existing = (try? String(contentsOf: url, encoding: .utf8)) ?? ""
            let updated = upsertCodexToml(existing, command: qbPath, args: args)
            try updated.write(to: url, atomically: true, encoding: .utf8)
            return
        }

        var root: [String: Any] = [:]
        if fm.fileExists(atPath: url.path) {
            let raw = (try? String(contentsOf: url, encoding: .utf8))?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            if !raw.isEmpty {
                guard let data = raw.data(using: .utf8),
                      let parsed = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else {
                    throw NSError(
                        domain: "QuantBenchMCP",
                        code: 1,
                        userInfo: [NSLocalizedDescriptionKey: "无法解析 \(url.path)，为保护现有配置未自动修改，请使用右侧复制配置手动粘贴。"]
                    )
                }
                root = parsed
            }
        }

        switch kind {
        case .zcode:
            // ZCode strict schema (`~/.zcode/cli/config.json` -> `mcp.servers["quant-bench"]`).
            var mcp = (root["mcp"] as? [String: Any]) ?? [:]
            var servers = (mcp["servers"] as? [String: Any]) ?? [:]
            servers[serverKey] = [
                "type": "stdio",
                "command": qbPath,
                "args": args
            ]
            mcp["servers"] = servers
            root["mcp"] = mcp
        case .claudeCode:
            var servers = (root["mcpServers"] as? [String: Any]) ?? [:]
            servers[serverKey] = [
                "type": "stdio",
                "command": qbPath,
                "args": args
            ]
            root["mcpServers"] = servers
        case .antigravity, .cursor:
            var servers = (root["mcpServers"] as? [String: Any]) ?? [:]
            servers[serverKey] = [
                "command": qbPath,
                "args": args
            ]
            root["mcpServers"] = servers
        case .codex:
            break
        }

        let out = try JSONSerialization.data(withJSONObject: root, options: [.prettyPrinted, .sortedKeys, .withoutEscapingSlashes])
        var text = String(data: out, encoding: .utf8) ?? "{}"
        if !text.hasSuffix("\n") { text.append("\n") }
        try text.write(to: url, atomically: true, encoding: .utf8)
    }

    /// Snippet or CLI command for users who prefer manual paste.
    static func snippet(for kind: CodingAgentKind, engineURL: String) -> String {
        let qb = resolveQbBinary()
        switch kind {
        case .claudeCode:
            return "claude mcp add --scope user quant-bench -- \"\(qb)\" mcp --engine-url \(engineURL)"
        case .codex:
            return """
            [mcp_servers.quant-bench]
            command = "\(qb)"
            args = ["mcp", "--engine-url", "\(engineURL)"]
            """
        case .zcode:
            return """
            {
              "mcp": {
                "servers": {
                  "quant-bench": {
                    "type": "stdio",
                    "command": "\(qb)",
                    "args": ["mcp", "--engine-url", "\(engineURL)"]
                  }
                }
              }
            }
            """
        case .antigravity, .cursor:
            return """
            {
              "mcpServers": {
                "quant-bench": {
                  "command": "\(qb)",
                  "args": ["mcp", "--engine-url", "\(engineURL)"]
                }
              }
            }
            """
        }
    }

    // MARK: - Private helpers

    private static func jsonHasQuantBench(_ root: [String: Any], kind: CodingAgentKind, url: URL) -> Bool {
        let dict: [String: Any]?
        if kind == .zcode && url.lastPathComponent == "config.json" {
            dict = (root["mcp"] as? [String: Any])?["servers"] as? [String: Any]
        } else {
            dict = root["mcpServers"] as? [String: Any]
        }
        guard let servers = dict else { return false }
        if servers[serverKey] != nil || servers["quant_bench"] != nil {
            return true
        }
        for (_, val) in servers {
            guard let entry = val as? [String: Any],
                  let cmd = entry["command"] as? String else { continue }
            let bin = URL(fileURLWithPath: cmd).lastPathComponent
            let args = (entry["args"] as? [String]) ?? []
            if (bin == "qb" || cmd.contains("quant-bench")) && args.contains("mcp") {
                return true
            }
        }
        return false
    }

    private static func tomlHasQuantBench(_ toml: String) -> Bool {
        let patterns = [
            "[mcp_servers.quant-bench]",
            "[mcp_servers.\"quant-bench\"]",
            "[mcp_servers.'quant-bench']",
            "[mcp_servers.quant_bench]"
        ]
        return patterns.contains { toml.contains($0) }
    }

    private static func upsertCodexToml(_ existing: String, command: String, args: [String]) -> String {
        let argsLiteral = args.map { "\"\($0)\"" }.joined(separator: ", ")
        let block = """
        [mcp_servers.quant-bench]
        command = "\(command)"
        args = [\(argsLiteral)]
        """

        let headers = [
            "[mcp_servers.quant-bench]",
            "[mcp_servers.\"quant-bench\"]",
            "[mcp_servers.'quant-bench']",
            "[mcp_servers.quant_bench]"
        ]
        let lines = existing.components(separatedBy: .newlines)
        var startIdx: Int?
        for (i, line) in lines.enumerated() {
            let t = line.trimmingCharacters(in: .whitespaces)
            if headers.contains(t) {
                startIdx = i
                break
            }
        }
        if let start = startIdx {
            var end = lines.count
            for j in (start + 1)..<lines.count {
                let t = lines[j].trimmingCharacters(in: .whitespaces)
                if t.hasPrefix("[") && !t.hasPrefix("[[") {
                    end = j
                    break
                }
            }
            var out = Array(lines[..<start])
            out.append(contentsOf: block.components(separatedBy: .newlines))
            if end < lines.count {
                out.append("")
                out.append(contentsOf: lines[end...])
            }
            var joined = out.joined(separator: "\n").trimmingCharacters(in: .whitespacesAndNewlines)
            joined.append("\n")
            return joined
        } else {
            var base = existing.trimmingCharacters(in: .whitespacesAndNewlines)
            if !base.isEmpty { base.append("\n\n") }
            base.append(block)
            base.append("\n")
            return base
        }
    }
}
