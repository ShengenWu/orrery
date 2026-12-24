import SwiftUI

/// Series colors for side-by-side views, in list order.
enum ComparePalette {
    static let colors: [Color] = [
        Color(red: 0.36, green: 0.55, blue: 1.00),
        Color(red: 1.00, green: 0.62, blue: 0.30),
        Color(red: 0.30, green: 0.78, blue: 0.55),
        Color(red: 0.86, green: 0.42, blue: 0.86),
        Color(red: 0.95, green: 0.80, blue: 0.30),
        Color(red: 0.36, green: 0.80, blue: 0.90),
        Color(red: 0.95, green: 0.45, blue: 0.45),
        Color(red: 0.62, green: 0.62, blue: 0.68),
    ]

    static func color(_ i: Int) -> Color { colors[i % colors.count] }
}

// MARK: - 因子相关性

/// Several factors selected: value correlation and Rank IC correlation, as matrices.
struct FactorCompareView: View {
    @EnvironmentObject var appState: AppState
    @AppStorage("priceColorMode") private var priceColorRaw: String = PriceColorMode.greenUp.rawValue

    private var remainingFactors: [FactorSpec] {
        appState.factors.filter { !appState.compareFactorIds.contains($0.id) }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 20) {
            compareChips
            if let err = appState.factorCorrError {
                Label(err, systemImage: "exclamationmark.triangle")
                    .foregroundStyle(QB.statusError)
                    .textSelection(.enabled)
            } else if let c = appState.factorCorr, c.factorIds == appState.compareFactorIds {
                Group {
                    HStack(spacing: 8) {
                        FactTag(text: "\(c.window.first ?? "") – \(c.window.last ?? "")")
                        FactTag(text: String(localized: "\(c.forwardDays) 日"))
                        FactTag(text: String(localized: "\(c.sampleDates) 个截面"))
                    }
                    VStack(alignment: .leading, spacing: 10) {
                        Text("Rank IC").font(.headline)
                        rankIcRow(c)
                    }
                    HStack(alignment: .top, spacing: 16) {
                        matrixCard(String(localized: "因子值相关"), c.valueCorr, ids: c.factorIds)
                        matrixCard(String(localized: "Rank IC 相关"), c.icCorr, ids: c.factorIds)
                    }
                }
                .opacity(appState.isCorrelating ? 0.5 : 1)
            } else {
                ProgressView()
                    .frame(maxWidth: .infinity)
                    .padding(.vertical, 60)
            }
        }
    }

    private func name(_ id: String) -> String {
        appState.factors.first(where: { $0.id == id })?.name ?? id
    }

    private var compareChips: some View {
        HStack(spacing: 8) {
            ForEach(Array(appState.compareFactorIds.enumerated()), id: \.element) { i, id in
                CompareItemChip(title: name(id), color: ComparePalette.color(i)) {
                    appState.toggleCompareFactor(id)
                }
            }
            if !remainingFactors.isEmpty {
                Menu {
                    ForEach(remainingFactors) { f in
                        Button(f.name) { appState.toggleCompareFactor(f.id) }
                    }
                } label: {
                    Image(systemName: "plus")
                        .font(.callout.weight(.medium))
                        .padding(.horizontal, 8)
                        .padding(.vertical, 4)
                }
                .menuStyle(.borderlessButton)
                .fixedSize()
                .background(.fill.quaternary, in: RoundedRectangle(cornerRadius: 5))
            }
        }
    }

    private func rankIcRow(_ c: FactorCorrelation) -> some View {
        LazyVGrid(columns: [GridItem(.adaptive(minimum: 170), spacing: 10)], spacing: 10) {
            ForEach(Array(c.factorIds.enumerated()), id: \.offset) { i, id in
                let v = i < c.meanRankIc.count ? c.meanRankIc[i] : 0
                MetricTile(label: name(id), value: String(format: "%+.3f", v), color: QB.signColor(v))
            }
        }
    }

    private func matrixCard(_ title: String, _ m: [[Double?]], ids: [String]) -> some View {
        VStack(alignment: .leading, spacing: 12) {
            Text(title).font(.headline)
            Grid(horizontalSpacing: 4, verticalSpacing: 4) {
                GridRow {
                    Color.clear.gridCellUnsizedAxes([.horizontal, .vertical])
                    ForEach(Array(ids.enumerated()), id: \.offset) { j, _ in
                        Text("\(j + 1)")
                            .font(.caption.monospacedDigit())
                            .foregroundStyle(.secondary)
                    }
                }
                ForEach(Array(ids.enumerated()), id: \.offset) { i, id in
                    GridRow {
                        Text("\(i + 1)  \(name(id))")
                            .font(.callout)
                            .lineLimit(1)
                            .truncationMode(.tail)
                            .frame(maxWidth: 170, alignment: .leading)
                        ForEach(0..<ids.count, id: \.self) { j in
                            cell(i < m.count && j < m[i].count ? m[i][j] : nil, diagonal: i == j)
                        }
                    }
                }
            }
        }
        .padding(16)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(.fill.quinary, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
    }

    private func cell(_ v: Double?, diagonal: Bool) -> some View {
        let text = v.map { String(format: "%.2f", $0) } ?? "—"
        let tint: Color = (v ?? 0) >= 0 ? QB.strategy : QB.loss
        let strength = diagonal ? 0.08 : min(1, abs(v ?? 0)) * 0.75
        return Text(text)
            .font(.callout.monospacedDigit())
            .foregroundStyle(diagonal ? .secondary : .primary)
            .frame(width: 52, height: 30)
            .background(tint.opacity(strength), in: RoundedRectangle(cornerRadius: 5, style: .continuous))
    }
}

