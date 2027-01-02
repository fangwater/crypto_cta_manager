# Repository Guidelines

## Project Scope

`crypto_cta_manager` contains both Crypto CTA Manager and CN Futures CTA Manager.
The native backend entry point is `cn_futures_web`, with code under
`src/native_futures/`. Keep the common library/package names and upstream
modules stable so changes can be merged. Use the shared auth and strategy tables
in a SEPARATE Manager database, with `CN_FUTURES_CTA_DATABASE_URL`.
Native reads use separate RocksDB secondaries; never write execution stores,
load trading SDKs, publish execution targets, submit orders or infer fill/strategy
identity. Preserve native trading days, groups, lots and open/close semantics.
CTP execution is forbidden on this development machine and all intranet hosts,
including SDK initialization, probes, tests and offline SDK runs. Compilation is allowed.

`crypto_cta_manager` is a Rust project for Exec/CTA management and
read-only order-history analysis. It is intentionally separate from
`/home/fanghaizhou/crypto_nav_manager`, whose current responsibility is
NAV-oriented order/history collection. Large Exec-specific changes belong here;
do not couple the two projects through relative paths or shared runtime state.

The crate was initialized as a Rust 2024 binary. Keep application code under
`src/`, the current database schema under `migrations/schema.sql`, deployment files under
`deploy/`, and operational scripts under `scripts/` as those areas are added.
Manager may keep its own TWAP RocksDB. It must never write into an Exec
`persist_manager` RocksDB or publish through persist_manager.

Exec runtime source code lives in `/home/fanghaizhou/mkt_signal`. When
investigating or fixing `exec-pre-trade`, `trade_engine`, pure-execution order
state, exchange order submission, or exchange execution reports, inspect that
repository and follow its own `AGENTS.md`. Keep the projects operationally
independent: do not add relative-path or shared-runtime coupling from Manager
to `mkt_signal`.

When a CTA host's disk fills, check Exec `persist_manager` WAL files first;
Manager's hot/cold archive does not manage Exec stores. Follow
`docs/exec_persist_manager_restart.md` in the `mkt_signal` repository for the
cancel, stop and restart procedure.

For crypto Exec deployments, set `EXEC_STRATEGY_CLOCK_MS=20` in each Exec
environment's `env.sh` on jp-meta (`jp-meta-elvpn`) and
`EXEC_STRATEGY_CLOCK_MS=200` on el01 (`cta_exec`). Verify the effective
interval in the `exec-pre-trade` startup log. Follow the Crypto Exec Strategy
Clock section in the `mkt_signal` repository's `AGENTS.md` for the Exec
deployment procedure.

## Crypto and CN Manager frontend

Keep Crypto Manager’s “信号配置” links connected to the existing editable
CTA 配置中心 for the account's active strategy. Reuse its layout, controls,
validation and save workflow when changing strategies or publishers. Never
replace this editor with a separate read-only page or a signal preview.
Zero shares and signal verification do not change the editing workflow.
Verify account permissions and the active configuration's read, validate,
save and reload paths before reporting a switch complete.
Use descriptive Perp profile names (Top6, S41 or S41 with its symbol subset).
Keep one Perp implementation and one editor. Isolate each profile's account,
authorization, configuration, publication and position history. Never assign
a retired publisher's history to a new profile.

Crypto CTA Manager owns the frontend and its browser API contract. CN Manager
uses the same frontend entry point, pages, navigation, layouts and interactions.
Implement domestic adaptations in the CN backend under `src/native_futures/`.
Limit visible differences to asset details such as the contract, venue, CNY
amounts, lot quantities and open/close flags. Preserve account-scoped permissions
and report missing financial data as unavailable.

For CN parity work, fetch the current upstream source and identify the frontend
release served by Crypto. The operator permits CN-only changes to asset labels,
units and the fields that supply them. Compare the source diff to the Crypto
release, check the shared layout and navigation on desktop and mobile, and
verify the SHA-256 of each published file against the local CN build. Exercise
the same pages with CN accounts to verify data, units and account selection.

Deploy CN product changes to CN Manager only. Publishing changes to the shared
`main` or releasing to Crypto production requires an explicit request covering
that target.

## Working Directory

Work directly in `/home/fanghaizhou/crypto_cta_manager`. Since 2026-12-24 CN
Manager runs in production only on 10.61.10.32, under
`/mnt/data/fanghaizhou/crypto_cta_manager/run/cn-futures`; never start the copy
in this checkout again (see `docs/cn_futures_pm2.md`). Make
edits, run checks, and prepare deployments here. Do not create additional Git
worktrees or alternate project checkouts unless the operator explicitly requests
one. Preserve existing and concurrent edits; merge overlapping changes instead
of overwriting them or resetting the working directory.

Do not put project checkouts or Rust build caches under `/tmp`. Use the existing
local `.cargo/config.toml` and its NVMe target directory for builds.

## Build And Test

Use the standard Rust workflow:

```bash
cargo fmt --check
cargo check
cargo test
cargo build --release
```

The standalone `cta_monitor` binary is the DingTalk health monitor for CTA
market data, order flow, and position execution. Keep it independent from
`cta_web`; build and deploy it as its own binary and
pmdaemon process:

```bash
cargo check --bin cta_monitor
cargo build --release --bin cta_monitor
cta_monitor --config config/cta-manager.toml --once --dry-run
```

`cta_monitor` is read-only. It subscribes to the public
`spread_pbs/<venue>/ask_bid_spread` Iceoryx BBO stream, opens each enabled
source's Exec `persist_manager` RocksDB read-only to inspect recent
`uniform_orders`, `order_updates`, and `trade_updates`, and reads the Exec Viz
`/snapshot` endpoint for `exec_pre_trade_state`. It must never write to an Exec
RocksDB, PostgreSQL, Redis, Exec Config endpoint, or exchange API.
Each source check is isolated so a missing or corrupt source cannot stop checks
for other accounts. For the Manager-vs-Exec ledger drift check, `cta_web`
writes only the `[monitor].manager_ledger_path` JSON file (current FIFO
quantities) and `cta_monitor` only reads it; keep that file the sole coupling.

When `[monitor].enabled = true`, DingTalk credentials are read only from the
environment names in `[monitor.dingtalk]` (`market_webhook_url_env` and
`order_webhook_url_env`, with optional per-channel signing secrets). Market
issues use the market webhook; order, report, and position issues use the order
webhook. Never commit or print a webhook URL, access token, signing secret, or
the host credential file. Each channel retries failed sends with exponential
backoff and keeps the issue pending until that channel succeeds. The monitor
sends on issue transitions, repeats unresolved issues at `repeat_alert_secs`,
and sends a recovery notice; it must not send one message on every poll. Each
channel also pushes a `[心跳]` proof-of-life message every
`market_heartbeat_hours`/`order_heartbeat_hours` aligned to Shanghai wall-clock
hour boundaries; heartbeats are suppressed inside the Shanghai-time quiet
window [`heartbeat_quiet_start_hour`, `heartbeat_quiet_end_hour`) while fault
alerts still send. Use
`--once --dry-run` before enabling the process. It runs as the pmdaemon
process `cta_monitor`, registered by `scripts/start_monitor.sh` /
`stop_monitor.sh` in the Manager remote root; registering or restarting it
must not start or restart trading, Viz, Config, Nginx, or `cta_web` services.

Run `cargo fmt` before committing Rust changes. Prefer focused tests while
iterating, then run the full crate tests when changing database schemas,
position snapshots, or shared order models.

Do not pre-start a local frontend development server by default. Verify frontend
changes with `npm run build`; start Vite only when the operator explicitly asks
for a live local URL or browser-render verification.

## Database Topology

Each CTA host owns a local PostgreSQL instance for Manager catalogs,
permissions, fee settings, symbol indexes, and immutable position snapshots.
Theoretical analysis is rebuilt on demand from Manager's archive and minute
Kline cache. Actual orders and fills remain in each Exec's
`persist_manager` RocksDB; Manager must not maintain a PostgreSQL order copy.
The unused RocksDB-to-PostgreSQL order-ingestion worker was removed by operator
request on 2026-10-05. el01 uses user-managed PostgreSQL; jp-meta uses the
existing system PostgreSQL cluster.

The PostgreSQL instance on `el_dev` is available for Manager aggregation, and
ClickHouse remains there for analytical data. A future Rust order/signal sync
must preserve durable source records and must not depend on PostgreSQL order
tables or make the central host the only durable copy.

The central development host is:

```text
SSH alias: el_dev
HostName: 172.16.30.42
User: fanghaizhou
```

Passwordless login with `~/.ssh/id_ed25519` was verified on 2026-08-13 UTC.
Connect with `ssh el_dev`. Do not hard-code credentials in this repository,
commits, logs, or chat output.

## Multi-Account Order History

A single host-level manager may read multiple local Exec deployments, such
as `binance_exec_trade01` and `binance_exec_trade02`. Treat each deployment as
an independent source with a stable, globally unique `source_id`; never infer
identity only from an account label, path, process name, or array position.

