# 指南：注册数据源和标的池

> 给 Agent 和用户看的操作说明。完整设计见 `docs/06-data-model.md` §5.1。

注册表在 `~/Library/Application Support/quant-bench/registry.toml`（可用环境变量 `QB_REGISTRY` 覆盖），本机所有研究项目共用。注册只记录位置和元信息，**不复制数据**。

## 1. 判断用哪种适配器

先看原始数据（列名、文件组织方式），对照 `qb://guides/data-format`：

- 已经是标准格式的 Parquet / CSV → `--adapter standard --layout long|per_symbol`。
- 不是 → 按 `qb://guides/write-adapter` 写一个 Rust 适配器。不要建议用户把数据转换后另存一份。

## 2. 注册数据源

```bash
qb source register vendor_daily \
  --name "某数据商日线" --market US --frequency 1d --timezone America/New_York \
  --currency USD --adjustment total_return \
  --path /Volumes/data/vendor/daily --adapter standard --arg layout=long
```

标准 CSV 或 Parquet 也可直接把单个文件传给 `--path`。文件名为标的代码时选 `layout=per_symbol`，文件内有 `symbol` 列时选 `layout=long`。

MCP：`register_source`，参数同上（`adapter_args` 里放 `layout` 等额外键）。注册时会自动抽样校验：启动适配器、列出标的、读几个标的和最近一周全市场，检查格式。不通过就不写入，并返回具体问题。

注册后可以：

- `qb source list`：查看全部数据源、字段、覆盖范围和错误。
- `qb source test <id>`：重新校验（改了适配器以后用）。

## 3. 注册标的池

截面因子和组合回测都在一个标的池内进行。一个标的池只属于一个市场。

```bash
# 固定列表
qb universe register us_etf_core --market US --type static --symbols US:SPY,US:QQQ,US:TLT
# 时点成分（由某个数据源的适配器 membership 接口提供，例如历史 SP500 成分）
qb universe register sp500_pit --market US --type membership --source massive_us_daily --membership sp500
# 某数据源每天有数据的全部标的
qb universe register us_all --market US --type all --source massive_us_daily
```

## 4. 设定默认值

- 每个市场的默认数据源：注册表 `[markets.US] primary_source = "…"`。请求不指定数据源时使用它；某市场只有一个日线数据源时自动选中。
- 研究项目的默认标的池：项目根目录 `quant-bench.toml` 的 `[workspace] default_universe = "…"`。

## 5. 使用

因子和策略都不绑定数据。评估和回测时才指定 `universe_id`、`source_id` 和时间窗口，例如 MCP `run_backtest`：

```json
{
  "strategy": { "id": "…", "name": "…", "signals": […], "portfolio": {…} },
  "universe_id": "us_etf_core",
  "source_id": "vendor_daily",
  "window": { "in_sample": ["2016-01-04", "2022-12-30"], "out_of_sample": ["2023-01-03", "2026-12-11"] }
}
```

省略 `universe_id` / `source_id` 时使用上面的默认值；基准默认是市场基准（美股 `US:SPY`）。
