import SwiftUI

struct NativeChartModel: Equatable {
    struct Point: Equatable {
        let x: Double
        let y: Double

        init(x: Double, y: Double) {
            self.x = x
            self.y = y
        }

        init(date: Date, value: Double) {
            self.init(x: date.timeIntervalSinceReferenceDate, y: value)
        }

        var isFinite: Bool { x.isFinite && y.isFinite }

        static func == (lhs: Self, rhs: Self) -> Bool {
            lhs.x.bitPattern == rhs.x.bitPattern && lhs.y.bitPattern == rhs.y.bitPattern
        }
    }

    struct Line: Equatable {
        let points: [Point]
        let color: Color
        let width: CGFloat
        var dash: [CGFloat] = []
        var name: String? = nil
    }

    struct Area: Equatable {
        let points: [Point]
        let color: Color
    }

    struct Bar: Equatable {
        let point: Point
        let color: Color
        var radius: CGFloat = 0
        var annotation: String? = nil
    }

    struct Rule: Equatable {
        let y: Double
        let dash: [CGFloat]
    }

    enum XAxis: Equatable {
        case time, hidden, categories([String])
    }

    enum YAxis: Equatable {
        case multiple, percent(digits: Int), fixed2

        func label(_ value: Double) -> String {
            switch self {
            case .multiple: String(format: "%.1f×", value)
            case .percent(let digits): QB.pct(value, digits: digits)
            case .fixed2: QB.num(value)
            }
        }
    }

    let lines: [Line]
    let area: Area?
    let bars: [Bar]
    let rule: Rule?
    let xBand: ClosedRange<Double>?
    let xAxis: XAxis
    let timeAxisGranularity: QB.BarTimeStyle
    let yAxis: YAxis
    let includesZero: Bool
    let barInterval: Double?
    let xDomain: ClosedRange<Double>?
    let yDomain: ClosedRange<Double>
    let hasAnnotations: Bool
    let accessibilityValue: String

    func hoverHeading(at x: Double) -> String? {
        switch xAxis {
        case .categories(let labels):
            guard let index = Int(exactly: x), labels.indices.contains(index) else { return nil }
            return labels[index]
        case .time, .hidden:
            return QB.formatBarTime(Date(timeIntervalSinceReferenceDate: x), style: timeAxisGranularity)
        }
    }

    func hoverValue(_ value: Double, name: String?) -> String {
        let formatted: String
        switch yAxis {
        case .percent: formatted = QB.pct(value, digits: 2)
        case .multiple: formatted = QB.num(value) + "×"
        case .fixed2: formatted = QB.num(value)
        }
        if lines.count > 1, let name { return name + " " + formatted }
        return formatted
    }

