export interface Account {
  source_id: string
  account: string
  exported_at_ms: number
  start_ms: number | null
  data_start_ms: number | null
  /** 0 表示暂停 */
  sync_hours: number
  sync: { started_ms: number; finished_ms: number | null; ok: boolean } | null
  next_sync_ms: number | null
  /** 此前的成交来自币安导出，没有策略归属 */
  history_end_ms: number | null
  last_fill_ms: number | null
  end_ms: number | null
  fills: number
  /** 同步成交按各时段费率计费 */
  fee_schedule: boolean
}

export interface Totals {
  fill_count: number
  volume_quote: number
  maker_fill_count: number
  maker_volume_quote: number
  taker_fill_count: number
  taker_volume_quote: number
  unknown_liquidity_fill_count: number
  unknown_liquidity_volume_quote: number
  realized_pnl_before_fee_quote: number
  estimated_trading_fee_quote: number
  floating_pnl_quote: number
  nav_change_before_fee_quote: number
  nav_change_after_fee_quote: number
}

/** [时间, 费前, 费后, 已实现, 浮动, 手续费, 累计估算资金费]；净值各列不含资金费 */
export type Point = [number, number, number, number, number, number, number]

/** funding 为估算资金费，正数为收入，不在 summary 内 */
export interface Series { name: string; summary: Totals; funding: number; points: Point[] }

export interface Timeline {
  start_ms: number
  end_ms: number
  summary: Totals
  funding: number
  /** 部分结算费率还不知道的合约 */
  funding_missing: string[]
  points: Point[]
  strategies: Series[]
  symbols: Series[]
}

export type LabelKind = 'strategy' | 'fee' | 'other'
export interface NavLabel { id: number; source_id: string; ts_ms: number; kind: LabelKind; text: string; created_by: string }
export const labelKinds: Record<LabelKind, { name: string; color: string }> = {
  strategy: { name: '策略切换', color: '#2563a7' },
  fee: { name: '手续费切换', color: '#b45309' },
  other: { name: '其他', color: '#64748b' },
}

let signedOut = () => {}
export const setSignedOutHandler = (handler: () => void) => { signedOut = handler }

async function check(response: Response, path: string) {
  if (response.ok) return response
  // Login itself reports a wrong password; anywhere else 401 ends the session.
  if (response.status === 401 && path !== '/api/login') signedOut()
  throw new Error(await response.text() || `HTTP ${response.status}`)
}

export async function get<T>(path: string, signal?: AbortSignal): Promise<T> {
  return (await check(await fetch(path, { signal }), path)).json() as Promise<T>
}

export async function send(method: 'POST' | 'PUT' | 'DELETE', path: string, body?: unknown) {
  await check(await fetch(path, body === undefined ? { method }
    : { method, headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body) }), path)
}

export const percent = (part: number, whole: number) => whole > 0 ? `${(part / whole * 100).toFixed(1)}%` : '--'

const clock = new Intl.DateTimeFormat('zh-CN', {
  timeZone: 'Asia/Shanghai', year: 'numeric', month: '2-digit', day: '2-digit', hour: '2-digit', minute: '2-digit', hourCycle: 'h23',
})
/** Every time on the page is Asia/Shanghai, whatever the browser's zone. */
export const time = (ms: number | null) => ms == null || !Number.isFinite(ms) ? '--' : clock.format(ms).replaceAll('/', '-')
const SHANGHAI_MS = 8 * 3_600_000
export const toInput = (ms: number) => new Date(ms + SHANGHAI_MS).toISOString().slice(0, 16)
export const fromInput = (text: string) => {
  const ms = Date.parse(`${text}:00Z`) - SHANGHAI_MS
  return Number.isFinite(ms) ? ms : null
}