Order histories and position ledgers must include `source_id`. Runtime market
ownership is deployment-specific: native OKX unified and RapidX Binance/OKX
linear Execs also manage USDT cash targets, identified by bare assets such as `BTC`; `BTCUSDT` and
`BTCUSDC` identify perpetuals. Keep cash and perpetual FIFO separate, then sum
strategy PnL. Other native linear Execs remain perpetual-only, and
`binance-coin-futures` Execs manage only USD coin-margined perpetuals. Never
automatically add COIN-M to a native U-margined source. Native OKX cash uses the
independent `okex-margin` scope and USDT pairs, with base-quantity targets and
account-wide collateral. Manager publishes both complete market scopes,
including an empty cash target vector when cash targets are removed.
Keep one Manager with independent sources, namespaces, Exec RocksDB stores and
Viz/Config gateways. Each Exec Viz declares its explicit venue and serves the
corresponding separately maintained frontend. Preserve historical archive identity;
never relabel old fills or targets to a newly provisioned source.
Source paths must be absolute and two enabled sources must not point at the same RocksDB.
Readers must not write into Exec RocksDB or require stopping a live trading
process. Retain NAV history's read-only incremental scans and overlap window.
By operator instruction on 2026-11-17, repeated NAV scans reuse Manager-owned
secondary readers and incrementally catch up with each source, avoiding repeated
full WAL recovery from reopening ordinary read-only handles. Serialize catch-up
and multi-column-family scans to preserve a stable local view. Keep secondary
scratch outside all live databases, select only required column families, and
invalidate readers on source identity/directory replacement or storage errors.
Primary compaction must not invalidate an active reader's selected SST files.
The same-version RocksDB secondary lifetime fix lives in
`vendor/librocksdb-sys/CTA_PATCHES.md`; keep its dropped/recreated-CF regression
tests and do not bypass it with an unpatched external native library.
`[dashboard].refresh_secs` controls the cached NAV report's refresh interval;
there is no `[ingestion]` section or per-source ingestion cursor configuration.

By operator request on 2026-10-05, the 29 historical SQL migrations and the
automatic sqlx migration/checksum mechanism were removed. Keep only the current
schema in `migrations/schema.sql`. `cta_web --init-db` initializes a new, empty
Manager database explicitly and atomically; normal startup and snapshot tools
must never run schema DDL or inspect `_sqlx_migrations`.
For existing databases, review and apply schema changes as explicit maintenance,
then update `schema.sql` to describe the resulting current schema for fresh
databases. Do not reintroduce numbered migration history or startup schema
updates. Do not remove the active `cta_order_sources` account catalog,
`cta_source_symbols` index, or position snapshots because their names refer to
orders. Dropping legacy tables is a separate database maintenance operation.

## CTA PnL Reconstruction

All sources use the same bounded FIFO, daily checkpoints and recent-fill window,
with one build policy for every host. Keep JSON's original numeric parsing for
immutable allocation fingerprints; derived daily state uses an exact binary
codec independently of JSON features. Read Exec-owned `uniform_orders` directly
for every backend and feed only validated fills into the shared FIFO. Preserve
frozen query generations using the uniform content revision for in-place writes.
RapidX evidence joins and historical maintenance belong to Exec. See
`docs/nav_daily_fifo_design.md`.

`nav_rebuild` reconstructs CTA PnL from a PostgreSQL position snapshot plus the
later local `uniform_orders` RocksDB history. PostgreSQL is only the immutable
recomputation anchor; order events remain sourced directly from RocksDB. A pure
RocksDB diagnostic mode may bypass snapshots. Positive `amount_update` values
are base-quantity fills. Estimated fees use
`price * amount_update * maker_fee_rate` for maker fills and
`price * amount_update * taker_fee_rate` for taker fills. Rates may be any
finite decimal; negative values represent rebates. Resolve liquidity from the
exchange trade update `is_maker` flag and use order type only as a fallback when
raw role data is unavailable.

All venue types use quantity FIFO. Keep FIFO state isolated by `source_id`,
symbol, and event venue; never close a position with a fill from another account
or venue. Order fills by `update_ts_us` and use the RocksDB receive key only as a
stable tie-breaker. Reports aggregate only after each isolated FIFO has been
evaluated. Store timestamped initial-position snapshots in PostgreSQL, never in
TOML. Insert those signed quantities as zero-volume, zero-fee FIFO lots. An
omitted reference price uses the first positive RocksDB fill for the same symbol
and venue. There is still no baseline equity: report NAV change from zero at the
snapshot rather than absolute NAV. By operator confirmation on 2026-10-21,
Binance linear/cash factual NAV APIs use the same completed one-minute candle
close marks as theoretical NAV at the window baseline, every sample and the end.
Real execution prices, quantities, FIFO realization and fees remain factual.
Use the existing dedicated-egress Manager Kline cache; never mix missing minute
marks with stale fill prices or expose a partial priced curve. Missing coverage
returns an explicit loading/unavailable response; the browser retries pending
coverage and aligns only the 30D shortcut to the moving retention boundary.
Keep source/symbol/venue isolation and account/strategy/residual additivity,
including offsetting strategy holdings in a flat account. Strategy exports,
funding-inclusive NAV and daily equity reconstruction use the same valuation.
Record the valuation in daily audit anchors without changing the daily write
schedule or rewriting snapshots. By operator instruction on 2026-10-24,
interactive timelines also support 60D, 90D and ALL beyond retention: replay the
entire window with local latest-fill valuation (`quantity_fifo_window_delta`),
explicitly identify floating/total NAV as trade-price estimates, and preserve
factual FIFO realization and fees. Never shorten 60D/90D/ALL to candle retention or
mix minute and fill marks in one curve. Unavailable theory/slippage must not
fail the factual query. Daily equity audit reconstruction remains strict about
minute prices. Older-than-retention ranges cannot use minute valuation.
Other venues and explicitly order-only offline diagnostics retain
their identified latest-fill valuation until their mark feed is connected.
Order-only reconstruction does not include funding, deposits,
withdrawals, liquidation charges, or other account-ledger movements; keep those
limitations explicit.

Native Binance USD-M sources may separately opt into funding in the Manager
account configuration UI, disabled by default in PostgreSQL. Host `[funding]`
locks the dedicated fixed egress. This persists factual funding income and per-symbol
observation starts/cursors in Manager PostgreSQL, then adds funding to account
overall NAV only. Begin historical funding at the account/symbol's earliest local
order creation timestamp, independently of activation and position snapshots.
Earlier discovered orders reopen affected cursors while preserving and
deduplicating existing income. Continue bounded historical increments until
caught up, then use the normal poll interval. Require explicit fixed local/public egress different from all
trading addresses, complete live trading-config exclusions, and verified public
egress before REST access. This operator requirement overrides the account-query
trading-IP guidance for funding income. No proxy/default-route/trading-IP fallback.
Enabling requires the configured environment token and successful bound public-IP
and signed income REST tests before saving the switch. The operator-selected
token is host-only, never committed or printed. Account polling intervals
(60–86400 seconds, default 300) are saved in PostgreSQL and hot-reloaded. Pausing
retains existing income for reconciliation; the NAV display switches to estimated
funding as specified below. Show enable/progress/error badges.
Funding never changes order FIFO, strategy attribution, or execution slippage.
Existing databases use explicit `scripts/apply_funding_schema.sql` and
`scripts/apply_funding_settings_schema.sql` maintenance;
normal startup must not run DDL. See `docs/funding_and_slippage.md`.

By operator instruction on 2026-10-15, jp-meta's three lgq RapidX CTA sources
(`binance_exec_trade05` / RX02, `binance_exec_trade06` / RX01 and
`binance_exec_trade07` / RX03) may collect factual funding statements using
their own fixed trading IP. This is an explicit per-source exception to the
dedicated funding egress rule above, recorded in
`funding.rapidx_trading_ip_sources`; it must not apply to native accounts or
other RapidX sources. Bind `funding.local_ip` explicitly, require it to match
the source's current first resolved trading IP, and verify `funding.public_ip`
before every collection pass. A binding change stops collection until reviewed.
Use RapidX `/api/v1/trading/statement` with `FUNDING_FEE`, validate portfolio,
exchange, perpetual symbol, currency, time and complete pagination, and deduplicate
by statement ID. Preserve per-source order-history starts and account-only PnL.
Do not write to Exec stores or change any trading bindings.

By operator instruction on 2026-10-15, public Binance USD-M funding-rate
history may use any egress, independently of signed account-income collection
and Kline egress constraints. `[funding_rates]` enables an in-memory, shared,
lazy 30-day cache, `limit=1000`, 1800-second incremental refresh, and six default
USDT symbols (BTC, ETH, BNB, SOL, XRP, DOGE). No credentials or database schema
are needed. Reconstruct estimated strategy funding from the same NAV snapshot
and validated fills, using signed quantity immediately before the scheduled
hour for regular settlements (discard publication millisecond drift) and
that settlement's public mark price/rate. Keep source/symbol/venue isolation,
initial/unallocated ownership and internal-cross attribution. Preserve factual
income separately and never double-count it with estimates. Compare only
symbol ranges actually covered by income collection; absent earlier statements
are unknown, not zero. RapidX reconciliation shows different position cutoffs and
mark-price samples, so actual income collection remains available. Never replace
the cutoff with a universal 15-second delay: observed settlements include both
later fills that were charged and earlier fills that were not. See
`docs/funding_estimate_20261015.md` and `docs/funding_and_slippage.md`.

The operator's final display choice on 2026-10-15 keeps account and strategy
funding separate: account overall NAV uses actual funding when collection is
enabled and estimated funding when disabled, including RapidX. Retained historical
statements normally do not override a disabled switch. By operator instruction
on 2026-10-24, when estimates are incomplete or unavailable, account views prefer
available saved actual income even for a paused collector. Show saved account
income separately in strategy views, never allocate it to strategies. Public
estimates must retain available overlapping periods/symbols with an explicit
partial-coverage reason, never invent missing income or double-count it with
actual income.
Only measurable settlements enter funding totals; exclude unknown holdings or
amounts individually and preserve other known settlements. An entirely unknown
estimate stays null, never zero. Strategy PnL defaults to including
the hourly estimate. Show
strategy funding as its own numeric column and an independent cumulative curve
with a zero reference, shared strategy selection, and enough decimal precision
to see small receipts/payments. Explain Binance's possible 15-second
collection-time deviation only in documentation, never in page notices.
Do not infer settlement delays or allocate factual
income into strategies to force reconciliation.

