import type { NativeSettlementIncome, SettlementSeriesKey } from '../types'

export function settlementSeries(key: SettlementSeriesKey, days: NativeSettlementIncome['days'], start: number, end: number) {
  if (!days.length || start <= 0 || end < start) return []
  let cents = 0
  const data = [[start, 0]]
  for (const day of days) {
    const at = day.posting_us / 1000
    if (at > end) break
    cents += Math.round(day[key] * 100)
    if (at <= start) data[0][1] = cents / 100
    else data.push([at, cents / 100])
  }
  if (end > data[data.length - 1][0]) data.push([end, cents / 100])
  return data
}
