import Foundation
import Testing
@testable import QuantBenchApp

struct NativeChartTests {
    private typealias Point = NativeChartModel.Point
    private typealias Math = NativeChartMath

    @Test func niceTicksUseReadableSteps() {
        #expect(Math.niceTicks(min: 0, max: 10, desired: 5) == [0, 2.5, 5, 7.5, 10])
        #expect(Math.niceTicks(min: -8, max: 8, desired: 5) == [-5, 0, 5])
        #expect(Math.niceTicks(min: 0, max: 4, desired: 5) == [0, 1, 2, 3, 4])
        #expect(Math.niceTicks(min: 0, max: 8, desired: 5) == [0, 2, 4, 6, 8])
        #expect(Math.niceTicks(min: 0, max: 1_000, desired: 100).count <= 12)
        #expect(Math.niceTicks(min: .nan, max: 0, desired: 4).isEmpty)
    }

    @Test func twentyYearAxisMaintainsTickSpacing() throws {
        let start = try #require(QB.date("2004-01-01"))
        let end = try #require(QB.date("2024-01-01"))
        let plotWidth: CGFloat = 700
        let ticks = Math.timeTicks(domain: start...end, plotWidth: plotWidth, minSpacing: 56)
        let gaps = zip(ticks, ticks.dropFirst()).map { plotWidth * $1.date.timeIntervalSince($0.date) / end.timeIntervalSince(start) }
        let closest = try #require(gaps.min())
        print("Twenty-year axis: \(ticks.count) ticks, closest gap \(closest) pt (minimum 56 pt)")
        #expect(closest >= 56)
        #expect(ticks.count == 10)
        #expect(ticks.allSatisfy { !$0.showsMonth && (start...end).contains($0.date) })
    }

    @Test func shortAxisUsesCalendarMonthsAndHandlesNarrowPlots() throws {
        let start = try #require(QB.date("2020-01-01"))
        let end = try #require(QB.date("2020-04-01"))
        let ticks = Math.timeTicks(domain: start...end, plotWidth: 500)
        #expect(ticks.count == 3 && ticks.allSatisfy(\.showsMonth))
        #expect(Math.timeTicks(domain: start...end, plotWidth: 42).count == 1)
        #expect(Math.timeTicks(domain: start...end, plotWidth: 0).isEmpty)
    }

    @Test func decimationKeepsEachColumnsExtremaInOrder() {
        let points = [Point(x: 0, y: 1), Point(x: 1, y: 8), Point(x: 2, y: -2), Point(x: 3, y: 4),
                      Point(x: 4, y: -6), Point(x: 5, y: 3), Point(x: 6, y: 7), Point(x: 7, y: 2)]
        let paths = Math.decimate(points: points, toColumns: 2, domain: 0...7)
        #expect(paths == [[points[1], points[2], points[4], points[6]]])
        #expect(paths.flatMap { $0 }.count <= 4)
        #expect(Math.decimate(points: points, toColumns: 0, domain: 0...7).isEmpty)
    }

    @Test func invalidValuesBreakLinesEvenWithinOneColumn() {
        let points = [Point(x: 0, y: -1), Point(x: 1, y: .nan), Point(x: 2, y: .infinity), Point(x: 3, y: 4)]
        let chart = NativeChartModel(lines: [.init(points: points, color: .red, width: 1)], yAxis: .fixed2)
        #expect(chart.xDomain == 0...3 && chart.yDomain == -1...4)
        #expect(Math.decimate(points: points, toColumns: 1, domain: 0...3) == [[points[0]], [points[3]]])
        #expect(chart == chart)
    }

    @Test func emptySingleAndFlatDomainsAreUsable() {
        let empty = NativeChartModel(lines: [.init(points: [Point(x: 1, y: .nan)], color: .blue, width: 1)], yAxis: .fixed2)
        #expect(empty.xDomain == nil && empty.yDomain == 0...1)
        #expect(Math.decimate(points: [], toColumns: 10, domain: 0...1).isEmpty)

        let single = NativeChartModel(lines: [.init(points: [Point(x: 0, y: 2)], color: .blue, width: 1)], yAxis: .fixed2)
        #expect(single.xDomain == -43_200...43_200 && single.yDomain == 1.5...2.5)
        let points = [Point(x: 0, y: 200), Point(x: 1, y: 200), Point(x: 2, y: 200)]
        let flat = NativeChartModel(lines: [.init(points: points, color: .blue, width: 1)], yAxis: .fixed2)
        #expect(flat.yDomain == 198...202)
        #expect(Math.decimate(points: points, toColumns: 1, domain: 0...2) == [[points[0], points[2]]])
        let withZero = NativeChartModel(lines: flat.lines, yAxis: .fixed2, includesZero: true)
        #expect(withZero.yDomain == 0...200)
    }

    @Test func nearestIndexHandlesTiesEdgesAndEmptySeries() {
        let xs = [1.0, 5, 5, 9, 20]
        #expect(Math.nearestIndex(xs: [], to: 5) == nil)
        #expect(Math.nearestIndex(xs: xs, to: .nan) == nil)
        #expect(Math.nearestIndex(xs: xs, to: -99) == 0)
        #expect(Math.nearestIndex(xs: xs, to: 99) == 4)
        #expect(Math.nearestIndex(xs: xs, to: 5) == 1)
        #expect(Math.nearestIndex(xs: xs, to: 7) == 3)
        #expect(Math.nearestIndex(xs: xs, to: 8) == 3)
        #expect(Math.nearestIndex(xs: xs, to: 19) == 4)
        #expect(Math.nearestIndex(xs: [5], to: 2) == 0)
    }
}
