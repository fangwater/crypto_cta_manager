import type { DashboardAccount, DashboardSnapshot, FeeMode, NavSeriesKey, TheoreticalStrategyNav } from '../types'

interface Timed {
  ts_us: number
}

/**
 * Comparison endpoint for actual NAV against theoretical references.
 *
 * The actual series ends at "now", while a theoretical reference ends at its
 * last complete execution window. Comparing the two ends mixes minutes of
 * price movement on the open exposure into the gap. Use the latest timestamp
 * present in the actual series and every reference; when none is shared, use
 * the earliest reference end. Null means there is no reference to compare.
 */
export function navComparisonEndUs(
  actual: readonly Timed[],
  references: readonly { points: readonly Timed[] }[],
): number | null {
  const populated = references.filter((reference) => reference.points.length > 0)
  if (!populated.length) return null
  const referenceEnd = Math.min(...populated.map((reference) => reference.points[reference.points.length - 1].ts_us))
  const shared = populated.map((reference) => new Set(reference.points.map((point) => point.ts_us)))
  for (let index = actual.length - 1; index >= 0; index -= 1) {
    const ts = actual[index].ts_us
    if (ts > referenceEnd) continue
    if (shared.every((timestamps) => timestamps.has(ts))) return ts
  }
  return referenceEnd
}

/** Points at or before the comparison endpoint; unchanged without one. */
export function clipToComparison<T extends Timed>(points: readonly T[], endUs: number | null): T[] {
  return endUs == null ? [...points] : points.filter((point) => point.ts_us <= endUs)
}

export function strategyTwapWindows(rows: readonly Pick<TheoreticalStrategyNav, 'twap_minutes'>[]) {
  const minutes = [...new Set(rows.flatMap(row => row.twap_minutes))].sort((a, b) => a - b)
  return minutes.length ? minutes.join(' / ') + ' 分钟' : ''
}

export function strategyTheoryKey(fee: FeeMode): NavSeriesKey {
  return fee === 'after' ? 'theoretical_nav_after_fee_quote' : 'theoretical_nav_before_fee_quote'
}

// A cached 1D response can predate the requested clock. Reuse its actual
// endpoints when refreshing a pending theoretical overlay independently.
export function overlayWindow(recentDay: boolean, report?: { start_ts_us: number, end_ts_us: number }) {
  return recentDay && report
    ? { recentDay: false, startMs: report.start_ts_us / 1000, endMs: report.end_ts_us / 1000 }
    : {}
}

// A closed minute is the smallest event that can advance a running TWAP.
// Pending market/history reads can complete between minute boundaries.
export function overlayRetryMs(references: readonly { loading: boolean, provisional_window_count?: number }[]) {
  if (references.some(row => row.loading)) return 10_000
  return references.some(row => (row.provisional_window_count ?? 0) > 0) ? 60_000 : null
}

// Invalidate only the affected 1D projections. Never re-use a response
// calculated with the previous model while the cache worker catches up.
export function withTheoryMode(snapshot: DashboardSnapshot | null, id: string, enabled: boolean) {
  if (!snapshot?.accounts) return snapshot
  const update = (account: DashboardAccount) =>
    account.source_id === id ? { ...account, strategy_twap_enabled: enabled, recent_day: undefined } : account
  return { ...snapshot, accounts: snapshot.accounts.map(account =>
    account.execution_sources?.some(leg => leg.source_id === id)
      ? { ...account, recent_day: undefined, execution_sources: account.execution_sources.map(update) }
      : update(account),
  ) }
}

// During cold indexing a new full replay can sit behind millions of signals.
// A recentDay lookup prioritizes this account without starting another replay.
export function initialTargetProgress(status?: { ready: boolean; loading: boolean; processed_messages: number }) {
  if (!status?.loading || status.ready) return null
  return Number.isSafeInteger(status.processed_messages) && status.processed_messages >= 0
    ? `正在读取目标历史，已处理 ${status.processed_messages.toLocaleString('zh-CN')} 条，完成后自动加载`
    : '正在读取目标历史，完成后自动加载'
}

export function retryNavGateway(status: number, retries: number) {
  return (status === 502 || status === 504) && retries < 3
}

// An early warmup can finish long after the snapshot it started from.
// Never move an open aggregate query back to an older cached cutoff.
export function usableDayEnd(end: number | null | undefined, aggregate: boolean, now: number, requested?: number | null) {
  if (!aggregate || end == null) return end
  return end >= Math.max(now - 5 * 60_000, requested ?? 0) ? end : undefined
}

export function splitDayQuery(aggregate: boolean, day: boolean, allSymbols: boolean, fromCache: boolean) {
  return aggregate && day && allSymbols && !fromCache
}

// A previous pair is for display only. Never splice an older theoretical
// series onto a newer factual report, even if their sampling grids match.
export function pairedDayThrough(references: readonly {
  execution_model?: string | null
  loading: boolean
  latest_point_ts_us?: number | null
  points: readonly Timed[]
}[], endUs: number) {
  const [row] = references
  if (references.length !== 1 || row.execution_model !== 'strategy_twap' || row.loading || !row.points.length) return null
  const through = row.latest_point_ts_us
  return through != null && through > 0 && through <= endUs ? through : null
}

// Keep an automatic day request stable across tabs and account switches
// between minute closes. Explicit custom ranges never use this helper.
export function dayQueryEndMs(nowMs: number, aggregate: boolean) {
  return aggregate ? Math.floor(nowMs / 60_000) * 60_000 : nowMs
}
