import Foundation

struct RunAnalytics: Decodable {
    let runId: String
    let segment: String
    let barsPerYear: Double
    let annualization: String
    let rfAnnual: Double
    let rollingBars: Int
    let monthlyReturns: [MonthlyReturn]
    let rolling: Rolling
    let relative: Relative
    let underwater: Underwater
    let warnings: [String]

    var hasInsufficientBars: Bool { warnings.contains("insufficient_bars") }

    private enum CodingKeys: String, CodingKey {
        case runId = "run_id"
        case segment
        case barsPerYear = "bars_per_year"
        case annualization
        case rfAnnual = "rf_annual"
        case rollingBars = "rolling_bars"
        case monthlyReturns = "monthly_returns"
        case rolling, relative, underwater, warnings
    }

    struct MonthlyReturn: Decodable {
        let year: Int
        let month: Int
        let strategyReturn: Double?
        let benchmarkReturn: Double?
        let excess: Double?
        let bars: Int
        let partial: Bool

        private enum CodingKeys: String, CodingKey {
            case year, month
            case strategyReturn = "return"
            case benchmarkReturn = "benchmark_return"
            case excess, bars, partial
        }
    }

    struct Rolling: Decodable {
        let dates: [String]
        let sharpe: [Double?]
        let excessReturn: [Double?]
        let trackingError: [Double?]
        let informationRatio: [Double?]

        private enum CodingKeys: String, CodingKey {
            case dates, sharpe
            case excessReturn = "excess_return"
            case trackingError = "tracking_error"
            case informationRatio = "information_ratio"
        }
    }

    struct Relative: Decodable {
        let trackingError: Double?
        let informationRatio: Double?
        let activeReturnAnnual: Double?

        private enum CodingKeys: String, CodingKey {
            case trackingError = "tracking_error"
            case informationRatio = "information_ratio"
            case activeReturnAnnual = "active_return_annual"
        }
    }

    struct Underwater: Decodable {
        let maxDurationBars: Int?
        let maxDurationStart: String?
        let maxDurationEnd: String?
        let recovered: Bool?
        let currentDurationBars: Int?
        let periods: [Period]

        private enum CodingKeys: String, CodingKey {
            case maxDurationBars = "max_duration_bars"
            case maxDurationStart = "max_duration_start"
            case maxDurationEnd = "max_duration_end"
            case recovered
            case currentDurationBars = "current_duration_bars"
            case periods
        }

        struct Period: Decodable {
            let start: String
            let trough: String
            let end: String
            let depth: Double
            let durationBars: Int

            private enum CodingKeys: String, CodingKey {
                case start, trough, end, depth
                case durationBars = "duration_bars"
            }
        }
    }

    static func monthlyWinRate(_ months: [MonthlyReturn]) -> Double? {
        let tradedMonths = months.filter { $0.bars > 0 }
        guard !tradedMonths.isEmpty else { return nil }
        let wins = tradedMonths.count { ($0.strategyReturn ?? 0) > 0 }
        return Double(wins) / Double(tradedMonths.count)
    }
}
