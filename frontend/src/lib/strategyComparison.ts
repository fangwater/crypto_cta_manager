import type { FeeMode, TheoreticalStrategyNav } from '../types'

export function strategyComparison(row: TheoreticalStrategyNav, feeMode: FeeMode) {
  const key = feeMode === 'after' ? 'nav_change_after_fee_quote' : 'nav_change_before_fee_quote'
  const end = row.points.at(-1)
  const actualEnd = row.actual_points?.at(-1)
  const reason = row.actual_unavailable_reason || (!actualEnd || !end
    ? '缺少实际策略净值'
    : row.points[0]?.ts_us !== row.actual_points?.[0]?.ts_us || end.ts_us !== actualEnd.ts_us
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
