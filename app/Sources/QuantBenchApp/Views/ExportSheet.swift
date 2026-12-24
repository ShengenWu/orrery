import AppKit
import SwiftUI
import UniformTypeIdentifiers

struct StrategyExportSelection: Equatable {
    let runId: String
    let generation: UInt64

    static func current(
        runId: String, selectedRunId: String?, generation: UInt64, isPreview: Bool, isWorkspaceHandoff: Bool
    ) -> Self? {
        guard !isPreview, !isWorkspaceHandoff, StrategyExportData.isSavedRunId(runId), selectedRunId == runId else {
            return nil
        }
        return Self(runId: runId, generation: generation)
    }

    @MainActor
    func isCurrent(in state: AppState) -> Bool {
        state.isCurrentGeneration(generation) && !state.isWorkspaceHandoff && state.selectedRun?.runId == runId
    }
}

struct StrategyExportButton: View {
    @EnvironmentObject private var appState: AppState
    @AppStorage("priceColorMode") private var priceColorRaw = PriceColorMode.greenUp.rawValue
    let run: BacktestRunSummary
    let isPreview: () -> Bool
    @State private var activeSelection: StrategyExportSelection?

    var body: some View {
        let selection = StrategyExportSelection.current(
            runId: run.runId, selectedRunId: appState.selectedRun?.runId, generation: appState.workspaceGeneration,
            isPreview: isPreview(), isWorkspaceHandoff: appState.isWorkspaceHandoff
        )
        Button {
            if let selection, !isPreview(), selection.isCurrent(in: appState) { activeSelection = selection }
        } label: {
            Label("导出", systemImage: "square.and.arrow.up")
        }
        .buttonStyle(.bordered)
        .disabled(selection?.isCurrent(in: appState) != true)
        .onChange(of: selection) { _, _ in activeSelection = nil }
        .sheet(isPresented: Binding(
            get: { activeSelection != nil },
            set: { if !$0 { activeSelection = nil } }
        )) {
            if let activeSelection {
                let priceColorMode = PriceColorMode(rawValue: priceColorRaw) ?? .greenUp
                ExportSheet(
                    selection: activeSelection,
                    loader: StrategyExportLoader(client: appState.client),
                    isCurrent: { !isPreview() && activeSelection.isCurrent(in: appState) },
                    metadata: { summary in
                        StrategyExport.Metadata(
                            universeName: summary.universeId.map { appState.universeName($0) },
                            sourceName: summary.sourceId.map { appState.sourceName($0) },
                            timezone: appState.sourceTimezone(summary.sourceId)
                        )
                    },
                    priceColorMode: priceColorMode
                )
            }
        }
    }
}

@MainActor
final class ExportSheetModel: ObservableObject {
    enum Phase: Equatable {
        case idle, working, failed(String), saved, truncated
    }

    @Published var format: StrategyExportFormat
    @Published private(set) var phase: Phase
    private var task: Task<Void, Never>?

    init(format: StrategyExportFormat = .html, phase: Phase = .idle) {
        self.format = format
        self.phase = phase
    }

    var canExport: Bool { phase != .working && phase != .saved && phase != .truncated }

    func start(operation: @escaping (StrategyExportFormat) async throws -> Phase) {
        guard canExport else { return }
        let format = format
        phase = .working
        task = Task { [weak self] in
            do {
                let result = try await operation(format)
                guard !Task.isCancelled else { return }
                self?.phase = result
            } catch {
                guard !Task.isCancelled else { return }
                self?.phase = error is CancellationError ? .idle : .failed(error.localizedDescription)
            }
        }
    }

    func cancel() {
        task?.cancel()
        task = nil
        if phase == .working { phase = .idle }
    }
}

struct ExportSheet: View {
    let selection: StrategyExportSelection
    let loader: StrategyExportLoader
    let isCurrent: () -> Bool
    let metadata: (BacktestRunSummary) -> StrategyExport.Metadata
    let priceColorMode: PriceColorMode
    var chooseDestination: (StrategyExportFormat, String) async throws -> ExportDestination? = ExportDestination.choose
    var bundle: Bundle = .main

