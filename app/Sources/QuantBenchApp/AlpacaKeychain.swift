import CryptoKit
import Foundation
import Security

struct AlpacaKeys: Codable, Sendable {
    let key_id: String
    let secret_key: String

    var valid: Bool {
        [key_id, secret_key].allSatisfy {
            (1...256).contains($0.utf8.count) && $0.utf8.allSatisfy { (33...126).contains($0) }
        }
    }
}

protocol AlpacaVault: Sendable {
    func read(_ account: String) async throws -> AlpacaKeys?
    func store(_ keys: AlpacaKeys?, account: String) async throws
}

actor AlpacaKeychain: AlpacaVault {
    private enum Failure: Error { case unavailable }
    private let service = (Bundle.main.bundleIdentifier ?? "dev.quantbench.app") + ".alpaca"

    nonisolated static func namespace(_ workspace: URL) -> String {
        SHA256.hash(data: Data(EngineProcessManager.canonical(workspace).path.utf8))
            .map { String(format: "%02x", $0) }.joined() + ":"
    }

    private func query(_ account: String) -> [CFString: Any] {
        [kSecClass: kSecClassGenericPassword, kSecAttrService: service, kSecAttrAccount: account,
         kSecAttrSynchronizable: false]
    }

    func read(_ account: String) throws -> AlpacaKeys? {
        var request = query(account)
        request[kSecReturnData] = true
        request[kSecMatchLimit] = kSecMatchLimitOne
        var result: CFTypeRef?
        let code = SecItemCopyMatching(request as CFDictionary, &result)
        if code == errSecItemNotFound { return nil }
        guard code == errSecSuccess, let data = result as? Data,
              let keys = try? JSONDecoder().decode(AlpacaKeys.self, from: data), keys.valid
        else { throw Failure.unavailable }
        return keys
    }

    func store(_ keys: AlpacaKeys?, account: String) throws {
        var request = query(account)
        guard let keys else {
            let code = SecItemDelete(request as CFDictionary)
            guard code == errSecSuccess || code == errSecItemNotFound else { throw Failure.unavailable }
            return
        }
        guard keys.valid, let data = try? JSONEncoder().encode(keys) else { throw Failure.unavailable }
        let values: [CFString: Any] = [kSecValueData: data]
        var code = SecItemUpdate(request as CFDictionary, values as CFDictionary)
        if code == errSecItemNotFound {
            request[kSecValueData] = data
            request[kSecAttrAccessible] = kSecAttrAccessibleWhenUnlockedThisDeviceOnly
            code = SecItemAdd(request as CFDictionary, nil)
        }
        guard code == errSecSuccess else { throw Failure.unavailable }
    }
}
