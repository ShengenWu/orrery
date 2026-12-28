import Foundation
import Observation

struct AlpacaSettings: Codable, Equatable {
    var scope = "curated"
    var account = "paper"
    var frequency = "1d"
    let since: String

    static func make(scope: String, frequency: String, now: Date = Date()) -> Self {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = TimeZone(identifier: "America/New_York")!
        let date = frequency == "1d" ? calendar.date(byAdding: .year, value: -5, to: now)!
            : calendar.date(byAdding: .day, value: -30, to: now)!
        let formatter = DateFormatter()
        formatter.locale = Locale(identifier: "en_US_POSIX")
        formatter.timeZone = calendar.timeZone
        formatter.dateFormat = "yyyy-MM-dd"
        return Self(scope: scope, frequency: frequency, since: formatter.string(from: date))
    }
}

struct AlpacaList: Decodable, Equatable {
    let name: String
    let symbols: [String]
}

struct AlpacaStatus: Decodable, Identifiable, Equatable {
    let source_id: String
    let settings: AlpacaSettings
    let state: String
    let last_success: String?
    let error: String?
    let successful_symbols: Int

    var id: String { source_id }
    var active: Bool { state == "running" || state == "pending" }
    var invalidKey: Bool { error == "authentication" && !active }
    var updated: String? {
        guard let stamp = last_success else { return nil }
        let parser = ISO8601DateFormatter()
        parser.formatOptions.insert(.withFractionalSeconds)
        guard let date = parser.date(from: stamp) ?? ISO8601DateFormatter().date(from: stamp) else { return nil }
        let formatter = DateFormatter()
        formatter.locale = Locale(identifier: "en_US_POSIX")
        formatter.dateFormat = "HH:mm"
        return formatter.string(from: date)
    }
}

private struct AlpacaFrame: Encodable {
    let op: String
    let source_id: String
    var key_id: String?
    var secret_key: String?
    var settings: AlpacaSettings?
}

@MainActor @Observable
final class AlpacaSession {
    enum Problem: Error { case keychain, control, unavailable, busy, cleanup }
    private let client: EngineClient
    private let vault: AlpacaVault
    private let preferences: UserDefaults
    private let prefix: String
    private let send: ((Data) async -> Bool)?
    private var monitor: Task<Void, Never>?
    private var stopped = false
    private var revision = 0
    private var removed = Set<String>()
    private var restored = Set<String>()
    private var pendingFirstRefresh = false
    private var saved = Set<String>()
    func hasSavedKeys(_ id: String) -> Bool { saved.contains(id) }

    private var connected = Set<String>()
    private var published = [String: String]()
    private(set) var jobs: [AlpacaStatus] = []
    private(set) var lists: [AlpacaList] = []
    private(set) var automatic = Set<String>()
    private(set) var busy = Set<String>()
    private(set) var problems = [String: Problem]()
    private(set) var unavailable = false
    var onPublication: (() async -> Void)?
    var managed: Bool { send != nil && !stopped }

    init(client: EngineClient, workspace: URL, preferences: UserDefaults,
         vault: AlpacaVault = AlpacaKeychain(), send: ((Data) async -> Bool)?) {
        self.client = client
        self.vault = vault
        self.preferences = preferences
        self.send = send
        prefix = AlpacaKeychain.namespace(workspace)
        saved = Set(preferences.stringArray(forKey: "alpaca.sources." + prefix) ?? [])
        automatic = Set(preferences.stringArray(forKey: "alpaca.auto." + prefix) ?? [])
    }

    func start() {
        guard monitor == nil else { return }
        monitor = Task { [weak self] in
            while !Task.isCancelled {
                guard self != nil else { return }
                await self?.poll()
                let active = self?.jobs.contains(where: \.active) == true || self?.pendingFirstRefresh == true
                try? await Task.sleep(for: .seconds(active ? 2 : 15))
            }
        }
    }

    func stop() {
        stopped = true
        monitor?.cancel()
        monitor = nil
    }

    func loadLists() async {
        guard !stopped else { return }
        lists = (try? await client.get("/api/v1/alpaca/curated")) ?? []
    }

