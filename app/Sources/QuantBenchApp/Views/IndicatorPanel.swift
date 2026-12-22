import SwiftUI

extension IndicatorKind {
    var name: String {
        switch self {
        case .sma: return String(localized: "简单移动平均线")
        case .ema: return String(localized: "指数移动平均线")
        case .boll: return String(localized: "布林带")
        case .donchian: return String(localized: "唐奇安通道")
        case .vwap: return String(localized: "滚动成交量加权平均价")
        case .supertrend: return String(localized: "超级趋势")
        case .volume: return String(localized: "成交量与均量线")
        case .macd: return String(localized: "指数平滑异同移动平均线")
        case .rsi: return String(localized: "相对强弱指标")
        case .atr: return String(localized: "平均真实波幅")
        case .kdj: return String(localized: "随机指标")
        }
    }
}

private extension IndicatorParameter {
    var name: String {
        switch self {
        case .period: return String(localized: "周期")
        case .mult: return String(localized: "倍数")
        case .fast: return String(localized: "快线")
        case .slow: return String(localized: "慢线")
        case .signal: return String(localized: "信号线")
        case .m1: return "M1"
        case .m2: return "M2"
        }
    }
}

struct IndicatorPanel: View {
    static let width: CGFloat = 440
    @Binding var config: IndicatorConfig
    @Binding var focusedID: UUID?
    @State private var resetRevision = 0

    var body: some View {
        VStack(spacing: 0) {
            HStack {
                Text("指标").font(.headline)
                Spacer()
                Button("恢复默认") {
                    config.restoreDefaults()
                    focusedID = nil
                    resetRevision += 1
                }
                .font(.system(size: 13))
                .frame(maxWidth: 144, alignment: .trailing)
            }
            .padding(14)
            Divider()
            ScrollViewReader { proxy in
                ScrollView {
                    VStack(alignment: .leading, spacing: 12) {
                        Text("已添加").font(.subheadline.weight(.semibold))
                        if config.instances.isEmpty {
                            Text("尚未添加指标").foregroundStyle(.secondary)
                        }
                        ForEach(config.instances) { instance in
                            editor(instance)
                                .id(instance.id)
                        }
                        .id(resetRevision)
                        Divider()
                        Text("添加").font(.subheadline.weight(.semibold))
                        HStack(alignment: .top, spacing: 16) {
                            library(String(localized: "主图"), kinds: IndicatorKind.overlays)
                            library(String(localized: "副图"), kinds: [.volume] + IndicatorKind.oscillators)
                        }
                    }
                    .padding(14)
                }
                .task(id: focusedID) {
                    await Task.yield()
                    if let id = focusedID, !Task.isCancelled { proxy.scrollTo(id, anchor: .center) }
                }
            }
        }
        .frame(width: Self.width, height: 470)
    }

    private func editor(_ instance: IndicatorInstance) -> some View {
        let id = instance.id
        return VStack(alignment: .leading, spacing: 8) {
            IndicatorEditor(
                instance: instance, shouldFocus: focusedID == id,
                onEdit: { params in
                    var updated = config
                    var error: IndicatorValidationError?
                    updated.update(id) { error = $0.updateParameters(params) }
                    if updated != config { config = updated }
                    return error
                },
                onToggle: { config.update(id) { $0.visible.toggle() } },
                onRemove: {
                    if focusedID == id { focusedID = nil }
                    config.remove(id)
                }
            )
            if instance.kind == .volume {
                HStack(spacing: 16) {
                    Toggle(String(localized: "快线"), isOn: $config.volume.fastVisible)
                    Toggle(String(localized: "慢线"), isOn: $config.volume.slowVisible)
                }
                .toggleStyle(.checkbox)
                .font(.caption)
            }
        }
        .padding(10)
        .background(.quaternary.opacity(0.4), in: RoundedRectangle(cornerRadius: 8))
    }