Public funding estimates were deployed to jp-meta on 2026-10-15 as release
`20261015T063658Z`, runtime/frontend commit `4a216a9`. The deployment uses the
default public cache configuration; host TOML and factual collection settings
are unchanged. Ten fixed account/strategy queries retained identical order NAV;
estimated funding sums and curve endpoints passed, including USDC. All 187
protected process identities, 29 configuration hashes, four snapshot tables,
and Manager CPU 24 were preserved. See
`docs/jp_meta_funding_estimate_20261015.md` for verification and cold target-index
rebuild status.

The same public-funding binaries/frontend were deployed to el01 on 2026-10-15
as `20261015T065429Z` (feature code `4a216a9`; checkout/manifest `0c7e864` only
adds deployment documentation). All 28 fixed account/strategy reports across 14
enabled accounts retained identical order NAV, and estimated funding additions
and curve endpoints passed. All 91 protected processes, 17 configuration hashes,
four snapshot tables and account collection switches were preserved. trade09
continues using actual funding; other accounts use estimates. See
`docs/el01_funding_estimate_20261015.md` for deployment verification. The final
el01 target index is ready after 3,819,438 messages, and trade09 funding is `ok`.
The jp-meta target index was also confirmed ready after 4,744,591 messages.

Exchange-owned forced-close fills are order events, not account-ledger charges.
Exec must persist liquidation, ADL, delisting settlement, and contract-delivery
fills into `uniform_orders` with their factual side, price, base quantity, venue,
and an `exchange_forced_close:<reason>` source prefix plus exchange order/trade
identifiers. Manager includes those fills in FIFO NAV. Do not attribute them to
a CTA strategy when the exchange event has no strategy identity. Liquidation
penalties and other balance adjustments remain excluded until a separate
account-ledger source is connected.

## CTA Dashboard

The CTA dashboard is a React/Vite application under `frontend/`, backed by the
`cta_web` API. The API refreshes its in-memory report every 60 seconds
from local PostgreSQL snapshots plus later RocksDB fills. It keeps the last good
report when a refresh fails and must never expose database credentials or write
to the live Exec RocksDB. `cta_web` also owns a host-global Manager RocksDB,
default `/home/el01/crypto_cta_manager/db`. This is not an Exec-account store,
so it must not live under `binance_exec_trade01`. Every logged-in user may create
a new position strategy; record that user's identity as its creator. Anonymous
requests and publish tokens alone must never create a missing strategy. Check
strategy access under the configuration lock before saving so concurrent
same-name creations cannot overwrite another user's strategy. The browser
exposes creation to ordinary users and uses the catalog's session-specific
`can_publish` flag when editing saved targets.
Creators implicitly hold configure permission for their own position strategies,
including strategy grant management. New account bindings also require the
destination account's configure permission. Explicit view grants must not
downgrade creator or publish-manager permissions; show these implicit permissions
in the browser rather than displaying "no permission" for an empty grant row.
Updates from machine publishers skip the browser session flow but are gated per strategy:
`POST /api/catalog/position-strategies` accepts an admin session, a session of
the strategy's creator or an authorized manager
(`cta_position_strategy_managers`), the strategy's publish token sent as
`X-CTA-Publish-Token`, or a fallback publish token from
`cta_publish_fallback_tokens` (accepted for every strategy). Tokens are stored
as SHA-256 hashes in PostgreSQL; a strategy without a token keeps the legacy
open push so existing publishers keep working until tokens are assigned.
Strategy visibility is a separate axis from publish authorization: a new
strategy is private by default (`open_visibility = false` on
`cta_position_strategies`) and only admins, the creator, granted viewers
(`cta_position_strategy_viewers`), and publish managers can see it in
`GET /api/catalog/position-strategies` and the position-update archive.
Setting `open_visibility` restores visibility for every logged-in user.
Strategy creators and admins manage that strategy's token (set, clear, or
generate a fresh random one); configure grants and publish-manager status alone
do not authorize token changes. Admins manage fallback tokens
(`/api/catalog/publish-tokens`), viewers, and publish
managers through
`/api/catalog/position-strategies-access` and the 权限管理 page. Accounts are
not self-registered: `/api/auth/register` only bootstraps the very first
administrator, and afterwards admins create users through
`POST /api/auth/users`. Each
accepted
`POST /api/catalog/position-strategies` is published to Exec, but by operator
instruction on 2026-12-21 it is archived as one immutable Protobuf target record
in column family `position_updates` only when its content differs from that
strategy's last archived record, or as a heartbeat at most once per 300 seconds
while unchanged. Content excludes only the receipt/update timestamps and the
projection market-rule fetch time. Exec/Redis delivery, reload notify and the
PostgreSQL mirror stay per request. A skipped repeat only updates the unsynced
recoverable current target; it has no archive record, Exec Viz snapshot or factual
enrichment; theoretical deltas, acquisition cost and
the five-minute reference bound use only target changes, which are always kept.
Hot records reference day-local, content-addressed account parameters in
`position_account_sets` (shares, fees, projection mappings) plus per-record
projection fetch times; projected quantities are stored only when not bit-exactly
derivable. Exports and cold segments always inline resolved accounts. Every new
hot encoding is decoded independently before writing, falling back to inline
accounts on any mismatch. HTTP publication/query remains JSON.
Manager stores factual observations separately in `position_observations` and
day-local, content-addressed `position_snapshots`, with packed doubles and bounded
absolute-value replacement chains. Explicit offline `cta_position_archive
migrate-json` verifies a complete original backup before converting JSON; normal
startup must never bulk-migrate records. Preserve the
existing JSON numeric parsing boundary and immutable financial fingerprints.
By the operator's latest instruction on 2026-11-16, explicit
`[archive.cold.hot_conversion]` enables bounded online conversion: new signals
use PB immediately, retained JSON records are verified and replaced at their
original keys, and expired records continue to cold. Only a durable, validated
conversion marker permits transitional JSON/PB reads; completed stores return
to PB-only reads after restart. Each batch atomically commits data and cursor,
preserves exact numerical bits, yields to publication backlog/CPU/I/O, and must
not force a flush or compaction. Automatic manual-range compaction defaults off;
an explicit opt-in must have an independent persisted cooldown.
By operator instruction on 2026-12-21, explicit `[archive.cold.history_rewrite]`
runs a one-time, resumable rewrite of retained hot history on a nice-19/idle-I/O
thread: it removes records that repeat the strategy's last kept record within
the 300-second heartbeat, converts inline accounts to account sets and compacts
each finished Shanghai day. A record is removed only after its reconstruction from
the kept record reproduces its typed target encoding exactly; the differing fields
and raw observation references are first fsynced to a restore manifest outside
the RocksDB (`cta_position_archive restore-history-rewrite`, offline). Each batch
atomically commits deletes, rewrites and cursor; records newer than one hour wait.
Cold archival defers until the rewrite completes. See
`docs/archive_dedup_20261221.md`.
Retiring a cold prefix must also retire the disposable theoretical target index
incrementally, preserving exact cumulative quantities; never rebuild the entire
target history for each small retention batch. Late target insertions still
invalidate/rebuild the index when required.
By operator instruction on 2026-11-16, optional `[archive.cold]` may keep an
existing all-JSON hot store writing JSON, without a bulk format migration.
Retain 33 days plus the execution guard in hot storage; move the oldest expired
prefix into at most one count/byte-bounded PB cold WriteBatch per minute (latest
operator instruction; default 1,000 records, 64 MiB),
only after sustained low CPU/I/O and no archive persistence backlog. Close cold
handles after each batch. At most one small hot-CF reclamation runs per attempt:
prefer whole expired SST deletion; small range compaction preflights full overlap
and memtable bytes, skipping oversized work. Keep disk headroom checks and
33-day checkpoints. Powerleader pull is explicitly operator-controlled; Manager
must not schedule or initiate network transfers. Source-side helpers export verified, closed files
locally under Shanghai-date folders before network transfer. The dedicated
powerleader `cta_archive_pull` uses pinned public IPv4 SCP, verifies durable local
restores, then reclaims only the exact expired source cold segment/package.
Network retries reuse the exported file. Never stream RocksDB export directly
over a lossy link or silently fall back to private IP/SSH proxies. This feature
never cleans Exec order/report/queue stores. See `docs/position_archive_cold_design.md`.
By the operator's latest instruction on 2026-11-17, jp-meta's confirmed expired
cold signals may instead be discarded without a backup. The independent user
timer `jp-meta-cold-prune.timer` runs every ten minutes, using
`scripts/prune_cold_signals.py` and the existing Rust `cold-delete` verifier.
Retain the 33-day execution guard, carried-inventory boundary and durable
retirement receipts; delete only confirmed oldest-first cold segments, never
hot/Exec files. The job is capped at 32 segments / 45 seconds, runs at low CPU/I/O
priority on CPU 36, and persists a pending receipt before deletion for recovery.
This explicit jp-meta discard policy supersedes backup-before-cold-deletion for
that host. No automatic pull is enabled.
See `docs/jp_meta_cold_discard_20261117.md`.
The operator extended this same policy to el01 on 2026-11-17. el01 now runs the
same PB/progressive/secondary-reader Manager and `el01-cold-prune.timer` (every ten
minutes; every two minutes since 2026-12-21 because the now-active cold worker
holds the cold root lock most of each minute), pinned to source identity `7faca35f-ab4c-459e-abc8-5a4102458e3f`.
Its pruner uses CPU 7; Manager retains its existing affinity across CPUs 0–7.
Because those CPUs also serve Exec, el01's cold CPU threshold was 75%. By
operator instruction on 2026-12-21 it is 100%: every el01 core measured ~90% busy,
so cold archival had not run since 2026-12-07 and hot storage held 74 days. The
cold worker thread now runs at nice 19 with the idle I/O class, and el01 cold
batches allow 5,000 records; the quiet/I/O/backlog/space limits and disabled
automatic manual compaction remain the same. No automatic pull or
whole-DB return is scheduled. See `docs/el01_progressive_secondary_20261117.md`.
See `docs/position_archive_storage.md`. The message includes the POST body, each
active bound account's then-current `shares`. Factual positions from each
source's Exec Viz `/snapshot` `exec_pre_trade_state.current_qty` are enriched
asynchronously after Exec publication for archived publications only, with their
own observation timestamps. Published qty
is reconstructed later as template qty × shares. Later changes to shares must
not rewrite older messages. A binding with `shares = 0` is stopped: Manager
archives and publishes one complete zero target vector under the original
strategy name when zero is saved, then excludes the binding from later
automatic position publishes. Keep the zero-share binding so a failed clear can
be retried. Do not route this normal stop through `SYSTEM_POSITION_CLOSE`;
attributed close fills must remain `batch_exec:<strategy_name>`. PostgreSQL
remains the configuration catalog and an asynchronous latest-target mirror. Deleting an account binding is allowed only after
its shares are zero and does not remove the zero-target strategy from Exec.

