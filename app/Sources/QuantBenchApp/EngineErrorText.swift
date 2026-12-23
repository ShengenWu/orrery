import Foundation

enum EngineErrorText {
    static func message(
        code: String?,
        params: [String: String]?,
        fallback: String,
        bundle: Bundle = .main,
        locale: Locale = .current
    ) -> String {
        func parameter(_ key: String) -> String? {
            guard let value = params?[key], !value.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
                return nil
            }
            return value
        }

        switch code {
        case "source_not_registered":
            guard let sourceID = parameter("source_id") else { return fallback }
            return String(localized: "Data source “\(sourceID)” is unregistered.", bundle: bundle, locale: locale)
        case "universe_not_registered":
            guard let universeID = parameter("universe_id") else { return fallback }
            return String(localized: "Universe “\(universeID)” is unregistered.", bundle: bundle, locale: locale)
        case "source_disabled":
            guard let sourceID = parameter("source_id") else { return fallback }
            let status: String
            switch parameter("status") {
            case "active": status = String(localized: "可用", bundle: bundle, locale: locale)
            case "conflict": status = String(localized: "冲突", bundle: bundle, locale: locale)
            case "unavailable": status = String(localized: "不可用", bundle: bundle, locale: locale)
            default: return fallback
            }
            return String(localized: "Data source “\(sourceID)” is disabled (\(status)).", bundle: bundle, locale: locale)
        case "workspace_untrusted":
            return String(localized: "Trust this workspace to run the strategy.", bundle: bundle, locale: locale)
        case "oos_budget_exceeded":
            return String(localized: "Out-of-sample budget exhausted.", bundle: bundle, locale: locale)
        case "dsl_syntax":
            guard let detail = parameter("detail") else { return fallback }
            return String(localized: "Formula syntax error: \(detail)", bundle: bundle, locale: locale)
        case "dsl_unknown_identifier":
            guard let name = parameter("name") else { return fallback }
            return String(localized: "Unknown formula identifier or function “\(name)”.", bundle: bundle, locale: locale)
        case "dsl_lookahead":
            guard let detail = parameter("detail") else { return fallback }
            return String(localized: "Lookahead is forbidden: \(detail)", bundle: bundle, locale: locale)
        case "dsl_arity":
            guard let name = parameter("name"),
                  let expected = parameter("expected"),
                  let got = parameter("got"),
                  isUnsignedInteger(expected),
                  isUnsignedInteger(got) else { return fallback }
            return String(localized: "“\(name)” expects \(expected) arguments, got \(got).", bundle: bundle, locale: locale)
        case "dsl_type_mismatch":
            guard let detail = parameter("detail") else { return fallback }
            return String(localized: "“\(detail)” needs an integer or duration for its window.", bundle: bundle, locale: locale)
        case "field_not_found":
            guard let sourceID = parameter("source_id"),
                  let field = parameter("field") else { return fallback }
            return String(localized: "Data source “\(sourceID)” has no field “\(field)”.", bundle: bundle, locale: locale)
        case "universe_empty_in_window":
            guard let universeID = parameter("universe_id") else { return fallback }
            return String(localized: "Universe “\(universeID)” is empty in this window.", bundle: bundle, locale: locale)
        case "no_bars":
            guard let sourceID = parameter("source_id"),
                  let universeID = parameter("universe_id") else { return fallback }
            return String(localized: "Data source “\(sourceID)” has no bars for universe “\(universeID)”.", bundle: bundle, locale: locale)
        case "timeframe_finer_than_source":
            guard let timeframe = parameter("timeframe"),
                  let frequency = parameter("frequency"),
                  ["4h", "1d", "1w"].contains(timeframe),
                  ["1m", "5m", "1h", "4h", "1d"].contains(frequency) else { return fallback }
            return String(localized: "Timeframe \(timeframe) is finer than source frequency \(frequency).", bundle: bundle, locale: locale)
        case "timeframe_required":
            guard let sourceID = parameter("source_id") else { return fallback }
            return String(localized: "Choose a timeframe (4h, 1d, or 1w) for “\(sourceID)”.", bundle: bundle, locale: locale)
        case "invalid_window":
            guard let start = parameter("start"),
                  let end = parameter("end"),
                  isWindowBound(start),
                  isWindowBound(end) else { return fallback }
            return String(localized: "Invalid window: \(start) to \(end).", bundle: bundle, locale: locale)
        case "preview_superseded":
            return String(localized: "A newer request replaced this preview.", bundle: bundle, locale: locale)
        default:
            return fallback
        }
    }

    private static func isUnsignedInteger(_ value: String) -> Bool {
        value.utf8.allSatisfy { (48...57).contains($0) } && UInt(value) != nil
    }

    private static func isWindowBound(_ value: String) -> Bool {
        let pattern = #/^([0-9]{4})-([0-9]{2})-([0-9]{2})(?:[Tt ](?:[01][0-9]|2[0-3]):[0-5][0-9]:(?:[0-5][0-9]|60)(?:\.[0-9]+)?(?:[Zz]|[+-](?:[01][0-9]|2[0-3]):[0-5][0-9]))?$/#
        guard let date = value.wholeMatch(of: pattern),
              let year = Int(date.1), let month = Int(date.2), let day = Int(date.3) else {
            return false
        }
        return DateComponents(calendar: Calendar(identifier: .gregorian), year: year, month: month, day: day)
            .isValidDate
    }
}
