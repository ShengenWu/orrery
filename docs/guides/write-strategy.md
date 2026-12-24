# 编写 Python 策略子进程

[English](write-strategy.en.md) · [Python SDK](../../sdk/python) · [回测请求契约](../../spec/BacktestRequest.schema.json)

## 生成策略骨架

在工作区内运行：

```sh
qb strategy scaffold --lang python --template pairs --name my_pairs
```

三个官方模板分别为 `pairs`（滚动 OLS 配对交易）、`rolling-ml`（用 LightGBM 滚动训练）和 `mvo`（用 CVXPY 做均值方差优化）。策略 ID 长度为 1–64 字符，可用 ASCII 小写字母、数字、下划线和连字符。默认输出位置为当前目录下的 `strategies/<id>/`。

```text
<workspace>/strategies/<id>/
  strategy.py
  strategy.toml
  README.md
```

在所选的 Python 3.11+ 环境中安装 SDK 和模板所需依赖。在 `strategy.toml` 中设置 `lookback_bars`，并按需声明行情字段 `fields`、已注册因子 `factors` 和默认参数 `params`。骨架会写入 `command = ["python", "strategy.py"]`。删去这一行即可使用 `QB_PYTHON` 指定的解释器，默认是 `python3`。

## 在回测中绑定本地策略 ID

将策略的 `spec_version` 设为 `2`，并提供 `portfolio`（可为空对象）。`StrategySpec.subprocess` 只按 `strategy_id` 在当前工作区中定位策略。HTTP 和 MCP 请求使用 `deny_unknown_fields`，因此 `subprocess` 拒绝 `command`、`argv`、`path`、`cmd`、`args`、`exe`。可选的 `params` 逐键覆盖 TOML 默认参数，`timeout_ms` 控制每次响应的超时（默认 30,000 毫秒）。

省略非空的 `signals`，以及声明式组合字段 `portfolio.select`、`sizing`、`scale`、`exit`、`overlay`、`rebalance_config`。按目标权重运行的策略可用 `portfolio.budget`。[演示请求](../../examples/demo-workspace/specs/04_subprocess_momentum.json)提供完整写法。

## 配置本地进程

- 仅由工作区作者编写的 `strategy.toml` 可以设置 `command`。`command[0]` 必须是 `python`、`python3`、与环境变量 `QB_PYTHON` 一致的解释器或策略目录内的可执行文件。如果直接指定 Python 解释器，须运行目录内的脚本。脚本前只允许 `-u`、`-B`、`-O`、`-OO`、`-s`、`-S`、`-q`，可用 `--` 结束选项。内联代码 `-c` 与模块运行 `-m` 均会被拒绝。
- 策略目录及其内容必须是实际目录或普通文件，禁止符号链接。参与哈希的文件合计最多 64 MiB，跳过点文件、`__pycache__` 和 `.pyc`，并单独计算 TOML 的哈希。
- 进程以策略目录为工作目录，只继承宿主的 `PATH`、`HOME`、`LANG`、`TMPDIR` 和 `QB_*`，并设置 `PYTHONHASHSEED=0`。引擎会清除 `PYTHONPATH`，请在所选解释器中安装 SDK。使用 daemon 时，在启动 daemon 前设置 `QB_PYTHON`。

## 读取窗口并返回决策

继承 `quant_bench.strategy.Strategy`，在入口调用 `run_strategy`。首次回调会收到截至决策 bar 的 Arrow IPC 历史窗口，后续只发送上次回调后新增的 bar。`ctx.window()` 会跨回调保留最多 `lookback_bars + 1` 个时间戳的记录，`ctx.latest()` 只取最新时间戳。用 `ctx.members` 看当前标的池成员。通过决策对象返回 `next_wakeup_bars: n` 后，第 *n* 根新增 bar 才会再次回调。期间持仓权重随价格变化。

默认的 `target_weights` 模式返回 `Targets`。引擎按生效的执行配置撮合目标权重，最早在下一根 bar 成交。要输出订单，声明 `capability = "orders"` 并返回 `Orders`，同时使用 `accounting = "shares"`。订单从下一根 bar 开始参与撮合。

## 成分掩码

协商成功后，`ctx.window()` 和 `ctx.latest()` 的末列为不可空的布尔列 `in_universe`，表示标的在该行 `ts` 时是否属于标的池。回看窗口可能包含标的入池前或出池后的历史行。按历史时点选股前，应保留 `in_universe == True` 的行。使用 `ctx.window(only_members=True)` 可按各行的历史时点筛选。若要在当前 bar 生成候选标的，使用 `ctx.members` 确认当前成员。

`ctx.window()` 默认保留全部行。旧引擎发送的 Arrow 数据没有成分掩码，仍可读取原始窗口。此时调用 `ctx.window(only_members=True)` 会抛出 `ValueError`。在尚未收到首个 Arrow 数据流时也会抛出该错误。若 SDK 未声明掩码支持，运行证据会提示成分前视风险。请在 `strategy.toml` 中为自定义字段或因子使用其他名称，`in_universe` 为保留列名。

## 授信、重放与排查失败

核对工作区和策略代码后，通过 App 弹窗或 `qb workspace trust --workspace <目录>` 授信。未授信的回测在启动策略前返回 HTTP 409。在 macOS 上，长回测期间执行 `qb workspace untrust --workspace <目录>` 会通知引擎终止在途策略与本地适配器的进程组，被中断的请求返回 HTTP 409。调用 `setsid` 新建会话的后代进程可以脱离原进程组。授信代码以引擎用户的系统权限执行。[工作区信任契约](../02-contract-and-agent-protocol.md#工作区信任模型)

已保存的运行包含三类 SHA-256 证据，分别是策略文件（`code`）、`strategy.toml`（`config`）和依赖清单（`deps`，Python 策略包含解释器版本）。重放会重新检查授信和哈希。发生漂移时默认返回 HTTP 409 并列出受影响的类别。如果确认接受漂移，可以在重放请求中传入 `allow_strategy_drift: true`，并核对结果报告中的变动。

正式回测失败时，可在 `<state_dir>/runs/failed/<run_id>/` 找到已完成部分的净值与成交、`error.json`，以及最多 1 MiB 的 `stderr.log`。引擎保留最近 20 个失败记录。子进程策略暂不支持网格扫描、滚动前推或稳定性 `Sweep`，请求会在启动子进程前被拒绝。

## 运行示例

在运行策略的 Python 环境中执行 `pip install quant_bench-0.1.2-py3-none-any.whl` 安装发布版 SDK。源码开发时，在仓库根目录执行 `pip install -e sdk/python`。以下示例从仓库根目录执行。

```sh
cd examples/demo-workspace
qb workspace trust
qb backtest --workspace . --spec specs/04_subprocess_momentum.json
```

[演示策略目录](../../examples/demo-workspace/strategies/demo_momentum/)包含确定性的 20 日动量 Top-3 等权策略，复用 `demo_us_daily` 和 `demo_us_8`。[演示说明](../../examples/demo-workspace/README.md)
