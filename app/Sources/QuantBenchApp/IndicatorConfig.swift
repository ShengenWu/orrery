import Foundation

enum IndicatorKind: String, Codable, CaseIterable, Identifiable {
    case sma, ema, boll, donchian, vwap, supertrend
    case volume, macd, rsi, atr, kdj

    var id: Self { self }

    static let overlays: [Self] = [.sma, .ema, .boll, .donchian, .vwap, .supertrend]
    static let oscillators: [Self] = [.macd, .rsi, .atr, .kdj]

    var fields: [IndicatorField] {
        switch self {
        case .sma, .ema, .boll, .donchian, .vwap:
            let period = IndicatorField(.period, default: 20)
            return self == .boll ? [period, .init(.mult, 0.5...5, default: 2)] : [period]
        case .rsi, .atr: return [.init(.period, default: 14)]
        case .supertrend: return [.init(.period, 2...200, default: 10), .init(.mult, 0.5...10, default: 3)]
        case .volume: return [.init(.fast, default: 5), .init(.slow, default: 20)]
        case .macd: return [.init(.fast, default: 12), .init(.slow, default: 26), .init(.signal, default: 9)]
        case .kdj: return [.init(.period, 2...200, default: 9),
                           .init(.m1, 1...50, default: 3), .init(.m2, 1...50, default: 3)]
        }
    }

    func validationError(in params: IndicatorParameters) -> IndicatorValidationError? {
        for field in fields {
            guard let value = params[field.key], value.isFinite, field.range.contains(value),
                  !field.isInteger || value.rounded() == value else {
                return .range(field)
            }
        }
        if self == .macd, let fast = params[.fast], let slow = params[.slow], fast >= slow {
            return .macdOrder
        }
        return nil
    }

    func clamped(_ params: IndicatorParameters) -> IndicatorParameters {
        var result = IndicatorParameters()
        for field in fields {
            var value = params[field.key] ?? field.defaultValue
            if !value.isFinite { value = field.defaultValue }
            if field.isInteger { value = value.rounded() }
            result[field.key] = min(max(value, field.range.lowerBound), field.range.upperBound)
        }
        if self == .macd, let fast = result[.fast], let slow = result[.slow], fast >= slow {
            // Preserve the clamped fast period unless it consumes both upper bounds.
            let limit = fields[1].range.upperBound
            result[.fast] = min(fast, limit - 1)
            result[.slow] = min(fast + 1, limit)
        }
        return result
    }
}

enum IndicatorParameter: String {
    case period, mult, fast, slow, signal, m1, m2
}

struct IndicatorField: Equatable, Identifiable {
    let key: IndicatorParameter
    let range: ClosedRange<Double>
    let defaultValue: Double

    var id: IndicatorParameter { key }
    var isInteger: Bool { key != .mult }

    init(_ key: IndicatorParameter, _ range: ClosedRange<Double> = 2...500, default value: Double) {
        self.key = key
        self.range = range
        defaultValue = value
    }
}

enum IndicatorValidationError: Equatable {
    case range(IndicatorField)
    case macdOrder
}

struct IndicatorParameters: Codable, Equatable {
    private var values: [String: Double]

    init(_ values: [String: Double] = [:]) {
        self.values = values
    }

    subscript(_ key: IndicatorParameter) -> Double? {
        get { values[key.rawValue] }
        set { values[key.rawValue] = newValue }
    }

    init(from decoder: Decoder) throws {
        values = try decoder.singleValueContainer().decode([String: Double].self)
    }

    func encode(to encoder: Encoder) throws {
        var container = encoder.singleValueContainer()
        try container.encode(values)
    }
}

struct IndicatorInstance: Codable, Equatable, Identifiable {
    var id = UUID()
    let kind: IndicatorKind
    private(set) var params: IndicatorParameters
    var visible = true
    var colorIndex: Int

    init(kind: IndicatorKind, params: IndicatorParameters = .init(), colorIndex: Int = 0) {
        self.kind = kind
        self.params = kind.clamped(params)
        self.colorIndex = max(0, colorIndex)
    }

    @discardableResult
    mutating func updateParameters(_ candidate: IndicatorParameters) -> IndicatorValidationError? {
        if let error = kind.validationError(in: candidate) { return error }
        params = candidate
        return nil
    }

