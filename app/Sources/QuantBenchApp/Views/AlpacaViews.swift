import SwiftUI

extension AlpacaSession.Problem {
    func message(_ bundle: Bundle) -> String {
        switch self {
        case .keychain: String(localized: "无法读写钥匙串，请检查访问权限或重新填写 Key。", bundle: bundle)
        case .control: String(localized: "引擎未接受操作，请检查设置后重试。", bundle: bundle)
        case .unavailable: String(localized: "无法获取行情状态。", bundle: bundle)
        case .busy: String(localized: "正在更新，请稍后重试。", bundle: bundle)
        case .cleanup: String(localized: "注册已删除，但钥匙串清理失败。请解锁后重试。", bundle: bundle)
        }
    }
}

struct AlpacaCard: View {
    let session: AlpacaSession
    let job: AlpacaStatus
    let bundle: Bundle
    var source: SourceInfo?
    var primary = false
    let refill: () -> Void

    private var needsKeys: Bool {
        job.invalidKey || session.problems[job.id] == .keychain ||
            (job.state == "needs_credentials" && !session.hasSavedKeys(job.id))
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 7) {
            HStack(alignment: .firstTextBaseline) {
                Text(verbatim: source?.name ?? "Alpaca US " + job.settings.frequency)
                    .font(.headline).fixedSize(horizontal: false, vertical: true)
                Spacer(minLength: 0)
                if session.managed && !needsKeys {
                    Button {
                        Task { await session.update(job.id); await session.poll() }
                    } label: { Text("立即更新", bundle: bundle) }
                    .disabled(job.active)
                }
            }
            HStack(spacing: 6) {
                if primary {
                    Text("默认", bundle: bundle).foregroundStyle(Color.accentColor)
                        .padding(.horizontal, 5).padding(.vertical, 2)
                        .background(Color.accentColor.opacity(0.12), in: RoundedRectangle(cornerRadius: 4))
                }
                Text(verbatim: job.settings.frequency)
                Text("\(source?.coverage?.symbols ?? job.successful_symbols) 只", bundle: bundle)
                if job.settings.scope == "curated" { Text("美股精选与 ETF", bundle: bundle) }
                else { Text("美股全市场", bundle: bundle) }
            }
            .foregroundStyle(.secondary)
            if let dates = source?.coverage?.dateRange, dates.count == 2 {
                Text(verbatim: dates.joined(separator: " – ")).foregroundStyle(.secondary)
            }
            Divider()
            if session.unavailable {
                Text("无法获取行情状态。", bundle: bundle)
            } else if job.invalidKey {
                Text("Key 无效或已过期", bundle: bundle).foregroundStyle(QB.statusError)
            } else if job.active {
                Text("正在更新行情…", bundle: bundle)
            } else if job.state == "failed" || job.error != nil {
                Text("行情更新失败", bundle: bundle).foregroundStyle(QB.statusError)
            } else if job.state == "partial" {
                Text("部分标的更新失败", bundle: bundle).foregroundStyle(.orange)
            }
            if let time = job.updated {
                HStack(spacing: 5) {
                    Circle().fill(job.active ? Color.accentColor : QB.statusOk).frame(width: 7, height: 7)
                    Text("行情更新于 \(time)", bundle: bundle)
                }
            }
            if let problem = session.problems[job.id] {
                Text(verbatim: problem.message(bundle)).foregroundStyle(QB.statusError)
            }
            if session.managed {
                if needsKeys {
                    Button { refill() } label: { Text("重新填写 Key", bundle: bundle) }
                } else {
                    Toggle(isOn: Binding(get: { session.automatic.contains(job.id) }, set: { value in
                        Task { await session.update(job.id, auto: value); await session.poll() }
                    })) { Text("自动补数", bundle: bundle) }
                    .toggleStyle(.switch).tint(.green)
                    if session.hasSavedKeys(job.id) {
                        Text("Key 已存入 macOS 钥匙串", bundle: bundle).foregroundStyle(.secondary)
                    }
                }
            }
        }
        .font(.caption)
        .controlSize(.small)
        .buttonStyle(.bordered)
        .disabled(session.busy.contains(job.id))
        .fixedSize(horizontal: false, vertical: true)
    }
}

struct SourceChoices: View {
    @Binding var local: Bool
    let bundle: Bundle

    var body: some View {
        HStack(spacing: 12) {
            choice(false, Text("推荐全市场", bundle: bundle), Text("Alpaca 行情", bundle: bundle),
                   Text("免费模拟盘 Key 拉取美股", bundle: bundle))
            choice(true, Text("本地数据", bundle: bundle), Text("拖入 CSV / Parquet", bundle: bundle),
                   Text("支持单文件或目录", bundle: bundle))
        }
    }

    private func choice(_ file: Bool, _ label: Text, _ title: Text, _ hint: Text) -> some View {
        let selected = local == file
        return Button { local = file } label: {
            VStack(alignment: .leading, spacing: 4) {
                label.font(.caption.bold()).foregroundStyle(selected ? Color.accentColor : .secondary)
                title.font(.headline)
                hint.font(.caption).foregroundStyle(.secondary)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(12)
            .background(selected ? Color.accentColor.opacity(0.12) : .primary.opacity(0.04),
                        in: RoundedRectangle(cornerRadius: 10))
            .overlay(RoundedRectangle(cornerRadius: 10)
                .strokeBorder(selected ? Color.accentColor : .secondary.opacity(0.2), lineWidth: selected ? 2 : 1))
        }
        .buttonStyle(.plain)
        .accessibilityAddTraits(selected ? .isSelected : [])
    }
}

struct AlpacaDraft {
    var keyID = ""
    var secret = ""
    var scope = "curated"
    var frequency = "1d"
    var auto = true
    var problem: AlpacaSession.Problem?
    var keys: AlpacaKeys { AlpacaKeys(key_id: keyID, secret_key: secret) }

