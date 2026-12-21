import Testing
@testable import QuantBenchApp

@MainActor
struct AppLanguageSettingsTests {
    private static let key = "AppleLanguages"
    private static let domain = "LanguageTests"

    @Test func inheritedLanguageUsesSystemSetting() {
        let preferences = InMemoryTestPreferences(inheritedValues: [Self.key: ["en"]])
        let settings = AppLanguageSettings(preferences: preferences, domain: Self.domain)
        #expect(preferences.stringArray(forKey: Self.key) == ["en"])
        #expect(settings.selection == .system)
        #expect(!settings.needsRestart)
    }

    @Test(arguments: [
        (AppLanguage.simplifiedChinese, "zh-Hans"),
        (AppLanguage.traditionalChinese, "zh-Hant"),
        (AppLanguage.english, "en")
    ])
    func writesAnExplicitLanguageAndRestoresSystem(_ language: AppLanguage, _ identifier: String) {
        let preferences = InMemoryTestPreferences(inheritedValues: [Self.key: ["en"]])
        let settings = AppLanguageSettings(preferences: preferences, domain: Self.domain)
        settings.select(language)
        #expect(settings.selection == language)
        #expect(settings.needsRestart)
        #expect(preferences.persistentDomain(forName: Self.domain)?[Self.key] as? [String] == [identifier])

        let restarted = AppLanguageSettings(preferences: preferences, domain: Self.domain)
        #expect(restarted.selection == language)
        #expect(!restarted.needsRestart)

        settings.select(.system)
        #expect(settings.selection == .system)
        #expect(!settings.needsRestart)
        #expect(preferences.persistentDomain(forName: Self.domain)?[Self.key] == nil)
        #expect(preferences.stringArray(forKey: Self.key) == ["en"])
    }

    @Test func restartIndicatorTracksLaunchSelection() {
        let preferences = InMemoryTestPreferences(values: [Self.key: ["zh-Hant"]])
        let settings = AppLanguageSettings(preferences: preferences, domain: Self.domain)
        settings.select(.traditionalChinese)
        #expect(!settings.needsRestart)

        settings.select(.english)
        #expect(settings.needsRestart)
        settings.select(.system)
        #expect(settings.needsRestart)
        #expect(preferences.persistentDomain(forName: Self.domain)?[Self.key] == nil)

        settings.select(.traditionalChinese)
        #expect(!settings.needsRestart)
        #expect(preferences.stringArray(forKey: Self.key) == ["zh-Hant"])
    }
}
