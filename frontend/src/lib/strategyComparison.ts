import type { FeeMode, TheoreticalStrategyNav } from '../types'

export function strategyWindowLabel(row: TheoreticalStrategyNav) {
  if (!row.points.length) return '仅实际净值'
  if (row.twap_minutes.length) return row.twap_minutes.join(' / ') + ' 分钟'
  const configured = row.opening_twap_minutes?.join(' / ')
  return (configured ? configured + ' 分钟' : '时长未知') + ' · 区间内未调仓'
}

export function strategyComparison(row: TheoreticalStrategyNav, feeMode: FeeMode) {
  const key = feeMode === 'after' ? 'nav_change_after_fee_quote' : 'nav_change_before_fee_quote'
  const end = row.points.at(-1)
  const actualEnd = row.actual_points?.at(-1)
  const reason = row.actual_unavailable_reason || (!actualEnd
    ? '缺少实际策略净值'
    : end && (row.points[0]?.ts_us !== row.actual_points?.[0]?.ts_us || end.ts_us !== actualEnd.ts_us)
      ? '实际和理论区间不一致' : null)
  const actual = reason ? null : actualEnd?.[key] ?? null
  const theory = end?.[key] ?? null
  return {
    theory, actual, reason,
    gap: theory == null || actual == null ? null : theory - actual,
    theoryFee: end?.estimated_trading_fee_quote ?? null,
    actualFee: reason ? null : actualEnd?.estimated_trading_fee_quote ?? null,
  }
}

export function comparisonEntries(rows: TheoreticalStrategyNav[], fee: FeeMode) {
  return rows.map((row, colorIndex) => ({
    row,
    colorIndex,
    key: JSON.stringify([row.source_id, row.binding_name]),
    ...strategyComparison(row, fee),
  }))
}

// Prefer a comparable pair. Preserve explicit deselection across minute updates.
export function selectedBindings(entries: ReturnType<typeof comparisonEntries>, selected: Set<string> | null) {
  if (selected && (!selected.size || entries.some(entry => selected.has(entry.key)))) return selected
  const first = entries.find(item => item.gap != null) ?? entries.find(item => item.actual != null) ?? entries[0]
  return new Set(first ? [first.key] : [])
}
