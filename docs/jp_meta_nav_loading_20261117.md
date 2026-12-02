# jp-meta NAV startup loading — 2026-11-17

Manager PID `960306` started at 09:12:07 UTC (17:12:07 Shanghai). Its first
background NAV generation rebuilt source history sequentially. Until that
generation completes, `/manager/api/dashboard` and factual timeline endpoints
return HTTP 503 with `loading: true`; health remains available independently.
This differs from a failed refresh, which sets `last_refresh_error`.

## Startup cost

The previous reusable-secondary deployment improved ordinary refreshes from
approximately 40–44 seconds to 3–5 seconds. It did not implement validated
cross-process checkpoint/evidence recovery. A restart still reconstructs the
disposable RapidX evidence indexes and replays factual FIFO. This startup cost
remains unresolved by the frontend change below.

This startup completed trade01 at 09:17:14, trade02 at 09:17:56, trade03 at
09:19:48, trade04 at 09:21:37 and RX01 at 09:25:53 UTC. OKX and spread01
completed immediately afterwards. RX03 began at 09:25:54. The independent
theoretical index processed 10,101,707 target records in 735.801 seconds,
finishing at 09:24:26; that elapsed time overlaps factual reconstruction and
must not be added to it. Manager retained its CPU 24 affinity throughout.

RX03 completed at 09:44:37.728 UTC after 1,123.690 seconds (18 minutes
43.690 seconds), with 31,424 fills and 3,720,061 zero-fill lifecycle rows.
The new sbh11 source completed its empty history immediately afterwards.
The first complete dashboard generation finished at **09:44:38.037 UTC**
(17:44:38 Shanghai), after **1,947.071 seconds**, covering nine sources and
5,114,388 fills. Both diagnostic users subsequently observed health `ok`,
HTTP 200 dashboards, no refresh error and empty persistence queues.
The immediate catch-up generation took 25.812 seconds; the next ordinary
generation completed in 4.136 seconds at 09:45:15 UTC.

A six-second, 49 Hz userspace CPU sample during RX03 reconstruction collected
220 samples, with no lost samples. `LZ4_decompress_safe` accounted for 67.27%
and `XXH3_hashLong_64b_default` for 13.64%. These are samples of that phase,
not a decomposition of the entire startup. The sample establishes decompression
and block hashing as current hotspots; it does not identify every calling
operation. The disposable evidence index then exceeded 1 GiB, with its existing
8 MiB block cache, no Bloom filter and many hash-key lookups and prefix seeks.
Repeated block reads are an investigation target. No cache budget, compression,
checksum, account-mode policy or financial validation was changed.

## Frontend correction

The browser previously treated the explicit loading response as a general
failure and showed `数据请求失败：净值历史正在加载，请稍后重试`. JSON and
Protobuf requests now retain a separate history-loading flag without confusing
it with minute-price coverage. NAV and account-entry pages show a loading
notice and preserve health results even when the dashboard is not ready.
Dashboard polling continues every 15 seconds; an interrupted timeline retries
every 10 seconds. No empty successful NAV report is synthesized.

Frontend-only release: `20261117T094130Z-nav-loading`.
The previous original release remains `20261114T105203Z`; rollback metadata
is retained alongside the new release. All four built files were verified by
SHA-256 both after upload and through the existing port 4191 gateway.
No Manager, Exec, Viz, Config, monitor, Redis, Nginx or PostgreSQL restart was
performed. The initial frontend switch preserved 136 protected processes,
61 configuration hashes, 11 snapshot/catalog table hashes, funding settings,
Manager binary identity and CPU affinity.
After the final frontend switch and successful NAV recovery, 135 original
protected processes, all 61 configuration hashes and all 11 table hashes
still matched. The independent NAV Manager changed from PID `960418` to
`964070` during observation, with its command hash and CPU 35 affinity
unchanged; this task issued no action to that service. CTA Manager remained
PID `960306`, with its binary, affinity and funding settings unchanged.

`npm run build` and 16 focused error/transport/range tests passed. Lint returned
only the existing unused declarations in `Field.tsx` and `AuthGate.tsx`.

## Publication and evidence

Natural target requests continued returning HTTP 200 during reconstruction.
At 09:35:23 UTC, bound `rbf_big`, `rbf_small`, `rbf_mid`, `rbf_mid_1min` and
`CTA_TOP_V1/V2` publications completed in approximately 1–5 ms. Both temporary
diagnostic users' health responses at 09:42 UTC showed zero archive and SQL
mirror backlog and no persistence error. HTTP publication acknowledges Exec
publication, not final exchange execution or synchronous archive durability.

Diagnostic sessions were removed immediately after each probe. The private
profiling capture was deleted after retaining its symbol-only summary.
Evidence is under
`/home/fanghaizhou/artifacts/jp_meta_nav_loading_20261117` on the development
host. No source order database or immutable position snapshot was modified.

Two fixed predeployment trade01/trade03 `1000PEPEUSDT` account queries returned
HTTP 200 in 94 ms each and exactly matched their saved financial reports.
Their hashes remained `8d6a6f0de1cbde1bbbca5daa2b00ca751662e389f9cbd9d4049985d8ef57751a`
and `cfd2e893fa213d41107c0739cceb79d7dac63becd9b6db7cd2970d22786c5ea1`.
An lgq-scoped RX03 strategy BTCUSDT historical query also returned HTTP 200
in 28 ms, with 24 fills and 26 plotted points. No cross-source access was
needed for these checks.

## November 18 local prototype

RapidX standard-fill normalization now lives in the Exec persistence owner.
Its explicit historical repair tool prepares and verifies a complete plan,
retains an original native checkpoint and logical fill identities, and replaces
the active uniform quantities without counting lifecycle and recovered fills
twice. New fills use execution prices/quantities/roles and durable pending-order
receipts. Historical repair and new-order normalization share validation while
preserving already priced historical values.

The prototype selected `uniform_orders` using a source-bound completion receipt.
It also tuned the fallback evidence index and gave recent complete NAV queries
an independent compute worker.

Local verification passed the complete Manager test run, 112 Exec persistence
tests, seven trade-engine RapidX tests and 70 frontend tests. A further lifecycle
failure regression checks atomic admission of the original record, pending
receipt and uniform metadata. Both projects' affected binaries were checked
and built in release mode. One Kline timing test failed in the first highly
parallel run, then passed in isolation and in the full four-thread run.

The November 18 verification was local. The startup measurements above are from
the November 17 deployment.

## Current Manager implementation

Manager reads canonical `uniform_orders` directly for all sources. In-place
updates carry `uniform_orders_revision`, which invalidates the affected source's
FIFO state. The current read and rebuild rules are described in
[成交 FIFO、日界检查点与近期缓存](nav_daily_fifo_design.md).
