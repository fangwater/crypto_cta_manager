# Target publication

## Crypto 多策略批量发布

`POST /api/catalog/position-strategies/batch`（经 Nginx 为
`/manager/api/catalog/position-strategies/batch`）一次替换 1–64 个**已存在**
策略的完整目标。原单策略 POST 不变；新建策略仍须登录并走单策略接口。
请求体上限 1 MiB，每项必须显式提供 `targets`。以下为可直接用作
`batch.json` 的请求格式：

```json
{
  "strategies": [
    {"strategy_name":"alpha","targets":{"BTCUSDT":0.3,"ETHUSDT":"clear"}},
    {"strategy_name":"beta","targets":{"BTCUSDT":{"qty":-0.2,"signal":0}}}
  ]
}
```

每项可带 `symbol_order_strategy_overrides`。与单策略接口一样，目标是替换而非增量；
`{}` 是明确的空向量，数值 0 与强制清仓 `"clear"` 不等价。不能重复策略名、
重复币种（包括规范化后重复）或省略某项的目标。每个策略独立应用权限、订单模板、
账户模式、份数、信号开关、合约映射和市场准入；已停用的零份额绑定不参与。

- 浏览器沿用登录会话。机器可使用一个 `X-CTA-Publish-Token`，但它必须对每个
  需要令牌的策略有效。不同策略各有令牌时，使用 **一个** `X-CTA-Publish-Tokens`
  请求头，值为从策略名到各自令牌的 JSON 对象。仅允许本批策略名；两种头互斥。
  无令牌策略保留原有机器权限。凭据不放请求体，也不进入归档或响应。
- 下载的 Python 客户端支持 `python3 manager_publish_client.py --url "$MANAGER_API_URL" put-positions @batch.json`，
  也支持 `-` 从标准输入读取。由环境注入 `MANAGER_PUBLISH_TOKEN` 或
  `MANAGER_PUBLISH_TOKENS`，后者格式同复数请求头。只发送一次 POST，不自动重发。
- 成功返回 `{"strategies":[...]}`，顺序与请求一致。每项是原单策略响应
  （含 `strategy_name`、`targets`、`symbol_order_strategy_overrides`、
  `updated_at_us` 和按权限过滤的 `publishes`）。未绑定账户的策略仍独立归档，
  不写 Exec。HTTP 200 不代表持久化完成、Exec 已执行或已成交。

**顺序和失败边界**

1. 整批同时进入所有相关策略的 FIFO，任何交集都会排队，互不相交的请求可并发。
   等待期间不占用配置读锁。准入后即使客户端断开，也会继续执行到发布结束。
2. 在同一份内存配置下对所有成员鉴权、校验和冻结，归档队列为整批一次预留空间。
   准入失败（包括未授权、未知策略、配置刷新或队列不足）不会只更新前几项。
   通过后，每个策略独立保存目标和归档记录；同批共享接收时间，用归档序号区分。
   PG 仍只保留各自最新值，RocksDB 仍逐条写入；崩溃时未落盘部分可能丢失。
3. 同一 Manager 的所有目标、各市场的策略索引和切换请求在**本机同一个 Redis**
   一起提交。读集合按键去重，最多 3500 个键。通过 Redis `EVAL` 比较原始值，
   防止覆盖并发的算法切换；一次 `MSET` 后逐键回读确认，不在 Lua 中解析数量。
   Redis ACL 需允许上述操作。各绑定共用本次 Redis 版本，独立保留原策略键。
   每个受影响账户只发一次原格式的重载通知；同一账户有多个绑定时策略名为空，
   BatchExec 和 ChaseExec 都会重读整个账户。通知不带交易数据。
4. Redis 冲突或发布未确认时返回 502，不发送本批通知；已准入目标和归档队列保留。
   超时可能发生在写入之后，请先核对最新目标，避免重放已过时的信号。后台持久化
   不会自动补发。原子性仅指 Redis 目标切换，不是跨主机、跨存储事务，也不保证
   多个 Exec 同时读到或同时下单。分开 POST 的策略仍可使用 Paced 的动态收集窗口。

## Single-strategy publication and shared persistence

An existing strategy's `POST /api/catalog/position-strategies` does not query or
write PostgreSQL. Manager checks the prepared in-memory session/publish-token
permissions, order templates, bindings, startup account modes and target
projections. It freezes each binding's shares, projection and fees, updates the
memory target and queues both storage writes without waiting for either store.
Exec writes run directly from the received target and frozen metadata; the
existing confirmed Redis write/readback and reload-notify
contract is unchanged. All bound account writes complete before returning 200.
Same-strategy requests remain ordered through all their account writes, while
different strategies may proceed concurrently. An admitted publish survives
an HTTP client disconnect.

