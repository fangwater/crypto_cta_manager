# Paper 账户

Paper 账户是 Manager 内部的模拟账户：和普通账户一样绑定策略、接收目标，背后没有 Exec、执行库、柜台或交易所账户。
Manager 不下发目标，而是按理论 TWAP／VWAP 模拟执行，只展示理论净值。它和 Virtual 不同：Virtual 只是供真实账户跟随的配置模板，
自己没有净值；Paper 是可以单独查看净值的账户，在 crypto 下也可以跟随 Virtual。

## Crypto

`[[sources]]` 设置 `kind = "paper"`。示例见 `config/cta-manager.example.toml` 末尾。

- 配置：只保留 id、account、venue 和费率。设置了 `rocksdb_path`、`exec_config_url`、`exec_viz_url`、`gateway_prefix`、
  `ipc_namespace`、`account_ipc_service`、`env_path` 或 `target_proxy` 时，启动直接拒绝。`monitor_enabled` 固定为 false。
  Paper 不能作为托管账户（`[accounts]`）的执行腿。
- 存储：内部把执行库路径固定在 `/dev/null/cta-paper/<id>`，这个路径不可能存在。所有 Exec RocksDB 读取都只会看到
  "无执行库"，或直接报错，不会误读其他账户的库。
- 发布：普通目标推送、Virtual 跟随和模板同步、手动发布、停止，都照常写入目标归档，并冻结份数和理论费率；但不写 Exec Redis，
  不发 reload IPC，也不做交易所账户模式检查。推送结果中该 binding 的 `published` 为 null，不视为失败。
- 理论执行：固定使用"理论3min_vwap"和"理论3min_twap"两条参考，不包含瞬时 taker。按 (账户, binding) 的目标到目标 delta 逐策略执行，
  不同策略之间不轧差。费用使用归档时冻结的理论费率。
- 界面：账户卡片显示"Paper · 理论净值"标识。账户 binding 可以编辑；Exec 下单参数页对 Paper 不可用。净值页只显示理论曲线。
  不做实时权益、Funding 和每日权益重建。

## 国内期货

设置 `adapter = "paper"`，并在 `[sources.paper]` 中配置执行和费率。示例见 `config/cn-futures-manager.example.toml` 末尾。

- 执行：`execution` 是默认的 `{ model = "twap" | "vwap", minutes = 1..60 }`；`groups` 按 netting 策略组覆盖默认值。
  窗口取接收目标之后行情实际发布的前 N 根**交易分钟**，休市、无夜盘品种的夜间、周末和节假日都自然跳过；整个窗口收盘后，一次按窗口价成交。
  价格口径：
  - 1 分钟窗口直接使用 provider 的分钟 TWAP／VWAP。
  - 多分钟 TWAP 是有成交分钟 VWAP 的等权平均。
  - 多分钟 VWAP = Σ成交额 ÷ Σ手数 ÷ 合约乘数。
  - 整个窗口都没有成交时，该策略模拟不可用，不使用收盘价替代。
- 逐策略独立：每个策略按自己的目标变化单独成交，不轧差。同一策略、同一合约、同一窗口内，以最后一次目标为准。
- 开平：先平反向持仓（先平昨，再平今），剩余部分开仓。交易日取窗口最后一分钟的原生交易日。
- 费用：`fees` 为账户默认费率，`product_fees.<品种字母小写>` 按品种覆盖；每项为 `open`、`close_today`、`close_yesterday`，
  每手费用 = `per_lot + 价格 × 乘数 × notional_rate`。
- 账本：和真实账户一样，通过 netting `initialize` 建立策略组；Paper 必须从空仓开始，不能填起始持仓。
  目标批次、停止、恢复、删除配置、扩展成员都可用；`rebase` 不可用，因为没有执行库。
  Paper 不能配置 `exec_plan_readers`、`execution_monitor_urls`、`sync` 或导出。
- 净值：账户净值和分策略净值都由模拟成交代替 Exec 记录，复用现有的策略归因回放，按已完成分钟收盘价估值。
  每次查询从账本锚点开始重放全部目标，上限 400 天，需要 `[market_data]`。不提供 1min/5min 参考曲线，因为模拟本身已经是理论执行。
  界面主曲线标为"模拟净值（理论 TWAP/VWAP）"，账户类型显示为 "Paper · 国内期货模拟"。
- 不做：柜台资金、结算、成本分析、执行快照和持仓回放；访问这些接口时返回"没有执行库"。
- 执行设置只在 TOML 中配置，修改后需要重启 Manager，并重新计算全部历史。
- 历史回填：`cn_futures_paper_backfill --config … --source <paper> --input batches.jsonl --actor <用户> [--execute]`，
  只用于 Paper 账本。每行 `{"decision_us","trading_day","strategy_group"?,"strategies"}`，按决策时间严格递增；
  多个策略组可以交错，未写组的行使用 `--group`。同一组每行都要带完整成员名单。账本不存在时按全部组初始化，
  锚点默认是第一批前一分钟；写入的批次必须晚于账本里已有的全部事件，所以往前补历史要先备份并清空该账户账本。