By the operator's latest instruction on 2026-11-06, neither PostgreSQL nor
Manager RocksDB may delay normal target publication. Existing strategies use
the in-memory permission, session, order, binding and fee snapshot. Submit frozen
targets to bounded memory queues, then publish directly to Redis/IPC without
waiting for SQL, disk writes or account snapshot HTTP. Both stores use the same
independent background wake/flush/retry pattern: RocksDB preserves every signal
in order, while PG coalesces to one latest target per strategy. RocksDB writes
current target and immutable history in one synchronized WAL batch on a blocking
worker. Queue saturation rejects promptly before publication; it never silently
discards history. Acknowledgement confirms Exec publication, not durable archive
completion. Abnormal process termination can lose unflushed records; graceful
shutdown drains the archive within its timeout. Expose backlog/errors in health.
Cold readers overlay the in-memory target while PG is behind; restart restores
it from RocksDB. Configuration mutations invalidate the prepared snapshot under
the existing publication barrier; admission fails closed until reload completes.
Creating a new strategy remains a session-authorized configuration operation;
tokens cannot create strategies or overwrite a conflicting creator. See
`docs/target_publication.md` for ordering, recovery and failure semantics.

By operator instruction on 2026-11-05, verify trading account mode once per
enabled publishable source during Manager startup, before accepting target
requests. Keep the result in memory for that process lifetime; normal target
publishes and periodic workers must not repeat exchange account-mode queries.
A rejected, failed or absent check blocks only that source's nonzero targets;
all-zero clears remain allowed. Reload added sources, credentials and account
mode changes by correcting configuration and restarting Manager to revalidate.
Account-mode HTTP requests must explicitly bind the account's configured trading
IP and disable proxies. Keep these checks separate from periodic market rules.

Manager is the sole owner of pulling venue order-rule metadata used by Exec,
including price tick, quantity step, minimum quantity, minimum notional, symbol
status, and contract multiplier. It refreshes that metadata every 60 seconds,
publishes a complete source- and venue-scoped snapshot through the loopback
Redis runtime, and retains the last good snapshot when a refresh fails.
`exec-pre-trade` reads and hot-reloads the Manager-published cache; it must not
independently poll the venue for the same order rules during normal operation.
Only venue-active statuses are tradable. A complete loaded snapshot that omits a
symbol or marks it inactive must block new orders for that symbol. If an exchange
forced close has already changed the factual account position, BatchExec must
reconcile its per-strategy position ledger to that account position and must not
create an offsetting `SYSTEM_POSITION_CLOSE` loop for an untradable symbol.
Keep exactly one current internal cache contract. Never introduce parallel
`v1`/`v2` formats, version-suffixed Redis keys, versioned internal API paths,
versioned duplicate types, or multi-version compatibility branches. Do not add
a schema-version field for serving multiple formats. Make an incompatible
contract change as one coordinated Manager/Exec replacement of the single
format. Venue-owned external API paths such as Binance `/v1` or `/v2` endpoints
retain the names required by that venue and are not internal contract versions.
When `[kline]` is enabled, Manager's own RocksDB caches closed Binance USD-M
1-minute candles in `klines_1m`, with one compact 56-byte value per symbol/minute.
Retain at most 30 days. Never prune `position_updates` with the market-data cache.
Default maintenance pulls only BNBUSDT, XRPUSDT, ETHUSDT, BTCUSDT and SOLUSDT
every 300 seconds. All other symbols load on demand in backwards 24-hour blocks.
Fetch only missing minutes and coalesce concurrent misses with an in-memory
per-symbol lock. Failed/omitted minutes stay missing and are retried on a later
query or default-symbol refresh; do not persist separate retry records.
Cached candles must never be repeatedly downloaded.
This path must not join the Exec order hot path.
Allow Kline requests to run concurrently within the configured weight budget;
enforce that budget across a rolling 60-second window instead of spacing every
request by `60 / budget` seconds. Budget exhaustion waits for enough reservations
to expire, and exchange `Retry-After` cooldowns apply globally. Keep the existing
HTTP concurrency cap, dedicated egress, and lazy symbol loading. By operator
request on 2026-10-06, jp-meta's budget is 600 weight/minute (previously 120).
Latest-range verification must use the current clock, since a
fully cached older range does not exercise fresh minute backfills.

By operator instruction on 2026-10-23, el01's Kline budget is 1200 weight/minute
(previously 120), with HTTP concurrency still 8 and the explicit non-trading
local/public binding `154.197.32.10`. Both `.9` and `.10` public egresses were
verified; live trading's unspecified bindings resolve to `154.197.32.6`.
Keep existing IP exclusions and do not use a trading address to increase capacity.
Backfills share one disposable worker per symbol; retries merge ranges and newer
minutes interrupt an older pass. Fetch missing pages newest first and reserve
HTTP capacity together with weight, prioritizing newer candle ends. Historical
backfills must not hold every HTTP permit while waiting for the budget. Verify
fresh 1D requests across multiple new minutes, in addition to cached windows.

Require explicit `kline.local_ip` and expected `kline.public_ip` in TOML; disable
HTTP environment proxies and default-route fallback. Verify public egress before
Binance access. Read only the IP fields from every configured live trade engine
TOML and reject collisions with local_ips, primary/secondary or Binance whitelist
IPs. For private trading addresses also require their public NAT addresses in
`forbidden_public_ips`. Dedicated market-data egress must never share a trading
public address. Resolve a trading `0.0.0.0`/`::` binding to its actual default-route
local address without sending packets, exclude that address, and require its
public egress in the public exclusion list too. Do not change trading bindings
to enable Manager's Kline cache.
`GET /api/catalog/kline-status` exposes cache/backfill progress.

By operator instruction on 2026-10-08, el01's public addresses
`154.197.32.9` and `154.197.32.10` are reserved for public Kline queries,
data retrieval, order/order-history retrieval, wealth-management (Earn)
operations, transfers, and other special-purpose operations. Both are bound to
`ens18` as `/28`, with persistence in
`/etc/netplan/90-el01-extra-public-ips.yaml`; their public egress was verified.
Clients performing these operations must explicitly bind one of these addresses.
Never use either address for normal trading order submission or include it in
normal trade-engine egress bindings (`local_ips`, primary/secondary addresses).

By operator instruction on 2026-11-04, el01 is an explicit exception to the
preceding Kline and reserved-address trading restrictions: `154.197.32.6`,
`.9`, and `.10` may be used for normal trading and public market data. Kline
and public funding-rate queries may share a trading IP; retain explicit local
binding, public-IP verification, proxy exclusion, the rolling request budget,
and monitoring of the exchange-reported IP weight. Enable this only on el01
with `kline.allow_trading_ip = true`; the default and other hosts retain their
dedicated-egress checks. Signed factual funding collection still requires its
separate non-trading egress and is disabled for all el01 accounts by operator
request; retain existing statements. On 2026-11-04 all 13 enabled accounts
except p1prcp1/trade03 were switched to four UM connections on `.6`, `.9`,
`.10`, `.6`; the operator explicitly excluded p1prcp1 and retired prc. See
`docs/el01_shared_ip_20261104.md`.

By operator instruction on 2026-10-10, authenticated account, collateral,
balance, and position queries must explicitly bind the account's configured
trading IP and keep that binding fixed. This requirement takes precedence over
the special-purpose address guidance above for these account queries. Resolve
a trading `0.0.0.0`/`::` binding to its actual default-route local address
without sending packets, then bind that address explicitly; do not change the
trading configuration or fall back to an unbound HTTP client. On that date,
zy_group26 (`binance_exec_trade10`) and zy_group29 (`binance_exec_trade11`)
both resolved to `154.197.32.6`; re-check each account's live IP configuration
before later queries.

The minute Kline replacement was deployed to jp-meta on 2026-10-05 as release
`20261005T144032Z`, runtime commit `9023094`. Its dedicated non-trading binding
is `172.31.46.93`, verified public egress `18.181.48.65`; preserve the live
TOML's 24 trading-config exclusions and its explicitly configured weight budget
(raised to 600 weight/minute on 2026-10-06 by operator request). The two
Manager API Nginx routes now use a 180-second timeout. A trade03 one-day query
verified a complete theoretical curve and 18 close fallback samples across
four deltas; a repeat made no new exchange requests. Trading/Viz/Config remained
running, and the Exec gateway returned HTTP 200 and WebSocket 101.

