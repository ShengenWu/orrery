# Quant-Bench Demo

全部行情和行业标签均为确定性合成数据。工作区自带两套行情，可离线读取。回测和冒烟测试只需内置 `standard` 适配器。仅重新生成数据需要 Python 和 PyArrow（提交的数据由 PyArrow 24.0.0 生成）。

## 在 macOS App 打开

启动 Quant-Bench，按 ⌘O（文件 → 打开工作区…），选择 `examples/demo-workspace`。在工作区选择 `demo_us_8` 美股池或 `demo_crypto_4` 加密资产池查看合成行情。完成下面的 CLI 回测后，可在 App 打开同一目录查看已保存的运行。切换到 App 接管工作区前，先用 Ctrl-C 结束手动启动的 daemon。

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

如需重做一次 agent 研究流程，可从演示目录的干净副本重新开始。重新生成数据时，在演示目录运行 `python3 data/generate.py`。HTTP 冒烟测试使用由同一份 Parquet 派生的 `data/demo_sector.arrow` 流。Python 子进程策略示例将在 M7.1b 合入后补充。
