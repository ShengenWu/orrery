import SwiftUI

struct MonthlyReturnsTableModel {
    struct Cell {
        let value: Double?
        var partial = false

        func color(mode: PriceColorMode, maximum: Double) -> Color {
            guard let value, maximum > 0 else { return .clear }
            let direction = value >= 0 ? mode.gainColor : mode.lossColor
            return direction.opacity(Self.opacity(value: value, maximum: maximum))
        }

        static func opacity(value: Double, maximum: Double) -> Double {
            maximum > 0 ? min(abs(value) / maximum, 1) * 0.85 : 0
        }
    }

    struct Row: Identifiable {
        let year: Int
        let months: [Cell]
        let annual: Cell

        var id: Int { year }
    }

    let rows: [Row]
    let maximum: Double

    init(months: [RunAnalytics.MonthlyReturn]) {
        let byYear = Dictionary(grouping: months.filter { (1...12).contains($0.month) }, by: \.year)
        rows = byYear.keys.sorted().map { year in
            var cells = Array(repeating: Cell(value: nil), count: 12)
            for month in byYear[year, default: []] where month.bars > 0 {
                cells[month.month - 1] = Cell(value: month.strategyReturn, partial: month.partial)
            }
            let returns = cells.compactMap(\.value)
            let annual = returns.isEmpty ? nil : returns.reduce(1) { $0 * (1 + $1) } - 1
            return Row(year: year, months: cells, annual: Cell(value: annual))
        }
        maximum = rows.flatMap { $0.months + [$0.annual] }.compactMap(\.value).map(abs).max() ?? 0
    }
}

struct MonthlyReturnsTable: View {
    let model: MonthlyReturnsTableModel
    let priceColorMode: PriceColorMode

    var body: some View {
        Grid(horizontalSpacing: 4, verticalSpacing: 4) {
            GridRow {
                Color.clear
                    .frame(width: 34, height: 1)
                    .accessibilityHidden(true)
                ForEach(1...12, id: \.self) { month in
                    Text("\(month)月")
                        .foregroundStyle(.secondary)
                        .frame(minWidth: 0, maxWidth: .infinity)
                }
                Text("全年")
                    .fontWeight(.semibold)
                    .frame(minWidth: 0, maxWidth: .infinity)
            }
            ForEach(model.rows) { row in
                GridRow {
                    Text(verbatim: String(row.year))
                        .foregroundStyle(.secondary)
                        .frame(width: 34, alignment: .leading)
                    ForEach(row.months.indices, id: \.self) { index in
                        cell(row.months[index])
                    }
                    cell(row.annual).fontWeight(.semibold)
                }
            }
        }
        .font(.callout.monospacedDigit())
        .lineLimit(1)
        .minimumScaleFactor(0.55)
    }

    private func cell(_ cell: MonthlyReturnsTableModel.Cell) -> some View {
        let value = cell.value.map { QB.signedPct($0, digits: 1) } ?? "—"
        return Text(verbatim: value)
            .frame(minWidth: 0, maxWidth: .infinity, minHeight: 27)
            .background(cell.color(mode: priceColorMode, maximum: model.maximum), in: RoundedRectangle(cornerRadius: 5))
            .overlay(alignment: .topTrailing) {
                if cell.partial {
                    Path { path in
                        path.move(to: .zero)
                        path.addLine(to: CGPoint(x: 5, y: 0))
                        path.addLine(to: CGPoint(x: 5, y: 5))
                        path.closeSubpath()
                    }
                    .fill(.secondary.opacity(0.48))
                    .frame(width: 5, height: 5)
                    .padding(2)
                    .accessibilityHidden(true)
                }
            }
            .accessibilityLabel(cell.partial ? String(localized: "\(value)，非完整月份") : value)
    }
}