The traded-minute weighting change was deployed to jp-meta as release
`20261005T154639Z`, runtime commit `0a99d6e`. The same fixed trade03 one-day
query produced 100 theoretical points, no missing prices, three skipped-minute
samples and three all-empty targets (15 close samples). A repeated query made
zero new exchange requests. All 24 trading TOMLs and 120 trading/Viz/Config/Nginx
process IDs remained unchanged; only `cta_web` restarted. The four affected
`rbf_small` targets involve contracts settled and delisted on October 5;
see `docs/jp_meta_zero_volume_minutes_20261005.md` for the read-only evidence.
The final frontend release is `20261005T155217Z` from commit `72444b6`;
the runtime remains `0a99d6e`. Desktop 1440×1000 and mobile 390×1100 Chromium
checks verified the four independent account choices, source-scoped requests,
normal-flow pricing notices, no legacy-fee warning and no mobile horizontal
overflow. Workspace health shows checking while pending, then online. Exec
trade03 Viz/snapshot/Config returned 200 and its WebSocket returned 101.
Temporary auth sessions and browser profiles were removed after verification.

The trade04 blank-theory fix was deployed as `20261005T163349Z`, commit
`2c3290d`. Lazy backfill now triggers automatic same-query retries, cached
queries bypass long-running historical backfills, and NAV defaults to the
portfolio comparison. The fixed trade04 one-day range produced 98 theory
points with no missing prices; a repeat used only cache (requests 88 → 88).
Desktop/mobile Chromium checks confirmed both theory colors were drawn and
both series remained selected. A simulated pending response automatically
recovered with one retry, preserved factual NAV, and stopped retrying when
ready. All 24 trading TOMLs and 120 trading/Viz/Config/Nginx process IDs were
unchanged. This deployment used an isolated checkout and excludes unrelated
in-progress changes in the shared working tree.

The 5-second BBO recorder, its `/api/catalog/execution-cost` evaluation API,
browser page, and client command are removed. The PostgreSQL theoretical
materializer is removed; current initialization SQL does not create its derived
tables. Existing remote historical tables/cache files are not changed by this
replacement and are not analysis inputs. No automatic migration or data reset.

Execution delta metadata uses one disposable in-memory cache. Stream target
inputs from the archive once in the background, omitting factual snapshots;
resume subsequent reads after a stable `(received_at_us, seq)` key and re-read
the recent two-minute tail. A late insert before that checkpoint must invalidate
and rebuild the cache. Allocate sequences against existing keys and never let
an older append move the archive head backwards or overwrite a message. Concurrent
queries share initialization and receive an explicit loading reason while it
runs. The timeline exposes `theoretical.loading` for target-history loading or
pending Kline backfills. While true, the NAV browser repeats the same scoped
query after ten seconds without covering the factual chart; cancel the timer
and request on scope/range changes and stop after completion or a permanent
unavailable result. Default to the portfolio NAV comparison so both theoretical
series are visible. A cache hit must bypass any symbol lock held by a larger
historical backfill; double-check a miss after acquiring that lock.
Freeze archived shares and fees; resolve current fee fallbacks for legacy
messages at query time. `kline-status.target_history` exposes readiness and
processed-message counts. Do not recreate PostgreSQL materializer tables or
persist a second copy of this derived cache.

NAV performance changes were deployed to jp-meta on 2026-10-06 as release
`20261006T032703Z`, runtime `69133c3`, frontend `3a2e6c0`. Keep sorted factual
fills and up to four recent six-hour FIFO checkpoints per distinct view in one immutable dashboard generation, with
snapshots and actual/theoretical fee settings; atomically replace that generation
on refresh. Manual and periodic builds share one refresh lock. Same-key queries
coalesce in bounded disposable result caches. Use `dashboard.compute_threads`
(default available CPUs capped at 16) for CPU work, independently of Binance HTTP
concurrency/weights. Dense minute ranges use scans; sparse keys use deduplicated
MultiGet. Reuse decoded candles and complete five-minute prices, never negative
cache entries. Stream archive JSON in bounded parallel decode batches and apply
messages in key order. The browser requests factual NAV first using
`includeTheoretical=false`, then the full theoretical overlay. Fee/snapshot
reads belong to background preparation; auth checks still consult PostgreSQL.
Cold target-index initialization still scans the archive and must remain visible
as loading. Preserve source/symbol/venue FIFO isolation and exact start-boundary
behavior. See `docs/jp_meta_nav_performance_20261006.md` for measured costs and
unchanged financial results.

The latest-range Kline latency fix was deployed to jp-meta on 2026-10-06 as
release `20261006T034959Z`, runtime `6518a30`, with the existing `3a2e6c0`
frontend. Rolling-minute budgeting replaced per-request pacing. A fresh trade04
1D query pulled 81 requests/347 candles and returned 1,437 theoretical points
with zero missing prices in 666 ms; repeats made no exchange requests. Desktop
and mobile checks drew both theoretical series and verified automatic recovery
when the remaining minute budget was exhausted. Cold target indexing still took
139,450 ms. Only Manager restarted; 87 protected processes and all 24 trading
TOMLs remained unchanged. See the same performance document for before/after
measurement conditions.

The operator raised jp-meta's Kline budget to 600 weight/minute on 2026-10-06;
HTTP concurrency remains 8. The current release is `20261006T041103Z`, runtime
`dccbc39`, with the existing `3a2e6c0` frontend. Timestamp checks also aligned
the theoretical zero start point with factual NAV for minute-aligned custom
ranges, retaining exact-start executions in subsequent totals. In a fixed 1D
comparison, factual/cost reports and all 1,440 subsequent theoretical points per
account were identical. Two hundred target schedules and 200 factual fill times
were checked; Shanghai-time browser inputs round-tripped to the expected API
timestamps. See `docs/jp_meta_nav_timestamps_20261006.md`. Both account histories
checked here contain USDT quotes; the generic "报价币" UI label was introduced
by coin-margined support and does not change their currency.

The theoretical target model freezes `delta = target - previous distinct target`.
By operator instruction on 2026-10-22, RapidX sources expose three references
for theoretical NAV and acquisition cost: `理论3min_vwap`, `理论3min_twap`, and
`理论瞬时taker`. The instant taker estimate uses the open of the target receipt's
wall-clock minute (floor the receipt timestamp), with the entire delta applied at
receipt, never backdated. Use the account's quote-specific taker fee, archived for
new targets and resolved from current settings for legacy targets without it.
Keep the existing theoretical fee archive unchanged for the other references.
This minute-open proxy does not model bid/ask spread or market impact. Retain
closed-candle caching, missing-coverage handling, and completed-minute close marks;
the instant curve has no additional multi-minute execution delay. Identify the backend from each
source's Exec environment, honoring the exchange-specific backend map; never
infer it from RX01/RX02/RX03 labels. Starting at the first complete minute at or
after publication, price `[t,t+180s)` as total quote volume / total base volume.
For VWAP NAV replay, allocate the delta across those minutes in proportion to
their market base volumes, using each minute's VWAP. TWAP is the arithmetic mean
of the same three minute VWAPs and executes one third of the delta per minute;
zero-volume minutes use their closed-candle close instead. For a VWAP window
with zero total volume, use the arithmetic mean of its three closes and allocate one third of the delta per minute. By final operator request
on the same date, do not show fallback labels or notices for these RapidX references.
Keep diagnostic counts internally. A missing candle still remains unavailable.
Preserve source/symbol/venue isolation,
archived fees and shares, actual FIFO and funding, and the existing five-minute
order-signal reference matching bound. Include the execution model in derived
cache keys and expose all three references in the browser. The two three-minute
curves end two minutes before the latest closed-minute boundary. Existing
unsupported venue feeds remain explicitly unavailable. See
`docs/rapidx_theoretical_vwap.md`.

Other sources retain the following five-minute theoretical TWAP unchanged.
Each delta owns the first five complete wall-clock minutes after publication,
excluding a partial arrival minute. Each traded minute price is Binance quote
volume / base volume. By operator choice, cached minutes with zero base and
quote volume are skipped; the remaining N traded minutes each execute delta / N.
Only when all five cached minutes have zero volume do all five exchange closes
price delta / 5 each. NAV, cost totals and individual delta rows report separate
skipped-minute and all-empty fallback counts. Missing candles remain missing.
The virtual price is the arithmetic mean of priced minutes, never weighted
again by market volume. The first-price cost benchmark is the earliest priced
minute. Later target changes
own independent schedules; repeated targets and insignificant float tails must
not add deltas. New target archives include frozen theoretical fee rates with
each account's shares. Legacy archives without a fee use the current rate and
expose fallback counts in the API without a browser warning. No mark price is
needed for cost comparison. Quantity weights require the entire five-minute
window, so the live theoretical NAV ends four minutes before the latest closed
minute; show its latest timestamp. Reconstruct start-boundary inventory using
the same traded-minute weights, with no seed fees.
For a nonzero-duration interval, both factual and theoretical curves display
the same zero baseline at `startMs`. An execution exactly at that boundary still
belongs to the interval and must remain in subsequent PnL and fee totals. A
zero-duration interval keeps its one terminal point after boundary executions.

