# Account-only repair attribution in Crypto Manager

An operator may supply one read-only attribution manifest for a native Binance
USD-M account repair. Activation is scoped to the process and requires both
`CTA_NAV_ATTRIBUTION_FILE` and `CTA_NAV_ATTRIBUTION_SHA256`. Pin the digest of
the exact file bytes outside the file. Keep the manifest with the incident
evidence. Omit both variables for the original accounting view. Restart the
Manager web process to change the selected manifest. Use the same environment
for NAV diagnostics and any subsequent ownership reconciliation.

## Evidence

The JSON object contains the configured `source_id`, RocksDB `db_identity`,
the reserved label `人工误操作_YYYYMMDD`, `batch`, `paced_new`, and `closes`.
Each of the last three fields holds a record reference, with `closes` holding
an array of references. Each reference has exactly two string fields,
`key` and `sha256`, identifying a RocksDB key and the digest of its raw value.
The batch key selects a committed `native_fill_repairs` record. The NEW and
close references select `uniform_orders`.

The entire batch must consist of reviewed UUID fills and one full shared
completion. Check signed exchange facts, the frozen order and its execution
report against the original maintenance evidence before selecting a batch.
The manifest supplies no replacement owner names or percentages. For the
shared completion the original NEW supplies every authorized lot and generation.
A partial shared fill needs separate evidence and is rejected.

Select system-close keys individually. Establish the pre-incident inventory,
the absence of competing external flows, and the cause of the counter-trades
from the audit and execution logs. Opposite direction alone cannot establish
causation. The reader also checks that every selected close reduces the running
incident inventory for that market in exchange time. Newly arriving rows keep
their recorded ownership until reviewed. Never add a live wildcard for a
symbol, strategy or time range.

## Verification and rollback

Run `cta_web --config config/cta-manager.toml --check-allocations` with both
variables set before activating the service. Startup uses a temporary secondary,
checks the source identity, batch binding, hashes, key uniqueness and frozen
plan. An in-place history change requires revalidation. Rehearse on the same
history with the overlay off, on and off again. Compare account points, FIFO
quantities, fees, turnover, settlement income, individual strategy differences
and the restored report. Use complete minute marks for priced comparisons.

The projection affects only derived NAV owners and acquisition-cost matching.
Order history and the Exec database retain the original owner keys. Account
fees, order counts and positions still use each original physical fill once.
Internal crosses retain their original accounting treatment. Strategy funding
follows pre-settlement quantities. Factual account funding remains at account
level. The incident appears as a separate series outside CTA totals. The
manifest digest is included in the source-specific daily and restart inputs.

Verify a long window after the reviewed fills leave the recent in-memory
window. Compare a full replay with a query restored from a daily checkpoint
and older Exec records. Run it with five-minute aggregation disabled, then
enabled twice to exercise both cache creation and reuse. Use the same end
time and minute marks for a short window. Check that each owner's closing
quantity and exposure agree between windows, and that the owners' PnL sums
to the account at every sample within floating-point tolerance. Window PnL
itself can differ between the short and long windows.

Historical reads use the same verified projection as recent fills before
aggregation. For a source with an active manifest, the historical cache key
also distinguishes spans built with projected owners from older spans that
stored raw owners. No clearing of Manager data or edits to the manifest are
needed when upgrading.

A remaining difference against an Exec allocation is a separate reconciliation
item. Never offset it by inventing fills, inferring missing owners, or applying
a percentage split. Follow the ordinary complete signed-account and immutable
allocation procedure for any ownership transfer. Before removing an overlay,
check whether a later immutable transfer now depends on its quantities.
