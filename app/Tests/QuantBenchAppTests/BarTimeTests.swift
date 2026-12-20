import CoreFoundation
import Foundation
import Testing
@testable import QuantBenchApp

@Suite struct BarTimeTests {
    @Test func dateFormatterPreservesParsedDate() throws {
        let date = try #require(QB.date("2024-02-29"))
        #expect(QB.dateParser.string(from: date) == "2024-02-29")
    }

    @Test func localTodayMatchesCurrentCalendar() throws {
        let instants = [Date(),
            try #require(utc.date(from: DateComponents(year: 2024, month: 3, day: 1, hour: 0, minute: 1))),
            try #require(utc.date(from: DateComponents(year: 2024, month: 3, day: 1, hour: 23, minute: 59)))]
        for instant in instants {
            let components = Calendar.current.dateComponents(in: .current, from: instant)
            let expected = String(format: "%04d-%02d-%02d", try #require(components.year),
                                  try #require(components.month), try #require(components.day))
            #expect(QB.localToday(now: instant) == expected)
        }
    }

    @Test func parsesNativeDateAtNoonUTC() throws {
        let input = "2024-02-29"
        #expect(input.isContiguousUTF8)
        let expected = try #require(utc.date(from: DateComponents(year: 2024, month: 2, day: 29, hour: 12)))

        #expect(QB.parseBarTime(input) == expected)
        #expect(QB.date(input) == expected)
        #expect(QB.formatBarTime(input, timezone: "Pacific/Auckland") == input)
    }

    @Test func parsesNativeRFC3339WithAndWithoutFractionalSeconds() throws {
        let whole = "2025-01-02T14:30:00Z"
        let fractional = "2025-01-02T09:30:00.123-05:00"
        #expect(whole.isContiguousUTF8 && fractional.isContiguousUTF8)
        let expected = try #require(utc.date(from: DateComponents(year: 2025, month: 1, day: 2, hour: 14, minute: 30)))

        #expect(QB.parseBarTime(whole) == expected)
        let parsed = try #require(QB.parseBarTime(fractional))
        #expect(abs(parsed.timeIntervalSince(expected) - 0.123) < 0.000_001)
    }

    @Test func parsesBridgedTenByteDateThroughFallback() throws {
        let raw = "2024-02-29"
        let input = try bridgedUTF16(raw)
        #expect(input.utf8.count == 10)
        // This is the storage probe used by parseBarTime to select its fallback.
        try #require(input.utf8.withContiguousStorageIfAvailable { _ in true } == nil)
        let expected = try #require(utc.date(from: DateComponents(year: 2024, month: 2, day: 29, hour: 12)))

        let parsed = try #require(QB.parseBarTime(input))
        #expect(parsed == expected)
        #expect(parsed == QB.parseBarTime(raw))
        #expect(QB.formatBarTime(input, timezone: nil) == raw)
    }

    @Test(arguments: [
        ("2025-01-02T14:30:00Z", 0.0),
        ("2025-01-02T09:30:00.123-05:00", 0.123)
    ])
    func parsesBridgedRFC3339ThroughFallback(_ raw: String, _ fraction: TimeInterval) throws {
        let input = try bridgedUTF16(raw)
        #expect(input.utf8.count > 10)
        try #require(input.utf8.withContiguousStorageIfAvailable { _ in true } == nil)
        let expected = try #require(utc.date(from: DateComponents(year: 2025, month: 1, day: 2, hour: 14, minute: 30)))

        let parsed = try #require(QB.parseBarTime(input))
        #expect(abs(parsed.timeIntervalSince(expected) - fraction) < 0.000_001)
    }

    @Test func formatsTimestampInSelectedZoneOrUTC() {
        let raw = "2025-01-02T01:15:45.123Z"
        #expect(QB.formatBarTime(raw, timezone: "America/New_York") == "2025-01-01 20:15")
        #expect(QB.formatBarTime(raw, timezone: nil) == "2025-01-02 01:15")
        #expect(QB.formatBarTime(raw, timezone: "Invalid/Zone") == "2025-01-02 01:15")
    }

    @Test(arguments: ["", "not a date", "2025-13-02", "2025/01/02", "2025-01-02T14:30:00", "2025-01-02T14:30:00.xZ"])
    func rejectsInvalidTimeAndPreservesRawDisplay(_ input: String) {
        #expect(QB.parseBarTime(input) == nil)
        #expect(QB.formatBarTime(input, timezone: "UTC") == input)
    }

    private var utc: Calendar {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = TimeZone(secondsFromGMT: 0)!
        return calendar
    }

    private func bridgedUTF16(_ input: String) throws -> String {
        // Slice the ASCII payload from a UTF-16 CFString with non-ASCII boundaries.
        let padded = ("👀" + input + "👀") as CFString
        let range = CFRange(location: "👀".utf16.count, length: input.utf16.count)
        let slice = try #require(CFStringCreateWithSubstring(nil, padded, range))
        let result = (slice as NSString) as String
        #expect(result == input)
        return result
    }
}