Both cost analysis and theoretical NAV support only the last retained 1–30 days.
Older requested ranges must never trigger a backfill or show theoretical data.
NAV reconstructs carried inventory from archived delta schedules, seeds isolated
source/symbol/venue FIFO lots at the start's closed-minute mark with zero fees,
and applies each in-window virtual slice. Marks use completed minute close;
15-minute presentation ticks and execution timestamps are preserved. Missing
execution prices or open-position marks suppress the entire theoretical curve
with an explicit reason, keeping factual NAV available. Never consume a missing
delta or render ghost holdings. Cache warming may continue after an HTTP query
returns incomplete coverage or the browser disconnects.

`GET /api/catalog/acquisition-cost` is the canonical actual-versus-virtual cost
contract. It reconstructs archived delta schedules and reads factual `batch_exec:<strategy>`
fills, maps each fill by its stable order `signal_ts_us` to the latest preceding
same-symbol delta, and keeps the factual quantity unchanged on both price paths.
Target completion and actual-fill reference coverage are separate metrics. Price
shortfall is `factual_signed_qty * (actual_price - virtual_vwap)`; fee shortfall
is factual Maker/Taker fee minus the same-quantity virtual blended fee. Symbol,
side, liquidity, target-delay, and order-delay breakdowns must add to the total.
This endpoint and its `/manager/acquisition-cost/` browser do not use mark prices.

By operator instruction on 2026-11-21, the NAV page's `execution_slippage`
(净值差滑点) compares theoretical NAV only with the factual CTA strategy
ledgers and their turnover. Exclude `SYSTEM_BNB_RESERVE`, system position
closes, `__unallocated__`, `__unattributed__` and `__initial_position__`; they
remain in account NAV and the strategy table. Active unallocated opening
inventory makes slippage explicitly unavailable rather than guessing its owner.

The main NAV display is a time series, not a per-symbol contribution bar chart.
`GET /api/timeline` rebuilds it on demand and accepts camel-case `startMs`,
`endMs`, comma-separated `sourceIds`, comma-separated `symbols`, and
`maxPoints`. Process every post-snapshot fill before `startMs` to establish the
isolated FIFO state, capture that state as the window baseline, and report only
changes inside the selected window. A fill exactly at `startMs` belongs to the
window. Include explicit start and end points, resample to fixed 15-minute step
points, and preserve extrema when a response must be downsampled. The browser
must expose custom datetime-local start/end controls, `ALL`/`1D`/`7D`/`30D`/`60D`/`90D`
quick ranges, aggregate and per-symbol curves, account scope, and symbol
all/none selection.

The NAV and acquisition-cost browsers select exactly one visible enabled account.
There is no combined/all-account option. If the URL omits `source` or names an
unavailable account, select the first visible source and update the URL before
querying. Always send that source ID explicitly; never issue an unscoped query
while account metadata is loading. Keep the selected account when moving between
NAV and cost pages. The workspace at `/manager/workspace/` displays a Chinese account monitoring
table with filtering, sorting and optional 15-second refresh. Independent account
cards and configuration/Exec entry points live at `/manager/accounts/`. Show
only the reference table metrics: yesterday equity, equity, daily profit and
return, long/short exposure and leverage, net exposure, 15-day maximum drawdown,
initial margin and its ratio, data time and query time. Do not substitute
cumulative order NAV or add extra metric columns. The reference toolbar includes
filtered account count, total equity, total daily profit and leverage/timeout
alert counts. Sum only complete inputs; unknown facts and unconfigured alert
thresholds stay unknown, never zero. Historical equity is sampled independently
into Manager-owned RocksDB. Daily settlement, date selection and overview time
display use Asia/Shanghai, with a Shanghai 00:00 boundary (latest operator
instruction 2026-10-19, replacing the earlier UTC boundary).
By final operator instruction on 2026-10-19, reconstruct historical equity as
live anchor equity minus the change in the existing account fee-after NAV,
including actual funding when collection is enabled and estimates when disabled.
Use the NAV page's default mode and its matching history start: account mode
with actual funding, strategy allocation mode with estimated funding. The latter
must include the existing strategy initial snapshot in the whole-account total;
missing account-only snapshots must not silently turn that known opening position
into zero. Record the allocation mode in the reconstruction anchor.
Persist Shanghai daily results and their audit anchors in PostgreSQL
`cta_account_equity_daily`; bootstrap the available recent 30 Shanghai boundaries,
then successfully recompute once per Shanghai day per source, preserving older rows.
Use explicit schema maintenance, never startup DDL. Daily profit and return use
the persisted Shanghai opening equity and may refresh with live equity. Compute the
15-day drawdown from the same reconstructed NAV curve, retaining unknown for
insufficient coverage. Keep reconstructed records separate from immutable
exchange observations. Original alert thresholds
are still required to match the original service. Leverage requires positive, fresh equity and
compatible currency units. A pending health request is
"checking", not "data delayed"; only a returned degraded health status indicates
delayed data.
Keep theoretical-data notices in normal document flow above the chart.
`chart-empty` and `chart-loading` are absolute overlays and must only appear
inside a positioned `chart-stage`, never as page-level fee/cache notices.
The operator accepts using the current theoretical fee for legacy targets with
no archived rate. Keep that estimation metadata in the API, but do not show
missing historical fee counts as a NAV or cost-page warning.

The timeline also attributes each account's NAV by Exec strategy. Parse only
stable `batch_exec:<strategy_name>` values from `from_key_text`; group all
other fills under `__unattributed__`. Keep strategy FIFO isolated by source,
strategy, symbol, and venue, but mark every strategy bucket with the latest
account-level fill for the same symbol and venue so strategy NAV remains
additive to account NAV. Account-level PostgreSQL snapshots have no historical
strategy allocation, so expose them as `__initial_position__` instead of
assigning them to a CTA strategy. With an account-only snapshot, system-close
fills for the same source, symbol and venue share that initial unassigned FIFO
ledger, including fees and estimated funding, so closing carried inventory does
not leave offsetting phantom positions. Other symbols and venues retain their
original system-close attribution. Keep raw order attribution and snapshots
unchanged. Omit inactive initial/system/residual series only when the selected
window has no fills, PnL or nonzero quoted exposure; retain historical closes.
When a strategy-allocation snapshot is active, `system_position_close` fills
update only the account ledger and
`__unallocated__` is derived as the account residual after the named strategy
ledgers; never consume a named strategy lot for a system-close fill. The
browser must provide portfolio, per-symbol, and per-strategy curves plus a
strategy PnL table.

Timestamped ownership corrections are separate from initial position snapshots.
Use immutable `cta_strategy_allocation_snapshots` records only after replaying
the complete same-source history (including recovered RapidX fills) and matching
the observed account quantities. Transfers must net to zero per symbol/venue,
share the completed minute reference price, and preserve account FIFO, fills,
volume and fees. Apply them after fills at the same timestamp; preserve earlier
history and use corrected ownership for subsequent strategy funding estimates.
Reject changed pre-correction quantities rather than silently accepting late
history that invalidates an audited correction. Existing databases require the
explicit `scripts/apply_allocation_schema.sql` maintenance before deploying a
binary that loads these records. `nav_allocation_reconcile` prepares and verifies
a candidate read-only; insertion requires `--candidate`, `--apply` and `--note`.
It supports full history without an opening snapshot, account-only anchors and
immutable strategy anchors, and requires a settled Exec snapshot without active
orders. Without a strategy anchor, corrections retain the legacy
`system_position_close` FIFO as their zero-sum counterleg; never invent an
opening position to enable a repair. Strategy-anchor corrections audit
an explicit `__unallocated__` leg for every changed market; that residual remains
derived from the account quantity. Signed account observations may bracket the
Viz timestamp to provide complete decimal quantity coverage; both observations
must agree, and the full-history account match remains strictly below `1e-8`.
That preparation also requires unchanged complete Batch/Chase ownership ledgers
in the source namespace, checked against every Viz ownership row. Preserve
historical ownership for markets absent from both ledgers; retained explicit
zero entries can prove a retired target is flat. Keep opposing strategy lots.
Never alter account initial quantities to hide a strategy ownership mismatch.
Historical ownership reconstruction uses `nav_allocation_history` with archived
explicit strategy observations, completed minute marks and the same strict
complete signed-account proof. Existing databases require explicit
`scripts/apply_allocation_restatements_schema.sql` before the new binary.
Append historical transfers atomically; never edit a later immutable correction.
Additional observations may interleave unamended existing corrections, replayed
at their original timestamps. Refuse a timestamp collision or a later fixed
target that cannot stay zero-sum; never change that target or relax the gate.
A fingerprint-bound `restatements` audit may replace that correction's effective
before quantities only, preserving its original row, targets and reference marks.
Reject late fills that invalidate those audited quantities. Preserve raw forced
close and external-fill identity; an explicit flat ownership observation is a
zero-volume transfer, never a relabeled fill. See
`docs/jp_meta_prc_historical_ownership_20261024.md` for the prc repair evidence.
Both maintenance tools require a new `--manager-secondary` directory outside all
Exec and Manager stores. Their read-only candle view opens only the default and
Kline column families and pins files while the live primary compacts. Keep that
diagnostic metadata disposable and remove its exact directory after verification.
See `docs/jp_meta_trade05_system_close_20261021.md`
for the October 21 trade05 correction and its deployment evidence.

The NAV page must also show interval execution analysis for the selected
account scope and selected symbols: Maker, Taker, and explicitly Unclassified
liquidity each need fill count, quote volume, and their share of the selected
interval total. The strategy PnL table must expose the same per-strategy
Maker/Taker/Unclassified fill-count and quote-volume breakdown. Use exchange
trade-update `is_maker` when available, with existing order-type fallback; do
not silently fold unclassified fills into Maker or Taker.

