# cn_futures_cta_manager

基于 `crypto_cta_manager` 共同 Git 历史的国内期货 fork。第一阶段支持易达 SHFE / INE 的账户、策略、权限和只读订单／成交／今昨仓观察。

后端入口为 `cn_futures_web`。网页沿用 Crypto CTA Manager 的入口、页面和交互，以 `npm run build` 构建。国内资产按原生合约、手数和 CNY 展示。详细配置、接口及验证方法见 [国内期货说明](docs/native_futures.md)。

```bash
cargo build --release --bin cn_futures_web
cargo run --bin cn_futures_web -- --config config/cn-futures-manager.example.toml --check-config
```

以下保留上游 Crypto 管理器参考文档；其中生产部署路径与主机不是国内期货环境的配置。

## 上游 crypto_cta_manager

`crypto_cta_manager` reads order events from one or more local CTA Exec
`persist_manager` RocksDB databases to reconstruct CTA PnL/NAV changes.
Actual orders and fills remain in Exec RocksDB; Manager does not copy them into
PostgreSQL. PostgreSQL stores catalogs, permissions, fees, symbol indexes,
immutable position snapshots.
`cta_web` can also keep a Manager-owned
closed 1-minute Binance Kline cache; that RocksDB is separate from Exec.

Each configured source is isolated by a stable `source_id`, so accounts such
as `trade01` and `trade02` keep separate order histories and position ledgers.
Manager opens each Exec RocksDB read-only and never requires stopping trading.

## Configure

Create a deployment-local config based on
`config/cta-manager.example.toml`. The file must use absolute RocksDB paths.
Keep the PostgreSQL URL in the host credential file:

```bash
set -a
source ~/.config/crypto-cta-manager/database.env
set +a
```

The default URL variable is `CRYPTO_CTA_LOCAL_DATABASE_URL`.

The Manager order-strategy catalog supports Batch, POV, CTaker, Grid and
Paced TWAP in the source-scoped `batch_exec:*` namespace. Chase uses
`chase_exec:*`. For Paced TWAP, select `paced_twap` and set `twap_minutes` to
a positive integer (default 5, maximum 2,147,483,647). Use 60 for one hour.
A symbol template can override the duration.
Contract Execs require a live CDF subscription. On a unified account, select
a cash-compatible template for each cash target. Existing Manager databases
require `scripts/apply_paced_twap_order_schema.sql` even if Paced TWAP is already
installed. Upgrade Exec and its config server before enabling custom durations in
Manager. Older versions accept only the original fixed durations.
Per-symbol templates can select another Batch-family algorithm. They cannot cross into Chase
inside one binding because the two execution families keep independent
position ledgers. A published binding can switch between the two families:
Manager records an `exec_switch:*` request, Exec freezes the old target, cancels
and reconciles every working child, transfers the binding's net position into
the destination ledger, and only then activates the new algorithm. The exchange
position is not flattened. Another strategy in the old family may not retain
the same account-symbol while the destination family takes ownership.

POV and Chase are experimental algorithms. Saving either algorithm, selecting
one for a binding or symbol override, and re-enabling a stopped experimental
binding requires the HTTP header `X-Experimental-Algorithm-Token: testtest`.
Stopping an experimental binding and switching it back to Batch remain
available without the token. The browser sends this header from its password
input and never stores the token in PostgreSQL or Redis.

## Login and account permissions

`cta_web` protects all Manager APIs with an HttpOnly session cookie. On a new
database, open `/manager/` and register the first user; that account is made an
administrator automatically. Afterwards administrators create ordinary users;
public registration is closed. Ordinary users have no visible accounts until
they are granted access.

Administrators can open `/manager/admin/` to promote users and select the
configured `source_id` values each ordinary user may view. Dashboard, NAV
timeline, acquisition-cost, account details, and Manager
position-update responses are filtered on the server. The machine-to-machine
`POST /api/catalog/position-strategies` lets every logged-in user create a new
private strategy and records the creator. Creation requires a valid session;
anonymous requests and publish tokens alone cannot create a missing strategy.
Strategy creators and administrators may set, reset or clear that strategy's
publish token in the permissions page. Configure grants and publish-manager
status alone do not authorize token changes. Global fallback tokens remain
administrator-managed.
Updates require an administrator, creator, publish-manager or configure-grantee
session, or a strategy/fallback publish token. Existing tokenless strategies
retain legacy machine pushes without a session. Catalog responses include a
session-specific `can_publish` flag so creators can edit their own targets.
For existing Crypto strategies, `POST /api/catalog/position-strategies/batch`
or `manager_publish_client.py put-positions` accepts one `{"strategies":[...]}`
request. It checks each strategy, archives them separately and commits the
host's Redis targets together before one reload hint per affected account.
See [batch authorization, examples and failure semantics](docs/target_publication.md).
Creators and publish managers implicitly hold strategy configure access and
may manage its user grants. Account binding also requires separate configure
access to the destination account.
Direct Exec Viz and Config gateway routes also
validate the same session and source permission.

The password is stored as a salted PBKDF2-HMAC-SHA256 record in Manager's
PostgreSQL; session tokens are stored only as SHA-256 hashes. Do not copy the
database credential file or session values into this repository.

Account fee settings support separate USDT/USDC/USD overrides through
`quote_fee_rates`. Facts use the fill symbol's quote; new theoretical targets
freeze those overrides in the archive. Existing frozen fees stay unchanged.
See [quote fee settings and explicit database maintenance](docs/quote_fee_rates.md).

Set `maker_fee_rate` and `taker_fee_rate` on every source used for NAV
reconstruction. Both accept any finite decimal rate; negative values represent
rebates. Each fill uses `price * amount_update * role_fee_rate`. Liquidity role
comes first from each uniform fill's `fill_liquidity` field. An explicit Unknown
stays Unclassified and uses the configured Taker rate for fee estimation; LIMIT
does not turn it into factual Maker. For historical records without the field,
retain the exchange trade-update index and order-type fallback. Internal crosses
have zero fees. All fees are estimates, not exchange commission amounts.

The coordinated Exec change appends one role byte after the existing 83-byte
signal BBO tail (0=unknown, 1=maker, 2=taker); Manager reads both new records and
historical records with no role field. Upgrade Manager/export readers before
switching Exec and persist_manager together. These changes are local and have
not been deployed to either live host.
Set an explicit one-segment `gateway_prefix`, such as `/exec_trade01`, for each
account whose Exec Viz and Config services are exposed through the unified
gateway. The dashboard never derives service paths from account names.

`cta_web` keeps a host-global Manager RocksDB at `kline.rocksdb_path`, default
`/home/el01/crypto_cta_manager/db`. This is not an Exec-account store, so it
must not live under `binance_exec_trade01` and must never reuse an Exec
`persist_manager` path. Each accepted `POST /api/catalog/position-strategies`
is also appended as one JSON message in column family `position_updates`.
Setting binding shares to zero appends an additional stop message before the
zero target is published. PostgreSQL remains the current catalog; RocksDB is
the append-only position-publication history. Each archived message records
the affected account's then-current `shares`, and factual positions from its
Exec Viz
`/snapshot` `exec_pre_trade_state` row (`current_qty` for that strategy).
Published qty is reconstructed later as template qty × shares. Later share
edits must not be used to reconstruct an older fill. Set
`exec_viz_url` to the loopback Viz origin, such as `http://127.0.0.1:10041/`. When `[kline]` is enabled, the same Manager-owned database caches closed
Binance USD-M 1-minute candles in `klines_1m`. Keys contain symbol and minute
open time; each value is 56 bytes (OHLC, base/quote volume, trade count).
Retention is configurable from 1 to 30 days, never more. Only the Kline cache
is pruned; archived target publications remain intact.

