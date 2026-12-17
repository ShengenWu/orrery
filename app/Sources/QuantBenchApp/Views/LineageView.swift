import SwiftUI

struct LineageView: View {
    @EnvironmentObject var appState: AppState

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 14) {
                Text("实验谱系与防过拟合护栏 (Lineage & Snooping Guard)")
                    .font(.title3.bold())

                ForEach(appState.runs) { run in
                    HStack(alignment: .top, spacing: 14) {
                        VStack(spacing: 4) {
                            Circle()
                                .fill(verdictColor(run.verdict))
                                .frame(width: 12, height: 12)
                            Rectangle()
                                .fill(.primary.opacity(0.12))
                                .frame(width: 2, height: 34)
                        }
                        VStack(alignment: .leading, spacing: 6) {
                            HStack {
                                Text(run.strategyName).font(.headline)
                                Text(run.verdict.uppercased())
                                    .font(.caption2.bold())
                                    .padding(.horizontal, 7)
                                    .padding(.vertical, 2)
                                    .background(verdictColor(run.verdict).opacity(0.2), in: Capsule())
                                Spacer()
                                Text("OOS 查看 ×\(run.snoopingGuard.oosAccessCount)")
                                    .font(.caption.monospacedDigit())
                                    .foregroundStyle(run.snoopingGuard.isTrulyUnseen ? .green : .orange)
                            }
                            Text("Run: \(run.runId)   Parent: \(run.parentRunId ?? "root")   By: \(run.createdBy)")
                                .font(.caption.monospaced())
                                .foregroundStyle(.secondary)
                            if !run.changeNote.isEmpty {
                                Text("改动说明：\(run.changeNote)")
                                    .font(.caption)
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
                    .qbContentCard()
                }
            }
            .padding(20)
        }
    }

    private func verdictColor(_ verdict: String) -> Color {
        switch verdict {
        case "supported": return .green
        case "unsupported": return .red
        case "insufficient_evidence": return .orange
        default: return .cyan
        }
    }
}
