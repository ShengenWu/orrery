import Foundation

extension EngineClient {
    func evaluateFactorHorizons(id: String, universeId: String?, sourceId: String?, window: [String]?,
                                primaryHorizon: Int, quantiles: Int) async throws -> FactorHorizonBatch {
        struct Request: Encodable {
            let universe_id: String?
            let source_id: String?
            let window: [String]?
            let primary_horizon: Int
            let quantiles: Int
            let horizons = FactorHorizonBatch.days
        }
        return try await post(
            "/api/v1/factors/\(id)/evaluate_horizons",
            body: Request(universe_id: universeId, source_id: sourceId, window: window,
                          primary_horizon: primaryHorizon, quantiles: quantiles)
        )
    }
}
