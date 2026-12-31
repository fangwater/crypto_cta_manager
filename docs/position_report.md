# 每日持仓报表

按账户开关，默认关闭。开启后每天上海时间 08:00 保存一次该账户的全部持仓，可在页面导出 CSV。

- 五列：账户、时间、币种、数量、价格。没有持仓的合约不写；数量带正负号，正数为多头。
- 开关和导出在“账户”页和配置中心“账户绑定”页的“持仓报表”。有账户查看权限可导出，有配置权限可开关。
- 支持 `binance-futures` 和 `okex-futures` 账户，要求主机启用 `[kline]`。

## 口径

- 数量：与净值同一套成交账本，回放到 08:00:00（含）。因此当时服务没有运行，之后也能补出 08:00 的持仓。
- 价格：07:59 开盘的 1 分钟 K 线收盘价，即 08:00 的价格。
- 08:01 之后、账本已读到 08:01 之后的数据时才生成。任一合约缺价则整份不写，每 30 秒重试，原因显示在页面上。
- 每份在一个事务里写入，同一账户同一天只生成一次，不会重算。

## 存储

PostgreSQL `cta_position_reports`，`report_time` 是上海时间（`timestamp without time zone`），主键
`(source_id, report_time, symbol)`。开关和进度在 `cta_position_report_settings`：`next_report_ms` 是下一份的时间，
停机期间错过的日期恢复后逐日补齐。首次开启从最近一个 08:00 开始；关闭期间的日期不补。

已有数据库需先执行 `scripts/apply_position_report_schema.sql`，启动时不会自动建表。

## 接口

```text
GET /api/catalog/accounts/{source_id}/position-report
PUT /api/catalog/accounts/{source_id}/position-report          {"enabled": true}
GET /api/catalog/accounts/{source_id}/position-report/export   ?start_date=YYYY-MM-DD&end_date=YYYY-MM-DD
```

## el01 deployment

Deployed on 2026-12-31 as release `20261231T045923Z`, enabled only for
`binance_exec_trade09`. The first report (08:00 that day, 41 symbols) was stored
right after the restarted Manager finished its first ledger refresh, about
15 minutes after the restart. Release `20261231T052607Z` then removed float
tails from large quantities; the first stored report predates it, so its
1000PEPEUSDT row reads `-3156027.99999999` for `-3156028`.
