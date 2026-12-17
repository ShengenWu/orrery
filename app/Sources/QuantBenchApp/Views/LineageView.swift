import SwiftUI

struct LineageView: View {
    @EnvironmentObject var appState: AppState

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 14) {
                Text("Experiment Lineage")
                    .font(.title2.weight(.semibold))
                Text("记录每一次策略演化、父子节点关系与样本外窗口查看次数")
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .padding(.bottom, 4)

                ForEach(appState.runs) { run in
                    WeatherBentoCard(
                        title: run.strategyName,
                        systemImage: "point.3.connected.trianglepath.dotted",
                        trailing: "OOS ×\(run.snoopingGuard.oosAccessCount)"
                    ) {
                        VStack(alignment: .leading, spacing: 6) {
                            HStack(spacing: 8) {
                                Text(run.verdict.replacingOccurrences(of: "_", with: " ").uppercased())
                                    .font(.caption2.bold())
                                    .padding(.horizontal, 8)
                                    .padding(.vertical, 2)
                                    .background(verdictColor(run.verdict).opacity(0.20), in: Capsule())
                                    .foregroundStyle(verdictColor(run.verdict))
                                Text("Run: \(run.runId)")
                                    .font(.caption2.monospaced())
                                    .foregroundStyle(.secondary)
                                Spacer()
                                Text("Parent: \(run.parentRunId ?? "root")")
                                    .font(.caption2.monospaced())
                                    .foregroundStyle(.tertiary)
                            }
                            if !run.changeNote.isEmpty {
                                Text(run.changeNote)
                                    .font(.callout)
                            }
                            if !run.snoopingGuard.complianceWarnings.isEmpty {
                                ForEach(run.snoopingGuard.complianceWarnings, id: \.self) { warn in
                                    Label(warn, systemImage: "exclamationmark.triangle.fill")
                                        .font(.caption)
                                        .foregroundStyle(.orange)
                                }
                            }
                        }
                    }
                }
            }
            .padding(24)
        }
    }

    private func verdictColor(_ verdict: String) -> Color {
        switch verdict {
        case "supported": return .mint
        case "unsupported": return Color(red: 0.98, green: 0.44, blue: 0.42)
        case "insufficient_evidence": return .orange
        default: return .cyan
        }
    }
}
