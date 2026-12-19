# Minute execution cache for Crypto NAV

Manager can materialize actual fills and simulated strategy TWAP slices on
demand. Add existing live source IDs to the host configuration at a Manager
release. An empty list disables reads and writes for this cache.

```toml
[dashboard]
agg_trade_sources = ["binance_exec_trade07"]
```

This example selects one account. It leaves the strategy TWAP switch, execution
templates, signal archive, order flow and market data unchanged. Only the
Manager process needs the configuration. No database migration or separate
sampler is required.

## Accounting

Bucket physical fills by FIFO time. For each source, symbol and venue, keep
the account and each strategy separately. A shared Paced execution counts once
at account level. Its frozen leg quantities supply each strategy. Buy and sell
each have a count, base quantity, quote turnover, signed fee and VWAP equal to
turnover divided by quantity. A side without volume has no price. Internal
crosses remain fee-free. The derived unallocated residual retains its existing
account-minus-named calculation.

For example, buying one unit at 100 and one at 120 gives a VWAP of 110.
Selling one at 130 realizes 30 under FIFO and leaves a lot at 120. Using 110
for both entries would report 20 realized. Each cached minute therefore carries
the exact closing FIFO state calculated from the ordered executions. Manager
requires matching inputs and opening state before restoring it. This lets the
timeline skip repeated attribution and FIFO work while preserving the original
realized/floating split. Closed-minute marks are applied independently.

## Coverage and invalidation

* Factual queries still obtain the same frozen fill history. The cache covers
  complete minutes on a minute-aligned sampling axis. Exact minute-boundary
  executions, partial minutes, groups below 24 fills, oversized groups,
  intraminute
  allocation boundaries and unsupported venues can use ordinary replay.
  Large groups are processed in bounded chunks. The fingerprint covers ordered
  factual inputs, attribution, fee rates and each affected opening ledger.
* Theoretical blocks follow the existing short strategy TWAP replay path
  (up to one day, durations up to 60 minutes, at most 512 inventories and
  65,536 deltas). Store the per-minute buy and sell aggregates with the exact
  FIFO contribution points and ending book, grouped by binding and market in
  hourly records. Blocks with fewer than 24 contributing deltas keep the
  existing in-memory cache. Reprice marks on the requested axis. A changed opening book,
  execution duration, signal, quantity, price schedule or fee invalidates reuse.
  Old models and larger queries retain their existing replay paths.
* History correction checks, raw order exports and funding keep their original
  precision and inputs. Manager still reads Exec only. No exchange subscriptions
  or target publications are involved.

## Resource limits

Disposable, versioned MessagePack values occupy 8,192 shared slots in the
Manager RocksDB default column family with a 32 KiB maximum per value
(256 MiB logical maximum plus keys). WAL, compaction and SST overhead are
additional. A slot collision evicts a value. The full input digest and payload
are checked together. A miss, read error or damaged entry falls back to replay.
Writes are low priority, skip write stalls and require 10 GiB free space plus
one maximum entry. Removing a source from the list stops future use. Existing
values are overwritten through normal slot reuse.

For a local comparison run the following against synthetic shared fills.

```sh
cargo test --release --locked --lib agg_trade -- --include-ignored --test-threads=1 --nocapture
```
