# Quant-Bench Demo

全部行情和行业标签均为确定性合成数据，可离线读取。前三个策略只使用内置 `standard` 适配器，打开工作区和运行这些策略无须授信或安装 Python。第四个策略需要授信和 Python 环境。

本地 `registry.toml` 的 `[markets.US]` 与 `[markets.CRYPTO]` 按整条替换语义覆盖全局同名市场条目，包括主数据源和默认基准。

## 在 macOS App 打开

启动 Quant-Bench，按 ⌘O（文件 → 打开工作区…），选择 `examples/demo-workspace`。在工作区选择 `demo_us_8` 美股池或 `demo_crypto_4` 加密资产池查看合成行情。完成下面的 CLI 回测后，可在 App 打开同一目录查看已保存的运行。切换到 App 接管工作区前，先用 Ctrl-C 结束手动启动的 daemon。

回测编辑器的数据源选择器在打开时预选可用的市场主源。未选中任何源时显示「未选择」，主源停用时须手动选择可用源。

## 用 CLI 运行

准备好 `qb`、`curl` 和 `jq`。从仓库根目录在第一个终端启动 daemon：

```sh
cd examples/demo-workspace
qb serve --workspace . --port 0
```

等待终端输出 `listening`。在第二个终端从仓库根目录进入演示目录，注册 Parquet 行业数据和两个 DSL 因子：

```sh
cd examples/demo-workspace
api="$(jq -er '.url' .quant-bench/daemon.json)/api/v1"
qb dataset register --workspace . --id demo_sector --file data/demo_sector.parquet
jq -c '.[]' specs/factors.json | while IFS= read -r factor; do
  curl -fsS "$api/factors" -H 'Content-Type: application/json' --data-binary "$factor" || exit
  printf '\n'
done
```

`sector` 按各标的标签生效日向后匹配。多因子策略每个行业最多选一只股票，海龟策略将 UTC 小时线重采样为 4 小时线，并用 ATR 定仓和跟踪止损。

```sh
qb backtest --workspace . --spec specs/01_rank_multifactor.json
qb backtest --workspace . --spec specs/02_rule_turtle_4h.json
```

## 研究样例

在同一终端继续。示例先创建假设，再以 agent 身份发起第三个回测并使用默认的一次样本外额度。DSR 和 Finding 都引用本次服务端返回的 run ID。

```sh
hypothesis_id=$(curl -fsS "$api/hypotheses" -H 'Content-Type: application/json' \
  --data-binary @specs/03_research_hypothesis.json | jq -er '.id')
run_id=$(curl -fsS "$api/runs" -H 'Content-Type: application/json' -H 'X-QB-Actor: agent' \
  --data-binary @specs/03_research_oos_momentum.json | jq -er '.run_id')
curl -fsS "$api/hypotheses/$hypothesis_id" | jq -e '.hypothesis | .oos_budget == 1 and .oos_used == 1'
curl -fsS "$api/runs/$run_id/dsr?segment=out_of_sample" | jq .
jq --arg run_id "$run_id" '.run_ids = [$run_id]' specs/03_research_finding.json |
  curl -fsS "$api/hypotheses/$hypothesis_id/findings" -H 'Content-Type: application/json' --data-binary @- | jq .
```

人类用户也可在假设已创建后直接从 CLI 运行同一份研究请求：

```sh
qb backtest --workspace . --spec specs/03_research_oos_momentum.json
```

如需重做一次 agent 研究流程，可从演示目录的干净副本重新开始。

## Python 子进程策略

[`04_subprocess_momentum.json`](specs/04_subprocess_momentum.json) 调用 [`demo_momentum`](strategies/demo_momentum/)，使用已有的 `demo_us_daily` / `demo_us_8`，每日等权持有 20 个交易日涨幅最高的三只合格标的。

先核对策略目录，再对工作区执行 `qb workspace trust`。在实际运行策略的 Python 3.11+ 环境中安装 SDK，安装时会引入 PyArrow。引擎只继承指定的宿主变量，`PYTHONPATH` 会被清除，单靠它无法导入 SDK。若使用 venv，把 `QB_PYTHON` 指向该环境的解释器，且应在启动 daemon 前设置。已运行的 daemon 若使用了其他解释器，请重启它或停止后直接用 CLI 运行。

发布版用户在运行策略的环境中执行 `pip install quant_bench-0.1.0-py3-none-any.whl`。源码开发时，在仓库根目录执行 `pip install -e sdk/python`。以下命令从仓库根目录执行。使用 venv 时，请先激活该环境。

```sh
export QB_PYTHON="$(command -v python3)"
cd examples/demo-workspace
qb workspace trust
qb backtest --workspace . --spec specs/04_subprocess_momentum.json
```

## 重新生成数据

如需重新生成数据，在演示目录运行 `python3 data/generate.py`。提交的数据由 PyArrow 24.0.0 生成。HTTP 冒烟测试使用由同一份 Parquet 派生的 `data/demo_sector.arrow` 流。
