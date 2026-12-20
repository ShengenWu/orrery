# 指南：编写数据适配器

[English](write-adapter.en.md) · [数据模型与格式](../06-data-model.md)

> 给 Agent 和用户看的操作说明。数据格式见 `qb://guides/data-format`，完整设计见 `docs/06-data-model.md` §5.2。

原始数据不是标准格式时，写一个适配器：一个小 Rust 程序，**按请求读取原始文件，实时输出标准格式**。原始数据只存一份，不要先转换再存一份。

## 1. 生成工程

```bash
qb source scaffold ~/qb-adapters/my_source
cd ~/qb-adapters/my_source
```

生成的工程依赖 `qb-adapter-sdk`，`src/main.rs` 里有一个可以直接改的骨架。

## 2. 实现 `Adapter` trait

```rust
impl Adapter for MySource {
    fn describe(&self) -> Result<SourceDescription>;               // 市场、频率、时区、币种、复权、字段、自然顺序
    fn instruments(&self) -> Result<Vec<InstrumentEntry>>;         // 每个标的的起止日期；必须快
    fn read(&self, req: &ReadRequest, sink: &mut BarSink) -> Result<()>; // 按请求读
    fn membership(&self, name: &str) -> Result<Vec<MembershipRow>> // 可选：时点成分表
}
```

要点：

1. **必须下推**。`read` 只打开请求涉及的文件：
   - 一标的一文件（`NaturalOrder::BySymbol`）：只读 `req.symbols` 里的文件；`req.symbols == None` 表示全部。
   - 一日一文件（`NaturalOrder::ByTime`）：只读 `req.start..=req.end` 范围内的文件，再按 `req.wants_symbol()` 过滤行。
   - 用 `req.wants_symbol(&id)`、`req.wants_date(d)` / `req.wants_date_str("YYYY-MM-DD")` 判断。
2. **输出全局 ID**：`sink.push("US:AAPL", ts, &bar)`，市场前缀必须和 `describe().market` 一致。
3. **时间**：日线推 `Ts::Date(NaiveDate)`；日内推 `Ts::Millis(utc_ms)`（K 线开始时刻）。同一标的内按时间严格递增推送。
4. **单位**：价格为每股价格，成交量为股数（或币数）。没有的可选字段留 `None`。
5. **`instruments()` 要快**：原始数据按日期分文件时，第一次调用可以扫一遍建索引，缓存到数据目录旁边（例如 `<path>/.qb-index.json`），后续直接读缓存。
6. **不要往 stdout 打印**：stdout 是数据通道，日志用 `eprintln!`。
7. 自定义参数：注册表里写的额外键（如 `calendar = "nyse"`）会以 `--calendar nyse` 传给适配器，用 `args.get("calendar")` 读取。

## 3. 本地测试

```bash
cargo run --release -- test --path /path/to/raw/data
cargo run --release -- test --path /path/to/raw/data --symbols US:AAPL,US:MSFT
```

它会调用 `describe`、`instruments`，抽样读取几个标的的全部历史和最近一周的全市场数据，按标准逐条校验并打印耗时，最后一行是 `RESULT: PASS` 或 `RESULT: FAIL`。

## 4. 构建并注册

```bash
cargo build --release
qb source register my_source \
  --name "我的数据源" --market US --frequency 1d --timezone America/New_York \
  --currency USD --adjustment split \
  --path /path/to/raw/data --adapter ~/qb-adapters/my_source
```

`--adapter` 可以是工程目录（引擎运行 `target/release/<包名>`）或可执行文件路径。注册时会自动抽样校验，不通过就不会写入注册表（`--force` 可以强制写入）。改了适配器代码后重新 `cargo build --release`，再运行 `qb source test my_source` 即可，引擎会在下次读取时启动新进程。

## 5. 运行方式

引擎首次用到数据源时启动 `<adapter> serve --path <path> --market … [--key value]…`，进程常驻；请求是 stdin 上的一行 JSON，数据以 Arrow IPC 流写回 stdout。适配器崩溃只影响它自己，引擎会报错并在下次请求时重启它。

