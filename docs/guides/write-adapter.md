# 指南：编写 Rust 数据适配器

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