    func poll() async {
        guard !stopped else { return }
        let version = revision
        let status: [AlpacaStatus]
        do { status = try await client.get("/api/v1/alpaca/status") }
        catch { if version == revision { unavailable = true }; return }
        guard !stopped, version == revision, !Task.isCancelled else { return }
        revision += 1
        unavailable = false
        pendingFirstRefresh = false
        jobs = status.filter { !removed.contains($0.id) }
        var changed = false
        for job in jobs {
            guard !stopped else { return }
            let id = job.id
            if let stamp = job.last_success, published[id] != stamp {
                if restored.contains(id) || connected.contains(id) { changed = true }
                published[id] = stamp
            }
            guard managed, !busy.contains(id), !removed.contains(id) else { continue }
            if job.invalidKey { connected.remove(id) }
            if restored.insert(id).inserted && automatic.contains(id) && job.state == "needs_credentials" {
                await update(id, auto: true)
            } else if !automatic.contains(id), connected.contains(id), !job.active {
                busy.insert(id)
                if await control(AlpacaFrame(op: "disconnect", source_id: id)) {
                    connected.remove(id)
                    problems[id] = nil
                } else { problems[id] = .control }
                busy.remove(id)
            }
        }
        if changed && !stopped { await onPublication?() }
    }

    private func control(_ frame: AlpacaFrame) async -> Bool {
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.withoutEscapingSlashes]
        guard managed, var bytes = try? encoder.encode(frame), bytes.count < 4096 else { return false }
        bytes.append(10)
        return await send?(bytes) == true
    }

    private func remember(_ id: String, auto: Bool) {
        if auto { automatic.insert(id) } else { automatic.remove(id) }
        preferences.set(Array(automatic), forKey: "alpaca.auto." + prefix)
    }

    func register(id: String, keys: AlpacaKeys, settings: AlpacaSettings, auto: Bool) async throws {
        guard managed, keys.valid, !id.contains(keys.key_id), !id.contains(keys.secret_key),
              busy.insert(id).inserted else { throw Problem.control }
        var released = false
        defer { if !released { busy.remove(id) } }
        revision += 1
        let account = prefix + id
        let previous: AlpacaKeys?
        do {
            previous = try await vault.read(account)
            try await vault.store(keys, account: account)
        } catch { throw Problem.keychain }
        let frame = AlpacaFrame(op: "connect", source_id: id, key_id: keys.key_id,
                                secret_key: keys.secret_key, settings: settings)
        guard await control(frame) else {
            do { try await vault.store(previous, account: account) } catch { throw Problem.keychain }
            throw Problem.control
        }
        saved.insert(id)
        preferences.set(Array(saved), forKey: "alpaca.sources." + prefix)
        removed.remove(id)
        restored.insert(id)
        connected.insert(id)
        problems[id] = nil
        remember(id, auto: auto)
        revision += 1
        busy.remove(id)
        released = true
        await poll()
    }

    // A nil choice means a single manual update. A disconnected job queues
    // immediately on connect, so it must not receive a second refresh frame.
    func update(_ id: String, auto: Bool? = nil) async {
        guard managed, !removed.contains(id), busy.insert(id).inserted else { return }
        revision += 1
        defer { busy.remove(id); revision += 1 }
        problems[id] = nil
        if auto == false {
            remember(id, auto: false)
            // Only a fresh terminal status can authorize disconnect.
            return
        }
        if !connected.contains(id) {
            guard let keys = try? await vault.read(prefix + id), keys.valid else {
                problems[id] = .keychain
                return
            }
            guard await control(AlpacaFrame(op: "connect", source_id: id, key_id: keys.key_id,
                                            secret_key: keys.secret_key)) else {
                problems[id] = .control
                return
            }
            connected.insert(id)
            pendingFirstRefresh = true
        } else if auto == nil {
            guard await control(AlpacaFrame(op: "refresh", source_id: id)) else {
                problems[id] = .control
                return
            }
        }
        if let auto { remember(id, auto: auto) }
    }

    func delete(_ id: String) async throws {
        guard managed, busy.insert(id).inserted else { throw Problem.busy }
        defer { busy.remove(id); revision += 1 }
        let current: [AlpacaStatus]
        do { current = try await client.get("/api/v1/alpaca/status") }
        catch { throw Problem.unavailable }
        guard !stopped, let job = current.first(where: { $0.id == id }), !job.active else { throw Problem.busy }
        let wasConnected = connected.contains(id)
        if wasConnected {
            guard await control(AlpacaFrame(op: "disconnect", source_id: id)) else { throw Problem.control }
            connected.remove(id)
        }
        guard !stopped else { throw Problem.unavailable }
        do { try await client.deleteSource(id: id) }
        catch {
            if wasConnected && automatic.contains(id) {
                busy.remove(id)
                await update(id, auto: true)
            }
            throw Problem.control
        }
        // Registry deletion does not evict an in-memory scheduler job.
        removed.insert(id)
        jobs.removeAll { $0.id == id }
        remember(id, auto: false)
        saved.remove(id)
        preferences.set(Array(saved), forKey: "alpaca.sources." + prefix)
        try await clearKeys(id)
    }

    func clearKeys(_ id: String) async throws {
        do { try await vault.store(nil, account: prefix + id) }
        catch { throw Problem.cleanup }
    }
}
