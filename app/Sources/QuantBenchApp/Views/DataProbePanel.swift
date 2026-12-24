import SwiftUI
import UniformTypeIdentifiers

struct DataProbePanel: View {
    let state: ProbeState
    @Binding var form: ProbeRegistrationForm
    let bundle: Bundle
    let choose: () -> Void
    let drop: ([NSItemProvider]) -> Bool
    @State private var targeted = false

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            switch state {
            case .idle:
                dropArea
            case .probing:
                HStack(spacing: 10) {
                    ProgressView().controlSize(.small)
                    Text("正在探测数据…", bundle: bundle)
                    Spacer()
                    chooseAgain
                }
                .padding(12)
            case .ready(let probe):
                summary(probe)
                recognition(probe)
                DataProbePreview(sample: probe.sample, bundle: bundle)
                registrationFields(guess: probe.time.frequencyGuess)
            case .failed(let code, _):
                HStack(alignment: .top) {
                    Label {
                        Text(verbatim: ProbeErrorText.message(for: code, in: bundle))
                    } icon: {
                        Image(systemName: "exclamationmark.circle")
                    }
                    .foregroundStyle(QB.statusError)
                    Spacer()
                    chooseAgain
                }
                .padding(12)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .contentShape(Rectangle())
        .onDrop(of: [.fileURL], isTargeted: $targeted, perform: drop)
    }

    private var dropArea: some View {
        VStack(spacing: 12) {
            Image(systemName: "arrow.down.to.line")
                .font(.title)
                .foregroundStyle(QB.strategy)
                .accessibilityHidden(true)
            Text("拖入 CSV 或 Parquet 文件或文件夹", bundle: bundle)
                .font(.headline)
                .multilineTextAlignment(.center)
            Button(action: choose) { Text("选择文件或文件夹", bundle: bundle) }
                .buttonStyle(.borderedProminent)
        }
        .padding(24)
        .frame(maxWidth: .infinity)
        .background(QB.strategy.opacity(targeted ? 0.16 : 0.06), in: RoundedRectangle(cornerRadius: QB.cardRadius))
        .overlay {
            RoundedRectangle(cornerRadius: QB.cardRadius)
                .strokeBorder(QB.strategy.opacity(targeted ? 1 : 0.65), style: StrokeStyle(lineWidth: 1, dash: [5, 4]))
                .allowsHitTesting(false)
        }
    }

    private var chooseAgain: some View {
        Button(action: choose) { Text("重新选择…", bundle: bundle) }
    }

    private func summary(_ probe: ProbeResult) -> some View {
        let ready = probe.standardReady && probe.kind == "directory"
        return HStack(alignment: .top, spacing: 12) {
            VStack(alignment: .leading, spacing: 4) {
                Label {
                    Group {
                        if probe.kind == "file" {
                            Text("请将文件放入专用文件夹，再选择该文件夹注册", bundle: bundle)
                        } else if ready {
                            Text("已识别标准数据", bundle: bundle)
                        } else {
                            Text("已探测数据", bundle: bundle)
                        }
                    }
                    .font(.callout.weight(.medium))
                } icon: {
                    Image(systemName: ready ? "checkmark.circle" : "info.circle")
                }
                .foregroundStyle(ready ? QB.statusOk : Color.primary)

                HStack(spacing: 12) {
                    if probe.format == "mixed" {
                        Text("CSV 与 Parquet", bundle: bundle)
                    } else {
                        Text(verbatim: probe.format == "parquet" ? "Parquet" : probe.format.uppercased())
                    }
                    Text("\(probe.fileCount) 个文件", bundle: bundle)
                    Text("\(probe.symbols.distinctInSample) 个样本标的", bundle: bundle)
                }
                .foregroundStyle(.secondary)
                if let min = probe.time.min, let max = probe.time.max {
                    Text(verbatim: min == max ? min : "\(min) – \(max)")
                        .foregroundStyle(.secondary)
                } else {
                    Text("未识别时间范围", bundle: bundle)
                        .foregroundStyle(.secondary)
                }
                Text(verbatim: probe.path)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                    .truncationMode(.middle)
                    .help(probe.path)
            }
            Spacer(minLength: 0)
            chooseAgain
        }
        .padding(12)
        .background(
            ready ? QB.statusOk.opacity(0.10) : Color.primary.opacity(0.05),
            in: RoundedRectangle(cornerRadius: QB.cardRadius)
        )
    }