    init(lines: [Line] = [], area: Area? = nil, bars: [Bar] = [], rule: Rule? = nil,
         xBand: ClosedRange<Double>? = nil, xAxis: XAxis = .time, yAxis: YAxis,
         timeAxisGranularity: QB.BarTimeStyle = .date, includesZero: Bool = false, barInterval: Double? = nil, accessibilityContext: [String] = []) {
        self.lines = lines
        self.area = area
        self.bars = bars
        self.rule = rule.flatMap { $0.y.isFinite ? $0 : nil }
        self.xBand = xBand
        self.xAxis = xAxis
        self.timeAxisGranularity = timeAxisGranularity
        self.yAxis = yAxis
        self.includesZero = includesZero
        self.barInterval = barInterval
        hasAnnotations = bars.contains { $0.annotation != nil }

        var first: Double?, last: Double?
        var minX = Double.infinity, maxX = -Double.infinity
        var minY = Double.infinity, maxY = -Double.infinity
        func include(_ point: Point) {
            guard point.isFinite else { return }
            if point.x < minX { first = point.y }
            if point.x >= maxX { last = point.y }
            minX = min(minX, point.x)
            maxX = max(maxX, point.x)
            minY = min(minY, point.y)
            maxY = max(maxY, point.y)
        }
        for line in lines { line.points.forEach(include) }
        area?.points.forEach(include)
        bars.forEach { include($0.point) }

        guard let first, let last else {
            xDomain = nil
            yDomain = 0...1
            accessibilityValue = "—"
            return
        }
        var summary = accessibilityContext + [
            (String(localized: "开始"), first), (String(localized: "结束"), last),
            (String(localized: "低"), minY), (String(localized: "高"), maxY),
        ].map { "\($0.0) \(yAxis.label($0.1))" }
        if let rule = self.rule { summary.append("\(String(localized: "均值")) \(yAxis.label(rule.y))") }
        accessibilityValue = summary.joined(separator: ", ")

        switch xAxis {
        case .categories(let labels): xDomain = -0.5...max(0.5, Double(labels.count) - 0.5)
        case .time, .hidden:
            let padding = barInterval.map { $0 / 2 } ?? (minX == maxX ? 43_200 : 0)
            xDomain = (minX - padding)...(maxX + padding)
        }
        if includesZero || area != nil || !bars.isEmpty {
            minY = min(0, minY)
            maxY = max(0, maxY)
        }
        if let rule, rule.y.isFinite {
            minY = min(minY, rule.y)
            maxY = max(maxY, rule.y)
        }
        if minY == maxY {
            let padding = max(0.5, abs(minY) * 0.01)
            minY = max(-Double.greatestFiniteMagnitude, minY - padding)
            maxY = min(Double.greatestFiniteMagnitude, maxY + padding)
        }
        yDomain = minY...maxY
    }
}

enum NativeChartMath {
    struct TimeTick: Equatable {
        let date: Date
        let showsMonth: Bool
    }

    static let utc = TimeZone(secondsFromGMT: 0)!
    private static let calendar: Calendar = {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = utc
        return calendar
    }()

    static func niceTicks(min lower: Double, max upper: Double, desired: Int) -> [Double] {
        guard lower.isFinite, upper.isFinite, upper >= lower, desired >= 2 else { return [] }
        guard lower < upper else { return [lower] }
        let limit = min(desired, 12)
        let intervals = Double(limit - 1)
        let target = (upper - lower).isFinite ? (upper - lower) / intervals : upper / intervals - lower / intervals
        let power = pow(10, floor(log10(target)))
        guard power.isFinite, power > 0 else { return [lower, upper] }
        let unit = [1.0, 2, 2.5, 5, 10].first { $0 >= target / power } ?? 10
        let step = unit * power
        guard step.isFinite else { return [lower, upper] }
        let first = ceil(lower / step - 1e-10)
        let candidates = (0..<limit).map { (first + Double($0)) * step }
        let ticks = candidates.filter { $0.isFinite && $0 >= lower - step * 1e-10 && $0 <= upper + step * 1e-10 }
        return ticks.count >= 2 ? ticks : [lower, upper]
    }

    static func timeTicks(domain: ClosedRange<Date>, plotWidth: CGFloat, minSpacing: CGFloat = 56) -> [TimeTick] {
        let start = domain.lowerBound
        let span = domain.upperBound.timeIntervalSince(start)
        guard span.isFinite, plotWidth.isFinite, plotWidth > 0, minSpacing > 0,
              let monthStart = calendar.dateInterval(of: .month, for: start)?.start else { return [] }
        let components = calendar.dateComponents([.year, .month], from: monthStart)
        guard let year = components.year, let month = components.month else { return [] }
        let monthIndex = year * 12 + month - 1
        let limit = min(12, max(1, Int(min(plotWidth / minSpacing, 12))))

        // Align to calendar boundaries and check real distances, including leap years and short months.
        for step in [1, 3, 6, 12, 24, 36, 60, 120] {
            var offset = (step - monthIndex % step) % step
            var dates: [Date] = []
            while dates.count <= limit,
                  let date = calendar.date(byAdding: .month, value: offset, to: monthStart), date <= domain.upperBound {
                if date >= start { dates.append(date) }
                offset += step
            }
            let gaps = zip(dates, dates.dropFirst())
            if dates.count <= limit, gaps.allSatisfy({ span > 0 && $1.timeIntervalSince($0) / span * plotWidth >= minSpacing }) {
                if dates.isEmpty { break }
                return dates.map { TimeTick(date: $0, showsMonth: step < 12) }
            }
        }
        return [TimeTick(date: start.addingTimeInterval(span / 2), showsMonth: span < 31_536_000)]
    }