NAV starts with the account's portfolio comparison, including both theoretical
fee series. If a query needs target-history loading or Kline backfill, its
`theoretical.loading` flag makes the browser repeat that same query every ten
seconds until ready, preserving the factual chart. Changing accounts/ranges
cancels the old retry. Permanent unsupported ranges do not loop. Already cached
minutes can be read immediately while older backfills for that symbol continue.

The browser uses Protobuf plus HTTP gzip, sharing time axes and loading symbol
or strategy curves only for the selected view. Exactly empty symbol curves are
omitted; interval execution statistics remain in summaries. It requests factual
NAV first with `includeTheoretical=false`, then loads a theory-only overlay
without retransmitting the factual report. Funding coverage retries separately.
See [NAV browser transport](docs/nav_browser_transport.md) for the schema and
binding generation. Existing JSON clients and Arrow exports keep their contracts.
Factual retries for recent windows of up to seven days reuse a bounded result
cache within the same dashboard generation. Background refreshes prepare sorted
fills and up to four FIFO checkpoints per distinct account or strategy view
across the latest 24 hours, aligned to 00:00, 06:00, 12:00 and 18:00 Shanghai time, then
publish them atomically with the snapshots and actual/theoretical fee settings.
Queries replay from a checkpoint at or before their start. Earlier windows
restore a Manager disk day boundary and reuse the available seven-day fill tail.
A fill at the start remains part of the selected window.
Late fills, liquidity corrections, fee changes and snapshot changes rebuild the
generation before it replaces the previous one.
Manual and periodic refreshes share one lock so a slower old build cannot
overwrite a newer fee/snapshot generation.
The dashboard summary reuses the same FIFO preparation instead of replaying
history a second time. Theoretical curves for windows of up to seven days can
be reused. A 30-day query releases its completed factual and theoretical results.

`dashboard.compute_threads` controls the bounded analysis CPU pool (default:
available CPUs capped at 16). Source preparation, minute reads and five-minute
pricing run in parallel. Dense Kline ranges use one range scan, sparse missing
keys use deduplicated batched MultiGet, and decoded candles and complete
five-minute prices are reused in memory for seven days plus a six-minute guard.
Historical queries read older minutes from the Manager RocksDB candle cache.
Missing minutes and incomplete curves are never retained as successful results.
The target cache indexes cumulative quantities by account/symbol/venue so a NAV
query can establish carried inventory without traversing every old target.
Cold target-history reads decode bounded batches in parallel, then apply them
in archive order; neither resume keys nor the durable JSON archive change.
All these caches are disposable; no derived PostgreSQL tables are introduced.

PostgreSQL stores account/strategy catalogs, permissions, fee settings and
immutable starting-position snapshots. Exec RocksDB remains the source for
orders/fills; Manager RocksDB holds target archives and minute candles. NAV and
acquisition-cost computation use the background fee snapshot rather than issuing
fee queries for every page request. Session and permission checks still consult
PostgreSQL so revoked access is effective immediately. Timeline logs expose
`actual_duration_ms` and `theoretical_duration_ms`; Kline status also reports
disk range/batch reads, decoded-candle hits and shared-pricing hits.
Theory logs also separate coverage checks, minute pricing, mark scans and FIFO
curve generation and include target/slice/symbol counts.

The default symbols are BNBUSDT, XRPUSDT, ETHUSDT, BTCUSDT and SOLUSDT.
Every 300 seconds only these five are maintained. Queries warm other symbols
on demand, backwards in 24-hour blocks capped at retention. Each block requests
only missing minutes with pages of at most 499; persisted candles are never
requested again. A per-symbol in-memory async lock coalesces simultaneous misses.
Failed or omitted minutes stay missing and are retried on the next query or
default-symbol refresh, without separate retry records. A zero-volume candle
is cached and skipped within a theoretical five-minute window. The remaining
traded minutes share the entire target quantity equally. Only a window with
five zero-volume candles uses all five exchange closes. NAV, cost totals and
delta rows expose separate skipped-minute and all-empty fallback counts.
Only closed candles are accepted. A missing candle is never filled by this rule.

TOML must explicitly configure `kline.local_ip`, the assigned socket binding
address, and `kline.public_ip`, its expected public address after NAT. The
client disables environment proxies and redirects, verifies public egress via
ipify before Binance access, and never falls back to the default route. List
all live `trade_engine.toml` files in `kline.trade_engine_configs`; their
`local_ips`, primary/secondary addresses and Binance whitelist IPs are excluded
at startup and before requests. `forbidden_public_ips` lists all trading NAT
addresses, including unbound engines' default public egress. A trading
`0.0.0.0` or `::` binding is resolved to its actual local default-route address
without sending a packet, and that address is excluded too. The public exclusion
list is required for private or unbound trading addresses. No Exec credentials
are read. Templates keep Kline disabled
until dedicated egress is filled in. Existing host TOMLs must replace `[twap]`
with `[kline]` before replacing the binary; deployment refuses the old section.

REST concurrency defaults to 8, with a shared rolling 60-second weight budget
(default 600; el01 uses 1200 on its dedicated non-trading IP).
Binance 429/418 responses pause the whole client according to Retry-After.
`GET /api/catalog/kline-status` exposes active backfills, requests, cache hits,
fetched candles and the latest error. Queries wait up to 10 seconds for warming;
remaining work continues in the background and missing coverage is explicit.
Concurrent queries share one backfill worker per symbol. Newer requested minutes
interrupt and extend an older pass; both 24-hour blocks and their missing pages
load newest first. HTTP capacity and weight are granted together, prioritizing
newer candle ends, so historical requests cannot occupy all HTTP slots while
waiting for budget. Completed cache ranges bypass those workers.

Target history is indexed once in the background into an in-memory delta cache,
then updated from a stable timestamp/sequence checkpoint, re-reading the recent
two-minute tail to include publications that complete out of order. A late
insert before that checkpoint invalidates the cache and rebuilds from the
durable archive. Queries keep legacy
fee fallbacks current while preserving archived fees and shares.
The operator accepts current-rate estimates for legacy targets; the browser
does not display missing historical fee counts as warnings.
`kline-status.target_history` reports readiness, active loading, processed message
count, and errors. During initial loading the NAV response still returns factual
points and explains why theory is pending. This cache adds no PostgreSQL tables
or additional durable copy of the target archive.

100 symbols at 1,440 candles/day produce 144,000 records, about 10.9 MB/day
of uncompressed key/value payload. The offline synthetic measurement produced
8.2 MB of compacted LZ4 SST data for this day. Reserve 20–30 MB/day including RocksDB
and compaction headroom, or about 0.6–0.9 GB for 30 days. This excludes the
immutable position archive and actual Exec orders. The offline synthetic
capacity measurement can be repeated with:

```bash
cargo test --lib kline::tests::measure_100_symbols_one_day_storage -- --ignored --nocapture
```

