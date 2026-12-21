import SwiftUI

struct WorkspaceTrustSheet: View {
    @EnvironmentObject var appState: AppState
    let review: WorkspaceTrustReview

    var body: some View {
        VStack(alignment: .leading, spacing: 18) {
            Text(review.info.reason == .registryChanged ? String(localized: "registry.toml 已变更") : String(localized: "信任工作区？"))
                .font(.title2.weight(.semibold))
            Text(verbatim: review.path)
                .monospaced()
                .textSelection(.enabled)
            LabeledContent("SHA-256") {
                Text(review.info.registrySha256 ?? String(localized: "无"))
                    .monospaced()
                    .textSelection(.enabled)
            }
            if !review.info.customAdapters.isEmpty {
                ScrollView {
                    VStack(alignment: .leading, spacing: 12) {
                        ForEach(review.info.customAdapters) { command in
                            VStack(alignment: .leading, spacing: 8) {
                                Text(verbatim: command.sourceId).font(.headline)
                                LabeledContent("适配器") { Text(verbatim: command.adapterPath) }
                                LabeledContent("数据") { Text(verbatim: command.dataPath) }
                                LabeledContent("argv") { Text(verbatim: arguments(command.argv)) }
                            }
                            .monospaced()
                            .textSelection(.enabled)
                            .padding(12)
                            .background(.fill.quinary, in: RoundedRectangle(cornerRadius: 8))
                        }
                    }
                }
                .frame(maxHeight: 300)
            }
            if let error = appState.trustError {
                Text(error).foregroundStyle(QB.statusError)
            }
            HStack {
                Spacer()
                Button("暂不信任") { appState.declineWorkspaceTrust(review) }
                    .keyboardShortcut(.cancelAction)
                    .disabled(appState.isChangingTrust)
                Button("信任此工作区") {
                    Task { await appState.trustCurrentWorkspace(review) }
                }
                .buttonStyle(.borderedProminent)
                .keyboardShortcut(.defaultAction)
                .disabled(appState.isChangingTrust || appState.isReloadingRegistry || review.info.trusted)
            }
        }
        .padding(24)
        .frame(width: 690)
        .interactiveDismissDisabled()
    }

    private func arguments(_ argv: [String]) -> String {
        let encoder = JSONEncoder()
        encoder.outputFormatting = .withoutEscapingSlashes
        guard let data = try? encoder.encode(argv) else { return "" }
        return String(decoding: data, as: UTF8.self)
    }
}
