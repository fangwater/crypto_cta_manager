# FR 账户首页聚合

> 2026-12-28 起，Crypto Manager 已移除主机名单 `source_viewers` 与 `viewer_usernames`，
> 可见范围只由角色和数据库授权决定。以下相关内容仅为历史记录。

2026-11-04，修复 `gate_fr_arb04` 已进入总览但未加入 NAV 自动历史采集的问题。
此前成交和资金费源表为空，四小时曲线虽然完整却错误地全为零。已从该账户
登记起点完整补采，取得 7,921 条成交及 101 条资金费，利息和强平各为零；
NAV 提交 `3565c67` 将该账户加入每 15 分钟的自动采集。部署后上游重放返回
48 点完整曲线，2026-11-04 08:00 上海时间的累计已实现净收益为
36.14904685 报价币。主面板保留的旧四小时缓存将在下一整期刷新；这次只重启
NAV 服务，没有修改交易配置或重启交易进程。

2026-11-03，恢复 `gate_fr_arb04` 到 JP 主面板：仅从
`dashboard.nav_overview.excluded_source_ids` 移除该项，并补齐 `lgq` 的外部账户查看授权；
`gate_fr_arb05` 继续排除。上游 NAV 中 `okex_mm_alpha` 已设置 `enabled=false`，
退出账户目录及对外总览，历史数据保留。`bybit_fr_arb01` 原接入正常，已复核
SG 来源的事实权益和完整四小时净值曲线；EUR/HFT 缺价仍按原规则显示部分估值。
权限继续仅限 `lgq`，管理员 `prc` 不绕过。未启动或停止 FR/MM 交易进程，
未重启 NAV、SG 服务或修改任何交易参数。
审计 `artifacts/fr_overview_and_funding_20261103/`。

2026-10-29，SG Bybit CTA与MM已退役并从管理移除：NAV停用
`bybit_mm_alpha`及旧CTA登记`bybit-intra-arb02`；jp-meta移除`sg-cta`
provider，并停用两项对应的外部目录记录。SG配置移除`bybit_exec_trade01`，
历史数据与订单归档保留；Bybit FR及其他账户保持原登记。
下文的Bybit MM与SG Exec接入描述保留为历史设计记录。

CTA Manager 主动轮询 NAV Manager 的只读接口，将全部已启用的
`funding_rate` 账户加入首页。当前接入目标仅为 jp-meta；账户数量由 NAV
目录决定，不固定为 9 个。两个项目只通过 HTTP 通信，各自保留自己的
数据库、历史数据、计算和运行目录。

2026-10-27 按操作员要求，同一接口增加 `okex_mm_alpha` 与 `bybit_mm_alpha`。
`account_kind` 区分 FR、MM 和 CTA；MM 使用 NAV 自己的既有金额 FIFO 模型，
不会被改为 FR 数量 FIFO。每日收益同样为已实现净收益，权益倒算和回撤
包含浮盈亏。历史重放单独后台执行且并发数为一，不阻塞实时仓位轮询。

SG 的 `bybit_exec_trade01` 从 SG Manager 的
`/manager/api/integrations/account-overview` 读取，由 SG 独立计算；
配置为 `[[dashboard.external_overviews]]` 的第二个 provider。该接口仅
导出 `[dashboard.overview_export].source_ids`，使用独立环境 Bearer token，
浏览器 session 无效。不会在 jp-meta 注册一个指向 SG RocksDB 的 Exec 来源。
SG 的详情链接直接进入其自己的 Manager，仍须通过 SG 登录与权限检查。

两组 provider 在 jp-meta 均设置 `viewer_usernames = ["lgq"]`。这是主机
明确授权及可见上限，管理员 `prc` 也不能绕过；账户行、汇总输入、外部日期、
provider 状态与权限列表都按此过滤。空列表保留原来的管理员及账户授权行为。
此设置只限定接入数据，不改变本机 CTA 权限或其他平台的登录权限。

## 展示与口径

- 首页可筛选全部、CTA、FR，再按账户、交易所和上海日期筛选。
- FR 与 CTA 共用昨日权益、权益、今日盈利、收益率、多空持仓、多空杠杆、
  轧差、15 日回撤、初始保证金及占比、数据时间和查询时间这些列。
