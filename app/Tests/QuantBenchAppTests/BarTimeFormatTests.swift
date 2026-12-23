import Testing
@testable import QuantBenchApp

struct BarTimeFormatTests {
    private let newYork = "America/New_York"

    @Test(arguments: ["1d", "1w"])
    func calendarBarsUseTheUTCDate(timeframe: String) {
        for timestamp in ["2024-07-08T00:00:00Z", "2024-07-07T20:00:00-04:00"] {
            #expect(QB.formatBarTime(timestamp, timeframe: timeframe, timezone: newYork) == "2024-07-08")
        }
        #expect(QB.formatBarTime("2024-07-08", timeframe: timeframe, timezone: newYork) == "2024-07-08")
    }

    @Test func intradayBarsKeepSourceLocalHoursAndMinutes() {
        #expect(QB.formatBarTime("2024-07-08T00:00:00Z", timeframe: "4h", timezone: newYork) == "2024-07-07 20:00")
        #expect(QB.formatBarTime("2024-01-08T00:00:00Z", timeframe: "4h", timezone: newYork) == "2024-01-07 19:00")
        #expect(QB.formatBarTime("2024-07-08T14:25:00Z", timeframe: "5m", timezone: newYork) == "2024-07-08 10:25")
    }
}