## CTA Health Monitor

`cta_monitor` is an independent process that checks the public BBO stream, the
recent read-only Exec order records, and each Exec Viz pre-trade position
snapshot. It reports stale market data, stalled live orders, unmatched order or
trade updates, stale/not-ready position state, and inconsistent or overdue
position execution to DingTalk. It never writes to Exec RocksDB, PostgreSQL,
Redis, Exec Config, or an exchange API.

Configure `[monitor]` and `[monitor.dingtalk]` in the host TOML. Set the market
webhook in `CTA_DINGTALK_MARKET_WEBHOOK_URL` and the order/position webhook in
`CTA_DINGTALK_ORDER_WEBHOOK_URL` in the host `EnvironmentFile`; optional
signing secrets use the per-channel environment names in the TOML. Do not put
the full webhook URLs in this repository.

For accounts that collect live equity without running Exec pre-trade, list
their exact source IDs in `position_check_disabled_sources = ["source_id"]`
in `cta-monitor.toml` next to the host TOML. This skips only Exec position
execution checks for those accounts. If a quiet NEW limit requires a
Paced check and the source has a Viz endpoint, the order check can still
read its plan. A failed read keeps the ordinary order timeout in effect.
Restart `cta_monitor` after editing the file.

```bash
cta_monitor --config /home/el01/crypto_cta_manager/config/cta-manager.toml \
  --once --dry-run
```

After reviewing the dry-run output, set `monitor.enabled = true` and start the
independent monitor under pmdaemon with `scripts/start_monitor.sh`. Each
channel retries failed
webhook requests with exponential backoff. Notifications are sent on state
transitions, repeated at `repeat_alert_secs`, and followed by a recovery notice;
the monitor does not send every poll.

To limit only the monitor's swap on a cgroup v2 host, put an unsigned
integer in `config/cta-monitor.swap-max-mib` beside the deployed configuration.
For example, `128` sets a 128 MiB limit. The start script verifies the kernel
limit in a temporary user scope before stopping the old monitor. pmdaemon
then runs the new monitor in its own scope with the same limit. Removing the
file restores ordinary pmdaemon startup on the next restart. The limit does
not apply to RAM, Manager Web or trading processes.

For monitored OKX futures sources, the market channel also checks
`dat_pbs/okex-futures/derivatives` independently of BBO. A valid positive
mark with a recent exchange timestamp keeps the channel live. Funding,
index prices and old IPC history cannot clear `market:okex-futures:mark`.
The check uses `market_stale_secs` and covers stream liveness across contracts.
The alert is delivered on the next completed check.

Paced TWAP progress uses the per-strategy, per-symbol Exec deadline after
matching the ready Viz snapshot to the Redis target and version. That
deadline includes the effective minutes and any per-symbol override. A live
60-minute parent cannot mask a late 5-minute parent on the same contract.
After the deadline plus `execution_grace_secs`, actionable gaps are grouped
by strategy under `position:paced-overdue`. The account comparison removes
only the signed gaps being worked or already reported.

A quiet NEW limit may rest until the same deadline plus grace when the
order key identifies the owner, the order belongs within the plan window,
and Viz still reports enough live quantity on that side. Shared orders
require all frozen owners. A verified partial fill needs matching cumulative
trade evidence before reducing the remaining quantity. Viz exposes aggregate
live quantities per strategy, so this check cannot establish an individual
order's terminal status.

When all Paced owners and their current plans match but one sample shows
zero or too little working quantity for a NEW limit, the monitor checks
again on the next poll before sending the first inactivity alert. A second
consecutive observation triggers the account alert even if the order ID
changes. A definite fault on the same account takes priority. Unknown owners,
opposite-side working orders, expired plans, and unverified partial fills
remain subject to the ordinary inactivity rule. Missing fills, unapplied
targets, stale snapshots and ledger drift retain their own timers.

### Independent disk and memory alerts

Install the same build separately as `bin/cta_disk_monitor` with the user unit
`deploy/crypto_cta_manager/crypto-cta-disk-monitor.service`. The separate path
keeps the trading monitor stop script from matching this process. The
`--disk-only` entry point checks host resources independently of Manager Web,
pmdaemon, Redis, the trading stores and any trading or market data feed.
It reads only the monitor configuration, runtime mode and storage locations
so unrelated dashboard schema additions cannot break startup. Test both
modes with `--once --dry-run` before enabling them.

The resource watchdog uses the order robot and the configured poll and
repeat intervals. On el01 it checks every 10 seconds. A first low reading
alerts immediately and repeats every 10 minutes while unresolved, including
at night. Recovery sends one notice. The following limits are strict.

| Resource | Alert condition |
| --- | --- |
| Memory | Linux `MemAvailable` below 2 GiB |
| Disk | Less than 10 GiB available to the service user on any monitored filesystem |

Swap usage appears in the readings and does not trigger a separate alert.
The service checks the root filesystem, Manager hot and configured cold
paths, and enabled non-paper Exec stores, once per device. Failed readings,
read-only filesystems and exhausted inodes are reported separately from
capacity thresholds. The watchdog never deletes or truncates files.

Healthy resource heartbeats include available RAM, Swap usage if enabled,
and free disk space. They follow four-hour Shanghai wall-clock boundaries
and skip the configured heartbeat quiet window. With the el01 midnight to
06:00 quiet window, beats fall at 08:00, 12:00, 16:00 and 20:00. Restarting
does not backfill missed slots. The regular market and order monitors keep
their own heartbeat schedules.

Two checks guard Manager's fill-derived ledgers against Exec:

- Unmatched fills: a positive-cumulative fill recorded in the Exec
  `trade_updates_unmatched` column family alerts (`orders:unmatched-fill`) when
  the recent `uniform_orders` window has no rows of the same client order id,
  or an external forced-close row naming its exchange order id, carrying at
  least that quantity as positive `amount_update` increments. Records younger
  than `unmatched_fill_grace_secs` (default 60) or older than
  `unmatched_fill_window_secs` (default 3600) are not judged, so the alert
  recovers after the condition stops. It reuses the monitor's existing
  read-only newest-`recent_order_records` scan.
- Ledger drift: with `monitor.manager_ledger_path` set, `cta_web` atomically
  writes its current account and named-strategy FIFO quantities (inverse
  venues omitted; strategies omitted when an account opening inventory has no
  strategy anchor) after each dashboard refresh, and `cta_monitor` compares
  them per symbol with Viz `account_position_qty` and per strategy and symbol
  with Viz `current_qty`. A symbol is compared only when the Viz snapshot is
  fresh and `position_ready`, every row of the symbol is execution-complete
  with no live order quantity, and Manager's history scan started after the
  monitor first saw those settled Exec quantities. A difference above
  `ledger_drift_usdt` (default 200) that persists for `ledger_drift_grace_secs`
  (default 900) alerts once per source and level
  (`ledger:account-drift`/`ledger:strategy-drift`); unsettled or missing
  evidence keeps the drift open. A repeat needs both the configured interval
  and a comparable observation from a new Manager scan. Held items show the
  time of the last comparison. A missing ledger file or one older than the
  grace alerts as `ledger:snapshot`/`ledger:stale`. Investigate account quantity
  differences against exchange reports and uniform fills. Only use an audited
  allocation correction (`nav_allocation_reconcile`) when the same-time account
  replay matches and the remaining difference is in strategy ownership.