在 `registry.toml` 中填写凭据。每次启动带凭据数据源的 `serve` 进程时，引擎在首个业务请求前通过 stdin 发送 `{"op":"init","args":{…}}`。新版 SDK 会在适配器构造前合并参数。手写协议适配器须接收该行，将 `args` 合并到启动参数（同名键以 `init` 为准），并回复 `{"ok":true,"result":{"init":true}}`。表和数组以 JSON 传递。无凭据的数据源沿用原启动协议。独立 `test` 子命令不读取 stdin。校验带凭据的数据源时，先在 `registry.toml` 登记并人工授信，再运行 `qb source test <id>`。详见 [凭据初始化与诊断脱敏](../02-contract-and-agent-protocol.md#适配器凭据初始化)。

## 6. 用 Rust SDK 编写事件源

在 `describe` 中返回 `SourceKind::Events`，并在注册表条目中设置 `kind = "events"`。可填写 `frequency = "events"` 或省略该项。声明事件的数值和分类列。Trait 仍要求实现 `read`，事件读取在 `read_events(&self, req: &ReadRequest, sink: &mut EventSink) -> Result<()>` 中完成。

每行输出标的、UTC 毫秒格式的 `event_time` 和 `available_at`，以及请求投影的字段。按 `available_at` 的 UTC 日期过滤，包含日期范围首尾。注册表显式配置正整数延迟（如 `delay = "1d"`）时可以省略整列 `available_at`，通过 `EventSink::omit_available_at()` 也可声明空流的省略模式。此时按 `event_time` 过滤。请求字段的缺失值用 `EventValue::Null`。

引擎按 `available_at` 或 `event_time + delay` 计算可见时刻，与目标 bar 的结束时间对齐。修订单独保留一行，并记录自己的可见时间。同一个 `cargo run --release -- test --path …` 走 SDK 的 `self_test`，调用 `read_events` 并校验 Arrow 事件流。[事件源契约](../02-contract-and-agent-protocol.md#事件型数据源m73b)

## 7. 用 Python SDK 编写适配器

Python SDK 支持 `bars` 和 `events`。默认 `kind` 为 `"bars"`，行情适配器在 `read` 中使用 `BarSink`。参见 [SDK 实现](../../sdk/python/src/quant_bench/adapter.py)和[合成行情适配器](../../sdk/python/examples/sample_adapter.py)。

在 Python 3.11+ 环境中执行 `pip install quant_bench-0.1.0-py3-none-any.whl` 安装发布版 SDK。源码开发时，在仓库根目录运行 `pip install -e sdk/python`。确保 `qb` 在 `PATH` 中，再从仓库根目录运行源码示例。

```sh
python3 sdk/python/examples/sample_adapter.py test --path examples/demo-workspace/data --frequency 4h
```

示例自行生成测试行情。测试使用临时注册表调用 `qb source test`，通过 `PATH` 或 `QB_BIN` 查找 `qb`。

### 事件源

在注册表和 `SourceDescription` 中设置 `kind = "events"`。`frequency` 可用 `"events"` 或空字符串。在 `read_events` 中按请求投影构造 PyArrow 批次，并调用 `EventSink.write_batch`。`sink.schema` 提供事件键和投影字段的类型。以下示例使用同一 `event_time` 给出首次发布和后续修订。

```python
from datetime import datetime, timezone

import pyarrow as pa

from quant_bench import Adapter, EventSink, InstrumentEntry, ReadRequest, SourceDescription, run


class Earnings(Adapter):
    def __init__(self, args):
        self.symbol = "US:AAPL"

    def describe(self):
        return SourceDescription(
            "US", "events", "UTC", "USD", "raw", ["eps"], "by_symbol",
            ["rating"], kind="events",
        )

    def instruments(self):
        return [InstrumentEntry(self.symbol, "2024-01-02", "2024-01-04")]

    def read(self, req, sink):
        raise NotImplementedError

    def read_events(self, req: ReadRequest, sink: EventSink) -> None:
        event_time = datetime(2024, 1, 2, 15, tzinfo=timezone.utc)
        releases = [
            (datetime(2024, 1, 3, 21, tzinfo=timezone.utc), 2.0, "initial"),
            (datetime(2024, 1, 4, 20, tzinfo=timezone.utc), 1.8, "revised"),
        ]
        schema = sink.schema
        columns = {field.name: [] for field in schema}
        for available_at, eps, rating in releases:
            if req.wants_symbol(self.symbol) and req.wants_date(available_at.date().isoformat()):
                row = dict(symbol=self.symbol, event_time=event_time,
                           available_at=available_at, eps=eps, rating=rating)
                for name in columns:
                    columns[name].append(row[name])
        sink.write_batch(pa.RecordBatch.from_arrays(list(columns.values()), schema=schema))


if __name__ == "__main__":
    run(Earnings)
```

显式 `available_at` 每行必填且不早于 `event_time`，请求日期按 `available_at` 的 UTC 日期过滤。注册表设有正 `delay`（如 `delay = "1d"`）时，可以在取用 `sink.schema` 前调用 `sink.omit_available_at()` 省略整列，并改按 `event_time` 的 UTC 日期过滤。将示例存为 `earnings.py` 后运行 `python3 earnings.py test --path .`。对省略整列的版本，自测时传入 `--delay 1d`。

## 8. 使用工作区本地注册表

在 `quant-bench.toml` 同级的 `registry.toml` 中新增或覆盖条目。引擎按 ID 整条替换同名的数据源、标的池和市场条目，并以工作区为基准解析本地相对路径。[演示工作区](../../examples/demo-workspace)使用内置 `standard` 适配器，无须授信或安装 Python 即可打开。[演示注册表](../../examples/demo-workspace/registry.toml)展示了本地路径与市场覆盖。`qb source register` 写入全局注册表，需要仅在工作区内生效的条目时请直接编辑本地文件。

未授信时，本地自定义源处于停用状态，仍会遮蔽同 ID 的全局源。核对注册表与适配器程序后，可通过 App 弹窗或 `qb workspace trust --workspace /path/to/workspace` 授信。授信绑定本地注册表的原始字节。编辑后重载会刷新配置，修改任意字节后须重新核对并授信。在 macOS 上运行 `qb workspace untrust` 会撤销信任，并终止在途本地适配器进程组。[工作区信任契约](../02-contract-and-agent-protocol.md#工作区信任模型)