// MARK: - 多次运行对比

/// Several runs selected: their out-of-sample curves on a shared start, and their numbers in one table.
struct RunCompareView: View {
    @EnvironmentObject var appState: AppState
    @AppStorage("priceColorMode") private var priceColorRaw: String = PriceColorMode.greenUp.rawValue

    @State private var hasBenchmark = false
    @State private var equityChart = NativeChartModel(yAxis: .fixed2)

    private var runs: [BacktestRunSummary] {
        appState.compareRunIds.compactMap { id in appState.runs.first(where: { $0.runId == id }) }
    }

    private var remainingRuns: [BacktestRunSummary] {
        appState.runs.filter { !appState.compareRunIds.contains($0.runId) }
    }

    private func effectiveWindow(_ run: BacktestRunSummary) -> [String] {
        if let oos = run.window?.outOfSample, oos.count == 2, !oos[0].isEmpty {
            return oos
        }
        return run.window?.inSample ?? []
    }

    /// Latest out-of-sample (or single-window) start among the runs: every curve is rebased to 1 there.
    private var commonStart: String? {
        runs.compactMap { effectiveWindow($0).first }.filter { !$0.isEmpty }.max()
    }

    private struct ChartInput: Equatable {
        let start: String?
        let names: [String]
        let benchmarks: [String?]
        let firstWindow: [String]
        let curves: [[EquityPoint]?]
        let barTimeStyle: QB.BarTimeStyle
    }

    static func benchmarkLine(ids: [String?], curve: [EquityPoint]?, window: [String],
                              start: String?) -> NativeChartModel.Line? {
        guard let id = ids.first ?? nil, !id.isEmpty, ids.allSatisfy({ $0 == id }),
              let curve, let start, window.count == 2, !window[0].isEmpty else { return nil }
        let rows = curve.filter { $0.date >= max(start, window[0]) && $0.date <= window[1] }
        guard let base = rows.first?.benchmarkEquity, base.isFinite, base > 0 else { return nil }
        let points = rows.compactMap { row -> NativeChartModel.Point? in
            guard let date = QB.date(row.date), row.benchmarkEquity.isFinite else { return nil }
            return .init(date: date, value: row.benchmarkEquity / base)
        }
        guard !points.isEmpty else { return nil }
        return .init(points: points, color: .secondary, width: 1, dash: [4, 3], name: String(localized: "基准"))
    }

    private func refreshChart(_ input: ChartInput) {
        var lines: [NativeChartModel.Line] = input.curves.enumerated().compactMap { index, curve in
            guard let curve, let start = input.start,
                  let base = curve.first(where: { $0.date >= start })?.equity,
                  base.isFinite, base > 0 else { return nil }
            let points = curve.compactMap { point -> NativeChartModel.Point? in
                guard point.date >= start, let date = QB.date(point.date) else { return nil }
                return .init(date: date, value: point.equity / base)
            }.sorted { $0.x < $1.x }
            return .init(points: points, color: ComparePalette.color(index), width: 1.6, name: input.names[index])
        }
        let benchmark = Self.benchmarkLine(ids: input.benchmarks, curve: input.curves.first ?? nil,
                                           window: input.firstWindow, start: input.start)
        hasBenchmark = benchmark != nil
        if let benchmark { lines.append(benchmark) }
        let series = String(localized: "运行") + " " + input.names.joined(separator: ", ")
        equityChart = NativeChartModel(lines: lines, yAxis: .fixed2,
                                       timeAxisGranularity: input.barTimeStyle, accessibilityContext: [series])
    }

