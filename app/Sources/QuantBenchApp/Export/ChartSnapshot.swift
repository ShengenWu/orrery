import AppKit
import SwiftUI

@MainActor
enum ChartSnapshot {
    enum Kind: Hashable {
        case equity, drawdown, exposure, rolling
    }

    static func render(
        _ report: StrategyExport, data: StrategyExportData, timezone: String,
        priceColorMode: PriceColorMode, bundle: Bundle = .main
    ) throws -> [Kind: Data] {
        var images: [Kind: Data] = [:]
        let style = QB.BarTimeStyle(timeframe: data.summary.timeframe, timezone: timezone)
        for section in report.sections {
            guard let kind = section.chart else { continue }
            let model = model(kind, data: data, style: style, priceColorMode: priceColorMode)
            guard model.xDomain != nil else { continue }
            let view = VStack(alignment: .leading, spacing: 10) {
                legend(kind, model: model, bundle: bundle)
                NativeChart(model: model, title: section.title)
                    .frame(height: 220)
            }
            .padding(12)
            .frame(width: 868)
            .background(Color.white)
            .environment(\.colorScheme, .light)
            let renderer = ImageRenderer(content: view)
            renderer.scale = 2
            guard let image = renderer.cgImage,
                  let png = NSBitmapImageRep(cgImage: image).representation(using: .png, properties: [:]) else {
                throw StrategyExportError.chartRendering
            }
            images[kind] = png
        }
        return images
    }

    static func model(
        _ kind: Kind, data: StrategyExportData, style: QB.BarTimeStyle, priceColorMode: PriceColorMode
    ) -> NativeChartModel {
        func points(_ keyPath: KeyPath<EquityPoint, Double>) -> [NativeChartModel.Point] {
            data.equity.compactMap { point in
                QB.date(point.date).map { .init(date: $0, value: point[keyPath: keyPath]) }
            }
        }
        switch kind {
        case .equity:
            return NativeChartModel(lines: [
                .init(points: points(\.benchmarkEquity), color: QB.benchmark, width: 1.2, dash: [4, 3]),
                .init(points: points(\.equity), color: QB.strategy, width: 2)
            ], yAxis: .multiple, timeAxisGranularity: style)
        case .drawdown:
            let series = points(\.drawdown)
            let color = priceColorMode.lossColor
            return NativeChartModel(lines: [.init(points: series, color: color, width: 1.2)],
                                    area: .init(points: series, color: color.opacity(0.25)),
                                    yAxis: .percent(digits: 0), timeAxisGranularity: style, includesZero: true)
        case .exposure:
            return StrategyExposurePanel.chart(points: data.equity, barTimeStyle: style)
        case .rolling:
            let rolling = data.analytics.rolling
            let series = zip(rolling.dates, rolling.sharpe).compactMap { day, value in
                QB.date(day).map { NativeChartModel.Point(date: $0, value: value ?? .nan) }
            }
            return NativeChartModel(lines: [.init(points: series, color: priceColorMode.gainColor, width: 1.6)],
                                    rule: .init(y: 0, dash: [3, 3]), yAxis: .fixed2,
                                    timeAxisGranularity: style, includesZero: true)
        }
    }

    @ViewBuilder
    private static func legend(_ kind: Kind, model: NativeChartModel, bundle: Bundle) -> some View {
        switch kind {
        case .equity:
            HStack(spacing: 14) {
                LegendItem(label: String(localized: "策略曲线", bundle: bundle), color: QB.strategy)
                LegendItem(label: String(localized: "基准", bundle: bundle), color: QB.benchmark, dashed: true)
            }
        case .exposure:
            HStack(spacing: 14) {
                LegendItem(label: String(localized: "总仓位", bundle: bundle), color: Color(nsColor: .systemBlue))
                if let net = model.lines.first {
                    LegendItem(label: String(localized: "净敞口", bundle: bundle), color: net.color)
                }
            }
        case .drawdown, .rolling:
            EmptyView()
        }
    }
}