    /// Points arrive in x order. An invalid point starts a new subpath even within a single pixel column.
    static func decimate(points: [NativeChartModel.Point], toColumns columns: Int,
                         domain: ClosedRange<Double>? = nil) -> [[NativeChartModel.Point]] {
        guard columns > 0 else { return [] }
        let range: ClosedRange<Double>
        if let domain {
            range = domain
        } else if let first = points.first(where: \.isFinite), let last = points.last(where: \.isFinite) {
            range = first.x...last.x
        } else {
            return []
        }
        typealias Sample = (index: Int, segment: Int)
        var column: Int?
        var low: Sample?, high: Sample?
        var segment = 0
        var lastSegment: Int?
        var paths: [[NativeChartModel.Point]] = []

        func append(_ sample: Sample) {
            if sample.segment != lastSegment {
                paths.append([])
                lastSegment = sample.segment
            }
            paths[paths.count - 1].append(points[sample.index])
        }
        func flush() {
            guard let low, let high else { return }
            if low.index <= high.index {
                append(low)
                if high.index != low.index { append(high) }
            } else {
                append(high)
                append(low)
            }
        }

        for (index, point) in points.enumerated() {
            guard point.isFinite else {
                segment += 1
                continue
            }
            let projected = fraction(point.x, in: range)
            let nextColumn = min(columns - 1, Int(projected * Double(columns)))
            let sample = (index, segment)
            if nextColumn != column {
                flush()
                column = nextColumn
                low = sample
                high = sample
            } else if let minimum = low, let maximum = high {
                if point.y < points[minimum.index].y { low = sample }
                if point.y >= points[maximum.index].y { high = sample }
            }
        }
        flush()
        return paths
    }

    static func nearestIndex<C: RandomAccessCollection>(xs: C, to target: Double) -> Int? where C.Element == Double, C.Index == Int {
        guard !xs.isEmpty, target.isFinite else { return nil }
        var low = xs.startIndex, high = xs.endIndex - 1
        while low < high {
            let mid = low + (high - low) / 2
            if xs[mid] < target { low = mid + 1 } else { high = mid }
        }
        if low > xs.startIndex, target - xs[low - 1] < xs[low] - target { return low - 1 }
        return low
    }

    static func fraction(_ value: Double, in domain: ClosedRange<Double>) -> Double {
        let low = domain.lowerBound, high = domain.upperBound
        guard low < high else { return 0.5 }
        guard value > low else { return 0 }
        guard value < high else { return 1 }
        let span = high - low
        return span.isFinite ? (value - low) / span : (value / 2 - low / 2) / (high / 2 - low / 2)
    }
}

/// Shared by the marks and the separate hover layer so their projections always coincide.
struct NativeChartPlot {
    let rect: CGRect
    let model: NativeChartModel

    init(size: CGSize, model: NativeChartModel) {
        self.model = model
        let top: CGFloat = model.hasAnnotations ? 20 : 8
        let bottom: CGFloat = (model.xAxis == .hidden ? 8 : 22) + (model.hasAnnotations ? 16 : 0)
        rect = CGRect(x: 8, y: top, width: max(0, size.width - 60), height: max(0, size.height - top - bottom))
    }

    func x(_ value: Double) -> CGFloat {
        guard let domain = model.xDomain else { return rect.midX }
        return rect.minX + NativeChartMath.fraction(value, in: domain) * rect.width
    }