Long alert messages are truncated at a UTF-8 character boundary before sending,
so a burst of Chinese order/position alerts cannot panic the monitor. This fix
was published independently to el01 on 2026-10-18; monitor recovery did not
restart Manager web, Nginx, or any Exec components.

`GET /api/catalog/position-updates` returns a raw JSON page from
`position_updates` (default `limit=100`, maximum `1000`). Each array member is
emitted from the raw JSON stored in Manager RocksDB, without rebuilding or
rescaling historical targets. To continue, set `afterUs` and `afterSeq` to the
`received_at_us` and `seq` of the preceding page's final member.

If the account already had positions when its RocksDB history began, store an
immutable position snapshot in PostgreSQL with `nav_snapshot`. Position
snapshots are recomputation anchors and are deliberately not deployment config.
For strategy PnL that follows Exec's actual allocation, create a later immutable
strategy-allocation snapshot with `nav_strategy_snapshot`; it becomes the new
recomputation anchor for that source.

## Run

Initialize a new, empty Manager PostgreSQL database and register sources:

```bash
cargo run --release --bin cta_web -- \
  --config config/cta-manager.toml --init-db
```

The unused RocksDB-to-PostgreSQL order-ingestion worker has been removed.
Dashboard refresh is configured separately:

```toml
[dashboard]
refresh_secs = 60
```

Before deploying this change, replace the live host's entire `[ingestion]`
section with `[dashboard]`, carrying its `poll_interval_secs` value into
`refresh_secs`. Remove `safety_lag_secs`, `overlap_secs`, and any per-source
`start_ts_us` or `poll_interval_secs` settings. The strict config parser rejects
these removed fields; the deployment script checks for them before uploading.
`cta_web --refresh-secs` still overrides the dashboard refresh interval.

`migrations/schema.sql` is the single current schema definition. The former
29 migration files, automatic migration runner, and migration checksum checks
have been removed. Normal Manager and snapshot-tool startup executes no schema
DDL and does not read `_sqlx_migrations`. Existing databases keep their business
data and do not need to replay the initialization SQL. Initialization uses one
transaction and fails if tables or sequences already exist.

Future schema changes update `schema.sql` for fresh databases and use an explicit,
reviewed SQL maintenance operation for existing databases. There is no automatic
schema upgrade at application startup. The old `_sqlx_migrations` table and the
three empty order-ingestion tables can be removed separately after all deployed
Manager tools use this code. The active `cta_order_sources` account catalog,
`cta_source_symbols` index and position snapshots remain in use. The symbol
index is refreshed from read-only RocksDB history.

## Rebuild CTA PnL

Store a position snapshot atomically. Quantities are signed base quantities;
the optional fourth field is a reference price:

```bash
cargo run --release --bin nav_snapshot -- \
  --config config/cta-manager.toml \
  --source binance_exec_trade01 \
  --snapshot-ts-us 1786284924397000 \
  --position BTCUSDT:1:-0.017 \
  --position ETHUSDT:1:-0.572
```

Snapshots with the same `(source_id, snapshot_ts_us)` cannot be overwritten.
Create a later snapshot for a new recomputation point. If a position omits its
reference price, `nav_rebuild` uses the first later positive RocksDB fill for
that symbol and venue.

## Rebase Strategy PnL

Strategy PnL before the first allocation anchor cannot be recovered from an
account-level snapshot: that snapshot does not record strategy ownership. To
begin an auditable strategy PnL period, capture the complete Exec allocation as
one immutable snapshot. The command reads the configured loopback Exec Viz
origin, requires the factual position state to be ready, and records the
snapshot's own timestamp and mark values:

```bash
nav_strategy_snapshot \
  --config /home/el01/crypto_cta_manager/config/cta-manager.toml \
  --source binance_exec_trade01 \
  --from-exec-viz \
  --venue-code 1 \
  --dry-run
```

After reviewing the printed snapshot, run the same command without `--dry-run`
to insert the immutable anchor:

```bash
nav_strategy_snapshot \
  --config /home/el01/crypto_cta_manager/config/cta-manager.toml \
  --source binance_exec_trade01 \
  --from-exec-viz \
  --venue-code 1 \
  --note 'strategy PnL allocation rebase'
```

`SYSTEM_POSITION_CLOSE` and any other non-strategy remainder are never
invented into a CTA strategy. The command records their account reconciliation
quantity as `__unallocated__`. After the anchor, `__unallocated__` is the
derived residual: for each symbol and venue it owns the account position and
NAV that the named strategy ledgers do not explain, matching how Exec assigns
the same remainder to `SYSTEM_POSITION_CLOSE`. System-close fills stay
unattributed, so they move the residual directly instead of consuming named
strategy lots, and the strategy rows always sum back to the account NAV. The
account NAV and the sum of strategy NAV therefore use the same anchor. Earlier
account history is excluded from the rebased strategy NAV rather than being
assigned without evidence.

For a controlled manual import, provide every nonzero strategy lot with a
single common mark for each symbol and venue:

```bash
nav_strategy_snapshot \
  --config config/cta-manager.toml \
  --source binance_exec_trade01 \
  --snapshot-ts-us 1787636000000000 \
  --position CTA_ALPHA:BTCUSDT:1:0.01:80500 \
  --position CTA_BETA:BTCUSDT:1:-0.002:80500
```

If the initial strategy anchor is missing after an Exec start, use
`nav_strategy_snapshot --infer-from-fills --venue-code 1 --dry-run` with the
account's `--config` and `--source`. It derives initial strategy quantities from
the current allocation minus later persisted fills and validates the replay.
An explicit `--snapshot-ts-us` can select the startup instant; otherwise it uses
the instant immediately before the first factual fill. This preserves the
startup executions when the anchor is saved. The mode refuses to replace an
existing strategy anchor.

An untouched holding may have no post-anchor fill price. Supply its independently
checked anchor valuation with `--reference-price SYMBOL:PRICE`, repeating the
flag for multiple symbols. A factual fill price takes precedence. The tool never
substitutes a later live mark automatically; record the price source in `--note`.
Missing prices still prevent an inferred snapshot from being saved.

Rebuild all enabled accounts directly from their complete RocksDB order history:

```bash
cargo run --release --bin nav_rebuild -- \
  --config config/cta-manager.toml
```

Select one or more accounts by stable source ID:

```bash
cargo run --release --bin nav_rebuild -- \
  --config config/cta-manager.toml \
  --source binance_exec_trade01 \
  --source binance_exec_trade02
```

The command loads only the latest position snapshot for each selected source
from PostgreSQL, then reconstructs exclusively from later RocksDB fills. It does
not read order events from PostgreSQL. Use `--no-position-snapshot` for a pure
RocksDB diagnostic rebuild.

Every snapshot position is inserted first as a zero-volume, zero-fee FIFO lot.
Every later positive `amount_update` is then treated as a fill in base quantity.
FIFO lots are isolated by `source_id`, symbol, and event venue;
accounts and venues never close each other's positions. Fills are ordered by
`update_ts_us`, with the RocksDB receive key used to break ties. The report
contains initial-position metadata plus venue, symbol, account, and
cross-account totals for volume, realized PnL before fees, estimated fees,
realized PnL after fees, floating PnL, and NAV change before and after fees.

