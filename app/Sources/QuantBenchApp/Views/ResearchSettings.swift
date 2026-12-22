import SwiftUI

struct OOSGrantDraft {
    static let deltaRange = 1...10

    var delta = 1
    var reason = ""

    var trimmedReason: String { reason.trimmingCharacters(in: .whitespacesAndNewlines) }

    func budget(after current: UInt64) -> UInt64? {
        guard Self.deltaRange.contains(delta) else { return nil }
        let (budget, overflow) = current.addingReportingOverflow(UInt64(delta))
        return overflow ? nil : budget
    }

    func canSubmit(currentBudget: UInt64) -> Bool {
        !trimmedReason.isEmpty && budget(after: currentBudget) != nil
    }

    static func errorMessage(_ error: Error) -> String {
        let response = error as NSError
        if response.domain == "QuantBenchEngine" {
            let detail = response.localizedDescription
            let fallback: String
            switch response.code {
            case 403: fallback = String(localized: "引擎拒绝了额度审批")
            case 404: fallback = String(localized: "找不到该研究假设")
            default: fallback = String(localized: "引擎返回错误")
            }
            return String(localized: "\(response.code)：\(detail.isEmpty ? fallback : detail)")
        }
        return error.localizedDescription
    }
}

@MainActor
struct ResearchSettings: View {
    private struct WorkspaceScope: Equatable {
        let generation: UInt64
        let workspaceURL: URL
        let engineURL: URL
    }

    private struct LoadRequest: Equatable {
        let scope: WorkspaceScope?
        let revision: UInt64
    }

    private struct Snapshot {
        let scope: WorkspaceScope
        let hypotheses: [Hypothesis]
    }

    private struct GrantTarget: Identifiable {
        let hypothesis: Hypothesis
        let scope: WorkspaceScope
        var id: String { hypothesis.id }
    }

    @EnvironmentObject private var appState: AppState
    @State private var snapshot: Snapshot?
    @State private var loadError: String?
    @State private var refreshRevision: UInt64 = 0
    @State private var archivedExpanded = false
    @State private var grantTarget: GrantTarget?

    private var scope: WorkspaceScope? {
        let generation = appState.workspaceGeneration
        guard appState.isConnected, !appState.isSwitchingWorkspace, appState.isCurrentGeneration(generation) else { return nil }
        return WorkspaceScope(generation: generation, workspaceURL: appState.workspaceURL, engineURL: appState.client.baseURL)
    }

    var body: some View {
        let currentScope = scope
        let request = LoadRequest(scope: currentScope, revision: refreshRevision)
        Form {
            Section {
                if let currentScope, let snapshot, snapshot.scope == currentScope {
                    hypothesisList(snapshot.hypotheses, scope: currentScope)
                } else if currentScope == nil {
                    Text("等待引擎连接").foregroundStyle(.secondary)
                } else if loadError == nil {
                    ProgressView().controlSize(.small)
                }
                if let loadError, currentScope != nil {
                    Label(loadError, systemImage: "exclamationmark.triangle")
                        .foregroundStyle(QB.statusError)
                        .textSelection(.enabled)
                    Button("刷新") { refreshRevision &+= 1 }
                }
            } header: {
                Text("研究假设与样本外额度")
            }
        }
        .formStyle(.grouped)
        .onChange(of: currentScope) { _, _ in
            grantTarget = nil
            archivedExpanded = false
            snapshot = nil
            loadError = nil
        }
        .task(id: request) {
            guard let currentScope = request.scope else { return }
            loadError = nil
            do {
                let hypotheses = try await appState.client.fetchHypotheses()
                guard isCurrent(request) else { return }
                snapshot = Snapshot(scope: currentScope, hypotheses: hypotheses)
            } catch {
                guard isCurrent(request) else { return }
                loadError = error.localizedDescription
            }
        }
        .sheet(item: $grantTarget) { target in
            OOSGrantSheet(hypothesis: target.hypothesis) { draft in
                guard scope == target.scope, grantTarget?.id == target.id else { throw CancellationError() }
                try await appState.client.grantOOS(hypothesisId: target.id, delta: draft.delta, reason: draft.trimmedReason)
                guard scope == target.scope, grantTarget?.id == target.id else { throw CancellationError() }
                grantTarget = nil
                snapshot = nil
                refreshRevision &+= 1
            }
        }
    }

