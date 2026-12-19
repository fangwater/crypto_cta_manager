# Five-minute execution cache for Crypto NAV

Manager can materialize actual fills and simulated strategy TWAP executions on
demand. Select live source IDs in the host configuration at a Manager release.
An empty list disables the additional cache.

```toml
[dashboard]
agg_trade_sources = ["binance_exec_trade07"]
```

This example selects one account. The strategy TWAP switch, execution templates,
signal archive, order flow and market data remain unchanged. The cache uses the
existing Manager process and database. It requires no migration or sampler.

## Accounting

The grid is aligned to :00, :05, :10 and so on, including the most recent
hour. Use separate buy and sell totals per source, symbol, venue and owner.
A shared Paced execution counts once at account level. Its frozen leg quantities
supply each strategy. Each side has a count, base quantity, quote turnover,
signed fee and VWAP equal to turnover divided by quantity. A side without
volume has no price. Each factual side also records all five fields separately
for Maker, Taker, Unknown and internal crosses. Every positive frozen strategy
leg counts once in its own row. The account counts the physical fill once.
The normal legacy role fallback still applies. An explicitly unknown role
keeps the estimated taker fee and its own count. Internal crosses remain
fee-free. The residual retains its account-minus-named calculation. Simulated
TWAP slices have no exchange liquidity classification.

Buying one unit at 100 and another at 120 gives a VWAP of 110. Selling one at
130 realizes 30 under FIFO and leaves a lot at 120. Using 110 for both entries
would report 20 realized. Each dense five-minute group therefore includes the
exact closing FIFO state derived from the original ordered fills. The timeline
can skip repeated attribution and FIFO work. It still applies the original
closed-minute marks at the requested samples.

## Historical replay

* Factual timeline intervals must be multiples of five minutes. Exact grid
  fills precede the tick. Partial head and tail, groups below 24 fills,
  ownership changes inside a group, unsupported venues and oversized books
  can use ordinary FIFO. A comparison ending inside a group splits that group
  after fills at the comparison timestamp. A batch holds at most 4,096 fills.
  The recent path verifies economic inputs, fees and affected opening books.
* For history before the seven-day in-memory tail, the first request also
  builds a compressed stream of five-minute closing states and the ordered
  fills needed at exceptions and edges. A matching timeline reuses the stream
  and attaches the frozen recent fills. The key covers source identity, history
  generation, revision, fees, position and allocation inputs, opening day,
  time bounds and comparison cuts. A full rebuild fingerprints uniform records
  and scanned legacy reports including the verified restart prefix. A hit still
  checks the Exec identity and current uniform revision through a read-only
  secondary. A revision change requires a refreshed generation.
* Theory computes each binding's configured schedule using the original
  per-minute prices, zero-volume handling and weights. A slice completed at
  10:05 contributes to 10:00–10:05. A complete aligned 60-minute execution
  spans twelve groups. Nonaligned windows can have partial groups at both ends.
  Hourly records pack five-minute buy and sell totals, exact NAV contribution
  samples and the closing book. The sampling axis and provisional prefix
  remain unchanged. A change to the schedule, price, quantity, fee or opening
  inventory invalidates reuse. The existing cross-account in-memory cache
  continues to check exact scaling and opening inventories.
* Eligible theoretical blocks cover up to 30 days when all participating
  sources are enabled, with strategy TWAP lengths of 1–60 minutes, up to
  512 inventories and 65,536 deltas. The original one-day in-memory path
  remains available to other sources. Ineligible requests retain normal
  replay. Blocks with fewer than 24 signals and blocks whose schedules all
  last at most five minutes use the in-memory path to avoid disk overhead.
* Funding, ownership audits, strategy exports and raw order queries keep
  their original inputs. Exec remains the durable source for all fills.

## Target index memory

The in-memory index stores deltas in pages of 4,096 rows. Stable history and
the two-minute tail each have their own pages. Growing the index allocates one
page at a time. Prefix retirement drops empty pages. Market offsets use the
low 32 bits of the absolute sequence and recover the relative index before
sorting. The live span is checked on append. Lifetime offsets retain their
original width. Cumulative quantities, prices, fees and timestamps retain
their original precision. The Manager still builds the target index by
streaming the archive at startup.

## Limits and verification

Versioned MessagePack values use the Manager RocksDB default column family.
8,192 slots of up to 32 KiB hold recent factual groups and hourly theoretical
blocks. Another 64 slots of up to 8 MiB hold DEFLATE-compressed cold streams,
each with a 32 MiB decoded size limit. The combined logical cap is 768 MiB
plus keys. WAL, SST and compaction overhead are additional. A collision evicts
a whole value. Checksums bind every payload to its complete input digest.
Missing or damaged entries fall back to ordinary replay. Writes are low
priority, skip write stalls and require 10 GiB free space plus the maximum
entry size. Removing a source from the list stops future use. Slots are
overwritten on reuse. The previous minute aggregate format is never read.

Run the synthetic FIFO, exactness and performance checks with

```sh
cargo test --release --locked --lib agg_trade -- --include-ignored --test-threads=1 --nocapture
```
