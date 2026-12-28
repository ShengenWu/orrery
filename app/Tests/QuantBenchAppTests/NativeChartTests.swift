import SwiftUI
import Foundation
import Testing
@testable import QuantBenchApp

struct NativeChartTests {
    private typealias Point = NativeChartModel.Point
    private typealias Math = NativeChartMath

    @Test(arguments: [
        (55.0, 40.0, 67.0),    // Left half, with a 12 pt gap.
        (165.0, 40.0, 113.0),  // Right half, with a 12 pt gap.
        (114.0, 110.0, 20.0),  // Right half, clamped to the left edge.
        (106.0, 110.0, 90.0),  // Left half, clamped to the right edge.
    ])
    func hoverReadoutPosition(cursor: Double, width: Double, expectedX: Double) throws {
        let plot = CGRect(x: 20, y: 14, width: 180, height: 100)
        let x = try #require(NativeChartPlot.readoutX(cursorX: cursor, width: width, in: plot))
        #expect(x == CGFloat(expectedX))
        #expect(x >= plot.minX && x + width <= plot.maxX)
        #expect(NativeChartPlot.readoutX(cursorX: cursor, width: 181, in: plot) == nil)
    }

    @Test func multiLineReadoutIncludesNamesAndPreservesUnnamedValues() {
        let points = [Point(x: 0, y: 1.25)]
        let named = NativeChartModel.Line(points: points, color: .blue, width: 1, name: "Q1")
        let other = NativeChartModel.Line(points: points, color: .green, width: 1, name: "Q5")
        let unnamed = NativeChartModel.Line(points: points, color: .red, width: 1)
        let chart = NativeChartModel(lines: [named, other, unnamed], yAxis: .multiple)
        #expect(chart.lines.map { chart.hoverValue($0.points[0].y, name: $0.name) } == ["Q1 1.25×", "Q5 1.25×", "1.25×"])
        let single = NativeChartModel(lines: [named], yAxis: .multiple)
        #expect(single.hoverValue(1.25, name: named.name) == "1.25×")
        let unnamedChart = NativeChartModel(lines: [unnamed, unnamed], yAxis: .percent(digits: 0))
        #expect(unnamedChart.hoverValue(0.0125, name: unnamed.name) == QB.pct(0.0125, digits: 2))
    }

    @Test(arguments: [
        ("2024-07-08", "2024-07-08"),
        ("2024-07-08T00:00:00Z", "2024-07-08 00:00"),
        ("2024-07-08T09:30:00Z", "2024-07-08 09:30"),
    ])
    func quantileHoverHeadingUsesEvaluationLabelsForHourlySource(label: String, expected: String) throws {
        let source = try decodeWire(SourceInfo.self, from: """
        {"id":"hourly","name":"Hourly","market":"US","frequency":"1h","timezone":"UTC",
         "currency":"USD","adjustment":"raw","path":"fixture","adapter":"csv","fields":["close"],"memberships":[]}
        """)
        let curve = QuantileCurve(quantile: 1, label: "Q1", points: [.init(date: label, value: 1)])
        let style = FactorsView.quantileTimeStyle(curves: [curve], timezone: source.timezone)
        let chart = NativeChartModel(yAxis: .multiple, timeAxisGranularity: style)
        let date = try #require(QB.date(label))
        #expect(chart.hoverHeading(at: date.timeIntervalSinceReferenceDate) == expected)
    }