    func y(_ value: Double) -> CGFloat {
        rect.maxY - NativeChartMath.fraction(value, in: model.yDomain) * rect.height
    }

    func value(atX position: CGFloat) -> Double? {
        guard let domain = model.xDomain, rect.width > 0 else { return nil }
        let fraction = min(1, max(0, (position - rect.minX) / rect.width))
        return (1 - fraction) * domain.lowerBound + fraction * domain.upperBound
    }

    static func readoutX(cursorX: CGFloat, width: CGFloat, in rect: CGRect) -> CGFloat? {
        guard width <= rect.width else { return nil }
        let preferred = cursorX < rect.midX ? cursorX + 12 : cursorX - 12 - width
        return min(rect.maxX - width, max(rect.minX, preferred))
    }
}

struct NativeChart: View, Equatable {
    let model: NativeChartModel
    let title: String
    @Environment(\.locale) private var locale

    var body: some View {
        Canvas { context, size in
            let plot = NativeChartPlot(size: size, model: model)
            guard !plot.rect.isEmpty else { return }
            drawAxes(context, plot: plot, size: size)
            if model.xDomain != nil { drawMarks(context, plot: plot) }
        }
        .overlay { Readout(chart: self, pointer: pointer) }
        .contentShape(Rectangle())
        .onContinuousHover(perform: pointer.update)
        .onChange(of: model) { _, _ in pointer.update(.ended) }
        .accessibilityElement()
        .accessibilityLabel(Text(verbatim: title))
        .accessibilityValue(Text(verbatim: model.accessibilityValue))
    }

    @Observable final class Pointer {
        private(set) var location: CGPoint?

        func update(_ phase: HoverPhase) {
            switch phase {
            case .active(let point): location = point
            case .ended: location = nil
            }
        }
    }

    @State private var pointer: Pointer

    init(model: NativeChartModel, title: String, pointer: Pointer = Pointer()) {
        self.model = model
        self.title = title
        _pointer = State(initialValue: pointer)
    }