    @Environment(\.dismiss) private var dismiss
    @StateObject var model = ExportSheetModel()

    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            Text(String(localized: "导出策略报告", bundle: bundle))
                .font(.headline)
            Picker(selection: $model.format) {
                ForEach(StrategyExportFormat.allCases) {
                    Text(verbatim: $0.label).tag($0)
                }
            } label: {
                Text(String(localized: "格式", bundle: bundle))
            }
            .labelsHidden()
            .pickerStyle(.radioGroup)
            .disabled(!model.canExport)
            if model.format == .csv {
                Text(String(localized: "将生成 3 个文件", bundle: bundle))
            }
            switch model.phase {
            case .failed(let error):
                Text(verbatim: error).foregroundStyle(.red).textSelection(.enabled)
            case .truncated:
                Text(Self.truncationNotice(bundle: bundle))
            default:
                EmptyView()
            }
            HStack {
                Spacer()
                if model.phase == .working {
                    ProgressView().controlSize(.small)
                }
                if model.phase == .truncated {
                    Button(String(localized: "完成", bundle: bundle)) { dismiss() }.keyboardShortcut(.defaultAction)
                } else {
                    Button(String(localized: "取消", bundle: bundle)) { dismiss() }.keyboardShortcut(.cancelAction)
                    Button(String(localized: "导出", bundle: bundle)) {
                        model.start(operation: export)
                    }
                    .buttonStyle(.borderedProminent)
                    .keyboardShortcut(.defaultAction)
                    .disabled(!model.canExport)
                }
            }
        }
        .padding(24)
        .frame(width: 390)
        .onChange(of: model.phase) { _, phase in if phase == .saved { dismiss() } }
        .onDisappear { model.cancel() }
    }

    static func truncationNotice(bundle: Bundle) -> String {
        String(localized: "成交记录已截断，仅包含前 200000 条", bundle: bundle)
    }

    @MainActor
    func export(_ format: StrategyExportFormat) async throws -> ExportSheetModel.Phase {
        let data = try await loader.load(runId: selection.runId, format: format, isCurrent: isCurrent)
        let filename = ExportDestination.filename(strategyName: data.summary.strategyName)
        guard let destination = try await chooseDestination(format, filename) else { return .idle }
        try Task.checkCancellation()
        guard isCurrent() else { throw CancellationError() }
        if format == .csv {
            let files = StrategyExport.csv(data)
            try destination.write(files)
        } else {
            let names = metadata(data.summary)
            let report = StrategyExport(data: data, metadata: names, bundle: bundle)
            let content: String
            if format == .html {
                let images = try ChartSnapshot.render(report, data: data, timezone: names.timezone,
                                                      priceColorMode: priceColorMode, bundle: bundle)
                content = report.html(images: images)
            } else {
                content = report.markdown()
            }
            try destination.write(Data(content.utf8))
        }
        return data.tradesTruncated ? .truncated : .saved
    }
}

struct ExportDestination {
    let url: URL
    let primaryExists: Bool

    static func filename(strategyName: String, date: Date = .now) -> String {
        let invalid = CharacterSet(charactersIn: "/:\\").union(.newlines).union(.controlCharacters)
        let cleaned = strategyName.components(separatedBy: invalid).joined(separator: "-")
            .trimmingCharacters(in: .whitespaces.union(CharacterSet(charactersIn: ".")))
        var name = ""
        var bytes = 0
        for character in cleaned {
            let count = character.utf8.count
            guard bytes + count <= 180 else { break }
            name.append(character)
            bytes += count
        }
        if name.isEmpty { name = String(localized: "策略曲线") }
        let day = date.formatted(
            Date.ISO8601FormatStyle(dateSeparator: .dash, timeZone: .current).year().month().day()
        )
        return name + "-" + day
    }

    @MainActor
    static func choose(_ format: StrategyExportFormat, filename: String) async throws -> Self? {
        try Task.checkCancellation()
        let panel = NSSavePanel()
        panel.allowedContentTypes = switch format {
        case .html: [.html]
        case .markdown: [UTType(filenameExtension: "md") ?? .plainText]
        case .csv: [.commaSeparatedText]
        }
        panel.nameFieldStringValue = filename + "." + format.fileExtension
        panel.isExtensionHidden = false
        panel.canCreateDirectories = true
        let response = await withTaskCancellationHandler {
            await withCheckedContinuation { continuation in
                panel.begin { continuation.resume(returning: $0) }
            }
        } onCancel: {
            Task { @MainActor in panel.cancel(nil) }
        }
        try Task.checkCancellation()
        guard response == .OK, let url = panel.url else { return nil }
        return Self(url: url, primaryExists: FileManager.default.fileExists(atPath: url.path))
    }

    func write(_ data: Data) throws {
        if primaryExists {
            try data.write(to: url, options: .atomic)
        } else {
            try install(data, at: url)
        }
    }

    func write(_ files: StrategyExport.CSVFiles) throws {
        let stem = url.deletingPathExtension().lastPathComponent
        let folder = url.deletingLastPathComponent()
        let companions = [
            (files.trades, folder.appending(component: stem + "-trades.csv")),
            (files.monthly, folder.appending(component: stem + "-monthly.csv"))
        ]
        let manager = FileManager.default
        guard companions.allSatisfy({ !manager.fileExists(atPath: $0.1.path) }) else {
            throw StrategyExportError.companionExists
        }
        var installed: [(URL, NSNumber?)] = []
        do {
            for (data, file) in companions {
                do {
                    let inode = try install(data, at: file)
                    installed.append((file, inode))
                } catch let error as CocoaError where error.code == .fileWriteFileExists {
                    throw StrategyExportError.companionExists
                }
            }
            try write(files.equity)
        } catch {
            for (file, inode) in installed {
                guard let inode, Self.inode(at: file) == inode else { continue }
                try? manager.removeItem(at: file)
            }
            throw error
        }
    }

    // Link a complete file into place without replacing an existing directory entry.
    @discardableResult
    private func install(_ data: Data, at destination: URL) throws -> NSNumber? {
        let manager = FileManager.default
        let staging = destination.deletingLastPathComponent().appending(component: ".orrery-" + UUID().uuidString)
        defer { try? manager.removeItem(at: staging) }
        try data.write(to: staging, options: .atomic)
        let inode = Self.inode(at: staging)
        try manager.linkItem(at: staging, to: destination)
        return inode
    }

    private static func inode(at url: URL) -> NSNumber? {
        (try? FileManager.default.attributesOfItem(atPath: url.path))?[.systemFileNumber] as? NSNumber
    }
}