- FR 权益和初始保证金来自账户风险订阅或 Viz 中同一账户监控器的事实值，
  选择带原始时间戳且有效的较新记录；持仓名义金额来自 FR Viz
  的事实 `pre_trade_exposure`，独立累计现货和合约腿，跳过合计行。
  按 2026-10-27 操作员对 Gate 缺价尾量的修复要求，有非零但未定价的资产时，
  保留已定价腿的持仓小计，轧差和杠杆使用同一小计，随响应返回
  `position_unpriced_assets`。首页在对应数值旁标 `*`，并可展开“部分估值”
  查看未计入的资产。不根据币数量判断价值，不把缺价余额估成零；某一侧完全
  未定价时该侧保持未知。不能用不完整杠杆证明低于告警阈值，但已定价部分
  超限仍告警。历史日期不沿用当前缺价清单；过期仓位不继续显示。
  独立有效的事实权益、保证金、盈利及其汇总不受仓位覆盖影响。
- NAV 用其现有 FR 数量 FIFO、手续费、实际资金费和利息计算方式重放，
  以事实权益减去区间 PnL 变化倒算上海零点权益。零点成交归入新一天。
  FR 保留 NAV 现有成交价格估值，不改用 CTA 的 Binance 分钟估值。
- FR 今日盈利使用当日 FIFO 已实现交易盈亏 + 实际资金费 − 手续费 − 借贷利息，
  不含未平仓浮盈亏，也不按实时权益减昨日权益推算。手续费在费后已实现盈亏中
  已扣除一次。按 2026-11-18 操作员要求，同币种减仓留下的单腿交易盈亏按基础
  数量递延。另一腿平掉对应数量，或原腿重新成交恢复对冲时，计入该上海日。
  原有超额仓位的平仓、手续费、资金费和借贷利息按各自发生日入账。零点事件
  进入新一天。历史日期使用相同已实现收益的日界差值，
  盈亏比例以零点权益为分母。历史重放约每 5 分钟更新，页面显示该收益口径。
- 15 日回撤使用未采样的总权益重放变化（包含浮盈亏）；历史不足时为空。最近 30 个完整上海日
  可查询，历史风险数值没有事实观测时保持为空，不由权益反推。
- NAV 每 15 秒采集事实值，历史重放至多每 300 秒一次；HTTP 请求只读缓存。
  历史派生缓存重启后重建。未定价的费用或利息使对应历史计算不可用。
- 该权益重建不包含未接入 NAV 的充值、提现或其他账户流水；不会制造这些流水。
- 汇总包含当前有权限且筛选后的账户。缺失或过期的数据不会作为零计入，
  也不会显示成完整总额；CTA 数据和其他 FR 账户继续展示。

FR 名称进入 `/nav/#/strategies/<slug>`，NAV 详情继续使用 NAV 自己的登录和权限。
首页的 FR 查看权限由 CTA 权限管理页单独管理，默认仅管理员可见。
FR 只登记到 `cta_external_overview_accounts`，不进入 Exec 账户目录，不能
绑定策略、发布目标或修改交易设置。查看授权单独保存在
`cta_external_overview_viewers`。

## 接口与配置

NAV 提供 `GET /api/integrations/fr-account-overview`，可选 `date=YYYY-MM-DD`。
网关地址为 `/nav-api/integrations/fr-account-overview`。响应含
`accounts`、`dates`、`generated_at_ms`、`loading`；账户字段沿用首页的
snake_case 指标，以及 `collection_status`（`live`、`stale`、`unavailable`、
`historical`）。`source_id` 是 NAV 的稳定 slug，不导出密码、环境文件路径或
原始成交。CTA 将其命名为 `external:<provider_id>:<slug>`。

接口必须使用 `Authorization: Bearer ...`。NAV 从
`CRYPTO_NAV_OVERVIEW_TOKEN` 读取主机环境中的 32–256 字符 token；缺少 token
时接口不接受请求，也不启动该聚合后台。普通浏览器 session 不授予机器接口权限。
CTA 只从配置指定的环境变量读 token，不向浏览器发送 token。

CTA 配置见 `config/cta-manager.example.toml` 的 `[dashboard.nav_overview]`。
默认关闭，使用网关 URL，禁用 HTTP 环境代理和重定向。最新结果每 15 秒主动
轮询，历史日期按需后台拉取并缓存 300 秒。保留最后成功结果，失败后继续重试；
首页明确标记过期，不会将最新值冒充历史值。单次响应限制 1 MiB。