    private func isCurrent(_ request: LoadRequest) -> Bool {
        !Task.isCancelled && LoadRequest(scope: scope, revision: refreshRevision) == request
    }

    @ViewBuilder
    private func hypothesisList(_ hypotheses: [Hypothesis], scope: WorkspaceScope) -> some View {
        if hypotheses.isEmpty {
            Text("还没有研究假设。Agent 通过 MCP 创建假设后会出现在这里。")
                .foregroundStyle(.secondary)
        } else {
            ForEach(hypotheses.filter { $0.status != .archived }) { hypothesis in
                row(hypothesis, scope: scope)
            }
            let archived = hypotheses.filter { $0.status == .archived }
            if !archived.isEmpty {
                DisclosureGroup("已归档（\(archived.count)）", isExpanded: $archivedExpanded) {
                    ForEach(archived) { hypothesis in row(hypothesis, scope: scope) }
                }
            }
        }
    }

    static func showsGrantButton(for status: Hypothesis.Status) -> Bool {
        status != .archived
    }

    private func row(_ hypothesis: Hypothesis, scope: WorkspaceScope) -> some View {
        HStack(alignment: .firstTextBaseline) {
            VStack(alignment: .leading, spacing: 4) {
                Text(verbatim: hypothesis.title).font(.body.weight(.medium))
                Text(verbatim: hypothesis.id)
                    .font(.caption.monospaced())
                    .textSelection(.enabled)
                HStack(spacing: 6) {
                    Text(verbatim: hypothesis.status.label)
                    Text("样本外 已用 \(hypothesis.oosUsed.formatted()) / 额度 \(hypothesis.oosBudget.formatted())")
                        .foregroundStyle(.secondary)
                }
                .font(.caption)
                .monospacedDigit()
            }
            Spacer()
            if Self.showsGrantButton(for: hypothesis.status) {
                Button("批准更多…") { grantTarget = GrantTarget(hypothesis: hypothesis, scope: scope) }
            }
        }
        .padding(.vertical, 4)
    }
}

@MainActor
private struct OOSGrantSheet: View {
    let hypothesis: Hypothesis
    let submit: (OOSGrantDraft) async throws -> Void
    @Environment(\.dismiss) private var dismiss
    @State private var draft = OOSGrantDraft()
    @State private var isSubmitting = false
    @State private var errorMessage: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            Text("批准更多样本外额度").font(.title3.weight(.semibold))
            Text(verbatim: hypothesis.title)
            Stepper("增加 \(draft.delta) 次", value: $draft.delta, in: OOSGrantDraft.deltaRange)
                .disabled(isSubmitting)
            if let budget = draft.budget(after: hypothesis.oosBudget) {
                Text("额度 \(hypothesis.oosBudget.formatted()) → \(budget.formatted())").monospacedDigit()
            }
            TextField("理由", text: $draft.reason, axis: .vertical)
                .textFieldStyle(.roundedBorder)
                .lineLimit(2...4)
                .disabled(isSubmitting)
            if let errorMessage {
                Label(errorMessage, systemImage: "exclamationmark.triangle")
                    .foregroundStyle(QB.statusError)
                    .textSelection(.enabled)
            }
            HStack {
                Spacer()
                Button("取消", role: .cancel) { dismiss() }.disabled(isSubmitting)
                Button("确认批准") { approve() }
                    .keyboardShortcut(.defaultAction)
                    .disabled(isSubmitting || !draft.canSubmit(currentBudget: hypothesis.oosBudget))
            }
        }
        .padding(20)
        .frame(width: 440)
        .interactiveDismissDisabled(isSubmitting)
    }

    private func approve() {
        guard !isSubmitting, draft.canSubmit(currentBudget: hypothesis.oosBudget) else { return }
        isSubmitting = true
        errorMessage = nil
        let submission = draft
        Task {
            defer { isSubmitting = false }
            do {
                try await submit(submission)
            } catch {
                errorMessage = OOSGrantDraft.errorMessage(error)
            }
        }
    }
}
