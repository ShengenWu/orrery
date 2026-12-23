import Foundation
import Testing

struct LocalizationCatalogTests {
    @Test func catalogMatchesAppSources() throws {
        let app = Catalog.appDirectory
        let sourceRoot = app.appendingPathComponent("Sources/QuantBenchApp")
        let files = try #require(FileManager.default.enumerator(at: sourceRoot, includingPropertiesForKeys: nil))
            .compactMap { $0 as? URL }.filter { $0.pathExtension == "swift" }
        let catalog = try Catalog.read()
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

    @Test func catalogContainsNoMiddleDots() throws {
        let data = try Data(contentsOf: Catalog.url)
        let root = try #require(JSONSerialization.jsonObject(with: data) as? [String: Any])
        let entries = try #require(root["strings"] as? [String: [String: Any]])
        for key in entries.keys.sorted() {
            #expect(!key.contains("·"), "Middle dot in catalog key \(key)")
            let localizations = try #require(entries[key]?["localizations"] as? [String: Any])
            for (language, translation) in localizations.sorted(by: { $0.key < $1.key }) {
                for value in translationValues(in: translation) where value.contains("·") {
                    Issue.record("Middle dot in \(language) translation for \(key): \(value)")
                }
            }
        }
    }

    @Test func uiSourcesContainNoMiddleDots() throws {
        for file in try swiftSourceFiles() {
            let scanner = SwiftStringScanner(try String(contentsOf: file, encoding: .utf8))
            for literal in scanner.middleDotLiterals {
                Issue.record("\(file.lastPathComponent):\(literal.location.line):\(literal.location.column) has a middle dot in \(literal.text)")
            }
        }

        let markup = try chartMarkupWithoutComments()
        for line in markup.split(whereSeparator: \.isNewline) where line.contains("·") {
            Issue.record("ChartWeb/chart.html has a middle dot in \(line.trimmingCharacters(in: .whitespaces))")
        }
    }

    @Test func chartLegendUsesNoEmojiGlyphs() throws {
        let markup = try chartMarkupWithoutComments()
        for scalar in Set(markup.unicodeScalars).sorted() where scalar.properties.isEmojiPresentation
            || (0x2600...0x27BF).contains(scalar.value) || scalar.value == 0x25CC {
            Issue.record("ChartWeb/chart.html contains \(scalar) (\(String(format: "U+%04X", scalar.value)))")
        }

        let icons = try #require(markup.range(of: #"\bconst\s+ICONS\s*=\s*\{[^}]*\}"#, options: .regularExpression))
        #expect(markup[icons].ranges(of: #"stroke="currentColor""#).count == 4)
    }

    @Test func navigationTitlesHaveNoOrreryPrefix() throws {
        for file in try swiftSourceFiles() {
            let scanner = SwiftStringScanner(try String(contentsOf: file, encoding: .utf8))
            for literal in scanner.navigationTitleLiterals where literal.text.hasPrefix("Orrery") {
                Issue.record("\(file.lastPathComponent):\(literal.location.line):\(literal.location.column) navigationTitle starts with Orrery: \(literal.text)")
            }
        }
    }

    private func chartMarkupWithoutComments() throws -> String {
        let chart = Catalog.appDirectory.appendingPathComponent("Sources/QuantBenchApp/Resources/ChartWeb/chart.html")
        let html = try String(contentsOf: chart, encoding: .utf8)
        let sections = try NSRegularExpression(
            pattern: #"<!--[\s\S]*?-->|<script\b[^>]*>([\s\S]*?)</script\s*>|<style\b[^>]*>([\s\S]*?)</style\s*>"#,
            options: .caseInsensitive
        )
        let markup = NSMutableString(string: html)
        let matches = sections.matches(in: html, range: NSRange(html.startIndex..., in: html))
        // Keep quoted strings and JS templates, including comment markers in their text.
        let quotes = #"("(?:\\[\s\S]|[^"\\])*"|'(?:\\[\s\S]|[^'\\])*'|\x60(?:\\[\s\S]|[^\x60\\])*\x60)"#
        for match in matches.reversed() {
            let script = match.range(at: 1)
            let style = match.range(at: 2)
            if script.location != NSNotFound || style.location != NSNotFound {
                let isScript = script.location != NSNotFound
                let range = isScript ? script : style
                let comments = isScript ? #"/\*[\s\S]*?\*/|//[^\r\n]*|"# : #"/\*[\s\S]*?\*/|"#
                let code = markup.substring(with: range)
                    .replacingOccurrences(of: comments + quotes, with: "$1", options: .regularExpression)
                markup.replaceCharacters(in: range, with: code)
            } else {
                markup.replaceCharacters(in: match.range, with: "")
            }
        }
        return markup as String
    }

    private func translationValues(in node: Any) -> [String] {
        if let fields = node as? [String: Any] {
            if let unit = fields["stringUnit"] as? [String: Any], let value = unit["value"] as? String {
                return [value] + fields.filter { $0.key != "stringUnit" }.values.flatMap(translationValues)
            }
            return fields.values.flatMap(translationValues)
        }
        if let array = node as? [Any] {
            return array.flatMap(translationValues)
        }
        return []
    }

    private func swiftSourceFiles() throws -> [URL] {
        let root = Catalog.appDirectory.appendingPathComponent("Sources")
        return try #require(FileManager.default.enumerator(at: root, includingPropertiesForKeys: nil))
            .compactMap { $0 as? URL }
            .filter { $0.pathExtension == "swift" }
            .sorted { $0.path < $1.path }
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
        // "注释 ·"
        /* "块注释 ·" /* "嵌套注释 ·" */ "注释结尾 ·" */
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
        #expect(scanner.middleDotLiterals.isEmpty)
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

    @Test func positionalPlaceholdersMatchByArgumentIndex() {
        #expect(Catalog.placeholders(in: "%3$lf %% %1$@ %2$lld") == ["%@", "%lld", "%lf"])
        #expect(Catalog.placeholders(in: "100%%") == [])
        for invalid in ["%0$@", "%01$@", "%2$@", "%1$@ %1$@", "%1$@ %lld",
                        "%1$@ %3$lld", "%999999999999999999999$@", "%1$d", "%1$", "%"] {
            #expect(Catalog.placeholders(in: invalid) == nil, Comment(rawValue: invalid))
        }
    }

    @Test func pluralBranchesMustBeCompleteTranslatedAndFormatCompatible() throws {
        let catalog = try JSONDecoder().decode(Catalog.self, from: Data(#"""
        {
          "sourceLanguage": "zh-Hans",
          "strings": {
            "%lld 笔": {"localizations": {
              "zh-Hans": {"stringUnit": {"state":"translated","value":"%lld 笔"}},
              "zh-Hant": {"variations":{"plural":{"other":{"stringUnit":{"state":"translated","value":"%lld 筆"}}}}},
              "en": {"variations":{"plural":{
                "one":{"stringUnit":{"state":"translated","value":"  "}},
                "other":{"stringUnit":{"state":"translated","value":"%1$@ trades"}}
              }}}
            }},
            "%lld 日": {"localizations": {
              "zh-Hans": {"stringUnit": {"state":"translated","value":"%lld 日"}},
              "zh-Hant": {"stringUnit": {"state":"translated","value":"%lld 天"}},
              "en": {"variations":{"plural":{"other":{"stringUnit":{"state":"needs_review","value":"%lld days"}}}}}
            }}
          }
        }
        """#.utf8))
        #expect(catalog.problems(referenced: ["%lld 笔", "%lld 日"]) == [
            "en plural categories missing or invalid for %lld 日",
            "en [other] translation missing, empty or unfinished for %lld 日",
            "en [one] translation missing, empty or unfinished for %lld 笔",
            "en [other] format placeholders differ for %lld 笔"
        ])
    }

    @Test func substitutionsMustPreserveAllArgumentIndicesAndTypes() throws {
        let key = "%@ %lld 项"
        func problems(
            format: String, index: Int = 2, specifier: String = "lld", other: String = "%lld tasks"
        ) throws -> [String] {
            let english: [String: Any] = [
                "stringUnit": ["state": "translated", "value": format],
                "substitutions": ["tasks": [
                    "argNum": index, "formatSpecifier": specifier,
                    "variations": ["plural": [
                        "one": ["stringUnit": ["state": "translated", "value": "%lld task"]],
                        "other": ["stringUnit": ["state": "translated", "value": other]]
                    ]]
                ]]
            ]
            let base = ["stringUnit": ["state": "translated", "value": key]]
            let bytes = try JSONSerialization.data(withJSONObject: [
                "sourceLanguage": "zh-Hans",
                "strings": [key: ["localizations": ["zh-Hans": base, "zh-Hant": base, "en": english]]]
            ])
            return try JSONDecoder().decode(Catalog.self, from: bytes).problems(referenced: [key])
        }
        #expect(try problems(format: "%#@tasks@ · %1$@").isEmpty)
        #expect(try !problems(format: "%#@tasks@ · %@").isEmpty)
        #expect(try !problems(format: "%#@tasks@ · %1$@", index: 1).isEmpty)
        #expect(try !problems(format: "%#@tasks@ · %1$@", index: 3).isEmpty)
        #expect(try !problems(format: "%#@tasks@ · %1$@", specifier: "lf").isEmpty)
        #expect(try !problems(format: "%#@tasks@ · %1$@", other: "tasks").isEmpty)
        #expect(try !problems(format: "%1$@ %2$lld").isEmpty)
        #expect(try !problems(format: "%1$@ %#@tasks@ %3$lf").isEmpty)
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

struct Catalog: Decodable {
    static let languages = ["zh-Hans", "zh-Hant", "en"]
    static let appDirectory = URL(fileURLWithPath: #filePath)
        .deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
        .resolvingSymlinksInPath()

    static var url: URL { appDirectory.appendingPathComponent("Localization/Localizable.xcstrings") }

    static func read() throws -> Catalog {
        try JSONDecoder().decode(Catalog.self, from: Data(contentsOf: url))
    }

    struct Entry: Decodable {
        struct Translation: Decodable {
            struct Unit: Decodable {
                let state: String
                let value: String
            }

            struct Variations: Decodable {
                struct Branch: Decodable {
                    let stringUnit: Unit?
                }

                let plural: [String: Branch]
            }

            struct Substitution: Decodable {
                let argNum: Int
                let formatSpecifier: String
                let variations: Variations
            }

            var stringUnit: Unit? = nil
            var variations: Variations? = nil
            var substitutions: [String: Substitution]? = nil

            func problems(key: String, language: String, source: [String]) -> [String] {
                var problems: [String] = []

                func check(_ unit: Unit?, argumentTypes: [String], label: String,
                           substitutions: [String: Int] = [:]) {
                    guard let unit, unit.state == "translated",
                          !unit.value.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
                        problems.append("\(label) translation missing, empty or unfinished for \(key)")
                        return
                    }
                    if Catalog.placeholders(in: unit.value, substitutionIndices: substitutions) != argumentTypes {
                        problems.append("\(label) format placeholders differ for \(key)")
                    }
                }

                func checkBranches(_ branches: Variations, label: String) {
                    let categories = Set(branches.plural.keys)
                    let required: Set<String> = language == "en" ? ["one", "other"] : ["other"]
                    let supported: Set<String> = ["zero", "one", "two", "few", "many", "other"]
                    if !required.isSubset(of: categories) || !categories.isSubset(of: supported) {
                        problems.append("\(label) plural categories missing or invalid for \(key)")
                    }
                    for category in categories.sorted() {
                        check(branches.plural[category]?.stringUnit, argumentTypes: ["%lld"],
                              label: "\(label) [\(category)]")
                    }
                }

                let substitutions = self.substitutions ?? [:]
                if let variations {
                    if source != ["%lld"] || stringUnit != nil || !substitutions.isEmpty {
                        problems.append("\(language) invalid standalone plural for \(key)")
                    }
                    checkBranches(variations, label: language)
                } else {
                    check(stringUnit, argumentTypes: source, label: language,
                          substitutions: substitutions.mapValues(\.argNum))
                }
                for name in substitutions.keys.sorted() {
                    guard let substitution = substitutions[name] else { continue }
                    if substitution.argNum < 1 || substitution.argNum > source.count ||
                        substitution.formatSpecifier != "lld" || source[substitution.argNum - 1] != "%lld" {
                        problems.append("\(language) invalid plural argument \(name) for \(key)")
                    }
                    checkBranches(substitution.variations, label: "\(language) \(name)")
                }
                return problems
            }
        }

        var comment: String? = nil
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
                guard let translation = strings[key]?.localizations[language] else {
                    problems.append("\(language) translation missing, empty or unfinished for \(key)")
                    continue
                }
                problems += translation.problems(key: key, language: language, source: placeholders)
            }
        }
        return problems
    }

    static func placeholders(in text: String, substitutionIndices: [String: Int] = [:]) -> [String]? {
        var suffix = text[...]
        var sequential: [String] = []
        var indexed: [Int: String] = [:]
        var usedSubstitutions: Set<String> = []

        while let marker = suffix.firstIndex(of: "%") {
            suffix = suffix[suffix.index(after: marker)...]
            if suffix.hasPrefix("%") {
                suffix = suffix.dropFirst()
                continue
            }
            if suffix.hasPrefix("#@") {
                let nameStart = suffix.dropFirst(2)
                guard let end = nameStart.firstIndex(of: "@") else { return nil }
                let name = String(nameStart[..<end])
                guard let index = substitutionIndices[name], index > 0,
                      usedSubstitutions.insert(name).inserted, indexed[index] == nil else { return nil }
                indexed[index] = "%lld"
                suffix = nameStart[nameStart.index(after: end)...]
                continue
            }

            let digits = suffix.prefix { $0.isASCII && $0.isNumber }
            var index: Int?
            if !digits.isEmpty {
                suffix = suffix.dropFirst(digits.count)
                guard digits.first != "0", let position = Int(digits), suffix.hasPrefix("$"),
                      indexed[position] == nil else { return nil }
                index = position
                suffix = suffix.dropFirst()
            }
            guard let token = ["@", "lld", "lf"].first(where: { suffix.hasPrefix($0) }) else { return nil }
            if let index {
                indexed[index] = "%" + token
            } else {
                sequential.append("%" + token)
            }
            suffix = suffix.dropFirst(token.count)
        }

        guard usedSubstitutions == Set(substitutionIndices.keys) else { return nil }
        if indexed.isEmpty { return sequential }
        let ordered = indexed.sorted(by: { $0.key < $1.key })
        guard sequential.isEmpty,
              ordered.enumerated().allSatisfy({ $0.offset + 1 == $0.element.key }) else { return nil }
        return ordered.map(\.value)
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
    private(set) var navigationTitleLiterals: [Literal] = []

    var middleDotLiterals: [Literal] { literals.filter { $0.text.contains("·") } }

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

    private mutating func scanCode(parenthesized: Bool = false) {
        var parentheses = parenthesized ? 1 : 0
        while offset < bytes.count {
            if consumeComment() { continue }
            if bytes[offset] == 46 && consume(Array(".navigationTitle".utf8)) {
                while offset < bytes.count {
                    if [9, 10, 13, 32].contains(bytes[offset]) {
                        advance()
                    } else if !consumeComment() {
                        break
                    }
                }
                if consume([40]) {
                    let first = literals.endIndex
                    scanCode(parenthesized: true)
                    navigationTitleLiterals.append(contentsOf: literals[first...])
                }
            } else if bytes[offset] == 34 || bytes[offset] == 35 {
                scanString()
            } else {
                let byte = bytes[offset]
                advance()
                guard parenthesized else { continue }
                if byte == 40 { parentheses += 1 }
                if byte == 41 { parentheses -= 1 }
                if parentheses == 0 { return }
            }
        }
    }

    private mutating func consumeComment() -> Bool {
        if consume([47, 47]) {
            while offset < bytes.count && bytes[offset] != 10 { advance() }
            return true
        }
        if consume([47, 42]) {
            scanBlockComment()
            return true
        }
        return false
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
                    scanCode(parenthesized: true)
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
