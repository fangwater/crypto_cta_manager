import type { DashboardAccount } from './types'

export const UI_FONT_SANS =
  '"PingFang SC", "Hiragino Sans GB", "Noto Sans CJK SC", "Noto Sans SC", "Source Han Sans SC", "Microsoft YaHei UI", "Microsoft YaHei", "WenQuanYi Micro Hei", ui-sans-serif, system-ui, sans-serif'

const moneyFormatter = new Intl.NumberFormat('zh-CN', {
  minimumFractionDigits: 2,
  maximumFractionDigits: 2,
})

const fundingFormatter = new Intl.NumberFormat('zh-CN', {
  minimumFractionDigits: 2,
  maximumFractionDigits: 8,
})

const compactMoneyFormatter = new Intl.NumberFormat('zh-CN', {
  notation: 'compact',
  minimumFractionDigits: 0,
  maximumFractionDigits: 2,
})

const quantityFormatter = new Intl.NumberFormat('zh-CN', {
  minimumFractionDigits: 0,
  maximumFractionDigits: 8,
})

const integerFormatter = new Intl.NumberFormat('zh-CN', {
  maximumFractionDigits: 0,
})

const timeFormatter = new Intl.DateTimeFormat('zh-CN', {
  month: '2-digit',
  day: '2-digit',
  hour: '2-digit',
  minute: '2-digit',
  second: '2-digit',
  hour12: false,
})

export function money(value: number | null | undefined) {
  return value != null && Number.isFinite(value) ? moneyFormatter.format(value) : '--'
}

export function moneyWithUnit(value: number | null | undefined, unit: string) {
  return value != null && Number.isFinite(value) ? `${money(value)} ${unit}` : '--'
}

export function fundingMoney(value: number) {
  return fundingFormatter.format(value)
}

export function compactMoney(value: number) {
  return compactMoneyFormatter.format(value)
}

export function quantity(value: number) {
  return quantityFormatter.format(value)
}

export function integer(value: number | null | undefined) {
  return value != null && Number.isFinite(value) ? integerFormatter.format(value) : '--'
}

export function timestampUs(value: number | null | undefined) {
  return value == null || !Number.isFinite(value) ? '--' : timeFormatter.format(value / 1_000)
}

export function feeBps(rate: number | null) {
  if (rate == null) return '--'
  return `${(rate * 10_000).toFixed(2)} bps`
}

export function isOkxVenue(venue: string) {
  const normalized = venue.toLowerCase()
  return normalized.includes('okx') || normalized.includes('okex')
}

export function isUnifiedVenue(venue: string) {
  return isOkxVenue(venue) || venue === 'bybit-futures' || venue === 'bitget-futures'
}

export function isNativeFuturesVenue(venue?: string) {
  // `paper`: a domestic paper account simulated by the CN Manager.
  return venue === 'ctp' || venue === 'yida' || venue === 'paper'
}

export function quoteUnit(native: boolean) {
  return native ? 'CNY' : '报价币'
}

export function liveAccountEquity(account: Pick<DashboardAccount, 'venue' | 'live_equity_quote' | 'live_equity_usdt'>) {
  return isNativeFuturesVenue(account.venue) ? account.live_equity_quote : account.live_equity_usdt
}

export function executionMarketLabel(venue: string) {
  if (isNativeFuturesVenue(venue)) return '国内期货 · CNY'
  if (venue === 'spread') return '多市场账户'
  return venue === 'binance-coin-futures' ? '币本位' : 'U 本位'
}

export function executionSymbolPlaceholder(venue: string) {
  if (isNativeFuturesVenue(venue)) return 'SHFE:rb2701 / CZCE:SA701'
  if (venue === 'bybit-futures' || venue === 'bitget-futures') return 'BTCUSDT / ETHUSDT'
  return venue === 'binance-coin-futures' ? 'BTCUSD / ETHUSD' : 'BTCUSDT / BTCUSDC'
}

export function symbolMatchesExecMarket(venue: string, symbol: string) {
  if (venue === 'binance-coin-futures') return /^[A-Z0-9]+USD$/.test(symbol)
  if (venue === 'bybit-futures' || venue === 'bitget-futures') return /^[A-Z0-9]+USDT$/.test(symbol)
  if (venue === 'binance-futures') return symbol.endsWith('USDT') || symbol.endsWith('USDC')
  return venue === 'okex-futures'
}

export function formatUniMmr(value: number | null | undefined) {
  if (value == null || !Number.isFinite(value)) return '--'
  return value.toLocaleString('zh-CN', {
    minimumFractionDigits: 2,
    maximumFractionDigits: 2,
  })
}

export function signedClass(value: number) {
  if (value > 0) return 'number-positive'
  if (value < 0) return 'number-negative'
  return ''
}

export function strategyLabel(strategy: string) {
  if (strategy === 'SYSTEM_BNB_RESERVE') return 'BNB 储备对冲'
  if (strategy === '__initial_position__') return '初始仓位（未归属）'
  if (strategy === '__unallocated__') return '未分配仓位'
  if (strategy === '__manual_close__') return '手工平仓'
  if (strategy === '__unattributed__') return '未归属成交'
  if (strategy.toLowerCase() === 'system_position_close') return '系统平仓'
  return strategy
}

export function accountFeeSummary(source: { maker_fee_rate: number | null; taker_fee_rate: number | null; quote_fee_rates: Record<string, { maker_fee_rate: number; taker_fee_rate: number }> }) {
  if (source.maker_fee_rate == null || source.taker_fee_rate == null) return '按市场配置'
  const overrides = Object.entries(source.quote_fee_rates)
  const base = `${feeBps(source.maker_fee_rate)} / ${feeBps(source.taker_fee_rate)}`
  return overrides.length ? [`默认 ${base}`, ...overrides.map(([quote, rates]) => `${quote} ${feeBps(rates.maker_fee_rate)} / ${feeBps(rates.taker_fee_rate)}`)].join(' · ') : base
}
