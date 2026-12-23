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
    static let applicationsFolderURL = URL(fileURLWithPath: "/Applications", isDirectory: true)
    static let moveToApplications = String(localized: "请在访达中找到下载的 Orrery.app（或打开 .dmg），把它拖进『应用程序』，再从那里重新打开")

    /// Resolve an absolute path to the `qb` executable so GUI-spawned Coding Agents never hit PATH issues.
    static func resolveQbBinary() -> String {
        EngineProcessManager.resolveQbBinary()?.path ?? "qb"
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

    static func isConfigured(_ kind: CodingAgentKind, configURLs: [URL]? = nil) -> Bool {
        let urls = configURLs ?? ([kind.primaryConfigURL] + kind.alternateConfigURLs)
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
    static func install(_ kind: CodingAgentKind, workspacePath: String?, engineURL: String,
                        configURL: URL? = nil) throws {
        guard !EngineProcessManager.isTranslocated(Bundle.main.bundleURL) else {
            throw NSError(domain: "QuantBenchMCP", code: 2, userInfo: [NSLocalizedDescriptionKey: moveToApplications])
        }
        let command = commandPath(workspacePath: workspacePath)
        let args = arguments(workspacePath: workspacePath, engineURL: engineURL)
        let url = configURL ?? kind.primaryConfigURL
        let fm = FileManager.default
        try fm.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)

        if kind == .codex {
            let existing = (try? String(contentsOf: url, encoding: .utf8)) ?? ""
            let updated = upsertCodexToml(existing, block: codexBlock(command: command, args: args))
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
                        userInfo: [NSLocalizedDescriptionKey: String(localized: "无法解析 \(url.path)，为保护现有配置未自动修改，请使用右侧复制配置手动粘贴。")]
                    )
                }
                root = parsed
            }
        }

        updateJSON(&root, kind: kind, command: command, args: args)
        let text = try formatJSON(root) + "\n"
        try text.write(to: url, atomically: true, encoding: .utf8)
    }

    /// Snippet or CLI command for users who prefer manual paste.
    static func snippet(for kind: CodingAgentKind, workspacePath: String?, engineURL: String) -> String {
        let command = commandPath(workspacePath: workspacePath)
        let args = arguments(workspacePath: workspacePath, engineURL: engineURL)
        switch kind {
        case .claudeCode:
            return "claude mcp add --scope user quant-bench -- \(launchCommand(workspacePath: workspacePath, engineURL: engineURL))"
        case .codex:
            return codexBlock(command: command, args: args)
        case .zcode, .antigravity, .cursor:
            var root: [String: Any] = [:]
            updateJSON(&root, kind: kind, command: command, args: args)
            return (try? formatJSON(root)) ?? ""
        }
    }

    static func launchCommand(workspacePath: String?, engineURL: String) -> String {
        let command = shellQuoted(commandPath(workspacePath: workspacePath))
        if workspacePath != nil { return "\(command) mcp --follow-app" }
        return "\(command) mcp --engine-url \(shellQuoted(engineURL))"
    }

    // A nil workspace path denotes an explicitly configured external engine.
    private static func commandPath(workspacePath: String?) -> String {
        EngineProcessManager.mcpQbCommandPath()
    }

    private static func arguments(workspacePath: String?, engineURL: String) -> [String] {
        if workspacePath != nil { return ["mcp", "--follow-app"] }
        return ["mcp", "--engine-url", engineURL]
    }

    private static func shellQuoted(_ value: String) -> String {
        if value.contains("!") { return "'" + value.replacingOccurrences(of: "'", with: "'\\''") + "'" }
        let escaped = value.replacingOccurrences(of: "\\", with: "\\\\")
            .replacingOccurrences(of: "\"", with: "\\\"")
            .replacingOccurrences(of: "$", with: "\\$")
            .replacingOccurrences(of: "\u{60}", with: "\\\u{60}")
        return "\"\(escaped)\""
    }

    private static func updateJSON(_ root: inout [String: Any], kind: CodingAgentKind, command: String, args: [String]) {
        var entry: [String: Any] = ["command": command, "args": args]
        switch kind {
        case .zcode:
            // ZCode strict schema (`~/.zcode/cli/config.json` -> `mcp.servers["quant-bench"]`).
            var mcp = (root["mcp"] as? [String: Any]) ?? [:]
            var servers = (mcp["servers"] as? [String: Any]) ?? [:]
            entry["type"] = "stdio"
            servers[serverKey] = entry
            mcp["servers"] = servers
            root["mcp"] = mcp
        case .claudeCode, .antigravity, .cursor:
            var servers = (root["mcpServers"] as? [String: Any]) ?? [:]
            if kind == .claudeCode { entry["type"] = "stdio" }
            servers[serverKey] = entry
            root["mcpServers"] = servers
        case .codex:
            break
        }

    }

    private static func formatJSON(_ root: [String: Any]) throws -> String {
        let data = try JSONSerialization.data(withJSONObject: root, options: [.prettyPrinted, .sortedKeys, .withoutEscapingSlashes])
        return String(decoding: data, as: UTF8.self)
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

    private static func tomlString(_ value: String) -> String {
        var result = "\""
        for scalar in value.unicodeScalars {
            switch scalar {
            case "\\": result += "\\\\"
            case "\"": result += "\\\""
            case "\u{0}"..."\u{1F}", "\u{7F}": result += String(format: "\\u%04X", scalar.value)
            default: result.unicodeScalars.append(scalar)
            }
        }
        return result + "\""
    }

    private static func codexBlock(command: String, args: [String]) -> String {
        let argsLiteral = args.map(tomlString).joined(separator: ", ")
        return """
        [mcp_servers.quant-bench]
        command = \(tomlString(command))
        args = [\(argsLiteral)]
        """
    }

    private static func upsertCodexToml(_ existing: String, block: String) -> String {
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
