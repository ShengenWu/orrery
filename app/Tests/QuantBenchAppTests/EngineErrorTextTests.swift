import Foundation
import Testing
@testable import QuantBenchApp

struct EngineErrorTextTests {
    struct Example {
        let code: String
        let params: [String: String]
        let expected: [String: String]

        init(_ code: String, _ params: [String: String], _ english: String, _ simplified: String, _ traditional: String) {
            self.code = code
            self.params = params
            expected = ["en": english, "zh-Hans": simplified, "zh-Hant": traditional]
        }
    }

    static let examples: [Example] = [
        .init("source_not_registered", ["source_id": "daily"],
              "Data source “daily” is unregistered.",
              "数据源「daily」尚未注册。",
              "資料來源「daily」尚未註冊。"),
        .init("universe_not_registered", ["universe_id": "core"],
              "Universe “core” is unregistered.",
              "标的池「core」尚未注册。",
              "標的池「core」尚未註冊。"),
        .init("source_disabled", ["source_id": "daily", "status": "conflict"],
              "Data source “daily” is disabled (Conflict).",
              "数据源「daily」已停用（冲突）。",
              "資料來源「daily」已停用（衝突）。"),
        .init("workspace_untrusted", [:],
              "Trust this workspace to run the strategy.",
              "运行此策略需要信任当前工作区。",
              "執行此策略需要信任目前的工作區。"),
        .init("oos_budget_exceeded", [:],
              "Out-of-sample budget exhausted.",
              "样本外额度已用尽。",
              "樣本外額度已用盡。"),
        .init("dsl_syntax", ["detail": "expected a value"],
              "Formula syntax error: expected a value",
              "公式语法错误：expected a value",
              "公式語法錯誤：expected a value"),
        .init("dsl_unknown_identifier", ["name": "sales"],
              "Unknown formula identifier or function “sales”.",
              "公式中存在未知标识符或函数「sales」。",
              "公式中有未知的識別碼或函式「sales」。"),
        .init("dsl_lookahead", ["detail": "close[-1]"],
              "Lookahead is forbidden: close[-1]",
              "公式禁止引用未来数据：close[-1]",
              "公式禁止引用未來資料：close[-1]"),
        .init("dsl_arity", ["name": "abs", "expected": "1", "got": "2"],
              "“abs” expects 1 arguments, got 2.",
              "「abs」需要 1 个参数，实际传入 2 个。",
              "「abs」需要 1 個引數，實際傳入 2 個。"),
        .init("dsl_type_mismatch", ["detail": "ts_mean"],
              "“ts_mean” needs an integer or duration for its window.",
              "「ts_mean」的窗口参数必须是正整数或时长。",
              "「ts_mean」的視窗引數必須是正整數或時長。"),
        .init("field_not_found", ["source_id": "daily", "field": "sales"],
              "Data source “daily” has no field “sales”.",
              "数据源「daily」缺少字段「sales」。",
              "資料來源「daily」缺少欄位「sales」。"),
        .init("universe_empty_in_window", ["universe_id": "core"],
              "Universe “core” is empty in this window.",
              "标的池「core」在所选区间内没有成分。",
              "標的池「core」在所選區間內沒有成分。"),
        .init("no_bars", ["source_id": "daily", "universe_id": "core"],
              "Data source “daily” has no bars for universe “core”.",
              "数据源「daily」中没有标的池「core」的行情。",
              "資料來源「daily」中沒有標的池「core」的行情。"),
        .init("timeframe_finer_than_source", ["timeframe": "4h", "frequency": "1d"],
              "Timeframe 4h is finer than source frequency 1d.",
              "周期 4h 小于数据源频率 1d 对应的周期。",
              "週期 4h 小於資料來源頻率 1d 對應的週期。"),
        .init("timeframe_required", ["source_id": "minute"],
              "Choose a timeframe (4h, 1d, or 1w) for “minute”.",
              "请为数据源「minute」指定周期（4h、1d 或 1w）。",
              "請為資料來源「minute」指定週期（4h、1d 或 1w）。"),
        .init("invalid_window", ["start": "2024-03-02", "end": "2024-03-01"],
              "Invalid window: 2024-03-02 to 2024-03-01.",
              "区间无效：2024-03-02 至 2024-03-01。",
              "區間無效：2024-03-02 至 2024-03-01。"),
        .init("preview_superseded", [:],
              "A newer request replaced this preview.",
              "此预览已被更新的请求替代。",
              "此預覽已被更新的請求取代。"),
    ] + ["15m", "30m", "2h", "1w"].map { frequency in
        Example("timeframe_finer_than_source", ["timeframe": "4h", "frequency": frequency],
                "Timeframe 4h is finer than source frequency \(frequency).",
                "周期 4h 小于数据源频率 \(frequency) 对应的周期。",
                "週期 4h 小於資料來源頻率 \(frequency) 對應的週期。")
    }

    @Test(arguments: ["abc", "15x", "", "15m\n"])
    func invalidFrequencyPreservesTheOriginalMessage(frequency: String) {
        let fallback = "Original engine message"
        #expect(EngineErrorText.message(code: "timeframe_finer_than_source",
                                       params: ["timeframe": "4h", "frequency": frequency],
                                       fallback: fallback) == fallback)
    }

    @Test func invalidOrUnrecognizedMetadataPreservesTheOriginalMessage() {
        let fallback = "Original engine message"
        #expect(EngineErrorText.message(code: nil, params: nil, fallback: fallback) == fallback)
        #expect(EngineErrorText.message(code: "future_error", params: [:], fallback: fallback) == fallback)
        #expect(EngineErrorText.message(code: "source_not_registered", params: nil, fallback: fallback) == fallback)
        #expect(EngineErrorText.message(code: "source_not_registered", params: ["source_id": " "], fallback: fallback) == fallback)
        #expect(EngineErrorText.message(code: "dsl_arity", params: ["name": "abs", "expected": "1.5", "got": "2"], fallback: fallback) == fallback)
        #expect(EngineErrorText.message(code: "source_disabled", params: ["source_id": "daily", "status": "invalid"], fallback: fallback) == fallback)
        #expect(EngineErrorText.message(code: "invalid_window", params: ["start": "2024-02-31", "end": "2024-02-01"], fallback: fallback) == fallback)

        for example in Self.examples where !example.params.isEmpty {
            for key in example.params.keys {
                var params = example.params
                params.removeValue(forKey: key)
                #expect(EngineErrorText.message(code: example.code, params: params, fallback: fallback) == fallback)
            }
        }
    }
}