    nonisolated static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.title == rhs.title && lhs.model == rhs.model
    }

    // Read the pointer only in this overlay, leaving the marks and layout untouched.
    private struct Readout: View {
        let chart: NativeChart
        let pointer: Pointer

        var body: some View {
            let location = pointer.location
            Canvas { context, size in
                guard let location else { return }
                let plot = NativeChartPlot(size: size, model: chart.model)
                guard plot.rect.contains(location), let value = plot.value(atX: location.x) else { return }
                chart.drawReadout(context, plot: plot, value: value, cursorX: location.x)
            }
            .allowsHitTesting(false)
            .accessibilityHidden(true)
        }
    }

    private func drawReadout(_ context: GraphicsContext, plot: NativeChartPlot, value: Double, cursorX: CGFloat) {
        typealias Point = NativeChartModel.Point
        var marks: [(point: Point, color: Color, name: String?)] = []
        if let index = NativeChartMath.nearestIndex(xs: model.bars.lazy.map { $0.point.x }, to: value) {
            let bar = model.bars[index]
            guard bar.point.isFinite else { return }
            let width = barWidth(plot: plot)
            let y = plot.y(bar.point.y), baseline = plot.y(0)
            let rect = CGRect(x: plot.x(bar.point.x) - width / 2, y: min(y, baseline),
                              width: width, height: abs(y - baseline))
            context.stroke(Path(roundedRect: rect, cornerRadius: bar.radius), with: .color(.primary), lineWidth: 1)
            marks.append((bar.point, bar.color, nil))
        }
        for line in model.lines {
            guard let index = NativeChartMath.nearestIndex(xs: line.points.lazy.map { $0.x }, to: value),
                  line.points[index].isFinite else { continue }
            marks.append((line.points[index], line.color, line.name))
        }
        guard let nearest = marks.min(by: { abs($0.point.x - value) < abs($1.point.x - value) }) else { return }
        let x = plot.x(nearest.point.x)
        segment(context, from: CGPoint(x: x, y: plot.rect.minY), to: CGPoint(x: x, y: plot.rect.maxY), opacity: 0.25)
        let snapped = marks.filter { $0.point.x == nearest.point.x }
        for mark in snapped {
            let dot = CGRect(x: x - 3, y: plot.y(mark.point.y) - 3, width: 6, height: 6)
            context.fill(Path(ellipseIn: dot), with: .color(mark.color))
        }

        guard let heading = model.hoverHeading(at: nearest.point.x) else { return }
        var rows = [Text(verbatim: heading)]
        for offset in stride(from: 0, to: min(snapped.count, 6), by: 2) {
            var row = AttributedString()
            for (point, color, name) in snapped.dropFirst(offset).prefix(2) {
                var dot = AttributedString("  ●")
                dot.foregroundColor = color
                row.append(dot)
                row.append(AttributedString(" " + model.hoverValue(point.y, name: name)))
            }
            rows.append(Text(row))
        }
        let labels = rows.map { context.resolve($0.font(.caption.monospacedDigit())) }
        let unconstrained = CGSize(width: CGFloat.infinity, height: CGFloat.infinity)
        let width = (labels.map { $0.measure(in: unconstrained).width }.max() ?? 0) + 12
        let height = CGFloat(labels.count * 16 + 8)
        guard height + 2 <= plot.rect.height,
              let boxX = NativeChartPlot.readoutX(cursorX: cursorX, width: width, in: plot.rect) else { return }
        let box = CGRect(x: boxX, y: plot.rect.minY + 2, width: width, height: height)
        context.fill(Path(roundedRect: box, cornerRadius: 6), with: .color(Color(nsColor: .windowBackgroundColor).opacity(0.95)))
        for (index, label) in labels.enumerated() {
            context.draw(label, at: CGPoint(x: box.maxX - 6, y: box.minY + 12 + CGFloat(index * 16)), anchor: .trailing)
        }
    }

    private func drawAxes(_ context: GraphicsContext, plot: NativeChartPlot, size: CGSize) {
        let rect = plot.rect
        segment(context, from: CGPoint(x: rect.minX, y: rect.maxY), to: CGPoint(x: rect.maxX, y: rect.maxY))
        segment(context, from: CGPoint(x: rect.maxX, y: rect.minY), to: CGPoint(x: rect.maxX, y: rect.maxY))
        let yTicks = NativeChartMath.niceTicks(min: model.yDomain.lowerBound, max: model.yDomain.upperBound, desired: 5)
        for value in yTicks {
            let y = plot.y(value)
            segment(context, from: CGPoint(x: rect.minX, y: y), to: CGPoint(x: rect.maxX, y: y))
            context.draw(label(model.yAxis.label(value), in: context), at: CGPoint(x: rect.maxX + 5, y: y), anchor: .leading)
        }
        guard let domain = model.xDomain else { return }
        var labelRight = -CGFloat.infinity
        func drawXLabel(_ value: String, at x: CGFloat) {
            let text = label(value, in: context)
            let halfWidth = text.measure(in: size).width / 2
            let center = min(size.width - halfWidth, max(halfWidth, x))
            guard center - halfWidth >= labelRight + 4 else { return }
            context.draw(text, at: CGPoint(x: center, y: size.height - 13))
            labelRight = center + halfWidth
        }
        switch model.xAxis {
        case .hidden: break
        case .categories(let labels):
            for (index, value) in labels.prefix(12).enumerated() {
                drawXLabel(value, at: plot.x(Double(index)))
            }
        case .time:
            let dates = Date(timeIntervalSinceReferenceDate: domain.lowerBound)...Date(timeIntervalSinceReferenceDate: domain.upperBound)
            for tick in NativeChartMath.timeTicks(domain: dates, plotWidth: rect.width) {
                var format = Date.FormatStyle.dateTime.locale(locale).year()
                format.timeZone = NativeChartMath.utc
                if tick.showsMonth { format = format.month(.abbreviated) }
                let x = plot.x(tick.date.timeIntervalSinceReferenceDate)
                segment(context, from: CGPoint(x: x, y: rect.minY), to: CGPoint(x: x, y: rect.maxY))
                drawXLabel(tick.date.formatted(format), at: x)
            }
        }
    }

    private func drawMarks(_ context: GraphicsContext, plot: NativeChartPlot) {
        let rect = plot.rect
        if let band = model.xBand {
            let left = plot.x(band.lowerBound), right = plot.x(band.upperBound)
            context.fill(Path(CGRect(x: left, y: rect.minY, width: right - left, height: rect.height)), with: .color(.primary.opacity(0.06)))
        }
        if let area = model.area {
            let path = seriesPath(area.points, plot: plot, baseline: plot.y(0))
            context.fill(path, with: .color(area.color))
        }
        if let rule = model.rule, rule.y.isFinite {
            let y = plot.y(rule.y)
            segment(context, from: CGPoint(x: rect.minX, y: y), to: CGPoint(x: rect.maxX, y: y),
                    opacity: 0.5, dash: rule.dash)
        }
        let baseline = plot.y(0)
        if !model.bars.isEmpty {
            let width = barWidth(plot: plot)
            for bar in model.bars where bar.point.isFinite {
                let x = plot.x(bar.point.x), y = plot.y(bar.point.y)
                let mark = CGRect(x: x - width / 2, y: min(y, baseline), width: width, height: abs(y - baseline))
                context.fill(Path(roundedRect: mark, cornerRadius: bar.radius), with: .color(bar.color))
                if let annotation = bar.annotation {
                    context.draw(label(annotation, in: context), at: CGPoint(x: x, y: y + (bar.point.y >= 0 ? -9 : 9)))
                }
            }
        }
        for line in model.lines {
            context.stroke(seriesPath(line.points, plot: plot), with: .color(line.color),
                           style: StrokeStyle(lineWidth: line.width, lineCap: .round, lineJoin: .round, dash: line.dash))
        }
    }

    private func seriesPath(_ points: [NativeChartModel.Point], plot: NativeChartPlot, baseline: CGFloat? = nil) -> Path {
        guard let domain = model.xDomain else { return Path() }
        let parts = NativeChartMath.decimate(points: points, toColumns: max(1, Int(plot.rect.width)), domain: domain)
        return Path { path in
            for part in parts {
                guard let first = part.first, let last = part.last else { continue }
                path.move(to: CGPoint(x: plot.x(first.x), y: baseline ?? plot.y(first.y)))
                for point in part { path.addLine(to: CGPoint(x: plot.x(point.x), y: plot.y(point.y))) }
                if let baseline {
                    path.addLine(to: CGPoint(x: plot.x(last.x), y: baseline))
                    path.closeSubpath()
                } else if part.count == 1 {
                    path.addLine(to: CGPoint(x: plot.x(first.x) + 0.01, y: plot.y(first.y)))
                }
            }
        }
    }

    private func barWidth(plot: NativeChartPlot) -> CGFloat {
        if let interval = model.barInterval, let domain = model.xDomain {
            return min(36, max(1, plot.rect.width * interval / (domain.upperBound - domain.lowerBound) * 0.82))
        }
        return min(56, max(1, plot.rect.width / CGFloat(model.bars.count) * 0.65))
    }

    private func label(_ text: String, in context: GraphicsContext) -> GraphicsContext.ResolvedText {
        context.resolve(Text(verbatim: text).font(.caption.monospacedDigit()).foregroundStyle(.secondary))
    }

    private func segment(_ context: GraphicsContext, from a: CGPoint, to b: CGPoint,
                         opacity: Double = 0.10, dash: [CGFloat] = []) {
        let path = Path { path in
            path.move(to: a)
            path.addLine(to: b)
        }
        context.stroke(path, with: .color(.primary.opacity(opacity)), style: StrokeStyle(lineWidth: 1, dash: dash))
    }
}
