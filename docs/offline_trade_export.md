# 币安官方历史成交导出

`binance_trade_export` 使用币安 USD-M 官方异步导出（`GET /fapi/v1/trade/asyn` 与
`/fapi/v1/trade/asyn/id`）获取早于 Exec 历史的成交原始文件，供离线 NAV 使用。
它只读，不写 Exec、Manager RocksDB 或 PostgreSQL。

## 限额

- 每账户每月 5 次，与网页导出共用；单次最长一年；下载链接 7 天有效。
- 申请占 1000 IP 权重，查询链接占 10。工具复用 `[kline]` 的本地／公网地址，
  始终拒绝任何账户的下单 IP，`kline.allow_trading_ip` 的例外在这里不生效。
- 申请前用 `/fapi/v1/time` 确认该 IP 当前一分钟已用权重不超过 700，并核对时钟。
- 本地只统计本工具的申请，网页导出次数需人工核对。

因此 jp-meta 可使用现有行情出口；el01 的三个公网地址都已用于交易，工具默认拒绝运行。
操作员明确同意时可传 `--trading-ip IP`：只接受该账户自己配置的下单 IP，仍核对公网出口、
已用权重和时钟。2026-12-30 操作员为 hxl（`binance_exec_trade14`）批准了一次 `154.197.32.9`；
同日又批准为 el01 所有 U 本位账户导出可追溯的历史，各用其自己的下单 IP，按“期初仓位为零即停止”逐年向前申请。

## 使用

在持有账户 `env.sh` 的主机上运行。日期为 UTC，结束日不含当天。

```bash
B="binance_trade_export --config /absolute/cta-manager.toml --source SOURCE_ID --output-dir /absolute/exports"
$B request --start 2025-01-01 --end 2026-01-01          # 只做本地检查
$B request --start 2025-01-01 --end 2026-01-01 --apply  # 消耗一次月度额度
$B fetch                                                # 查询一次，完成则下载
$B status                                               # 查看记录，不联网
```

申请记录先落盘再发送。超时或 5xx 记为 `unknown` 并计入次数，不会自动重发；先在币安
下载页核对，再决定是否使用 `--retry-unknown`。已下载或处理中的区间不能重复申请。
原始文件按内容识别扩展名保存，并记录大小和 SHA-256；签名链接不写入记录或日志。

## 当前范围

- 仅支持 `STANDARD` 模式的 Binance USD-M 原生账户，不支持统一账户、RapidX、OKX。
- 文件为 zip 内一个或多个带 BOM 的 CSV（每个约 100 万行，表头相同），字段带引号或不带引号都有，时间为 UTC、精确到秒；用 `offline_nav import-history` 导入。
- 查询下载链接时可能暂时返回 `status=null`，稍后再查即可，不要重新申请（申请占额度）。
- 下载地址是 CloudFront 域名，白名单只加了 2026-12-30 返回的那一个，换域名时会拒绝并提示。
