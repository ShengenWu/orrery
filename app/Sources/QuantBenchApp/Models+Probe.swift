import Foundation

struct ProbeResult: Decodable, Equatable {
    struct Column: Decodable, Equatable {
        let name: String
        let type: String
        let arrowType: String?
        let nullRatio: Double
        let roleGuess: String
        let reason: String?
    }

    struct Time: Decodable, Equatable {
        let column: String?
        let min: String?
        let max: String?
        let frequencyGuess: String?
    }

    struct Symbols: Decodable, Equatable {
        let column: String?
        let distinctInSample: Int
        let examples: [String]
    }

    struct Sample: Decodable, Equatable {
        let columns: [String]
        let rows: [[String]]
    }

    let path: String
    let kind: String
    let format: String
    let fileCount: Int
    let totalBytes: UInt64
    let inspectedFiles: [String]
    let layoutGuess: String
    let columns: [Column]
    let standardReady: Bool
    let missingRequired: [String]
    let suggestedMapping: [String: String]
    let time: Time
    let symbols: Symbols
    let sample: Sample
    let warnings: [String]

    static func decode(_ data: Data) throws -> Self {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return try decoder.decode(Self.self, from: data)
    }
}

struct ProbeRequestError: Decodable, Equatable, Error {
    let code: String
    let message: String

    private enum CodingKeys: String, CodingKey {
        case code = "error_code"
        case message
    }
}

enum ProbeState: Equatable {
    case idle
    case probing(UUID)
    case ready(ProbeResult)
    case failed(code: String, message: String)
}

struct ProbeRegistrationForm {
    static let markets = ["US", "CN", "HK", "CRYPTO"]
    static let marketDefaults = [
        "US": ("America/New_York", "USD"),
        "CN": ("Asia/Shanghai", "CNY"),
        "HK": ("Asia/Hong_Kong", "HKD"),
        "CRYPTO": ("UTC", "USDT"),
    ]
    static let frequencies = ["1m", "5m", "1h", "4h", "1d"]
    static let adjustments = ["raw", "split", "total_return"]

    var name = ""
    var market = "US"
    var frequency: String?
    var adjustment = "split"

    var trimmedName: String { name.trimmingCharacters(in: .whitespacesAndNewlines) }
    var identifier: String {
        guard !trimmedName.isEmpty else { return "" }
        let latin = trimmedName.applyingTransform(.toLatin, reverse: false) ?? trimmedName
        let plain = latin.folding(options: .diacriticInsensitive, locale: Locale(identifier: "en_US_POSIX"))
        let ascii = CharacterSet(charactersIn: "abcdefghijklmnopqrstuvwxyz0123456789")
        let slug = plain.lowercased().components(separatedBy: ascii.inverted)
            .filter { !$0.isEmpty }.joined(separator: "_")
        return slug.isEmpty
            ? "source_" + trimmedName.unicodeScalars.map { String($0.value, radix: 16) }.joined(separator: "_")
            : slug
    }
}

enum RegistrationBody {
    static func make(_ probe: ProbeResult, _ form: ProbeRegistrationForm) -> [String: String]? {
        guard probe.standardReady, probe.kind == "directory", !form.identifier.isEmpty,
              let frequency = form.frequency, ProbeRegistrationForm.frequencies.contains(frequency),
              ProbeRegistrationForm.adjustments.contains(form.adjustment),
              let (timezone, currency) = ProbeRegistrationForm.marketDefaults[form.market] else { return nil }
        return [
            "id": form.identifier,
            "name": form.trimmedName,
            "path": probe.path,
            "adapter": "standard",
            "layout": probe.layoutGuess == "long" ? "long" : "per_symbol",
            "market": form.market,
            "frequency": frequency,
            "timezone": timezone,
            "currency": currency,
            "adjustment": form.adjustment,
        ]
    }
}

struct ProbeWizard {
    private(set) var state: ProbeState = .idle
    var form = ProbeRegistrationForm()

    mutating func begin() -> UUID {
        let token = UUID()
        state = .probing(token)
        form = ProbeRegistrationForm()
        return token
    }

    func isCurrent(_ token: UUID) -> Bool { state == .probing(token) }

    mutating func finish(_ token: UUID, with result: Result<ProbeResult, ProbeRequestError>) {
        guard isCurrent(token) else { return }
        switch result {
        case .success(let probe):
            form.frequency = probe.time.frequencyGuess
            state = .ready(probe)
        case .failure(let error):
            state = .failed(code: error.code, message: error.message)
        }
    }

    var registrationBody: [String: String]? {
        guard case .ready(let probe) = state else { return nil }
        return RegistrationBody.make(probe, form)
    }

    @MainActor
    func register(_ submit: ([String: String]) async throws -> Void) async rethrows {
        guard let body = registrationBody else { return }
        try await submit(body)
    }
}