    private func library(_ title: String, kinds: [IndicatorKind]) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            Text(title).foregroundStyle(.secondary)
            ForEach(kinds) { kind in
                Button {
                    focusedID = config.add(kind)
                } label: {
                    HStack(alignment: .firstTextBaseline, spacing: 6) {
                        Image(systemName: "plus.circle").foregroundStyle(Color.accentColor)
                        Text(kind.name).fixedSize(horizontal: false, vertical: true)
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
            }
        }
        .font(.system(size: 12))
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

private struct IndicatorEditor: View {
    let instance: IndicatorInstance
    let shouldFocus: Bool
    let onEdit: (IndicatorParameters) -> IndicatorValidationError?
    let onToggle: () -> Void
    let onRemove: () -> Void

    @Environment(\.locale) private var locale
    @FocusState private var focusedField: IndicatorParameter?
    @State private var drafts: [IndicatorParameter: String] = [:]
    @State private var validationError: IndicatorValidationError?

    var body: some View {
        VStack(alignment: .leading, spacing: 7) {
            HStack(spacing: 8) {
                Text(instance.kind.name).font(.system(size: 13, weight: .medium))
                Spacer(minLength: 8)
                let visibilityLabel = instance.visible ? String(localized: "隐藏") : String(localized: "显示")
                Toggle(visibilityLabel, isOn: Binding(
                    get: { instance.visible }, set: { _ in onToggle() }
                ))
                .toggleStyle(.switch)
                .controlSize(.mini)
                .labelsHidden()
                .help(visibilityLabel)

                Button(role: .destructive, action: onRemove) {
                    Image(systemName: "xmark")
                        .frame(width: 20, height: 20)
                }
                .buttonStyle(.borderless)
                .accessibilityLabel(Text("删除"))
                .help("删除")
            }
            HStack(alignment: .top, spacing: 10) {
                ForEach(instance.kind.fields) { field in
                    let name = field.key.name
                    VStack(alignment: .leading, spacing: 3) {
                        Text(name).foregroundStyle(.secondary)
                        TextField(name, text: Binding(
                            get: { drafts[field.key] ?? display(field, from: instance.params) },
                            set: { edit($0, field: field) }
                        ))
                        .labelsHidden()
                        .textFieldStyle(.roundedBorder)
                        .monospacedDigit()
                        .focused($focusedField, equals: field.key)
                        .accessibilityIdentifier("indicator-\(instance.id)-\(field.key.rawValue)")
                    }
                    .frame(width: 92, alignment: .leading)
                }
            }
            .font(.system(size: 12))
            if let validationError {
                Text(message(validationError)).font(.caption).foregroundStyle(.red)
            }
        }
        .onChange(of: shouldFocus, initial: true) { _, focus in
            if focus { focusedField = instance.kind.fields.first?.key }
        }
        .onChange(of: instance.params) { _, saved in
            if candidate != saved {
                drafts.removeAll()
                validationError = nil
            }
        }
    }

    private var candidate: IndicatorParameters {
        var params = instance.params
        for (key, draft) in drafts {
            let normalized = draft.trimmingCharacters(in: .whitespacesAndNewlines)
                .replacingOccurrences(of: locale.decimalSeparator ?? ".", with: ".")
            params[key] = Double(normalized)
        }
        return params
    }

    private func edit(_ text: String, field: IndicatorField) {
        drafts[field.key] = text
        validationError = onEdit(candidate)
    }

    private func display(_ field: IndicatorField, from params: IndicatorParameters) -> String {
        let value = params[field.key] ?? field.defaultValue
        let number = field.isInteger ? String(Int(value)) : String(value)
        return number.replacingOccurrences(of: ".", with: locale.decimalSeparator ?? ".")
    }

    private func message(_ error: IndicatorValidationError) -> String {
        switch error {
        case .macdOrder:
            return String(localized: "快线周期需小于慢线周期")
        case .range(let field):
            if field.isInteger {
                return String(format: String(localized: "周期需在 %1$lld–%2$lld 之间"), locale: locale,
                              Int64(field.range.lowerBound), Int64(field.range.upperBound))
            }
            return String(format: String(localized: "倍数需在 %1$@–%2$@ 之间"), locale: locale,
                          field.range.lowerBound.formatted(.number.locale(locale)),
                          field.range.upperBound.formatted(.number.locale(locale)))
        }
    }
}