There is deliberately no baseline equity: `nav_change_*` starts from zero at
the initial-position snapshot. Snapshot lots do not add historic fees, volume,
or pre-snapshot PnL. Open lots are marked at the latest fill price for the same
source, symbol, and venue. Monetary fields ending in `_quote` are
`price * quantity` values and assume the aggregated instruments use a compatible
quote or settlement currency.

Order history alone cannot reconstruct deposits, withdrawals, funding payments,
liquidation charges, or absolute account equity. Those values are outside this
first CTA-specific estimate.

## CTA Dashboard

The dashboard follows the operational layout of `crypto_nav_manager` while
keeping CTA data isolated by source, symbol, and venue. `cta_web` loads the
latest position snapshot for every enabled source from local PostgreSQL,
rebuilds quantity FIFO from the later RocksDB fills once per minute, and keeps
serving the last good report if a later refresh fails.

The timeline can display the selected account as a portfolio, by symbol, or by
the strategy suffix in either `batch_exec:<strategy_name>` or
`chase_exec:<strategy_name>`. Before an allocation
anchor, account-level initial snapshot positions remain unallocated because they
do not contain historical strategy ownership. Once an immutable strategy
allocation anchor exists, it replaces the older account anchor for that source.
For a verified Binance USD-M opening account discrepancy, an audited
`cta_strategy_opening_restatements` record supplies the corrected quantities at
the original timestamp. It pins the original snapshot and affected historical
allocation records by SHA-256. Named positions and zero-sum transfers retain
their original quantities. Existing Manager databases need the explicit
`scripts/apply_strategy_opening_restatements_schema.sql` maintenance before
deploying this reader.

The portfolio view overlays theoretical NAV before and after estimated fees,
computed on demand from the immutable target archive and the minute cache.
A distinct scaled target vector freezes `delta = target - previous target`.
Each delta owns the first five complete wall-clock minutes at or after
publication; a partial arrival minute is excluded. Each traded minute's price
is `quote_volume / base_volume`. Zero-volume minutes are skipped and the
remaining `N` minutes each execute `delta / N`. The virtual price is their
arithmetic mean, not the five-minute volume-weighted average. If all five
minutes have zero volume, each instead executes `delta / 5` at its close. Later
targets never truncate earlier schedules. Unchanged targets and insignificant
floating-point persistence tails create no new delta.

New publications archive each account's theoretical fee rate with its shares.
Legacy publications without a frozen rate use the current configured rate and
are counted in the API without a browser warning. With `P` the mean of the
priced minutes, virtual cost is `delta * P` and the fee is
`abs(delta) * P * archived_fee_rate`. Determining the quantity per minute
requires the complete five-minute window; the live theoretical NAV therefore
ends four minutes before the latest closed minute and displays its timestamp.

`GET /api/catalog/acquisition-cost` and `/manager/acquisition-cost/` compare
factual strategy fills with the latest same-symbol delta preceding the stable
order `signal_ts_us`, using exactly the factual signed fill quantity on both
price paths. Target completion and reference coverage are separate. Price,
fee and after-fee shortfall are exposed by strategy, symbol, side, liquidity,
execution mode and delays. An incomplete latest delta blocks reference matching;
it must never silently fall back to an earlier completed delta. Completed and
not-yet-due missing references are counted separately. Cost needs no mark price.

The theoretical NAV reconstructs carried inventory directly from immutable
delta schedules before the requested start, seeds isolated source/symbol/venue
FIFO lots at the latest closed minute's close, and replays the in-window virtual
fills. It marks with the latest completed minute close, uses 15-minute presentation
points and preserves execution timestamps and extrema. Carried lots have zero
turnover and fees, so no older candles or entry prices are needed for window
NAV changes. If any required execution price or open-position mark is missing,
no theoretical curve is returned, and the reason is explicit; factual NAV stays
available. Unsupported venues and ranges older than the Kline retention do not
have theoretical data. Near the retention boundary an extra complete minute is
needed for the start mark. The portfolio overlay is hidden for a symbol subset.

The 5-second BBO recorder, its old evaluation endpoint/page/client command,
and the PostgreSQL theoretical materializer have been removed. The current
initial schema no longer creates their derived tables. Existing production
tables and old cache files have not been changed; they are neither read nor
written by the new analysis. No database reset is required for the new pricing
basis, which is always reconstructed from the target archive.

`GET /api/timeline` is the strategy-attribution timeline and uses the latest
strategy allocation anchor when one exists. `GET /api/account-timeline` uses
only the account-level PostgreSQL position snapshot and later RocksDB fills; it
therefore remains available for total-account PnL before a strategy allocation
anchor. The browser exposes these as separate `策略归因` and `账户 PnL` modes.

Quick ranges are `ALL`, `1D`, `7D`, `30D`, `60D`, and `90D`. Order history comes from
local RocksDB and is not capped by exchange REST or candle retention. For a
timeline starting before candle retention, the whole window uses the existing
local latest-fill valuation (`quantity_fifo_window_delta`): FIFO realized PnL,
quantities and fees remain factual, while floating PnL and total NAV use the
latest local execution price per source/symbol/venue, not a current market mark.
The UI identifies this valuation. `60D`, `90D` and `ALL` are never shortened to 30 days;
only `30D` aligns to the moving candle boundary. Retained windows continue to use
complete minute-close marks and retry pending backfills. Daily equity audit
reconstruction remains strict about minute marks.

Missing theoretical coverage makes slippage unavailable with a reason, without
failing the order timeline. Local funding statements remain visible, including
saved records from a paused collector. Public estimates sum available overlapping
rates and label incomplete coverage; unknown periods are not fabricated as zero.
Settlements with unreconstructable pre-snapshot holdings or non-finite amounts
are excluded individually, preserving the remaining known income. If no
settlement can be measured, the estimate stays unavailable rather than zero.
In account mode, saved actual funding takes precedence when estimates are
incomplete; a complete estimate remains the default for a paused collector.
Actual and estimated income are never added together. Strategy funding stays
estimated and account statements are displayed separately. See
[funding and slippage](docs/funding_and_slippage.md).

For DataFrame clients, `GET /api/pnl/account` returns a versioned Arrow IPC
account-PnL table keyed by `ts_us`; `GET /api/pnl/strategies` returns a long
Arrow IPC table keyed by `strategy_name, ts_us`. Both accept `startMs`, `endMs`,
`sourceIds`, `symbols`, and `maxPoints`. Both include independent
`realized_pnl_before_fee_quote`, `floating_pnl_quote`,
`estimated_trading_fee_quote`, `nav_change_before_fee_quote`, and
`nav_change_after_fee_quote` columns. The Python SDK is available as
`scripts/manager_pnl_sdk.py` and at `GET /api/manager_sdk.py`.
Both exports use the same effective opening snapshot as `/api/timeline`: the
latest applicable account or strategy snapshot, with strategy opening positions
summed into the account ledger. The account endpoint changes the output shape,
not the opening inventory. For the NAV page's estimated-funding curve, compare
`estimated_total_nav_after_fee_quote`; `nav_change_after_fee_quote` excludes
funding and `total_nav_after_fee_quote` includes saved actual funding only.

