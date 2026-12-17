import SwiftUI

/// Every run in order, with what changed, who ran it, what it derived from,
/// and how many times its out-of-sample window has been looked at.
struct LineageView: View {
    @EnvironmentObject var appState: AppState

    var body: some View {
        if appState.runs.isEmpty {
            ContentUnavailableView("还没有实验记录", systemImage: "clock.arrow.circlepath",
                                   description: Text("每次回测都会记录在这里，包括改动说明、父实验和样本外查看次数。"))
        } else {
            List(selection: Binding(
                get: { appState.selectedRunId },
                set: { id in
                    guard let id else { return }
                    appState.selectedRunId = id
                    Task {
                        await appState.loadEquity(runId: id)
                        await appState.loadChart()
                    }
                }
            )) {
                ForEach(appState.runs) { run in
                    LineageRow(run: run, parentName: parentName(of: run))
                        .tag(run.runId)
                }
            }
            .listStyle(.inset)
        }
    }

    private func parentName(of run: BacktestRunSummary) -> String? {
        guard let pid = run.parentRunId else { return nil }
        return appState.runs.first(where: { $0.runId == pid })?.strategyName ?? pid
    }
}

private struct LineageRow: View {
    let run: BacktestRunSummary
    let parentName: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(alignment: .firstTextBaseline, spacing: 10) {
                Text(run.strategyName).font(.headline)
                VerdictLabel(verdict: run.verdict)
                Spacer()
                Text(QB.signedPct(run.metrics.outOfSample.cagr))
                    .font(.callout.monospacedDigit())
                    .foregroundStyle(QB.signColor(run.metrics.outOfSample.cagr))
                    .help("样本外年化")
            }

            if !run.changeNote.isEmpty {
                Text(run.changeNote)
                    .font(.callout)
            }

            HStack(spacing: 14) {
                Label(parentName.map { "基于 \($0)" } ?? "初始版本", systemImage: "arrow.turn.down.right")
                Label(run.originLabel, systemImage: run.origin == nil ? "person" : "square.and.arrow.down")
                if let u = run.universeId, !u.isEmpty {
                    Label("\(u) · \(run.sourceId ?? "")", systemImage: "cylinder.split.1x2")
                }
                Label(run.origin == nil ? "样本外已查看 \(run.snoopingGuard.oosAccessCount) 次" : "样本外查看次数未知", systemImage: "eye")
                    .foregroundStyle(run.snoopingGuard.isTrulyUnseen ? Color.secondary : QB.caution)
                Text(formattedDate(run.createdAt))
            }
            .font(.caption)
            .foregroundStyle(.secondary)
            .labelStyle(.titleAndIcon)

            ForEach(run.snoopingGuard.complianceWarnings, id: \.self) { warn in
                Label(warn, systemImage: "exclamationmark.triangle")
                    .font(.caption)
                    .foregroundStyle(QB.caution)
            }
        }
        .padding(.vertical, 6)
    }

    private func formattedDate(_ s: String) -> String {
        // created_at is ISO-8601; show "yyyy-MM-dd HH:mm".
        let trimmed = s.replacingOccurrences(of: "T", with: " ")
        return String(trimmed.prefix(16))
    }
}
