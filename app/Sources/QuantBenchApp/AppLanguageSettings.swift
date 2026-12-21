import Combine
import Foundation

enum AppLanguage: String, CaseIterable, Identifiable {
    case system
    case simplifiedChinese = "zh-Hans"
    case traditionalChinese = "zh-Hant"
    case english = "en"

    var id: Self { self }

    var label: String {
        switch self {
        case .system: return String(localized: "跟随系统")
        case .simplifiedChinese: return "简体中文"
        case .traditionalChinese: return "繁體中文"
        case .english: return "English"
        }
    }
}

@MainActor
final class AppLanguageSettings: ObservableObject {
    private static let key = "AppleLanguages"

    private let preferences: UserDefaults
    private let launchSelection: AppLanguage
    @Published private(set) var selection: AppLanguage

    init(preferences: UserDefaults, domain: String = Bundle.main.bundleIdentifier ?? ProcessInfo.processInfo.processName) {
        self.preferences = preferences
        // The usual object(forKey:) lookup also searches the system's global domain.
        let languages = preferences.persistentDomain(forName: domain)?[Self.key] as? [String]
        let override = languages.flatMap { $0.count == 1 ? AppLanguage(rawValue: $0[0]) : nil }
        launchSelection = override ?? .system
        selection = launchSelection
    }

    var needsRestart: Bool { selection != launchSelection }

    func select(_ language: AppLanguage) {
        guard language != selection else { return }
        if language == .system {
            preferences.removeObject(forKey: Self.key)
        } else {
            preferences.set([language.rawValue], forKey: Self.key)
        }
        selection = language
    }
}
