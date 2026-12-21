import Foundation

/// Supplies AppState's preference reads and writes without involving cfprefsd.
final class InMemoryTestPreferences: UserDefaults {
    private var values: [String: String] = [:]

    override func string(forKey defaultName: String) -> String? {
        values[defaultName]
    }

    override func set(_ value: Any?, forKey defaultName: String) {
        values[defaultName] = value as? String
    }
}