新数据库由当前 `migrations/schema.sql` 初始化。现有数据库必须先显式执行
`scripts/apply_external_overview_schema.sql`，正常启动不执行 DDL。主机 token
应保存在权限 `0600` 的独立环境文件，由两个 Manager 的服务读取，禁止提交。

## 运行以来净值监控（2026-10-28）

总览保持原有账户表、筛选和统计。独立「净值」栏目位于
`/manager/net-value/`，按账户展示累计变化卡片，各账户使用独立坐标、缩放、
累计变化、历史起止时间和数据状态。原 CTA 详细净值页继续保留为「分析」。
图表使用 ECharts 盈亏配色、渐变填充、独立缩放和悬浮明细；卡片单列
本期变化，不按累计变化金额推算收益率。
每个账户从已有监控起点归零，不需要
初始权益，也不从当前权益倒推本金。CTA 保留其 FIFO 浮动盈亏、费率和资金费
选择；FR 使用已实现 FIFO 收益 + 实际资金费 − 手续费 − 利息，排除浮动盈亏；
MM 沿用 NAV 原有金额 FIFO 总收益模型。各账户独立计算，不跨账户或报价币合计。
已有起点之前的数据不会凭空补齐。入金、出金不作为交易收益加入。

NAV 提供 `GET /api/integrations/fr-account-overview/nav?sourceId=<slug>`，
网关路径为 `/nav-api/integrations/fr-account-overview/nav`，沿用机器 Bearer
认证，浏览器 session 不授予访问权。只返回已启用的总览账户，不导出逐笔、
凭证或数据路径。接口只读后台缓存；重放不依赖实时权益，也不阻塞事实轮询。

外部 CTA 主机提供同格式的
`GET /api/integrations/account-overview/nav?sourceId=<source_id>`，仍受独立
export token 和显式 source_ids 限制，不递归导出其他 provider。

CTA 浏览器接口为 `GET /api/account-overview/nav?sourceId=<namespaced_id>`。
本地账户按已有 source 权限过滤；外部账户必须先通过总览完全相同的主机
viewer_usernames、excluded_source_ids 和数据库 grant 过滤，之后才读取已保存结果。上游 HTTP 拉取只由后台任务执行。
上游地址由已配置的总览 URL 加 `/nav` 得到；没有共享数据库、文件路径或运行时。

响应格式为：

```json
{
  "source_id": "account_id",
  "start_ms": 1792800000000,
  "end_ms": 1792814400000,
  "generated_at_ms": 1792814400000,
  "interval_hours": 4,
  "valuation": "realized_fifo_after_fees_funding_interest",
  "funding": "actual",
  "complete": true,
  "loading": false,
  "unavailable_reason": null,
  "points": [
    {"ts_ms": 1792800000000, "pnl_quote": 0.0},
    {"ts_ms": 1792814400000, "pnl_quote": 12.5}
  ]
}
```

常规点位对齐上海时间 00/04/08/12/16/20 点，保留真实零起点；最后一点
必须是最近一期整点，不附加随当前时间移动的尾点。后台按固定整点截止时间计算，
初次部署补齐完整历史；后续四小时更新。外部 NAV/CTA 通过既有 HTTP 接口取回
各自曲线，仅接纳真实存在、连续且整点对齐的采样，不能用插值补缺点。NAV 的
边界沿用自身成交前边界约定（该时刻成交进入随后区间）；CTA 沿用既有 FIFO
边界语义。初始值始终为零。
`complete=false` 明确指出缺失资金费、过期历史等原因，不把未知资金费当作零。
NAV 上游重放约每 5 分钟更新；Manager 后台独立拉取，四小时结果存入自己
RocksDB 的 `nav_monitor` 列族，按 source_id 原子同步写入。启动时直接加载
保存结果到只读内存缓存；页面请求不重放逐笔、不访问上游。资金费启停变化会
重新计算当前一期。失败、数据尚未覆盖整点或历史缺点时保留原结果，按账户每
30 秒后台重试；新整点到来后标记更新中，不把旧点冒充新一期。
页面通常每 60 秒读取，加载中每 10 秒重试，关闭自动刷新后仅手动读取。
曲线始终展示运行以来历史，与总览日期筛选独立。

CTA 超出分钟行情保留期时沿用完整窗口成交价估值，界面标明浮动和总体净值为
估计值；不会截短历史或混合分钟/成交价格。资金费覆盖不足独立标明，不阻断订单
收益曲线。没有数据库 DDL、快照改写或 Exec RocksDB 写入。