Both stores use one wake/flush/retry worker pattern, with independent tasks so a
stalled store cannot stop the other. PostgreSQL uses its asynchronous sqlx I/O;
the RocksDB worker awaits `spawn_blocking` away from the request. Merely awaiting
`spawn_blocking` in the request would free the runtime thread while still delaying
Exec, so the request only enqueues memory work. The archive queue preserves every
signal in FIFO order and retains its front on errors. It holds at most 512 pending
messages, including the in-flight write. Saturation or shutdown returns503 before
changing memory or publishing, so history is never silently dropped to make room.
One worker performs synchronized atomic current-target/history WAL batches;
retrying an already committed target does not append duplicate history. PG may
finish ahead of RocksDB and always coalesces only the latest target per strategy.

HTTP200 confirms the Exec writes, not storage durability. A crash, forced kill,
or expired shutdown timeout can lose queued history and any current target that
neither store has saved yet. Startup restores only saved records and never
invents missing history. Normal shutdown closes admission and waits up to ten
seconds for queued archive writes after HTTP completion; a failed drain is logged.
Health exposes pending archive/mirror counts and a persistence-error flag;
background write errors mark health degraded and retain the work for retry.

PG `cta_position_strategies.targets`, overrides and `updated_at_us` are a
background latest-state mirror. Pending writes are coalesced by strategy, so
an outage does not create an unbounded per-message queue. A delayed write cannot
replace a newer version, recreate a deleted row, or update a new strategy that
reuses an old name. The original catalog creation time identifies that row.
PG mirror failures are logged and retried; they do not change a successful Exec
HTTP response. Normal target acknowledgements do not wait for the mirror.

The eventually written RocksDB `position_updates` history uses the compact
Protobuf target contract and remains the target input for theoretical
TWAP/VWAP, with frozen shares, projection and fees. One `position_current:<name>`
key in the existing default column family holds its recoverable current target
and catalog identity. Startup overlays a newer RocksDB target on the PG mirror
and schedules the mirror to catch up. A configuration-only archive event or
zero-share binding event does not overwrite the strategy's current template.
No historical targets are replayed automatically into Exec during startup.

Exec Viz factual positions are optional, bounded background enrichment after
the Exec writes. They wait for their archive event only in the background before
enriching it. Their actual observation timestamps remain attached; they are
not represented as observations made at target receipt. Snapshot timeout or
missing enrichment stays unknown and cannot delay a live target. The theoretical
target reader reads only targets, without loading the separate factual CFs.
See [position_archive_storage.md](position_archive_storage.md) for the snapshot
dictionary/replacement layout and explicit offline JSON migration requirement.

Configuration remains durable in PostgreSQL. Startup must load a complete
permission/order/binding/fee snapshot and session cache before opening target admission.
Publication configuration and authorization APIs invalidate that snapshot under the configuration
write lease, and a worker reloads it before reopening admission. Targets return
503 promptly while configuration is being edited or reloaded, rather than
waiting behind its SQL. In-flight admitted publications finish before the edit;
subsequent requests cannot use revoked access or stopped bindings. Correcting
configuration by external SQL requires a Manager restart to reload the snapshot.

Login, logout, registration and user creation do not take the configuration
lease or invalidate the publication catalog. Sessions have a separate memory
map: successful creation/deletion updates it directly, using the SQL expiration
time. An independent session-mutation mutex serializes those SQL/cache updates
with session reloads; publishers only read the memory map and never wait for that
mutex. Role changes and strategy/fallback-token permissions still use the
configuration lease and reload, so revoked publication access is not retained.
Funding settings and Virtual grant edits do not change the publication catalog.

Session-authorized creation of a previously unknown strategy is a cold
configuration operation and still needs PG. It inserts only an absent name and
rechecks the resulting ownership; a machine publish token cannot create one.
Existing targets continue using the memory catalog while a new name is being
created. Source/account-mode configuration retains its startup-only reload rule.

Catalog lists, previews, manual republish, binding changes and virtual activation
overlay the current memory target on any older PG target. They must not publish
the delayed mirror's quantity. A missing/failed startup account-mode check still
blocks nonzero targets; zero clears remain allowed. Redis/Exec publication
failure returns 502 and leaves the accepted target in memory and its background
storage queues for a caller retry. Background workers only persist records;
they never automatically replay old signals into Exec. Configuration-only
archive operations also offload RocksDB calls to blocking workers. Startup and
catalog reload read RocksDB off the runtime thread and before acquiring memory
locks used by live publications.

