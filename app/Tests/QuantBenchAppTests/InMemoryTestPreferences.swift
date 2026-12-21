import Foundation

/// Supplies AppState's preference reads and writes without involving cfprefsd.
final class InMemoryTestPreferences: UserDefaults {
    private var values: [String: Any]
    private let inheritedValues: [String: Any]

    init(values: [String: Any] = [:], inheritedValues: [String: Any] = [:]) {
        self.values = values
        self.inheritedValues = inheritedValues
        super.init(suiteName: nil)!
    }

    override func object(forKey defaultName: String) -> Any? {
        values[defaultName] ?? inheritedValues[defaultName]
    }

    override func string(forKey defaultName: String) -> String? {
        object(forKey: defaultName) as? String
    }

    override func stringArray(forKey defaultName: String) -> [String]? {
        object(forKey: defaultName) as? [String]
    }

    override func persistentDomain(forName domainName: String) -> [String: Any]? {
        values
    }

    override func set(_ value: Any?, forKey defaultName: String) {
        values[defaultName] = value
    }

    override func removeObject(forKey defaultName: String) {
        values.removeValue(forKey: defaultName)
    }
}
