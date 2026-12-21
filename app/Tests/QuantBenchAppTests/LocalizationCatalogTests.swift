import Foundation
import Testing

struct LocalizationCatalogTests {
    @Test func catalogMatchesAppSources() throws {
        let app = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
            .resolvingSymlinksInPath()
        let sourceRoot = app.appendingPathComponent("Sources/QuantBenchApp")
        let files = try #require(FileManager.default.enumerator(at: sourceRoot, includingPropertiesForKeys: nil))
            .compactMap { $0 as? URL }.filter { $0.pathExtension == "swift" }
        let catalog = try JSONDecoder().decode(
            Catalog.self, from: Data(contentsOf: app.appendingPathComponent("Localization/Localizable.xcstrings"))
        )
        let temporary = try TemporaryTestDirectory()
        defer { temporary.remove() }

        let captures = try extract(in: temporary.url, arguments: [
            "swift", "build", "--package-path", app.path,
            "--scratch-path", temporary.url.appendingPathComponent("build").path,
            "--target", "QuantBenchApp"
        ])
        let extraction = Dictionary(grouping: captures, by: { URL(fileURLWithPath: $0.source).resolvingSymlinksInPath() })
        var referenced = Set<String>()

        for file in files.sorted(by: { $0.path < $1.path }) {
            let url = file.resolvingSymlinksInPath()
            let capture = try #require(extraction[url], "Missing compiler output for \(file.lastPathComponent)")
            try #require(capture.count == 1)
            let entries = capture.flatMap { $0.tables["Localizable", default: []] }
            let scanner = SwiftStringScanner(try String(contentsOf: url, encoding: .utf8))
            for missing in scanner.unlocalized(using: entries, file: file.lastPathComponent) {
                Issue.record("\(file.lastPathComponent):\(missing.location.line):\(missing.location.column) has no uniquely extracted localization for \(missing.text)")
            }
            referenced.formUnion(entries.map(\.key))
        }

        for problem in catalog.problems(referenced: referenced) {
            Issue.record(Comment(rawValue: problem))
        }
    }