Binance USD-M sources (`venue = "binance-futures"`) default their Exec account
order limits to 1,200 orders per minute and 300 orders per ten seconds, matching
Binance `exchangeInfo`'s `ORDERS` limits checked on 2026-11-11. Manager fills
missing fields in `<source_id>:<venue>:pre_trade_risk_params` on configuration
reads, and for enabled sources at startup and every 60 seconds in a background
worker. `HSETNX` preserves existing values, including an explicit zero, and all
other risk parameters. Explicit saves take precedence over defaults. Missing
hashes and partially populated hashes recover without a service restart; failed
sources are retried independently. Other venues do not inherit these Binance
defaults. Invalid existing values remain errors rather than being overwritten.
This maintenance does not join target publication or contact an exchange API.

## Redis deadlines and reconnect recovery

`redis.request_timeout_secs` is one deadline for waiting for the serialized
connection, connecting (including the Redis handshake), and all commands plus
readback in that operation. The heartbeat uses the same deadline. Immutable
settings are read outside the connection mutex so checking the timeout cannot
itself wait indefinitely. A failed transport or elapsed operation clears the
connection while still holding that mutex; it does not reacquire the mutex
after failure. A request that times out waiting for the mutex sends no command.

Redis-rs connection and response timeouts are also explicit. Connection creation
does not hide retry backoff inside the mutex. A later request or heartbeat opens
a fresh connection; Manager does not retry or replay an old target inside the
failed operation. A timeout after dispatch still has an unknown Redis outcome,
so the confirmation/acknowledgement rules above continue to apply.

## Startup and analysis readiness

Manager loads account-mode results, publication permissions and sessions, targets,
bindings, order templates and fees before opening HTTP. It then builds the first
NAV generation on the background refresh worker. Target publication uses the
prepared catalog and does not wait for that reconstruction. Until a complete
generation exists, analysis endpoints return HTTP 503 with an explicit loading
or unavailable response and `Retry-After`; health reports `loading` or `degraded`.
There is no empty/partially reconstructed NAV generation. A later build failure
retains the last good generation and the worker retries at the refresh interval.

Funding/equity reconstruction workers and financial automation retain their
previous dependency on the first complete NAV build. Fee-setting saves queue a
coalesced background analysis refresh; they do not wait for reconstruction while
holding the publication configuration barrier. Corrected snapshot/allocation
fingerprints are still validated by the same full build before any NAV is served.

## 动态 Paced TWAP 时长

单条和批量推送的每个策略都可附带 `paced_twap_minutes`，取 1 至 60 的整数。

```json
{"strategy_name": "CTA_A", "targets": {"BTCUSDT": 0.5}, "paced_twap_minutes": 15}
```

- 带上字段时，该策略所有启用绑定的合约目标都用 Paced TWAP 按该时长执行，优先于账户绑定模板和币种覆盖模板。
  其余下单参数沿用模板，`signal=±1` 的立即 Taker 语义不变。现货没有穿价 CDF，仍按原模板执行。
- 不带字段（或为 `null`）时恢复模板算法。字段属于当次推送，不沿用上一次的值。
- 时长变化或从其他算法切入时，数量未变但尚未完成的币也从 Exec 收到本次推送起，按新时长重新排期。
  时长和目标都未变的重复推送不重置计时。频繁更换时长会不断推迟完成时刻。
- 绑定使用 Chase 模板时拒绝推送，因为 Chase 与 BatchExec 之间切换需要移交仓位归属。
- 份数归零的清仓使用绑定模板。重新发布和改份数沿用策略当前的时长。
- 时长随目标写入归档。分策略理论净值按归档时长回算，后续修改不影响历史信号。每次目标变化仍独立安排窗口，
  理论曲线不模拟“剩余量重新排期”。

Exec 所在主机必须运行对应合约市场的 `paced_cdf_pbs`。缺少该订阅时，Exec 会暂缓整条策略的配置和新目标，
此时 Redis 发布仍会成功，日志出现 `BatchExec config deferred`。

上线顺序：先发布支持重新计时的 Exec，再对 Manager 数据库执行 `scripts/apply_dynamic_paced_twap_schema.sql`，
最后发布 Manager 及同版本的归档工具。CN Manager 共用目录表，升级其二进制前也要执行该脚本；国内执行端不支持此字段，会拒绝。
