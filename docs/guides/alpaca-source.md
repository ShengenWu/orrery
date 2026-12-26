# Alpaca 托管源与引擎控制接口

日线为默认频率。来源为 Alpaca 历史 SIP，原价 `adjustment=raw`，关闭供应商代码重映射 `asof=-`。分钟支持 `1m`、`5m`、`15m`，仅保存已结束且超过 SIP 延时的常规交易时段 bar。交易日、节假日和提前收盘依据 Alpaca 交易日历，时区为 `America/New_York`。

## 应用如何交接运行时凭证

启动 `qb serve --alpaca-stdin --exit-on-stdin-eof`，为子进程提供匿名 stdin 管道，保持管道打开。读到 stdout 的 `listening` 事件后，在 stdin 写入换行分隔的 UTF-8 JSON。每帧上限 4096 字节，包含末尾换行。控制帧通过 UNIX 管道进入，运行中的 HTTP、MCP 和 CLI 参数没有凭证入口。App 在 Wave 2 从 macOS 钥匙串获得两个值。示例请使用模拟凭证。

| `op` | 字段 | 行为 |
| --- | --- | --- |
| `connect` | `source_id`、`key_id`、`secret_key`、`settings` | 在内存安装凭证，首次连接立即排队。重启后已注册的托管源可省略 `settings`。同一源正在刷新时，更换凭证返回 `ok:false`，可在任务结束后重试。 |
| `refresh` | `source_id` | 为已连接且空闲的源立即排队。 |
| `disconnect` | `source_id` | 清除调度器中持有的凭证并停止后续排队。已经开始的批次可以完成。 |

`settings` 接受 `since`（`YYYY-MM-DD`，必填）、`frequency`（默认 `1d`）、`scope`（默认 `curated`，另有 `whole_market`）和 `account`（默认 `paper`，另有 `live`）。首建日线的 `since` 最早为 2016-01-01。首建分钟源可选择近 30 天的起始日，持续刷新会保留此前积累的记录。不同频率使用不同 source ID。首次成功发布后，源的范围、频率、账号环境和起始日随行情注册保留。

每帧收到 `{"event":"alpaca_control","ok":true}` 或 `{"event":"alpaca_control","ok":false}`。这个布尔值表示帧是否接受。下载、鉴权、供应商故障和逐标的结果通过状态接口查看。帧、认证头及供应商错误正文均无需记录。密钥只用于固定 Alpaca HTTPS 端点的敏感请求头；客户端关闭代理、重定向和隐式重试。

## 状态和名单

- `GET /api/v1/alpaca/curated`（MCP `alpaca_curated`）返回有序的「热门美股 50」及「全球大类资产 ETF」。一轮精选刷新请求两张名单的 62 个标的。名单为当期示例，回测存在幸存者偏差。
- `GET /api/v1/alpaca/status`（MCP `alpaca_status`）返回每个任务的 `source_id`、`settings`、`last_success`、`next_run`、`state`、`error`、`successful_symbols` 和 `failed`。时间均为 UTC。状态包括 `needs_credentials`、`pending`、`running`、`ready`、`partial`、`failed`。部分成功返回固定错误码和逐标的明细。全标的失败、鉴权、限频、服务异常和格式异常有独立错误码。
- 日线在连接时补拉，交易日纽约 16:30 后刷新一次。分钟源在运行期间按 `max(频率, 5 分钟)` 从上次完成后排下一轮。API 和 CLI 的普通源列表及校验可使用已经发布的托管快照。

Basic 套餐文档列出 2016 年起的历史、每分钟最多 200 次历史请求和实时 IEX。免费历史 SIP 查询的结束时间需要至少滞后 15 分钟。引擎留 16 分钟缓冲，请求按约 187 次/分钟限速，429 结合 `Retry-After`、`X-RateLimit-Reset` 和指数退避处理，网络和 5xx 进行有界重试。每页上限 10,000 行，按返回的 `next_page_token` 续页。全市场范围为当前 Alpaca 资产目录中的 active US equities，依赖该目录对当前标的的覆盖。

## 快照与身份观测

注册条目的 path 指向当前快照目录。每个标的使用一个 CSV，例如 Alpaca `BRK.B` → `BRK.B.csv` → Orrery `US:BRK.B`。刷新按标的从现有尾部回叠一段时间，补写缺行和供应商修正，按时间去重。已有快照可供已保存运行引用，快照占用的磁盘空间随更新增长。使用原价的研究需另外提供适用的公司行动。

- `identity_observations.v1.jsonl` 为追加式资产目录观测。字段包括 `source`、全市场码 `symbol`、`alpaca_asset_id`、`origin`、`observed_at`、`known_at` 和两个为 null 的 `valid_from`、`valid_to`。观测来自 `/v2/assets`，两个时间是同一个实际 UTC 时刻。当前 UUID 只覆盖观测时点。目录缺项与代码变化需要独立历史证据。
- `download_coverage.v1.jsonl` 记录 feed、复权与 asof 选项、频率、请求范围、逐标的返回行数、失败明细和批次完整性。范围为每个请求的 `requested[symbol]` 到共享 `end`，均含边界。有效下载结果随注册表变更一次性发布。整体失败保留上一快照，由状态接口呈现此次错误。只保留当时已经观察到的供应商状态。

参考 [Basic 套餐和限额](https://docs.alpaca.markets/us/docs/about-market-data-api)、[历史 SIP 的访问条件](https://docs.alpaca.markets/us/docs/market-data-faq)、[历史 bars 与分页](https://docs.alpaca.markets/us/reference/stockbars)、[资产目录](https://docs.alpaca.markets/us/docs/working-with-assets)、[交易日历](https://docs.alpaca.markets/us/v1.4.2/reference/getcalendar-1)。