    mutating func clear() {
        keyID = ""
        secret = ""
    }
}

private enum CuratedTitle: String {
    case stocks = "热门美股 50"
    case funds = "全球大类资产 ETF"
}

struct AlpacaFields: View {
    @Binding var draft: AlpacaDraft
    let session: AlpacaSession?
    let replacing: AlpacaStatus?
    let bundle: Bundle
    @State var expanded = false

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            VStack(alignment: .leading, spacing: 7) {
                HStack {
                    Text("3 步获取免费 Alpaca 行情密钥", bundle: bundle).font(.headline)
                    Spacer()
                    Link(destination: URL(string: "https://app.alpaca.markets/signup")!) {
                        Text("前往注册页 ↗", bundle: bundle)
                    }
                }
                step(1, Text("注册免费的 Alpaca Paper Trading 模拟盘账号。", bundle: bundle))
                step(2, Text("进入 API Keys，点击 Generate New Key。", bundle: bundle))
                step(3, Text("粘贴两项密钥，提交后存入 macOS 钥匙串。", bundle: bundle))
            }
            .padding(12)
            .background(.primary.opacity(0.04), in: RoundedRectangle(cornerRadius: 10))

            VStack(alignment: .leading, spacing: 5) {
                Text(verbatim: "API Key ID")
                SecureField(text: $draft.keyID) { Text(verbatim: "API Key ID") }
                Text(verbatim: "API Secret Key")
                SecureField(text: $draft.secret) { Text(verbatim: "API Secret Key") }
            }
            .foregroundStyle(.secondary)
            .privacySensitive()
            .textFieldStyle(.roundedBorder)

            HStack {
                Picker(selection: $draft.scope) {
                    Text("美股精选与 ETF", bundle: bundle).tag("curated")
                    Text("美股全市场", bundle: bundle).tag("whole_market")
                } label: { Text("拉取范围", bundle: bundle) }
                Picker(selection: $draft.frequency) {
                    Text("日线，近 5 年", bundle: bundle).tag("1d")
                    ForEach(["1m", "5m", "15m"], id: \.self) { interval in
                        Text("\(interval)，近 30 天", bundle: bundle).tag(interval)
                    }
                } label: { Text("K 线周期", bundle: bundle) }
            }
            .disabled(replacing != nil)
            if draft.scope == "curated", let session {
                if session.lists.isEmpty {
                    Button { Task { await session.loadLists() } } label: {
                        Text("重新加载精选名单", bundle: bundle)
                    }
                } else {
                    DisclosureGroup(isExpanded: $expanded) {
                        ForEach(session.lists, id: \.name) { list in
                            VStack(alignment: .leading, spacing: 4) {
                                switch CuratedTitle(rawValue: list.name) {
                                case .stocks: Text("热门美股 50", bundle: bundle).bold()
                                case .funds: Text("全球大类资产 ETF", bundle: bundle).bold()
                                default: Text(verbatim: list.name).bold()
                                }
                                Text(verbatim: list.symbols.joined(separator: ", "))
                                    .foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
                                    #if DEBUG
                                    .layoutProbe("curated-symbols")
                                    #endif
                            }
                            .frame(maxWidth: .infinity, alignment: .leading)
                            #if DEBUG
                            .transformAnchorPreference(key: LayoutProbeKey.self, value: .bounds) { probes, anchor in
                                probes["curated-list"] = LayoutProbe(anchor: anchor)
                            }
                            #endif
                            .padding(.vertical, 4)
                        }
                        Text("当前名单用于历史回测可能产生幸存者偏差。", bundle: bundle)
                            .foregroundStyle(.secondary)
                            .multilineTextAlignment(.leading)
                            .fixedSize(horizontal: false, vertical: true)
                            #if DEBUG
                            .layoutProbe("curated-notice-text")
                            #endif
                            .frame(maxWidth: .infinity, alignment: .leading)
                            #if DEBUG
                            .transformAnchorPreference(key: LayoutProbeKey.self, value: .bounds) { probes, anchor in
                                probes["curated-notice"] = LayoutProbe(anchor: anchor)
                            }
                            #endif
                    } label: { Text("精选名单", bundle: bundle) }
                }
            }
            Toggle(isOn: $draft.auto) {
                VStack(alignment: .leading, spacing: 3) {
                    Text("开着 App 时自动补最新行情", bundle: bundle).bold()
                    Text("启动时补数，日线在美股收盘后更新。", bundle: bundle)
                        .font(.caption).foregroundStyle(.secondary)
                }.frame(maxWidth: .infinity, alignment: .leading)
            }
            .toggleStyle(.switch).tint(.green)
            .padding(10)
            .background(.primary.opacity(0.04), in: RoundedRectangle(cornerRadius: 9))
            if session?.managed != true {
                Text("请使用 App 启动的内置引擎接入 Alpaca。", bundle: bundle)
            } else if let problem = draft.problem {
                Text(verbatim: problem.message(bundle)).foregroundStyle(QB.statusError)
            }
        }
        .task { await session?.loadLists() }
    }

    private func step(_ number: Int, _ text: Text) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: 7) {
            Text(verbatim: String(number)).foregroundStyle(Color.accentColor)
                .frame(width: 18, height: 18).background(Color.accentColor.opacity(0.14), in: Circle())
            text.fixedSize(horizontal: false, vertical: true)
        }.font(.callout)
    }
}