`GET /api/nav/exchange` is a parameter-free real-time JSON endpoint separate
from PnL reconstruction. It returns the latest account-monitor exchange wallet
push for every enabled source, including
`equity_usdt`, wallet balance, exchange unrealized PnL, available balance,
exchange timestamp, and freshness status. It is an in-memory latest snapshot,
not a historical equity series and not part of the FIFO PnL totals.

## Strategy PnL Arrow Export

`GET /api/pnl/strategy` returns raw PnL rows for exactly one enabled account
and one `batch_exec:<strategy_name>` strategy. It requires camel-case query
parameters `sourceId`, `strategyName`, `startMs`, and `endMs`; timestamps are
Unix milliseconds and both interval boundaries are inclusive. The response is
an Arrow IPC stream with Zstd-compressed record batches and content type
`application/vnd.apache.arrow.stream`.

Rows are not resampled. `window_start` is a zero PnL baseline at `startMs`,
each `fill` row is one fill attributed to the requested strategy, and
`window_end` is the exact final PnL at `endMs`. Fills before the window build
the isolated `source_id + strategy + symbol + venue` FIFO state but are not
returned. The terminal row uses the latest account-level fill price for each
symbol and venue, so its floating PnL remains additive to the account even if
another strategy supplied the last mark.

The stream has identifiers, timestamp, row kind, optional fill identity, and
the cumulative window PnL fields `realized_pnl_before_fee_quote`,
`estimated_trading_fee_quote`, `realized_pnl_after_fee_quote`,
`floating_pnl_quote`, `nav_change_before_fee_quote`, and
`nav_change_after_fee_quote`. Monetary values are Arrow `Float64`, preserving
the existing Rust `f64` result bit-for-bit; the endpoint does not round or
reduce precision.

`GET /api/pnl/strategy/summary` accepts the same query parameters and returns
only the final selected-window totals as JSON. It does not return raw fill rows
and does not require an Arrow client.

```python
import pyarrow as pa
import pyarrow.ipc as ipc
import requests

response = requests.get(
    "http://172.16.30.42:10041/manager/api/pnl/strategy",
    params={
        "sourceId": "binance_exec_trade01",
        "strategyName": "CTA_ALPHA",
        "startMs": 1755648000000,
        "endMs": 1755734400000,
    },
    timeout=60,
)
response.raise_for_status()
table = ipc.open_stream(pa.BufferReader(response.content)).read_all()
frame = table.to_pandas()
```

The checked-in client validates the Arrow metadata and window rows. Its shortest
form queries `el01` / `binance_exec_trade01` for the previous day and prints a
JSON summary:

```bash
python3 scripts/manager_pnl_client.py CTA_SK_C4V6PosT1_LXY_filter_Position
```

Use options only when selecting another account, window, host, or Arrow output:

```bash
python3 -m pip install pyarrow
python3 scripts/manager_pnl_client.py \
  CTA_SK_C4V6PosT1_LXY_filter_Position \
  --target jp-meta \
  --source-id binance_exec_trade01 \
  --days 7 \
  --output /tmp/trade01-cta-pnl.arrow
```

```python
import pyarrow as pa
import pyarrow.ipc as ipc

table = ipc.open_stream(pa.memory_map("/tmp/trade01-cta-pnl.arrow", "r")).read_all()
frame = table.to_pandas()
```

Order strategies include `max_batch`, the estimated maximum batch count for a
single target update. When a target is activated, Exec values the outstanding
base quantity with the current mark price and calculates
`dynamic_single_usdt = delta_usdt / max_batch / orders_per_batch`. The effective
single-order amount is `max(single_order_usdt, dynamic_single_usdt)` and remains
fixed for that target generation. The Manager form shows the corresponding
maximum maker-path estimate:
`(max_batch - 1) * batch_interval_ms + (max_maker_requotes + 1) * maker_timeout_ms`.
Chase uses its own sizing contract. It freezes
`effective_batch_usdt = max(batch_floor_usdt, initial_delta_usdt / max_batch)`
for each target generation, releases one level-0 child per pass, and keeps the
total unfilled water level within
`effective_batch_usdt * max_open_batches`. Partial fills reopen the same amount
of capacity; the final residual may be smaller than `batch_floor_usdt`.
Chase also accepts `strategy_order_rate_limit_per_min` and
`strategy_order_rate_limit_10s` (both default to `0`, disabled). These rolling windows
aggregate new orders and amendments across every symbol under the actual
runtime strategy name. They are cumulative with the account Exec limits;
cancels consume neither quota. Strategy limits are top-level parameters and
cannot be selected through a symbol override.
An account binding's order strategy is the default execution template. A position
strategy may provide `symbol_order_strategy_overrides`, keyed by uppercase symbol
and valued by another named order-strategy template. Manager resolves those templates
at publish time and sends the effective per-symbol parameter differences to Exec.
Overrides affect execution parameters only, not target qty, binding shares, target
signal, or exchange contract leverage.

Build the API and frontend locally, then deploy one independent host:

Rust builds require `protoc` for the browser NAV Protobuf schema.

```bash
# compile here, then upload to one physical host
scripts/deploy_host.sh --target el01
scripts/deploy_host.sh --target jp-meta

# or compile first and reuse the artifacts
cargo build --release --bin cta_web --bin nav_rebuild --bin nav_snapshot --bin nav_strategy_snapshot
cd frontend && npm install && npm run lint && npm run build
../scripts/deploy_host.sh --target el01 --skip-build
```

Use `--manager-only` to update the Manager API, frontend and analysis tools
without publishing or restarting the monitor or changing Nginx. Only the
Manager web service restarts; Exec processes and configuration are untouched.
On el01, Nginx must use `Wants` rather than `Requires` for the Manager service;
the deployment refuses a strong dependency that would restart the gateway.

`el01` and `jp-meta` are two physical machines with two independent
stacks. The same local artifacts can be copied to either host. They do
not share PostgreSQL, Redis, Nginx, Manager RocksDB, or Exec accounts.
The live host `cta-manager.toml` is never overwritten; a
`cta-manager.toml.template` is uploaded beside it.

The known Exec deployment uses these loopback-only endpoints:

```text
CTA API:       127.0.0.1:18201
User Nginx:    127.0.0.1:10051
Manager:       /manager/
Manager Config:/manager/config/
Manager API:   /manager/api/
Exec Viz:      /exec_trade01/ through /exec_trade04/ (reserved: /exec_trade05/)
Exec Config:   /exec_trade01/config/
```

Nginx is installed without `sudo` by `scripts/install_nginx_user.sh`. The
script extracts pinned Ubuntu Noble packages under `~/.local/opt/nginx`, uses
the Tencent Ubuntu mirror by default, and verifies both package hashes before
installing. Host-global Manager, frontend, and Nginx files live under
`deploy/crypto_cta_manager/` and are installed to
`/home/el01/crypto_cta_manager` on the Exec host. They must not live under an
Exec account directory such as `binance_exec_trade01`.

jp-meta uses `deploy/jp_meta/` and installs to `/home/ubuntu/crypto_cta_manager`.
That host already has system PostgreSQL, Redis, and Nginx on port `4191`;
Manager publish is added as `/manager/` on that existing gateway instead of a
second user Nginx. `trade01` is enabled for catalog/publish against the
reserved Exec Config on `127.0.0.1:18161`. At the 2026-10-05 deployment, all four
`trade01`–`trade04` sources were enabled with their own runtime directories.
Do not regenerate the whole 4191 site from
`nginx_locations.txt`; install the CTA snippet instead.