    @Test func compilerExtractionUsesTheActualInterpolationTypes() throws {
        let temporary = try TemporaryTestDirectory()
        defer { temporary.remove() }
        let source = ##"""
        import Foundation
        let values = ["a": 4]
        let text = String(localized: "引号 \"quote\" \(values.keys.first ?? "fallback") \(values["a"] ?? 0) \(Double(2))")
        let nested = String(localized: "外层 \(String(localized: "内层 \(values.count)"))")
        let raw = String(localized: #"原样 \(noInterpolation) \#(values.count)"#)
        let escaped = String(localized: "\u{8bed}言")
        // "注释"
        /* "块注释" /* "嵌套注释" */ "注释结尾" */
        let verbatimProductCopy = "遗漏"
        """##
        let file = temporary.url.appendingPathComponent("Fixture.swift")
        try source.write(to: file, atomically: true, encoding: .utf8)
        let captures = try extract(in: temporary.url, arguments: [
            "swiftc", "-c", "-o", temporary.url.appendingPathComponent("fixture.o").path, file.path
        ], direct: true)
        let entries = captures.flatMap { $0.tables["Localizable", default: []] }
        #expect(Set(entries.map(\.key)) == [
            "引号 \"quote\" %@ %lld %lf", "外层 %@", "内层 %lld", #"原样 \(noInterpolation) %lld"#, "语言"
        ])
        let scanner = SwiftStringScanner(source)
        #expect(scanner.unlocalized(using: entries, file: "Fixture.swift").map(\.text) == ["遗漏"])
        let expected = try #require(entries.first { $0.key.hasPrefix("引号") })
        let mismatched = Catalog(sourceLanguage: "zh-Hans", strings: [
            "引号 \"quote\" %@ %@ %lf": .translated("引号 \"quote\" %@ %@ %lf")
        ])
        #expect(mismatched.problems(referenced: [expected.key]).count == 2)
    }

    @Test func catalogRejectsOrphansAndIncompleteOrIncompatibleTranslations() {
        let key = "已评估 %@，窗口 %lld，数值 %lf"
        let catalog = Catalog(sourceLanguage: "zh-Hans", strings: [
            key: .init(localizations: [
                "zh-Hans": .init(stringUnit: .init(state: "translated", value: key)),
                "zh-Hant": .init(stringUnit: .init(state: "translated", value: "已評估 %lld，時窗 %@，數值 %lf")),
                "en": .init(stringUnit: .init(state: "needs_review", value: ""))
            ]),
            "孤儿": .translated("孤儿")
        ])
        #expect(catalog.problems(referenced: [key]) == [
            "Orphan catalog key: 孤儿",
            "zh-Hant format placeholders differ for \(key)",
            "en translation missing, empty or unfinished for \(key)"
        ])
        #expect(Catalog.placeholders(in: "%% %@ %lld %lf") == ["%@", "%lld", "%lf"])
        #expect(Catalog.placeholders(in: "%d") == nil)
    }

    @Test func verbatimCopyAndDuplicateExtractionsFailCoverage() {
        let source = #"Text(verbatim: "产品文案")"#
        let location = Location(line: 1, column: 16)
        let entry = Capture.Entry(key: "产品文案", location: location)
        #expect(SwiftStringScanner(source).unlocalized(using: [], file: "Fixture.swift").count == 1)
        #expect(SwiftStringScanner(source).unlocalized(using: [entry, entry], file: "Fixture.swift").count == 1)
    }

    private func extract(in temporary: URL, arguments: [String], direct: Bool = false) throws -> [Capture] {
        let output = temporary.appendingPathComponent("localization")
        try FileManager.default.createDirectory(at: output, withIntermediateDirectories: false)
        let flags = ["-emit-localized-strings", "-emit-localized-strings-path", output.path]
        let log = temporary.appendingPathComponent("compiler.log")
        try Data().write(to: log)
        let handle = try FileHandle(forWritingTo: log)
        defer { try? handle.close() }
        let process = Process()
        process.executableURL = URL(fileURLWithPath: "/usr/bin/xcrun")
        process.arguments = arguments + (direct ? flags : flags.flatMap { ["-Xswiftc", $0] })
        process.standardOutput = handle
        process.standardError = handle
        try process.run()
        process.waitUntilExit()
        let diagnostics = try String(contentsOf: log, encoding: .utf8)
        try #require(process.terminationStatus == 0, Comment(rawValue: diagnostics))
        return try FileManager.default.contentsOfDirectory(at: output, includingPropertiesForKeys: nil)
            .filter { $0.pathExtension == "stringsdata" }
            .map { try JSONDecoder().decode(Capture.self, from: Data(contentsOf: $0)) }
    }
}

private struct Catalog: Decodable {
    static let languages = ["zh-Hans", "zh-Hant", "en"]

    struct Entry: Decodable {
        struct Translation: Decodable {
            struct Unit: Decodable {
                let state: String
                let value: String
            }

            let stringUnit: Unit
        }

        let localizations: [String: Translation]

        static func translated(_ value: String) -> Self {
            .init(localizations: Dictionary(uniqueKeysWithValues: Catalog.languages.map {
                ($0, Translation(stringUnit: .init(state: "translated", value: value)))
            }))
        }
    }

    let sourceLanguage: String
    let strings: [String: Entry]

    func problems(referenced: Set<String>) -> [String] {
        var problems: [String] = []
        if sourceLanguage != "zh-Hans" { problems.append("Expected zh-Hans source language") }
        let keys = Set(strings.keys)
        problems += referenced.subtracting(keys).sorted().map { "Missing catalog key: \($0)" }
        problems += keys.subtracting(referenced).sorted().map { "Orphan catalog key: \($0)" }

        for key in keys.sorted() {
            guard let placeholders = Self.placeholders(in: key) else {
                problems.append("Unsupported format sequence in catalog key: \(key)")
                continue
            }
            for language in Self.languages {
                guard let unit = strings[key]?.localizations[language]?.stringUnit, unit.state == "translated",
                      !unit.value.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
                    problems.append("\(language) translation missing, empty or unfinished for \(key)")
                    continue
                }
                if Self.placeholders(in: unit.value) != placeholders {
                    problems.append("\(language) format placeholders differ for \(key)")
                }
            }
        }
        return problems
    }

    static func placeholders(in text: String) -> [String]? {
        var suffix = text[...]
        var placeholders: [String] = []
        while let marker = suffix.firstIndex(of: "%") {
            suffix = suffix[marker...]
            guard let token = ["%%", "%@", "%lld", "%lf"].first(where: { suffix.hasPrefix($0) }) else {
                return nil
            }
            if token != "%%" { placeholders.append(token) }
            suffix = suffix.dropFirst(token.count)
        }
        return placeholders
    }
}

private struct Location: Decodable, Hashable {
    let line: Int
    let column: Int

    enum CodingKeys: String, CodingKey {
        case line = "startingLine"
        case column = "startingColumn"
    }
}

private struct Capture: Decodable {
    struct Entry: Decodable {
        let key: String
        let location: Location
    }

    let source: String
    let tables: [String: [Entry]]
}

/// Finds string literal starts independently of the compiler's localization output.
/// The compiler resolves interpolations and supplies their typed format keys.
private struct SwiftStringScanner {
    struct Literal {
        let location: Location
        let text: String
        let prefix: String
        let interpolated: Bool
    }

    private let bytes: [UInt8]
    private var offset = 0
    private var line = 1
    private var lineStart = 0
    private var literals: [Literal] = []

    init(_ source: String) {
        bytes = Array(source.utf8)
        scanCode()
    }

    func unlocalized(using entries: [Capture.Entry], file: String) -> [Literal] {
        let entriesAtLocation = Dictionary(grouping: entries, by: \.location)
        let keys = Set(entries.map(\.key))
        return literals.filter { literal in
            // Restrict the scripts themselves so a shared punctuation mark such
            // as the middle dot doesn't make a user-data template CJK copy.
            guard literal.text.range(of: #"[\p{sc=Han}\p{sc=Hiragana}\p{sc=Katakana}\p{sc=Hangul}]"#,
                                     options: .regularExpression) != nil else { return false }
            if file == "AppLanguageSettings.swift" {
                if literal.prefix == "case .simplifiedChinese: return" && literal.text == "简体中文" { return false }
                if literal.prefix == "case .traditionalChinese: return" && literal.text == "繁體中文" { return false }
            }
            if literal.prefix.range(of: #"\blogger\.(trace|debug|info|notice|warning|error|critical|fault)\(\s*$"#,
                                    options: .regularExpression) != nil { return false }
            // Historical enum raw values are persisted identifiers. Each still has
            // to match a separately extracted display label in the same file.
            if !literal.interpolated, keys.contains(literal.text),
               literal.prefix.range(of: #"^case \w+ =$"#, options: .regularExpression) != nil {
                return false
            }
            return entriesAtLocation[literal.location]?.count != 1
        }
    }

    private mutating func scanCode(interpolation: Bool = false) {
        var parentheses = interpolation ? 1 : 0
        while offset < bytes.count {
            if consume([47, 47]) {
                while offset < bytes.count && bytes[offset] != 10 { advance() }
            } else if consume([47, 42]) {
                scanBlockComment()
            } else if bytes[offset] == 34 || bytes[offset] == 35 {
                scanString()
            } else {
                let byte = bytes[offset]
                advance()
                guard interpolation else { continue }
                if byte == 40 { parentheses += 1 }
                if byte == 41 { parentheses -= 1 }
                if parentheses == 0 { return }
            }
        }
    }

    private mutating func scanBlockComment() {
        var nesting = 1
        while offset < bytes.count && nesting > 0 {
            if consume([47, 42]) {
                nesting += 1
            } else if consume([42, 47]) {
                nesting -= 1
            } else {
                advance()
            }
        }
    }

    private mutating func scanString() {
        let start = offset
        let location = Location(line: line, column: offset - lineStart + 1)
        let prefix = String(decoding: bytes[lineStart..<offset], as: UTF8.self)
            .trimmingCharacters(in: .whitespaces)
        while consume([35]) {}
        let hashes = Array(bytes[start..<offset])
        let quotes: [UInt8]
        if consume([34, 34, 34]) {
            quotes = [34, 34, 34]
        } else if consume([34]) {
            quotes = [34]
        } else {
            return
        }

        let terminator = quotes + hashes
        let escape: [UInt8] = [92] + hashes
        var text: [UInt8] = []
        var interpolated = false
        while offset < bytes.count {
            if consume(terminator) { break }
            if consume(escape) {
                if consume([40]) {
                    interpolated = true
                    scanCode(interpolation: true)
                } else if consume([117, 123]) {
                    let digitsStart = offset
                    while offset < bytes.count && bytes[offset] != 125 { advance() }
                    let digits = String(decoding: bytes[digitsStart..<offset], as: UTF8.self)
                    if let scalar = UInt32(digits, radix: 16).flatMap(UnicodeScalar.init) {
                        text.append(contentsOf: String(scalar).utf8)
                    }
                    _ = consume([125])
                } else if offset < bytes.count {
                    // An escape consumes its next byte, including an escaped quote.
                    text.append(bytes[offset])
                    advance()
                }
            } else {
                text.append(bytes[offset])
                advance()
            }
        }
        literals.append(Literal(location: location, text: String(decoding: text, as: UTF8.self),
                                prefix: prefix, interpolated: interpolated))
    }

    private mutating func consume(_ token: [UInt8]) -> Bool {
        guard bytes[offset...].starts(with: token) else { return false }
        for _ in token { advance() }
        return true
    }

    private mutating func advance() {
        let byte = bytes[offset]
        offset += 1
        if byte == 10 {
            line += 1
            lineStart = offset
        }
    }
}
