import type { OrderParameters } from '../types'

export const pacedTwapSuggestions = [3, 5, 12, 30, 60] as const
export const maxTwapMinutes = 2_147_483_647

export function validTwapMinutes(minutes: number): boolean {
  return Number.isInteger(minutes) && minutes > 0 && minutes <= maxTwapMinutes
}

export function formatPacedTwapMinutes(minutes: number): string {
  return minutes >= 60 && minutes % 60 === 0
    ? `${minutes / 60} 小时（${minutes} 分钟）`
    : `${minutes} 分钟`
}

export function maxEstimatedExecutionMs(parameters: OrderParameters): number {
  if (parameters.algorithm === 'paced_twap') return parameters.twap_minutes * 60_000
  if (parameters.algorithm === 'ctaker') return 0
  const maxBatch = Math.max(1, Math.trunc(parameters.max_batch || 0))
  const batchIntervalMs = Math.max(0, parameters.batch_interval_ms || 0)
  const makerAttempts = Math.max(1, Math.trunc(parameters.max_maker_requotes || 0) + 1)
  const makerTimeoutMs = Math.max(0, parameters.maker_timeout_ms || 0)

  return (maxBatch - 1) * batchIntervalMs + makerAttempts * makerTimeoutMs
}

export function formatDuration(milliseconds: number): string {
  const totalSeconds = Math.max(0, milliseconds) / 1_000
  if (totalSeconds < 60) return `${Number(totalSeconds.toFixed(1))} 秒`

  const minutes = Math.floor(totalSeconds / 60)
  const seconds = Math.round(totalSeconds % 60)
  return seconds === 0 ? `${minutes} 分钟` : `${minutes} 分 ${seconds} 秒`
}