    @Test func hoverHeadingUsesExplicitBarTimeGranularity() throws {
        let midnight = try #require(QB.date("2024-07-08T00:00:00Z")).timeIntervalSinceReferenceDate
        let noon = midnight + 43_200
        for timeframe in ["1d", "1w"] {
            let chart = NativeChartModel(yAxis: .fixed2,
                                         timeAxisGranularity: .init(timeframe: timeframe, timezone: "America/New_York"))
            #expect(chart.hoverHeading(at: midnight) == "2024-07-08")
            #expect(chart.hoverHeading(at: noon) == "2024-07-08")
        }
        let intraday = NativeChartModel(yAxis: .fixed2,
                                        timeAxisGranularity: .init(timeframe: "4h", timezone: "UTC"))
        #expect(intraday.hoverHeading(at: midnight) == "2024-07-08 00:00")
    }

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

@MainActor
struct ChartInteractionTests {
    @Test(arguments: [
        (CGSize(width: 320, height: 160), 156.0, 143.0, true), // 12 pt from the cursor
        (CGSize(width: 180, height: 160), 70.0, 9.0, true),    // Clamped to the left edge
        (CGSize(width: 110, height: 160), 34.0, 9.0, false),   // Too narrow for the date
        (CGSize(width: 320, height: 64), 156.0, 143.0, false), // Too short for both rows
    ])
    func rasterizedReadoutUsesCursorInsteadOfSnapAndStaysInsideAxes(
        size: CGSize, cursor: Double, sample: Double, showsReadout: Bool
    ) async throws {
        let model = NativeChartModel(lines: [.init(points: [
            .init(x: 0, y: 1), .init(x: 45, y: 1.5), .init(x: 100, y: 2)
        ], color: .blue, width: 1)], yAxis: .fixed2)
        let plot = NativeChartPlot(size: size, model: model)
        let cursorX = CGFloat(cursor)
        let snapX = plot.x(45)
        #expect(snapX < plot.rect.midX && cursorX > plot.rect.midX)
        let value = try #require(plot.value(atX: cursorX))
        #expect(NativeChartMath.nearestIndex(xs: [0, 45, 100], to: value) == 1)
        let pointer = NativeChart.Pointer()
        let host = NSHostingView(rootView: NativeChart(model: model, title: "Readout", pointer: pointer)
            .frame(width: size.width, height: size.height)
            .background(Color(red: 1, green: 0, blue: 1))
            .environment(\.colorScheme, .light))
        let frame = CGRect(origin: CGPoint(x: -10_000, y: -10_000), size: size)
        let window = NSWindow(contentRect: frame, styleMask: .borderless, backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        let notifications = NotificationCenter.default
        // Record each transition synchronously, even if the window is hidden again by teardown.
        let activationObservers = [NSWindow.didBecomeKeyNotification, NSWindow.didBecomeMainNotification].map { name in
            notifications.addObserver(forName: name, object: window, queue: nil) { notification in
                Issue.record("Offscreen chart window received \(notification.name.rawValue)")
            }
        }
        defer {
            #expect(!window.isVisible && !window.isKeyWindow)
            window.contentView = nil
            window.close()
            activationObservers.forEach(notifications.removeObserver)
        }
        window.contentView = host
        func rasterize() async throws -> NSBitmapImageRep {
            try await Task.sleep(for: .milliseconds(80))
            host.layoutSubtreeIfNeeded()
            let bitmap = try #require(host.bitmapImageRepForCachingDisplay(in: host.bounds))
            host.cacheDisplay(in: host.bounds, to: bitmap)
            return bitmap
        }
        let idle = try await rasterize()
        pointer.update(.active(CGPoint(x: cursorX, y: plot.rect.midY)))
        let hovered = try await rasterize()
        let scale = CGFloat(hovered.pixelsWide) / size.width
        let sampleColumn = Int(CGFloat(sample) * scale)
        let row = Int((plot.rect.minY + 17) * scale)
        let readoutChangedSample = hovered.colorAt(x: sampleColumn, y: row) != idle.colorAt(x: sampleColumn, y: row)
        #expect(readoutChangedSample == showsReadout)
        let rightOutside = Int((cursorX - 10) * scale)
        if size.width == 320 {
            #expect(hovered.colorAt(x: rightOutside, y: row) == idle.colorAt(x: rightOutside, y: row))
        }
        var changedOutsidePlot = 0
        for y in 0..<hovered.pixelsHigh {
            let start = CGFloat(y) / scale >= plot.rect.maxY ? 0 : Int(plot.rect.maxX * scale)
            for x in start..<hovered.pixelsWide where hovered.colorAt(x: x, y: y) != idle.colorAt(x: x, y: y) {
                changedOutsidePlot += 1
            }
        }
        #expect(changedOutsidePlot == 0)
    }

    private final class Counter {
        var evaluations = 0
    }

    private struct Parent: View {
        let pointer: NativeChart.Pointer
        let counter: Counter
        let observe: Bool

        var body: some View {
            let _ = counter.evaluations += 1
            let title = observe ? String(describing: pointer.location) : "Test"
            NativeChart(model: NativeChartModel(bars: [
                .init(point: .init(x: 0, y: 1), color: .red),
                .init(point: .init(x: 1, y: 2), color: .blue)
            ], xAxis: .categories(["A", "B"]), yAxis: .fixed2), title: title, pointer: pointer)
            .equatable()
            .frame(width: 320, height: 160)
        }
    }

    @Test func hoverInvalidatesOnlyReadout() async throws {
        for observe in [false, true] {
            let counter = Counter()
            let pointer = NativeChart.Pointer()
            let host = NSHostingView(rootView: Parent(pointer: pointer, counter: counter, observe: observe))
            let window = NSWindow(contentRect: CGRect(x: -10000, y: -10000, width: 320, height: 160),
                                  styleMask: .borderless, backing: .buffered, defer: true)
            window.contentView = host
            defer { window.contentView = nil }
            host.layoutSubtreeIfNeeded()
            try await Task.sleep(for: .milliseconds(80))
            let before = counter.evaluations
            #expect(before > 0)
            for phase in [HoverPhase.active(CGPoint(x: 74, y: 35)), .active(CGPoint(x: 203, y: 60)), .ended] {
                pointer.update(phase)
                try await Task.sleep(for: .milliseconds(40))
                host.layoutSubtreeIfNeeded()
            }
            #expect(pointer.location == nil)
            #expect(!window.isVisible)
            let delta = counter.evaluations - before
            print("Hover parent observing = \(observe), body delta = \(delta)")
            #expect(observe ? delta > 0 : delta == 0)
        }
    }

    @Test func benchmarkRequiresMatchingExplicitIDsAndRebasesOnlyOOS() throws {
        let curve = [50.0, 80, 100, 105, 180].enumerated().map { index, value in
            EquityPoint(date: "2024-01-0\(index + 1)", equity: 10, drawdown: 0, benchmarkEquity: value,
                        benchmarkDrawdown: 0, dailyReturn: 0, grossExposure: 0, cash: nil, marginUsed: nil, netExposure: nil)
        }
        func line(_ ids: [String?]) -> NativeChartModel.Line? {
            RunCompareView.benchmarkLine(ids: ids, curve: curve, window: ["2024-01-02", "2024-01-04"], start: "2024-01-03")
        }
        let benchmark = try #require(line(["SPY", "SPY"]))
        #expect(benchmark.points.map(\.y) == [1, 1.05])
        #expect(benchmark.dash == [4, 3] && benchmark.width == 1 && benchmark.color == .secondary)
        #expect(line(["SPY", "QQQ"]) == nil)
        #expect(line(["SPY", nil]) == nil)
        #expect(line([nil, nil]) == nil)
    }

    @Test func quantilePaletteDistance() {
        func lab(_ hex: Int) -> [Double] {
            let rgb = [16, 8, 0].map { shift -> Double in
                let c = Double((hex >> shift) & 255) / 255
                return c <= 0.04045 ? c / 12.92 : pow((c + 0.055) / 1.055, 2.4)
            }
            let r = rgb[0], g = rgb[1], b = rgb[2]
            let l = cbrt(0.4122214708*r + 0.5363325363*g + 0.0514459929*b)
            let m = cbrt(0.2119034982*r + 0.6806995451*g + 0.1073969566*b)
            let s = cbrt(0.0883024619*r + 0.2817188376*g + 0.6299787005*b)
            return [0.2104542553*l + 0.7936177850*m - 0.0040720468*s,
                    1.9779984951*l - 2.4285922050*m + 0.4505937099*s,
                    0.0259040371*l + 0.7827717662*m - 0.8086757660*s]
        }
        for scheme in [ColorScheme.dark, .light] {
            let colors = FactorsView.quantileRGB(scheme)
            let expected = scheme == .dark
                ? [0xFF5A52, 0xFF9F0A, 0x98989D, 0x32D5E8, 0x0A84FF]
                : [0xE6544F, 0xF59E0B, 0x8E8E93, 0x00A5B5, 0x007AFF]
            #expect(colors == expected)
            let reference = scheme == .dark
                ? [16.332, 20.349, 34.960, 37.631, 20.364, 28.223, 40.758, 17.517, 20.736, 23.498]
                : [18.401, 18.381, 29.601, 36.213, 20.878, 28.097, 41.607, 11.256, 21.616, 17.913]
            var index = 0
            let labs = colors.map(lab)
            for i in labs.indices {
                for j in (i + 1)..<labs.count {
                    let differences = zip(labs[i], labs[j]).map { $0 - $1 }
                    let delta = 100 * sqrt(differences.reduce(0) { $0 + $1 * $1 })
                    print("OKLab \(scheme) Q\(i + 1)/Q\(j + 1) = \(delta)")
                    #expect(delta > (j == i + 1 && i < 3 ? 7 : 12))
                    #expect(abs(delta - reference[index]) < 0.01)
                    index += 1
                }
            }
        }
    }
}
