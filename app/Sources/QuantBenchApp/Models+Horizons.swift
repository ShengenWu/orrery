import Foundation

struct FactorHorizonBatch: Codable, Hashable {
    static let days = [1, 5, 10, 20]

    let factorId: String
    let universeId: String
    let sourceId: String
    let timeframe: String
    let window: [String]
    let quantiles: Int
    let primaryHorizon: Int
    let trial: Trial
    let horizons: [FactorHorizon]
    let warnings: [String]

    struct Trial: Codable, Hashable {
        let counted: Bool
        let primaryEvalId: String?

        enum CodingKeys: String, CodingKey {
            case counted
            case primaryEvalId = "primary_eval_id"
        }
    }

    enum CodingKeys: String, CodingKey {
        case factorId = "factor_id"
        case universeId = "universe_id"
        case sourceId = "source_id"
        case timeframe, window, quantiles, trial, horizons, warnings
        case primaryHorizon = "primary_horizon"
    }

    func horizon(_ days: Int) -> FactorHorizon? {
        horizons.first { $0.days == days }
    }
}

struct FactorHorizon: Codable, Hashable {
    let days: Int
    let isPrimary: Bool
    let ic: Double?
    let rankIc: Double?
    let icir: Double?
    let rankIcir: Double?
    let icTStatNW: Double?
    let rankIcTStatNW: Double?
    let nwLag: Int
    let icPoints: Int
    let icPositiveRatio: Double?
    let icSeries: [DateValuePoint]
    let rankIcSeries: [DateValuePoint]
    let curveMethod: String
    let quantileCurves: [QuantileCurve]
    let quantileAnnual: [Double]
    let longShortAnnual: Double?
    let turnover: Double?
    let warmupBars: Int
    let warnings: [String]
    let error: String?

    enum CodingKeys: String, CodingKey {
        case days = "horizon"
        case isPrimary = "is_primary"
        case ic, icir, turnover, warnings, error
        case rankIc = "rank_ic"
        case rankIcir = "rank_icir"
        case icTStatNW = "ic_t_stat_nw"
        case rankIcTStatNW = "rank_ic_t_stat_nw"
        case nwLag = "nw_lag"
        case icPoints = "ic_points"
        case icPositiveRatio = "ic_positive_ratio"
        case icSeries = "ic_series"
        case rankIcSeries = "rank_ic_series"
        case curveMethod = "curve_method"
        case quantileCurves = "quantile_curves"
        case quantileAnnual = "quantile_annual"
        case longShortAnnual = "long_short_annual"
        case warmupBars = "warmup_bars"
    }
}