    private var barTimeStyle: QB.BarTimeStyle {
        let zones = Set(runs.compactMap { run -> TimeZone? in
            let style = QB.BarTimeStyle(timeframe: run.timeframe, timezone: appState.sourceTimezone(run.sourceId))
            guard case .intraday(let zone) = style else { return nil }
            return zone
        })
        guard let zone = zones.first else { return .date }
        return .intraday(zones.count == 1 ? zone : TimeZone(secondsFromGMT: 0)!)
    }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 24) {
                HStack(alignment: .firstTextBaseline) {
                    Text("\(runs.count) 次运行").font(.largeTitle.weight(.semibold).monospacedDigit())
                    Spacer()
                    if let s = commonStart {
                        let label = QB.formatBarTime(s, style: barTimeStyle)
                        FactTag(text: String(localized: "\(label) 起"))
                    }
                }
                runChips
                curves
                table
            }
            .padding(.horizontal, 32)
            .padding(.vertical, 28)
            .frame(maxWidth: 1100, alignment: .leading)
            .frame(maxWidth: .infinity)
        }
        .onChange(of: ChartInput(start: commonStart, names: runs.map(\.strategyName),
                                 benchmarks: runs.map(\.benchmark), firstWindow: runs.first?.window?.outOfSample ?? [],
                                 curves: runs.map { appState.equityCurves[$0.runId] }, barTimeStyle: barTimeStyle),
                  initial: true) { _, input in
            refreshChart(input)
        }
    }

    private var curves: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                Text("样本外净值").font(.headline)
                if hasBenchmark {
                    LegendItem(label: String(localized: "基准"), color: .secondary, dashed: true)
                }
            }
            NativeChart(model: equityChart, title: String(localized: "样本外净值"))
                .equatable()
                .frame(height: 300)
        }
        .padding(16)
        .background(.fill.quinary, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
    }

    private struct Column {
        let title: String
        let value: (BacktestRunSummary) -> Double?
        let format: (Double) -> String
        var signed = false
        var color: Color = .primary
    }

    private var columns: [Column] {
        [
            Column(title: String(localized: "样本外年化"), value: { $0.metrics.outOfSample.cagr }, format: { QB.signedPct($0) }, signed: true),
            Column(title: String(localized: "超额"), value: { $0.metrics.outOfSample.cagr - $0.metrics.benchmarkOos.cagr }, format: { QB.signedPct($0) }, signed: true),
            Column(title: String(localized: "夏普"), value: { $0.metrics.outOfSample.sharpe }, format: { QB.num($0) }),
            Column(title: String(localized: "卡玛"), value: { $0.metrics.outOfSample.calmar }, format: { QB.num($0) }),
            Column(title: String(localized: "年化波动"), value: { $0.metrics.outOfSample.annualVol }, format: { QB.pct($0, digits: 1) }),
            Column(title: String(localized: "样本外最大回撤"), value: { $0.metrics.outOfSample.maxDd }, format: { QB.pct($0) }, color: QB.loss),
            Column(title: String(localized: "年化换手"), value: { $0.origin?.kind == "equity" ? nil : $0.metrics.full.turnoverAnnual }, format: { String(format: "%.1f×", $0) }),
            Column(title: String(localized: "样本内年化"), value: { $0.metrics.inSample.cagr }, format: { QB.signedPct($0) }, signed: true),
        ]
    }

    private var runChips: some View {
        HStack(spacing: 8) {
            ForEach(Array(runs.enumerated()), id: \.element.runId) { i, r in
                CompareItemChip(title: r.strategyName, color: ComparePalette.color(i)) {
                    appState.toggleCompareRun(r.runId)
                }
            }
            if !remainingRuns.isEmpty {
                Menu {
                    ForEach(remainingRuns) { r in
                        Button("\(r.strategyName) (\(QB.signedPct(r.metrics.outOfSample.cagr, digits: 1)))") {
                            appState.toggleCompareRun(r.runId)
                        }
                    }
                } label: {
                    Image(systemName: "plus")
                        .font(.callout.weight(.medium))
                        .padding(.horizontal, 8)
                        .padding(.vertical, 4)
                }
                .menuStyle(.borderlessButton)
                .fixedSize()
                .background(.fill.quaternary, in: Capsule())
            }
        }
    }

    private var table: some View {
        let columns = columns
        return Grid(alignment: .leading, horizontalSpacing: 12, verticalSpacing: 10) {
            GridRow {
                Text(verbatim: "")
                ForEach(columns.indices, id: \.self) { index in
                    Text(columns[index].title).foregroundStyle(.secondary).gridColumnAlignment(.trailing)
                }
            }
            .font(.callout)
            Divider().gridCellUnsizedAxes(.horizontal)
            ForEach(Array(runs.enumerated()), id: \.element.runId) { i, run in
                GridRow {
                    HStack(spacing: 8) {
                        Circle().fill(ComparePalette.color(i)).frame(width: 9, height: 9)
                        VStack(alignment: .leading, spacing: 1) {
                            Text(verbatim: run.strategyName).lineLimit(1)
                            Text(span(effectiveWindow(run)))
                                .font(.caption.monospacedDigit())
                                .foregroundStyle(.secondary)
                        }
                    }
                    .frame(maxWidth: 300, alignment: .leading)
                    ForEach(columns.indices, id: \.self) { index in
                        let c = columns[index]
                        let v = c.value(run)
                        Text(v.map(c.format) ?? "—")
                            .monospacedDigit()
                            .foregroundStyle(c.signed ? QB.signColor(v ?? 0) : c.color)
                    }
                }
            }
        }
        .padding(16)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(.fill.quinary, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
    }

    private func span(_ w: [String]) -> String {
        w.count == 2 ? "\(w[0]) – \(w[1])" : w.joined(separator: " – ")
    }
}