CTA timeline series are NAV before estimated fees, NAV after estimated fees,
realized PnL, floating PnL, and estimated trading fees. There is no baseline
equity, interest, deposit, or withdrawal series. Opt-in account views expose a
separate factual funding series and total NAV including funding; with collection
disabled, NAV uses the separate public estimate. Order-only API series retain
their original meaning; strategy PnL displays the estimated funding total alongside
its independent funding amount. The first point at a
normal window boundary is zero; the final point must equal the selected-window
summary. PostgreSQL snapshots remain immutable source-specific initial-position
anchors. Never merge FIFO state across source ID, symbol, or venue.

The unified gateway below was deployed and verified on 2026-08-14 UTC. On
2026-08-31 UTC, `trade01` through `trade04` were deployed and enabled on the CTA
Exec host. `trade05` is provisioned in Manager and Nginx on `10045`/`18165`, but
remains disabled and stopped until explicitly requested. Do not enable a
reserved source or assume its upstream exists without checking the remote
deployment and listeners.

On the CTA Exec host, Manager is host-global under
`/home/el01/crypto_cta_manager`. `cta_web` binds to `127.0.0.1:18201` and
`crypto-cta-nginx.service` binds to `127.0.0.1:10051`. Both are active
`systemd --user` services.

jp-meta is a different host: user `ubuntu`, system PostgreSQL 16 on
`127.0.0.1:5432`, system Redis on `127.0.0.1:6379`, and the existing
host Nginx on port `4191`. Manager there lives under
`/home/ubuntu/crypto_cta_manager` and is exposed as `/manager/` on that
existing 4191 gateway. It must not reuse el01 paths, the user-level
PostgreSQL on `15432`, or a second user Nginx. `binance_exec_trade01`
stays enabled so catalog/publish can target the reserved Exec Config on
`127.0.0.1:18161`; a missing persist_manager directory is an empty NAV
source. `trade02`/`trade03`/`trade04` prefixes and loopback ports are
reserved and stay disabled until those Exec accounts exist. The 4191 site
(`sites-available/crypto_proxy_4191.conf`) is regenerated whole from
`/home/ubuntu/nginx_locations.txt` by mkt_signal's `setup_nginx_4191.sh`;
that mapping is the single source of truth for every route on the gateway.
CTA contributes exactly one row via the `# BEGIN/END managed: crypto cta
manager` block: `/manager/ external:/etc/nginx/snippets/crypto_cta_manager.conf`,
which emits an `include` of the snippet. The snippet
(`deploy/jp_meta/crypto-cta-nginx-snippet.conf`, installed by
`scripts/install_jp_meta_nginx.sh`) owns every `/manager`, `/cta-api`, and
`/exec_tradeNN` location including the SPA `try_files` fallback and the
`auth_request` gates. Never add plain proxy or static rows for those paths
to the mapping: they duplicate snippet locations and drop the auth gates,
and a `/manager/api/` row defeats the generator's `/manager` rewrite guard.
Manager binaries, config, frontend webroot, Nginx
prefix, and the Manager RocksDB live in that tree and must not live under an
Exec account such as `binance_exec_trade01`. The Nginx service is the single
loopback gateway and must not replace, restart, or reconfigure the existing
Viz service on port `10041`, its Config service on port `18161`, or any
trading process.

The host-global Manager layout is:

```text
/home/el01/crypto_cta_manager/bin/{cta_web,nav_rebuild,nav_snapshot}
/home/el01/crypto_cta_manager/config/cta-manager.toml
/home/el01/crypto_cta_manager/nginx/{nginx.conf,logs,run,tmp}
/home/el01/crypto_cta_manager/webroot -> web-releases/<timestamp>
/home/el01/crypto_cta_manager/web-releases/
/home/el01/crypto_cta_manager/db/
```

The deployed Nginx routes are:

```text
/                         -> multi-account CTA workspace
/manager/                 -> CTA Manager frontend
/manager/api/             -> cta_web /api/
/exec_trade01/            -> Exec Viz
/exec_trade01/ws          -> Exec Viz WebSocket
/exec_trade01/snapshot    -> Exec Viz snapshot
/exec_trade01/config/     -> Exec Viz's Config proxy
/exec_trade02/            -> Exec Viz (127.0.0.1:10042)
/exec_trade03/            -> Exec Viz (127.0.0.1:10043)
/exec_trade04/            -> Exec Viz (127.0.0.1:10044)
/exec_trade05/            -> reserved Exec Viz (127.0.0.1:10045)
/cta/                     -> compatibility redirect to /manager/
/cta-api/                 -> compatibility proxy to cta_web /api/
```

The root multi-account workspace was deployed and browser-verified on
2026-08-14 UTC at 1440x1000 and 390x1100. Its `trade01` card linked to the
source-scoped NAV view, `/exec_trade01/`, and `/manager/config/`; the NAV
deep link selected the requested source, and the Viz WebSocket still returned
`101 Switching Protocols` after the Nginx reload.

Keep `absolute_redirect off` in this Nginx server. Without it, redirects expose
the loopback gateway port `10051`, which is not reachable through the external
single-port entry. Preserve the WebSocket `Upgrade` and `Connection` headers,
disable proxy buffering on streaming/API routes, and retain a long read timeout.
The WebSocket is the long-lived real-time Viz channel; HTTP serves the page,
snapshot, and Config requests. An end-to-end WebSocket handshake through the
gateway returned `101 Switching Protocols` during deployment verification.

The el01 internal entry point is `http://172.16.30.42:10041`. The jp-meta
public entry point is `http://13.115.227.29:4191`. Browser and script GET/POST
must use that host's Nginx, never loopback `18201` or `18161`. On `el_dev`,
`cta-exec-gateway-tunnel.service` forwards `172.16.30.42:10041` to the Exec
host's loopback Nginx on port `10051`; it must not bypass Nginx by forwarding
directly to Viz. The normal unit is installed under `~/.config/systemd/user/`, is active
and enabled, and replaced the old transient `el01-exec-viz-tunnel.service`.
Linger is enabled for `fanghaizhou`, so the user manager can start the tunnel
after reboot without an interactive login. Keep the real SSH destination only
in `~/.config/crypto-cta-manager/gateway-tunnel.env` on `el_dev`, with mode
`0600`; never copy it into this repository, logs, or chat.

Additional Exec accounts receive distinct path prefixes and loopback Viz
ports. `trade02`/`trade03`/`trade04` are deployed as
`/exec_trade02`:`10042`/`18162`, `/exec_trade03`:`10043`/`18163`, and
`/exec_trade04`:`10044`/`18164`. `trade05` is reserved as
`/exec_trade05`:`10045`/`18165` and remains disabled/stopped. After a reserved
account is explicitly activated, enable that source and start its own
Viz/Config listeners; the external port and SSH tunnel remain unchanged. Never
route two account prefixes to the same upstream by accident.
Each source must declare its explicit one-segment `gateway_prefix`; the API
exposes that prefix with sanitized account metadata so the root workspace can
render source-scoped NAV, Exec Viz, and Config links. Never infer a gateway path
from an account label or source ID. The root workspace may list multiple
configured sources, while `/manager/` remains the detailed NAV timeline.

`/manager/config/` is the browser editor for strategy catalog, account bindings,
and publish. The Exec `/exec_trade01/config/` page stays read-only. The browser
talks only to Manager endpoints below `/manager/api/`; it never connects to
Redis or an Exec Config write port. Catalog writes stay in PostgreSQL. Each
account binding stores a non-negative `shares` multiplier. A positive value is
active; zero has the stop-and-clear behavior described above. Runtime Redis
JSON is written when Manager scales each target `qty` by shares, copies `signal`
unchanged, assembles the Exec payload, and `POST`s `/api/strategy`. A
successful `POST /api/catalog/position-strategies` does that automatically for
every account bound to the strategy. Changing binding shares affects later
automatic publishes; the per-binding publish endpoint applies it immediately
when needed. Exchange contract leverage is a separate per-symbol venue setting
and never scales CTA qty. `GET /api/catalog/accounts/{source_id}/contract-leverage?symbol=BTCUSDT`
reads that account's live exchange contract leverage from the venue.
`PUT /api/catalog/accounts/{source_id}/contract-leverage` with
`{"symbol":"BTCUSDT","contract_leverage":5}` sets one symbol. Both read the
account `env.sh` (optional `env_path`, default `<rocksdb_path>/../../env.sh`).
Binance STANDARD uses `/fapi/v2/positionRisk` and `/fapi/v1/leverage`; UNIFIED
uses `/papi/v1/um/positionRisk` and `/papi/v1/um/leverage`. OKX uses
`/api/v5/account/leverage-info` and `/api/v5/account/set-leverage`. PUT records
the last requested value in PostgreSQL table `cta_account_symbol_leverages`.
GET may also return that recorded value as `recorded_contract_leverage`, but
the live exchange `contract_leverage` is the source of truth. Range is 1–125.
Missing `symbol` is HTTP 400. Venue or `env.sh` failures are HTTP 502. Neither
call scales published qty, writes Exec Redis, nor notifies `exec-pre-trade`.
The browser account and bindings pages expose Query and Set. The served
publish client has `get-contract-leverage` and `set-contract-leverage`.
Manager keeps one loopback Redis long
connection (`[redis]` in the host toml, default `redis://127.0.0.1:6379/0`)
with keepalive ping and reconnect. Position publish writes the strategy JSON
and `batch_exec:strategy_names` on that connection, rereads both, and only then
publishes a small iceoryx notify on
`<ipc_namespace>/batch_exec_pubs/reload_notify` so `exec-pre-trade` reloads
immediately. The existing 30s Redis poll remains the fallback if notify is
lost. Notify never carries qty/signal. Parameter-only updates still go through
loopback Exec Config. The per-binding publish endpoint
remains only as a manual republish. There is no write token. Each target is
`{"qty": <f64>, "signal": <int>}` with `signal` in `-2,-1,0,1,2`; omitted or
legacy bare-number targets become `signal=0`. `signal=±1` means that symbol's
current execution is all-taker and must not convert taker to maker when the
bound order strategy has `signal_execution_enabled = true`. Disabling that
order-strategy switch preserves the archived signal value, while Manager writes
`signal=0` to the Exec runtime target so Exec follows its unchanged normal
algorithm liquidity path. `POST
/api/targets` is gone. Parameter-only
updates of an existing strategy still use
`POST /api/order-parameters` and require a positive `expected_updated_at_us`,
Redis optimistic concurrency, and a PostgreSQL audit row in
`cta_exec_order_config_audit`. Scripts must not write Redis through Exec Config.
The replacement push client is `scripts/manager_publish_client.py`, served at
`GET /api/manager_publish_client.py` (`/manager/api/manager_publish_client.py`
through Nginx). It writes the catalog; bound accounts are republished by
Manager. It never talks to Redis. el01 and jp-meta are independent physical
hosts. The client requires `--target el01` or `--target jp-meta` (or an
explicit `--url` / `MANAGER_API_URL`). Build locally, then deploy one host
with `scripts/deploy_host.sh --target el01|jp-meta`. Do not overwrite the
live host toml; the script uploads `cta-manager.toml.template` beside it.