On 2026-10-05, release `20261005T144032Z` (runtime commit `9023094`) was
deployed to jp-meta with the minute Kline replacement and zero-volume close
fallback. The existing host TOML uses `172.31.46.93` / public `18.181.48.65`
for market-data egress, excluding all 24 trade engine configs and their public
addresses. The request budget remains 120 weight/minute. Manager API routes
use a 180-second Nginx timeout. A cached trade03 one-day query returned 100
theoretical points, no missing prices, and 18 close fallback samples across
four deltas. Repeating that query added no exchange requests. Frontend assets,
Exec HTTP routes, and the WebSocket handshake were checked through the 4191
gateway; trading/Viz/Config process IDs and all 24 trading TOML checksums stayed
unchanged. Only Manager restarted, and only Manager API timeouts required an
Nginx reload. No remote schema DDL or legacy data deletion was performed.

Frontend-only release `20261005T151243Z` (commit `a435d1b`) subsequently removed
combined-account NAV/cost selection and workspace financial totals. Browsers
default to the first visible account and send one explicit source ID, retaining
it between NAV and cost pages. Pending health checks are distinct from degraded
data. Theoretical fee and cache notices use normal layout instead of full-page
chart overlays. Chromium checks at 1440×1000 and 390×1100 verified account
switches, account-scoped requests, notice placement and mobile width. This
static release did not restart Manager or change host TOML, Nginx, or trading
configs; the runtime remains commit `9023094`.

Keep the service loopback-only like the existing Exec Viz deployment. Access it
through an SSH tunnel:

```bash
ssh -N -L 10051:127.0.0.1:10051 cta_exec
```

Then open `http://127.0.0.1:10051/manager/`. The same Nginx entry point also
proxies the Exec dashboard, WebSocket, snapshots, and configuration service
below `/exec_trade01/`. On el01, `trade01` through `trade04` are deployed and
enabled. `trade05` has reserved `/exec_trade05/`, `10045`, and `18165` routes,
but stays disabled and stopped until explicitly activated.

GET and POST from browsers and scripts must go through that environment's
Nginx. Do not call loopback `18201` or `18161` from outside the host.

el01 is reached from `el_dev` at `http://172.16.30.42:10041`. The user service
forwards that address to the Exec host's loopback Nginx on port `10051`; the
SSH destination is stored only in
`~/.config/crypto-cta-manager/gateway-tunnel.env` on `el_dev`. jp-meta is
reached directly at `http://13.115.227.29:4191`. The two hosts do not share an
IP or port.

```text
el01     http://172.16.30.42:10041/manager/
el01     http://172.16.30.42:10041/manager/workspace/
el01     http://172.16.30.42:10041/manager/api/
el01     http://172.16.30.42:10041/exec_trade01/
el01     http://172.16.30.42:10041/exec_trade01/config/
jp-meta  http://13.115.227.29:4191/manager/
jp-meta  http://13.115.227.29:4191/manager/workspace/
jp-meta  http://13.115.227.29:4191/manager/api/
jp-meta  http://13.115.227.29:4191/exec_trade01/
jp-meta  http://13.115.227.29:4191/exec_trade01/config/
```

The Chinese overview at `/manager/workspace/` shows a sortable account table,
account/type/status filters, and optional 15-second refresh. Each account keeps
its own equity, order NAV, exposure and estimated leverage; account values are
not aggregated. Account cards and configuration/Exec entry points live separately
at `/manager/accounts/`.

On el01, `/` redirects into `/manager/workspace/`. On jp-meta, `/` stays the
host Nginx welcome page; the CTA workspace is `/manager/workspace/`.
`/manager/` is the NAV timeline. `/manager/config/` owns strategy catalog,
account bindings, and publish. The Exec `/exec_trade01/config/` page stays
read-only. Runtime Redis JSON is written only by Manager through the loopback
Exec Config `POST /api/strategy`. There is no write token. Each target is
`{qty, signal}`. An explicit `{"qty":"clear","signal":0}` remains a clear
through catalog storage, shares scaling, archival and Exec publication. Its
numeric quantity for NAV is zero; ordinary numeric zero retains ordinary
execution tolerance. Batch/POV/Ctaker Exec clears bypass that notional tolerance.
When the selected order strategy has
`signal_execution_enabled=true`, `signal=±1` means that symbol uses taker-only
for the current execution. With the switch disabled, Manager keeps the factual
signal in its archive but writes `signal=0` into the Exec runtime target, so Exec
follows its unchanged normal Maker/Taker path. A successful
`POST /api/catalog/position-strategies` republishes
every active bound account automatically using `qty × shares`. Each binding
stores a non-negative `shares` multiplier. Setting it to zero immediately
publishes one complete zero target vector under the original strategy name,
then excludes that binding from later automatic publishes. This closes the
strategy without routing its fills through `SYSTEM_POSITION_CLOSE`. Manager
keeps a reconnecting Redis long connection, writes and rereads the runtime JSON there, then notifies
`exec-pre-trade` over iceoryx. The 30s Redis poll remains the fallback.

A native Binance Exec source configured as `venue = "binance-futures"` supports
USD-M and COIN-M perpetuals under the same source id, account and IPC namespace.
No second Exec environment or Manager source is required. Manager partitions
targets and symbol overrides into the existing per-market Redis scopes and
commits both scopes atomically with the same `updated_at_us`. Config reads merge
both scopes; parameter updates and removals apply to both. Rule refresh,
leverage, commission and market monitoring follow the selected symbol market.
`venue = "binance-coin-futures"` remains the COIN-M-only option. RapidX/LTP
accounts support USD-M only and reject coin targets before publishing.
Perpetual target symbols use `BTCUSDT` for USDT margin, `BTCUSDC` for USDC
margin and `BTCUSD` for coin margin. Native `binance-futures` sources accept all
three suffixes; COIN-M-only sources accept USD. Manager stores `BTCUSD` in target
and symbol-template override keys, restores `BTCUSD_PERP` only at Binance API boundaries, and
rejects delivery contracts and alias collisions.
`qty = 0.01` is 0.01 BTC. Shares still multiply only this base quantity. Exec
converts the target gap at the current COIN-M mark into contract counts using
Manager's `contractSize` and venue quantity step. USD is the quote currency;
collateral and settlement are in the underlying coin. Batch, POV and Chase use
native STANDARD DAPI or UNIFIED PAPI CM execution. COIN-M Chase amendments keep
the contract quantity and use `/dapi/v1/order` or `/papi/v1/cm/order`.

COIN-M leverage queries/updates and commission queries restore the Binance wire
symbol and use the same DAPI/CM routes. Factual NAV matches inverse fills by USD
face value and reports trade PnL in USD (coin PnL converted at the close/mark).
It does not include collateral revaluation, funding or transfers. Existing
minute-kline theoretical analysis and the USDT/BFUSD live-equity widget remain
USD-M only; they do not fabricate a COIN-M estimate or collateral total.