    private func recognition(_ probe: ProbeResult) -> some View {
        let extra = probe.columns.filter { $0.roleGuess == "extra_numeric" }.map(\.name)
        return VStack(alignment: .leading, spacing: 8) {
            Text("识别到的列", bundle: bundle).font(.headline)
            HStack(alignment: .top, spacing: 20) {
                VStack(alignment: .leading, spacing: 3) {
                    Text("时间列", bundle: bundle).foregroundStyle(.secondary)
                    columnStatus(probe.time.column, expected: "ts")
                }
                VStack(alignment: .leading, spacing: 3) {
                    Text("标的列", bundle: bundle).foregroundStyle(.secondary)
                    if probe.layoutGuess == "per_symbol" {
                        Label { Text("按文件名识别", bundle: bundle) } icon: { Image(systemName: "checkmark") }
                            .foregroundStyle(QB.statusOk)
                    } else {
                        columnStatus(probe.symbols.column, expected: "symbol")
                    }
                }
            }
            HStack(spacing: 12) {
                ForEach(["open", "high", "low", "close", "volume"], id: \.self) { name in
                    let present = probe.columns.contains { $0.name == name }
                    Label(name, systemImage: present ? "checkmark" : "xmark")
                        .foregroundStyle(present ? QB.statusOk : QB.statusError)
                }
            }
            if !probe.standardReady {
                Text("缺少标准列：\(probe.missingRequired.joined(separator: ", "))", bundle: bundle)
                    .foregroundStyle(QB.statusError)
                if !probe.suggestedMapping.isEmpty {
                    let suggestions = probe.suggestedMapping.sorted(by: { $0.key < $1.key })
                        .map { "\($0.value) → \($0.key)" }.joined(separator: ", ")
                    Text("建议改名：\(suggestions)", bundle: bundle)
                        .foregroundStyle(.secondary)
                }
            }
            if !extra.isEmpty {
                Text("可直接用于因子公式：\(extra.joined(separator: ", "))", bundle: bundle)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(12)
        .background(Color.primary.opacity(0.05), in: RoundedRectangle(cornerRadius: QB.cardRadius))
    }

    private func columnStatus(_ name: String?, expected: String) -> some View {
        Group {
            if let name {
                Label(name, systemImage: name == expected ? "checkmark" : "exclamationmark.circle")
                    .foregroundStyle(name == expected ? QB.statusOk : Color.secondary)
                    .lineLimit(1)
            } else {
                Label { Text("未识别", bundle: bundle) } icon: { Image(systemName: "xmark") }
                    .foregroundStyle(QB.statusError)
            }
        }
    }

    private func registrationFields(guess: String?) -> some View {
        Form {
            TextField(String(localized: "名称", bundle: bundle), text: $form.name)
            LabeledContent {
                Text(verbatim: form.identifier.isEmpty ? "—" : form.identifier)
                    .lineLimit(1)
                    .truncationMode(.middle)
            } label: {
                Text("标识（自动生成）", bundle: bundle)
            }
            Picker(String(localized: "复权口径", bundle: bundle), selection: $form.adjustment) {
                Text("不复权", bundle: bundle).tag("raw")
                Text("拆股调整", bundle: bundle).tag("split")
                Text("全收益（含分红再投）", bundle: bundle).tag("total_return")
            }
            Picker(String(localized: "市场", bundle: bundle), selection: $form.market) {
                ForEach(ProbeRegistrationForm.markets, id: \.self) { Text(verbatim: $0).tag($0) }
            }
            Picker(String(localized: "频率", bundle: bundle), selection: $form.frequency) {
                if let guess {
                    if !ProbeRegistrationForm.frequencies.contains(guess) {
                        Text("\(guess)（不支持注册）", bundle: bundle)
                            .tag(Optional(guess))
                            .disabled(true)
                    }
                } else {
                    Text("请选择频率", bundle: bundle)
                        .tag(nil as String?)
                        .disabled(true)
                }
                ForEach(ProbeRegistrationForm.frequencies, id: \.self) { frequency in
                    Text(verbatim: frequency).tag(Optional(frequency))
                }
            }
        }
        .formStyle(.columns)
    }
}

struct DataProbePreview: View {
    let sample: ProbeResult.Sample
    let bundle: Bundle

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Text("前 5 行数据预览", bundle: bundle).font(.headline)
            ScrollView(.horizontal) {
                VStack(alignment: .leading, spacing: 0) {
                    row(sample.columns)
                        .fontWeight(.semibold)
                        .foregroundStyle(.secondary)
                        .overlay(alignment: .bottom) { Divider() }
                    ForEach(Array(sample.rows.prefix(5).enumerated()), id: \.offset) { index, values in
                        row(values)
                            .background(index.isMultiple(of: 2) ? Color.primary.opacity(0.045) : Color.clear)
                    }
                }
                .font(.callout.monospaced())
            }
            .scrollBounceBehavior(.basedOnSize)
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        .padding(12)
        .background(Color.primary.opacity(0.05), in: RoundedRectangle(cornerRadius: QB.cardRadius))
    }

    private func row(_ values: [String]) -> some View {
        HStack(spacing: 0) {
            ForEach(sample.columns.indices, id: \.self) { column in
                Text(verbatim: column < values.count ? values[column] : "")
                    .lineLimit(1)
                    .truncationMode(.tail)
                    .frame(width: 92, alignment: .leading)
                    .padding(.horizontal, 6)
                    .padding(.vertical, 3)
            }
        }
    }
}

enum ProbeErrorText {
    static func message(for code: String, in bundle: Bundle) -> String {
        switch code {
        case "probe_requires_human": return String(localized: "请在应用中选择数据进行探测。", bundle: bundle)
        case "invalid_probe_request": return String(localized: "探测请求无效。请重新选择数据。", bundle: bundle)
        case "invalid_sample_rows": return String(localized: "预览行数超出允许范围。", bundle: bundle)
        case "path_not_absolute": return String(localized: "请选择具有绝对路径的文件或文件夹。", bundle: bundle)
        case "path_not_found": return String(localized: "找不到所选文件或文件夹。", bundle: bundle)
        case "permission_denied": return String(localized: "没有权限读取所选数据。", bundle: bundle)
        case "unsupported_file": return String(localized: "请选择 CSV 或 Parquet 文件或文件夹。", bundle: bundle)
        case "no_data_files": return String(localized: "此文件夹中没有 CSV 或 Parquet 文件。", bundle: bundle)
        case "unreadable_file": return String(localized: "无法读取数据文件。", bundle: bundle)
        case "too_many_files": return String(localized: "此文件夹中的文件太多，无法探测。", bundle: bundle)
        case "probe_timeout": return String(localized: "探测超时。请选择文件较少的文件夹，或重试。", bundle: bundle)
        case "drop_requires_one": return String(localized: "请一次拖入一个文件或文件夹。", bundle: bundle)
        case "drop_unreadable": return String(localized: "无法读取拖入的位置。请重新选择。", bundle: bundle)
        default: return String(localized: "无法探测所选数据。请重试。", bundle: bundle)
        }
    }
}