End-to-end HTTP checks from both `el_dev` and the development host returned
`200` for Manager, Manager API, Exec Viz, snapshot, and Config. The development
host has a global HTTP proxy that can intercept private-address curl requests;
use `curl --noproxy '*'` (or an appropriate `NO_PROXY`) for direct checks.
Desktop and mobile browser-render checks were subsequently completed with
Chromium on `el_dev`; remove their screenshots and temporary browser profiles
after verification instead of leaving them in the deployment environment.

The timeline version was deployed on 2026-08-14 UTC. A real all-history query
returned 452 fixed 15-minute points for 12 symbols: its start point was zero,
its final point matched the window summary, and NAV-before-fee minus
NAV-after-fee equaled the estimated fee total. A one-day BTC-only query returned
one symbol series and a matching aggregate summary. Exec Viz and Config still
returned HTTP 200, and the proxied Viz WebSocket returned `101 Switching
Protocols`. Only `crypto-cta-manager-web.service` was restarted; Nginx and all
trading processes remained running. Upload to timestamped `.next` paths, verify
checksums, switch atomically, and remove deployment staging files, temporary
backups, test screenshots, and browser profiles after successful verification.
Resolve and delete exact paths only, then confirm they are absent; do not use
broad globs or recursive cleanup rooted at a runtime directory.

Install the pinned Ubuntu Noble Nginx package without sudo through
`scripts/install_nginx_user.sh`. Its default mirror is Tencent Cloud and its
package checksums are fixed in the script. Host-global Manager, frontend, and
Nginx deployment files live under `deploy/crypto_cta_manager/`.

FR homepage aggregation pulls the independent NAV Manager's
`/api/integrations/fr-account-overview` over authenticated HTTP, enabled only
through `[dashboard.nav_overview]`. Discover all enabled funding-rate accounts;
keep namespaced identities, separate read-only catalogs/view grants and NAV
detail links. Never register an FR account as an Exec source or publish to it.
Keep last good rows on failures, mark stale data and suppress incomplete totals.
Existing databases need explicit `scripts/apply_external_overview_schema.sql`;
normal startup never runs DDL. FR homepage profit uses realized trading PnL plus
actual funding minus fees and interest, excluding open-position floating PnL;
equity remains factual. See `docs/fr_account_overview.md`.
By operator request on 2026-10-27, unpriced FR balances must not hide all
otherwise priced holdings. Display priced position/leverage/net subtotals with
an explicit partial-valuation label and `position_unpriced_assets`; never assume
unknown values are zero or dust based on base quantity alone. Entirely unpriced
sides remain unknown, and partial leverage cannot establish a below-limit alert.
By operator request on 2026-10-27, jp-meta also aggregates `okex_mm_alpha`,
`bybit_mm_alpha` and SG's `bybit_exec_trade01` through independent HTTP summary
providers. NAV retains MM's existing PnL model; SG owns its own Exec calculation.
The optional
CTA `/api/integrations/account-overview` requires its separate host-only Bearer
token and an explicit export source list; never export external providers again.
By operator instruction on 2026-12-28, Crypto Manager has no host viewer lists:
`dashboard.source_viewers` and provider `viewer_usernames` are removed. Account
visibility comes only from roles and database grants
(`cta_user_source_permissions`, `cta_external_overview_viewers`) edited on the
权限管理 page without a restart. Administrators see every account except
`grant_only_sources`, which still need an explicit grant. `/api/symbols` requires
login. Before deploying this binary to a host, delete both keys from its live
TOML (including an empty `[dashboard.source_viewers]` table); they are rejected
as unknown fields. On jp-meta, `fanghaizhou` is the administrator and `prc` is an
ordinary user with configure grants on trade01–04. CN Manager keeps its own
independent `source_viewers` setting. Grant replacement must retain
hidden-source grants.
Gate `gate_fr_arb04` and `gate_fr_arb05` are temporarily excluded from the
jp-meta monitoring overview using `dashboard.nav_overview.excluded_source_ids`;
preserve upstream collection and history. Other accounts still require complete
data for total equity and profit; never turn missing values into zero.

## Central PostgreSQL Layout

el_dev runs the native PostgreSQL 16 cluster `16/cta` with the following
verified storage layout:

```text
Root:        /mnt/Data/postgresql
Data:        /mnt/Data/postgresql/16/cta
Unix socket: /mnt/Data/postgresql/16/run
Logs:        /mnt/Data/postgresql/16/log
```

PostgreSQL 16.15 was installed and verified on 2026-08-13 UTC. The cluster is
online, owned by `postgres`, and enabled through `postgresql.service`. It
listens on `127.0.0.1:5432` and `172.16.30.42:5432`. The application role and
database are both named `crypto_cta_manager`; TCP authentication uses SCRAM.
Remote access is restricted to that role/database pair from
`172.16.30.38/32`. Credentials are stored only on el_dev in
`~/.config/crypto-cta-manager/database.env` with mode `0600`.

el_dev reports Ubuntu 22.04 Jammy, but its Ubuntu base APT entries still target
Focal. PostgreSQL packages come from the Tencent Cloud `jammy-pgdg` mirror with
the official PostgreSQL signing key. Do not run a broad package upgrade or
rewrite the host's base APT sources without explicit operator approval.

## Known CTA Exec PostgreSQL

Connect to the first known CTA Exec with `ssh cta_exec`. Always re-check
`hostname -f` and the runtime directory before operating because this is a live
trading host. The expected runtime is `/home/el01/binance_exec_trade01`; never
read or print its `env.sh`, and do not start, stop, or deploy trading processes
as part of database maintenance.

PostgreSQL is installed entirely under the `el01` account and binds only to
loopback. The following layout was deployed and verified on 2026-08-14 UTC:

```text
Version:      PostgreSQL 16.15
Binary:       /home/el01/.local/opt/postgresql/16
Data:         /home/el01/.local/var/lib/postgresql/16/cta
Unix socket:  /home/el01/.local/run/postgresql
Logs:         /home/el01/.local/var/log/postgresql
TCP:          127.0.0.1:15432
User unit:    postgresql-cta.service
Credentials:  /home/el01/.config/crypto-cta-manager/database.env
```

The application role and database are both `crypto_cta_manager`. The credential
file uses `CRYPTO_CTA_LOCAL_DATABASE_URL`, is mode `0600`, and must never be
copied into this repository, logs, or chat. Manage the server with
`systemctl --user`; lingering is enabled for `el01`, so the unit starts without
an interactive login. The source build is intentionally loopback-only and omits
TLS, readline, and compressed client tooling. The source build and installer
are respectively `scripts/build_postgresql_user_bundle.sh` and
`scripts/install_postgresql_cta_exec.sh`.

## Central ClickHouse Layout

el_dev already has a user-managed ClickHouse instance with this verified
layout:

```text
Root:           /mnt/Data/fanghz/clickhouse
Binary:         /mnt/Data/fanghz/clickhouse/clickhouse
Config:         /mnt/Data/fanghz/clickhouse/config
Data:           /mnt/Data/fanghz/clickhouse/data
Logs:           /mnt/Data/fanghz/clickhouse/log
Runtime files:  /mnt/Data/fanghz/clickhouse/run
Temporary data: /mnt/Data/fanghz/clickhouse/tmp
User files:     /mnt/Data/fanghz/clickhouse/user_files
Format schemas: /mnt/Data/fanghz/clickhouse/format_schemas
```

The configured endpoints are loopback-only on el_dev: HTTP
`127.0.0.1:18123` and native TCP `127.0.0.1:19000`. The data directory was
confirmed through `system.disks` as `/mnt/Data/fanghz/clickhouse/data/` on
2026-08-13 UTC. Run ClickHouse commands through `ssh el_dev` or an explicit SSH
tunnel; do not expose these ports or assume the conventional 8123/9000 ports.

## Data Safety

Treat both databases as persistent trading infrastructure. Default to
read-only inspection, keep PostgreSQL schema maintenance explicit and reviewable, and keep
ClickHouse DDL explicit and reviewable. Never drop, truncate, replace, or bulk
rewrite remote data unless the user explicitly authorizes the exact host,
database, tables, and operation. Before any mutating remote command, state the
target and expected impact and take a recoverable backup when applicable.
