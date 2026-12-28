import SwiftUI

struct HorizonStrip: View {
    let batch: FactorHorizonBatch
    let selectedDays: Int
    let onSelect: (Int) -> Void
    @Environment(\.factorPageBundle) private var bundle

    private var largestRankIc: Double {
        batch.horizons.compactMap(\.rankIc).map(abs).max() ?? 0
    }

    var body: some View {
        let maxRankIc = largestRankIc
        HStack(spacing: 8) {
            ForEach(FactorHorizonBatch.days, id: \.self) { days in
                let row = batch.horizon(days)
                let available = row != nil && row?.error == nil
                let isSelected = days == selectedDays
                let rankIc = available ? row?.rankIc : nil
                let rankColor = rankIc.map(QB.signColor) ?? .secondary
                let select = { onSelect(days) }
                let button = Button(action: select) {
                    VStack(alignment: .leading, spacing: 5) {
                        HStack(spacing: 4) {
                            Text("\(days) 日", bundle: bundle).font(.callout.weight(.medium))
                            Spacer(minLength: 0)
                            if available {
                                let turnover = row?.turnover.map { QB.pct($0, digits: 1) } ?? "—"
                                Text("换手 \(turnover)", bundle: bundle).font(.caption).foregroundStyle(.secondary)
                            }
                        }
                        HStack(alignment: .firstTextBaseline, spacing: 6) {
                            Text(rankIc.map { String(format: "%+.3f", $0) } ?? "—")
                                .font(.headline)
                                .foregroundStyle(rankColor)
                            if available {
                                let icir = row?.rankIcir.map { String(format: "%.2f", $0) } ?? "—"
                                Text("ICIR \(icir)").font(.caption).foregroundStyle(.secondary)
                            }
                        }
                        GeometryReader { geometry in
                            let fraction = maxRankIc > 0 ? abs(rankIc ?? 0) / maxRankIc : 0
                            RoundedRectangle(cornerRadius: 1.5)
                                .fill(.quaternary)
                                .overlay(alignment: .leading) {
                                    RoundedRectangle(cornerRadius: 1.5)
                                        .fill(rankColor)
                                        .frame(width: geometry.size.width * fraction)
                                }
                        }
                        .frame(height: 3)
                        .accessibilityHidden(true)
                    }
                    .monospacedDigit()
                    .lineLimit(1)
                    .minimumScaleFactor(0.7)
                    .padding(8)
                    .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .leading)
                    .background(isSelected ? Color.accentColor.opacity(0.12) : .clear,
                                in: RoundedRectangle(cornerRadius: 8))
                    .overlay {
                        RoundedRectangle(cornerRadius: 8)
                            .strokeBorder(isSelected ? Color.accentColor : Color.primary.opacity(0.1))
                            .allowsHitTesting(false)
                    }
                    .contentShape(.rect)
                }
                .buttonStyle(.plain)
                .disabled(!available)
                .accessibilityIdentifier("factor-horizon-\(days)")
                .accessibilityAddTraits(isSelected ? .isSelected : [])
#if DEBUG
                .layoutProbe("factor-horizon-\(days)", selected: isSelected ? String(days) : nil,
                             value: available ? Binding(get: { Double(days) }, set: { _ in select() }) : nil)
#endif

                if row?.isPrimary == true {
                    button.help("计入试错")
                } else {
                    button
                }
            }
        }
        .frame(height: 58)
    }
}