    mutating func normalize() {
        params = kind.clamped(params)
        colorIndex = max(0, colorIndex)
    }
}

struct IndicatorConfig: Codable, Equatable {
    static let currentVersion = 1

    struct Volume: Codable, Equatable {
        var movingAverages: IndicatorInstance? = .init(kind: .volume)
        var fastVisible = true
        var slowVisible = true
    }

    var overlays: [IndicatorInstance]
    var subPane: IndicatorInstance?
    var volume: Volume

    static let defaults = Self(overlays: [
        .init(kind: .sma, params: .init(["period": 20]), colorIndex: 0),
        .init(kind: .sma, params: .init(["period": 60]), colorIndex: 1)
    ], volume: .init())

    private enum CodingKeys: String, CodingKey {
        case version, overlays, subPane, volume
    }

    private init(overlays: [IndicatorInstance], volume: Volume) {
        self.overlays = overlays
        self.volume = volume
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        guard try container.decode(Int.self, forKey: .version) == Self.currentVersion else {
            throw DecodingError.dataCorruptedError(forKey: .version, in: container,
                                                   debugDescription: "Unsupported indicator configuration")
        }
        overlays = try container.decode([IndicatorInstance].self, forKey: .overlays)
        subPane = try container.decodeIfPresent(IndicatorInstance.self, forKey: .subPane)
        volume = try container.decode(Volume.self, forKey: .volume)

        var ids = Set<UUID>()
        func normalized(_ instance: IndicatorInstance) -> IndicatorInstance {
            var result = instance
            while !ids.insert(result.id).inserted { result.id = UUID() }
            result.normalize()
            return result
        }
        overlays = overlays.filter { IndicatorKind.overlays.contains($0.kind) }.map(normalized)
        subPane = subPane.flatMap { IndicatorKind.oscillators.contains($0.kind) ? normalized($0) : nil }
        volume.movingAverages = volume.movingAverages.flatMap { $0.kind == .volume ? normalized($0) : nil }
    }

    func encode(to encoder: Encoder) throws {
        var container = encoder.container(keyedBy: CodingKeys.self)
        try container.encode(Self.currentVersion, forKey: .version)
        try container.encode(overlays, forKey: .overlays)
        try container.encodeIfPresent(subPane, forKey: .subPane)
        try container.encode(volume, forKey: .volume)
    }

    static func load(_ json: String) -> Self {
        (try? JSONDecoder().decode(Self.self, from: Data(json.utf8))) ?? .defaults
    }

    func encoded() -> String? {
        (try? JSONEncoder().encode(self)).map { String(decoding: $0, as: UTF8.self) }
    }

    var instances: [IndicatorInstance] {
        overlays + [volume.movingAverages, subPane].compactMap { $0 }
    }

    @discardableResult
    mutating func add(_ kind: IndicatorKind) -> UUID {
        let instance: IndicatorInstance
        if IndicatorKind.overlays.contains(kind) {
            // Fill the first palette slot not in use. The renderer cycles its palette.
            let used = Set(overlays.map(\.colorIndex))
            let color = (0...overlays.count).first { !used.contains($0) } ?? 0
            instance = IndicatorInstance(kind: kind, colorIndex: color)
            overlays.append(instance)
        } else if kind == .volume {
            if let existing = volume.movingAverages { return existing.id }
            instance = IndicatorInstance(kind: kind)
            volume = Volume(movingAverages: instance)
        } else {
            if let existing = subPane, existing.kind == kind { return existing.id }
            instance = IndicatorInstance(kind: kind)
            subPane = instance
        }
        return instance.id
    }

    mutating func update(_ id: UUID, _ edit: (inout IndicatorInstance) -> Void) {
        if let index = overlays.firstIndex(where: { $0.id == id }) {
            edit(&overlays[index])
        } else if subPane?.id == id, var instance = subPane {
            edit(&instance)
            subPane = instance
        } else if volume.movingAverages?.id == id, var instance = volume.movingAverages {
            edit(&instance)
            volume.movingAverages = instance
        }
    }

    mutating func remove(_ id: UUID) {
        overlays.removeAll { $0.id == id }
        if subPane?.id == id { subPane = nil }
        if volume.movingAverages?.id == id { volume.movingAverages = nil }
    }

    mutating func restoreDefaults() {
        self = .defaults
    }
}
