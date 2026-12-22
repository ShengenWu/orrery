import Testing
@testable import QuantBenchApp

@Suite struct EquitySamplingTests {
    @Test(arguments: [0, 1, 499, 500])
    func keepsEveryPointAtOrBelowLimit(_ count: Int) {
        let points = (0..<count).map { point(at: $0, equity: Double($0)) }

        #expect(QB.equitySampleIndices(points) == Array(points.indices))
    }

    @Test func keepsEveryBucketExtremumInTimeOrder() {
        var points = [point(at: 0, equity: 12)]
        var expected = [0]
        // 249 triples put an interior point between known extrema in every single-series bucket.
        for bucket in 0..<249 {
            let start = points.count
            let peak = Double(bucket + 100)
            let first = bucket.isMultiple(of: 2) ? peak : -peak
            points.append(point(at: start, equity: first))
            points.append(point(at: start + 1, equity: 0))
            points.append(point(at: start + 2, equity: -first))
            expected.append(contentsOf: [start, start + 2])
        }
        expected.append(points.count)
        points.append(point(at: points.count, equity: 13))

        let indices = QB.equitySampleIndices(points)
        #expect(indices == expected)
        #expect(indices.count == 500)
        let sampled = indices.compactMap { points.indices.contains($0) ? points[$0] : nil }
        #expect(sampled.first == points.first)
        #expect(sampled.last == points.last)
        #expect(sampled.map(\.equity).min() == -348)
        #expect(sampled.map(\.equity).max() == 348)
    }

    @Test func keepsExtremaForEachOverviewSeries() {
        // Each seven-point bucket has six distinct extrema and one neutral row.
        let bucket: [(equity: Double, benchmark: Double, drawdown: Double)] = [
            (9, 0, 0), (0, -8, 0), (0, 0, -7), (0, 0, 0), (-9, 0, 0), (0, 8, 0), (0, 0, 7)
        ]
        var points = [point(at: 0, equity: 0)]
        var expected = [0]
        for _ in 0..<83 {
            let start = points.count
            points.append(contentsOf: bucket.enumerated().map { offset, row in
                point(at: start + offset, equity: row.equity, benchmark: row.benchmark, drawdown: row.drawdown)
            })
            expected.append(contentsOf: [start, start + 1, start + 2, start + 4, start + 5, start + 6])
        }
        expected.append(points.count)
        points.append(point(at: points.count, equity: 0))

        #expect(QB.equitySampleIndices(points, preserving: [\.equity, \.benchmarkEquity, \.drawdown]) == expected)
    }

    @MainActor
    @Test func strategyChartsKeepEndpointsAndMaximumDrawdownAfterThinning() {
        let deepest = 137
        let bestEquity = 233
        let bestBenchmark = 377
        let points = (0..<500).map { index in
            point(at: index, equity: index == bestEquity ? 50 : Double(index % 7),
                  benchmark: index == bestBenchmark ? 40 : Double(index % 5),
                  drawdown: index == deepest ? -0.88 : -0.1)
        }
        let indices = OverviewView.plottedEquityIndices(points)
        let sample = indices.map { points[$0] }

        #expect(sample.count == 400)
        #expect(indices == Set(indices).sorted())
        #expect(sample.first == points.first)
        #expect(sample.last == points.last)
        #expect(sample.contains(points[deepest]))
        #expect(sample.map(\.drawdown).min() == -0.88)
        #expect(sample.contains(points[bestEquity]))
        #expect(sample.contains(points[bestBenchmark]))
    }

    @MainActor
    @Test(arguments: [0, 1, 259, 260, 1000])
    func strategyChartsKeepShortHistoryAndPopulateFlatLongHistory(_ count: Int) {
        let points = (0..<count).map { point(at: $0, equity: 1) }
        let indices = OverviewView.plottedEquityIndices(points)

        #expect(indices.count == min(count, 260))
        #expect(indices == Set(indices).sorted())
        #expect(indices.first == points.indices.first)
        #expect(indices.last == points.indices.last)
    }

    private func point(at index: Int, equity: Double, benchmark: Double = 0, drawdown: Double = 0) -> EquityPoint {
        EquityPoint(date: String(index), equity: equity, drawdown: drawdown, benchmarkEquity: benchmark,
                    benchmarkDrawdown: 0, dailyReturn: 0, grossExposure: 0, cash: nil, marginUsed: nil, netExposure: nil)
    }
}