Before publishing any non-zero target, Manager checks that source's live account
mode with its Exec `env.sh`. Native Binance accounts support STANDARD with
Multi-Assets Mode enabled (`/fapi/v1/accountConfig`) or UNIFIED Portfolio Margin.
An OKX source must be a unified account: `acctLv` 3 (multi-currency margin) or 4 (portfolio margin)
from `/api/v5/account/config`. Query failures also block the publish. Complete
zero target vectors bypass this gate so an operator can always stop a strategy
and reduce risk. Live Maker/Taker queries use Binance `commissionRate` or OKX
`/api/v5/account/trade-fee`. OKX selects the instrument `groupId` inside
`feeGroup`; a negative OKX rate is a cost and is returned with the positive
Manager sign.

Exchange contract leverage is an independent venue margin setting. Query and
set it per account and per symbol through Manager. Both calls read that account's
Exec `env.sh` (default `<rocksdb_path>/../../env.sh`). GET is the live venue
value; PUT records the last requested value in PostgreSQL as
`recorded_contract_leverage`. Neither call scales published qty, writes Exec
Redis, or notifies `exec-pre-trade`. Range is 1–125.

Native Bybit and Bitget unified accounts are supported as USDT-perpetual Manager
sources, including account IPC equity/risk, complete market-rule refresh,
source-scoped target publication, account-mode checks, leverage and fee queries.
See [native UTA accounts](docs/native_uta_accounts.md) for configuration, supported
account modes and limitations. Exec runtime migration/deployment is separate.

Account configure users may read and update the shared Exec order-action rate
limits through
`GET/PUT /api/catalog/accounts/{source_id}/exec-order-rate-limits`. Manager
updates only `exec_order_rate_limit_per_min` and
`exec_order_rate_limit_10s` in that account's
`{source_id}:{venue}:pre_trade_risk_params` Redis hash and immediately reads
them back. It does not replace the other risk fields. `0` disables the
corresponding window. Batch, POV, and Chase new orders plus Chase amendments
share this account-local Exec bucket; cancels are not counted. Exec picks up a
saved value on its existing risk-parameter refresh, within about 60 seconds.

```bash
# el01
curl --noproxy '*' -sS \
  'http://172.16.30.42:10041/manager/api/catalog/accounts/binance_exec_trade01/contract-leverage?symbol=BTCUSDT'

curl --noproxy '*' -sS -X PUT \
  'http://172.16.30.42:10041/manager/api/catalog/accounts/binance_exec_trade01/contract-leverage' \
  -H 'Content-Type: application/json' \
  -d '{"symbol":"BTCUSDT","contract_leverage":5}'

# jp-meta is a different physical host. Choose it explicitly.
python3 manager_publish_client.py --target jp-meta get-contract-leverage binance_exec_trade01 BTCUSDT
python3 manager_publish_client.py --target jp-meta set-contract-leverage binance_exec_trade01 BTCUSDT 5
python3 manager_publish_client.py --target jp-meta get-acquisition-cost
python3 manager_publish_client.py --target el01 get-contract-leverage binance_exec_trade01 BTCUSDT
```

External push scripts only POST the catalog
through the same Nginx:

```text
el01     http://172.16.30.42:10041/manager/api/manager_publish_client.py
jp-meta  http://13.115.227.29:4191/manager/api/manager_publish_client.py
```

Do not POST targets or full configs to Exec Config.

BNB reserve management is available beside BFUSD automation, with independently
configurable refill trigger/target quantities, fee-wallet reserves, Flexible Earn
and a protected Exec hedge. Refills only use direct BFUSD → BNB Convert and run
independently of USDT/BFUSD subscriptions. Shared egress clients enforce rolling
request weights and exchange cooldowns. It is disabled and dry-run by default. Both asset
controllers require explicit `[treasury]` egress: a dedicated `local_ip` or
operator-selected `use_account_ip_rotation`; see
[BNB reserve management](docs/bnb_reserve_management.md) before enabling.
The automatic Earn page lets users with account configure permission set the
USDT-to-BFUSD trigger, per-round cap, and retained futures-wallet USDT balance
(`reserve_usdt`) using their existing login session, without a separate operation
token. Only the wallet balance above the reserve can be subscribed, subject to
withdrawable funds, margin headroom, quota, and the per-round cap. That resulting
amount must strictly exceed the trigger. The reserve defaults to zero for existing
settings; for example, a 1,500 USDT wallet with a 1,000 USDT reserve can subscribe
at most 500 USDT, and a wallet at or below the reserve skips subscription.
BNB operations use the same account permissions. Read-only users can view settings.
The hedge contract is BNBUSDC, reserved for the system strategy on
the adopting account. This separates contract positions from CTA BNBUSDT but
does not isolate collateral in Multi-Assets Mode. Normal updates require both a
quantity change above the configured tolerance and a minimum interval (default
300 seconds); existing BNBUSDT reserve shorts migrate in bounded steps. The
jp-meta deployment still uses BNBUSDT pending the combined virtual-account release.

## Virtual 账户权限

登录用户可以创建自己的 Virtual 账户。创建者和管理员可以在 Virtual 页面的
“管理授权”中授予或撤销其他用户的管理权限。获授权用户可以编辑组合和删除无
跟随者的账户；授权管理仍由创建者或管理员负责。未获授权的组合保持只读。
此授权不改变实际账户的配置权限、仓位策略的可见性或发布权限。

Virtual 的添加选项同时支持仓位策略和子 Virtual。子 Virtual 沿用自己的下单模板，
配比逐层相乘，再乘实际账户的跟随倍率；相同发布名的贡献相加，仓位策略和下单
模板必须一致。修改子组合会更新跟随任意上层组合的实际账户。禁止循环引用，
有上层引用的 Virtual 不能删除。已有数据库需先显式执行
[嵌套 Virtual 维护脚本](scripts/apply_nested_virtual_schema.sql)，详见
[Virtual 账户说明](docs/virtual_accounts.md)。

### NAV reconstruction

All sources use the same bounded FIFO replay, daily checkpoints and recent-fill
window. Only validated fills enter FIFO; source adapters handle decoding,
deduplication and liquidity evidence. Builds use the standard Cargo commands on
every host. See [reconstruction and resource boundaries](docs/nav_daily_fifo_design.md).

### Optional funding and execution slippage

The NAV page exposes before/after-fee NAV gaps against the minute-VWAP theoretical portfolio, divided by actual quote turnover in the same time window and expressed in bps. Acquisition cost also reports after-fee execution shortfall bps on its existing same-fill-quantity benchmark.

Native Binance USD-M accounts may opt into durable funding-income collection. It is disabled by default. Account configuration in Manager controls the switch and polling interval without restarting; enabling requires the host-configured token and successful fixed-IP/public-egress and authenticated REST tests. Host `[funding]` requires a fixed non-trading local/public IP with complete trading-IP exclusions. The operator-authorized jp-meta LGQ RapidX sources (trade05/RX02, trade06/RX01 and trade07/RX03) instead use explicit `funding.rapidx_trading_ip_sources` exceptions: the configured fixed egress must match each account’s current trading IP, with verified public egress. RapidX collects factual `FUNDING_FEE` statements and deduplicates statement IDs. Pausing preserves historical funding in overall PnL. Funding backfills from each account/symbol's earliest local order creation time, preserves existing income when earlier history is discovered, and shows incremental progress until caught up. Funding is shown separately and added to account overall PnL, while execution slippage and strategy FIFO remain order-only. See [configuration, formulas and explicit database maintenance](docs/funding_and_slippage.md).
