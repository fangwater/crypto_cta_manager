import { fetchTimeline } from './lib/timelineRequest'
import { ApiError, parseApiError } from './lib/apiError'
export { ApiError } from './lib/apiError'
import type { TimelinePayload } from './lib/timelineProto'
import type { NativeSettlementIncome, TimelineOverlay } from './types'
import type { AccountOverview } from './lib/accountOverview'
import { normalizeTargetMap } from './lib/targetPositions'
import { normalizeAcquisitionCost } from './lib/acquisitionCostResponse'
import { serverClock } from './lib/serverClock'
import type {
  AccountStudio,
  BindingTargetPreview,
  FundingSettings,
  AccountConfiguration,
  VirtualAccount,
  VirtualBinding,
  VirtualChild,
  CatalogOrderStrategy,
  DashboardSnapshot,
  ExecOrderRateLimits,
  HealthResponse,
  OrderParameters,
  OrderStrategyList,
  OrderStrategyView,
  PositionStrategy,
  SavedPositionStrategy,
  SavedSymbolContractLeverage,
  SharesHistory,
  SharesHistoryCursor,
  TimelineSnapshot,
} from './types'

const API_BASE = import.meta.env.VITE_CTA_API_BASE ?? '/manager/api'

interface RequestOptions {
  signal?: AbortSignal
  method?: 'GET' | 'POST' | 'PUT' | 'DELETE'
  body?: unknown
  headers?: Record<string, string>
}

export interface SourceGrant {
  source_id: string
  access_level: 'view' | 'configure'
}

export interface AuthUser {
  user_id: number
  username: string
  role: 'admin' | 'user'
  source_grants: SourceGrant[]
}

export interface AuthStatus {
  authenticated: boolean
  setup_required: boolean
  user: AuthUser | null
  auto_earn_available?: boolean
  nominal_leverage_available?: boolean
}

async function requestJson<T>(path: string, options: RequestOptions = {}): Promise<T> {
  const headers: Record<string, string> = { Accept: 'application/json' }
  Object.assign(headers, options.headers)
  if (options.body !== undefined) headers['Content-Type'] = 'application/json'
  const response = await fetch(API_BASE + path, {
    method: options.method ?? 'GET',
    headers,
    body: options.body === undefined ? undefined : JSON.stringify(options.body),
    cache: 'no-store',
    credentials: 'same-origin',
    signal: options.signal,
  })
  serverClock.observe(response.headers.get('Date'))
  if (!response.ok) {
    const payload = (await response.json().catch(() => null)) as
      | { error?: string; code?: string; loading?: boolean; available_from_us?: number }
      | null
    throw parseApiError(response.status, payload)
  }
  if (response.status === 204) return undefined as T
  return response.json() as Promise<T>
}

export function getAuthStatus(signal?: AbortSignal) {
  return requestJson<AuthStatus>('/auth/status', { signal })
}

export interface ShareRollSettings {
  following: boolean
  pending: boolean
  target_leverage: number | null
  current_leverage: number | null
  nominal_usdt: number | null
  partial: boolean
  missing_strategies: string[]
  interval_days: number
  next_roll_ms: number | null
  last_roll_ms: number | null
  last_error: string | null
}

export interface ShareRollRequest {
  target_leverage: number
  interval_days: number
  enabled: boolean
}

export function setAccountShareRoll(sourceId: string, body: ShareRollRequest) {
  return requestJson<void>(`/catalog/accounts/${encodeURIComponent(sourceId)}/share-roll`, { method: 'PUT', body })
}

export interface NominalLeverageSettings {
  strategies: Array<{ strategy_name: string; amount_per_share_usdt: number | null; can_configure: boolean }>
  accounts: Array<{ source_id: string; account: string; enabled: boolean; can_configure: boolean; roll?: ShareRollSettings }>
}

export function getNominalLeverageSettings(signal?: AbortSignal) {
  return requestJson<NominalLeverageSettings>('/catalog/nominal-leverage', { signal })
}

export function setStrategyNominalAmount(name: string, amount: number | null) {
  return requestJson<void>(`/catalog/position-strategies/${encodeURIComponent(name)}/nominal-amount`, {
    method: 'PUT', body: { amount_per_share_usdt: amount },
  })
}

export function setStrategyTwap(sourceId: string, enabled: boolean) {
  return requestJson<void>(`/catalog/accounts/${encodeURIComponent(sourceId)}/strategy-twap`, {
    method: 'PUT', body: { enabled },
  })
}

export function setAccountNominalLeverage(sourceId: string, enabled: boolean) {
  return requestJson<void>(`/catalog/accounts/${encodeURIComponent(sourceId)}/nominal-leverage`, {
    method: 'PUT', body: { enabled },
  })
}

export function register(username: string, password: string) {
  return requestJson<{ user: AuthUser }>('/auth/register', {
    method: 'POST',
    body: { username, password },
  })
}

export function login(username: string, password: string) {
  return requestJson<{ user: AuthUser }>('/auth/login', {
    method: 'POST',
    body: { username, password },
  })
}

export function logout() {
  return requestJson<void>('/auth/logout', { method: 'POST' })
}

export function listAuthUsers(signal?: AbortSignal) {
  return requestJson<AuthUser[]>('/auth/users', { signal })
}

export function createAuthUser(username: string, password: string) {
  return requestJson<AuthUser>('/auth/users', {
    method: 'POST',
    body: { username, password },
  })
}

export function setAuthUserSources(userId: number, grants: SourceGrant[]) {
  return requestJson<AuthUser>(`/auth/users/${userId}/sources`, {
    method: 'PUT',
    body: { grants },
  })
}

export interface AccountGrant {
  user_id: number
  username: string
  access_level: 'view' | 'configure'
}

export function listAccountGrants(sourceId: string, signal?: AbortSignal) {
  return requestJson<AccountGrant[]>(
    `/catalog/accounts/${encodeURIComponent(sourceId)}/grants`,
    { signal },
  )
}

export function setAccountGrants(
  sourceId: string,
  grants: Array<{ user_id: number; access_level: 'view' | 'configure' }>,
) {
  return requestJson<AccountGrant[]>(
    `/catalog/accounts/${encodeURIComponent(sourceId)}/grants`,
    { method: 'PUT', body: { grants } },
  )
}

export function setAuthUserRole(userId: number, role: 'admin' | 'user') {
  return requestJson<AuthUser>(`/auth/users/${userId}/role`, {
    method: 'PUT',
    body: { role },
  })
}

export function getDashboard(signal?: AbortSignal) {
  return requestJson<DashboardSnapshot>('/dashboard?includeSymbols=false', { signal })
}

export function saveAccountAlias(sourceId: string, alias: string | null) {
  return requestJson<{ source_id: string; account: string; display_alias: string | null }>(
    `/catalog/accounts/${encodeURIComponent(sourceId)}/alias`,
    { method: 'PUT', body: { alias } },
  )
}

export interface AutoEarnSettings {
  enabled: boolean
  interval_secs: number
  round_cap_usdt: number
  trigger_usdt: number
  reserve_usdt: number
  paused: boolean
  running: boolean
  last_result: string | null
}

const autoEarnPath = (sourceId: string) =>
  `/catalog/accounts/${encodeURIComponent(sourceId)}/bfusd-auto`

export function getAutoEarn(sourceId: string, signal?: AbortSignal) {
  return requestJson<AutoEarnSettings>(autoEarnPath(sourceId), { signal })
}

export function saveAutoEarn(
  sourceId: string,
  settings: Pick<AutoEarnSettings, 'enabled' | 'interval_secs' | 'round_cap_usdt' | 'trigger_usdt' | 'reserve_usdt'>,
) {
  return requestJson<AutoEarnSettings>(autoEarnPath(sourceId), {
    method: 'PUT',
    body: {
      enabled: settings.enabled,
      interval_secs: settings.interval_secs,
      round_cap_usdt: settings.round_cap_usdt,
      trigger_usdt: settings.trigger_usdt,
      reserve_usdt: settings.reserve_usdt,
    },
  })
}

export function runAutoEarn(sourceId: string) {
  return requestJson<{ result: string }>(`${autoEarnPath(sourceId)}/run`, {
    method: 'POST',
  })
}

export function resumeAutoEarn(sourceId: string) {
  return requestJson<AutoEarnSettings>(`${autoEarnPath(sourceId)}/resume`, {
    method: 'POST',
  })
}

export function getHealth(signal?: AbortSignal) {
  return requestJson<HealthResponse>('/health', { signal })
}

export interface TimelineQuery {
  recentDay?: boolean
  view?: 'portfolio' | 'symbols' | 'sectors' | 'strategies'
  includeTheoretical?: boolean
  startMs?: number
  endMs?: number
  sourceIds?: string[]
  symbols?: string[]
  maxPoints?: number
  signal?: AbortSignal
}

export function getTimeline(query: TimelineQuery) {
  return getTimelineReport('/timeline', query)
}

export function getAccountTimeline(query: TimelineQuery) {
  return getTimelineReport('/account-timeline', query)
}

async function getTimelineReport(path: string, query: TimelineQuery): Promise<TimelineSnapshot> {
  const payload = await getTimelineFromPath(path, query, query.view ?? 'portfolio')
  if (!payload.report) throw new Error('净值响应缺少报表')
  return payload as TimelineSnapshot
}

export async function getTimelineOverlay(query: TimelineQuery, account: boolean): Promise<TimelineOverlay> {
  return getTimelineFromPath(account ? '/account-timeline' : '/timeline', query, 'theoretical')
}

async function getTimelineFromPath(path: string, query: TimelineQuery, view: string): Promise<TimelinePayload> {
  const params = new URLSearchParams()
  if (query.recentDay) params.set('recentDay', 'true')
  if (query.startMs !== undefined) params.set('startMs', String(query.startMs))
  if (query.endMs !== undefined) params.set('endMs', String(query.endMs))
  if (query.sourceIds?.length) params.set('sourceIds', query.sourceIds.join(','))
  if (query.symbols?.length) params.set('symbols', query.symbols.join(','))
  params.set('maxPoints', String(query.maxPoints ?? 3_000))
  if (query.includeTheoretical !== undefined) params.set('includeTheoretical', String(query.includeTheoretical))
  params.set('view', view)
  return fetchTimeline(`${API_BASE}${path}?${params}`, query.signal,
    (message, status, pricing, historyLoading) => new ApiError(message, status, pricing, historyLoading),
    value => serverClock.observe(value))
}

export interface AcquisitionCostQuery {
  startMs?: number
  endMs?: number
  sourceIds?: string[]
  strategyName?: string
  rowSymbol?: string
  rowStrategy?: string
  rowSort?: 'latest' | 'price_shortfall'
  page?: number
  pageSize?: number
  signal?: AbortSignal
}

export function getAcquisitionCost(query: AcquisitionCostQuery) {
  const params = new URLSearchParams()
  params.set('startMs', String(query.startMs))
  params.set('endMs', String(query.endMs))
  if (query.sourceIds?.length) params.set('sourceIds', query.sourceIds.join(','))
  if (query.strategyName) params.set('strategyName', query.strategyName)
  if (query.rowSymbol) params.set('rowSymbol', query.rowSymbol)
  if (query.rowStrategy) params.set('rowStrategy', query.rowStrategy)
  if (query.rowSort) params.set('rowSort', query.rowSort)
  if (query.page) params.set('page', String(query.page))
  if (query.pageSize) params.set('pageSize', String(query.pageSize))
  return requestJson<unknown>(`/catalog/acquisition-cost?${params}`, {
    signal: query.signal,
  }).then(normalizeAcquisitionCost)
}

export interface KlineCacheStatus {
  target_history?: { ready: boolean; loading: boolean; processed_messages: number }
  enabled: boolean
  active_backfills: number
  requests: number
  fetched_candles: number
  cache_hits: number
  last_error: string | null
}
export function getKlineCacheStatus(signal?: AbortSignal) {
  return requestJson<KlineCacheStatus>('/catalog/kline-status', { signal })
}

export function authenticateOrderConfig(signal?: AbortSignal) {
  return requestJson<{ ok: boolean }>('/order-config/auth', {
    method: 'POST',
    signal,
  })
}

export function getOrderConfigStrategies(sourceId: string, signal?: AbortSignal) {
  return requestJson<OrderStrategyList>(
    `/order-config/${encodeURIComponent(sourceId)}/strategies`,
    { signal },
  )
}

export function getOrderConfigStrategy(
  sourceId: string,
  strategyName: string,
  signal?: AbortSignal,
) {
  const query = new URLSearchParams({ name: strategyName })
  return requestJson<OrderStrategyView>(
    `/order-config/${encodeURIComponent(sourceId)}/strategy?${query}`,
    { signal },
  )
}

export function saveOrderParameters(
  sourceId: string,
  strategyName: string,
  expectedUpdatedAtUs: number,
  orderParameters: OrderParameters,
  experimentalAlgorithmToken?: string,
) {
  return requestJson<OrderStrategyView>(
    `/order-config/${encodeURIComponent(sourceId)}/order-parameters`,
    {
      method: 'POST',
      body: {
        strategy_name: strategyName,
        expected_updated_at_us: expectedUpdatedAtUs,
        order_parameters: orderParameters,
      },
      headers: experimentalAlgorithmToken
        ? { 'X-Experimental-Algorithm-Token': experimentalAlgorithmToken }
        : undefined,
    },
  )
}

function decodePositionStrategy(raw: PositionStrategy): PositionStrategy {
  return {
    ...raw,
    targets: normalizeTargetMap(raw.targets),
    symbol_order_strategy_overrides: raw.symbol_order_strategy_overrides ?? {},
  }
}

export async function listPositionStrategies(signal?: AbortSignal) {
  const strategies = await requestJson<PositionStrategy[]>('/catalog/position-strategies', {
    signal,
  })
  return strategies.map(decodePositionStrategy)
}

export async function savePositionStrategy(
  body: PositionStrategy,
  experimentalAlgorithmToken?: string,
) {
  const saved = await requestJson<SavedPositionStrategy>('/catalog/position-strategies', {
    method: 'POST',
    body: {
      strategy_name: body.strategy_name,
      targets: body.targets,
      symbol_order_strategy_overrides: body.symbol_order_strategy_overrides,
      paced_twap_minutes: body.paced_twap_minutes ?? undefined,
    },
    headers: experimentalAlgorithmToken
      ? { 'X-Experimental-Algorithm-Token': experimentalAlgorithmToken }
      : undefined,
  })
  return {
    ...decodePositionStrategy(saved),
    publishes: saved.publishes ?? [],
  }
}

export function deletePositionStrategy(name: string) {
  return requestJson<void>(`/catalog/position-strategies/${encodeURIComponent(name)}`, {
    method: 'DELETE',
  })
}

export interface PositionManager {
  user_id: number
  username: string
}

export interface PositionGrant {
  user_id: number
  username: string
  access_level: 'view' | 'configure'
}

export interface PositionAccess {
  strategy_name: string
  created_by: string | null
  publish_token_set: boolean
  /** True = every logged-in user can see it. False = private to admins, the creator, granted users, and managers. New strategies default to private. */
  open_visibility: boolean
  managers: PositionManager[]
  grants: PositionGrant[]
}

export function listPositionAccess(signal?: AbortSignal) {
  return requestJson<PositionAccess[]>('/catalog/position-strategies-access', { signal })
}

export function setPositionPublishToken(strategyName: string, publishToken: string) {
  return requestJson<PositionAccess>(
    `/catalog/position-strategies/${encodeURIComponent(strategyName)}/publish-token`,
    { method: 'PUT', body: { publish_token: publishToken } },
  )
}

export function resetPositionPublishToken(strategyName: string) {
  return requestJson<{ publish_token: string; access: PositionAccess }>(
    `/catalog/position-strategies/${encodeURIComponent(strategyName)}/publish-token/reset`,
    { method: 'POST' },
  )
}

export function setPositionManagers(strategyName: string, userIds: number[]) {
  return requestJson<PositionAccess>(
    `/catalog/position-strategies/${encodeURIComponent(strategyName)}/managers`,
    { method: 'PUT', body: { user_ids: userIds } },
  )
}

export function setPositionGrants(
  strategyName: string,
  grants: Array<{ user_id: number; access_level: 'view' | 'configure' }>,
  openVisibility: boolean,
) {
  return requestJson<PositionAccess>(
    `/catalog/position-strategies/${encodeURIComponent(strategyName)}/grants`,
    { method: 'PUT', body: { grants, open_visibility: openVisibility } },
  )
}

export interface PublishToken {
  token_id: number
  note: string
  created_at: string
}

export function listPublishTokens(signal?: AbortSignal) {
  return requestJson<PublishToken[]>('/catalog/publish-tokens', { signal })
}

export function addPublishToken(note: string, publishToken?: string) {
  return requestJson<PublishToken & { publish_token: string }>(
    '/catalog/publish-tokens',
    {
      method: 'POST',
      body: publishToken ? { note, publish_token: publishToken } : { note },
    },
  )
}

export function deletePublishToken(tokenId: number) {
  return requestJson<void>(`/catalog/publish-tokens/${tokenId}`, { method: 'DELETE' })
}

export async function listOrderStrategies(signal?: AbortSignal) {
  const strategies = await requestJson<CatalogOrderStrategy[]>('/catalog/order-strategies', { signal })
  return strategies
}

export function saveOrderStrategy(body: CatalogOrderStrategy, experimentalAlgorithmToken?: string) {
  return requestJson<CatalogOrderStrategy>('/catalog/order-strategies', {
    method: 'POST',
    signal: AbortSignal.timeout(15_000),
    body: {
      strategy_name: body.strategy_name,
      order_parameters: body.order_parameters,
    },
    headers: experimentalAlgorithmToken
      ? { 'X-Experimental-Algorithm-Token': experimentalAlgorithmToken }
      : undefined,
  })
}

export function deleteOrderStrategy(name: string) {
  return requestJson<void>(`/catalog/order-strategies/${encodeURIComponent(name)}`, {
    method: 'DELETE',
  })
}

export function getAccountStudio(sourceId: string, signal?: AbortSignal) {
  return requestJson<AccountStudio>(`/catalog/accounts/${encodeURIComponent(sourceId)}`, {
    signal,
  })
}

export function getMultiMarketAccountStudio(accountId: string, signal?: AbortSignal) {
  return requestJson<{ source_id: string; execution_sources: AccountStudio[] }>(`/catalog/accounts/${encodeURIComponent(accountId)}`, { signal })
}

export function saveAccountEstimatedFeeRate(sourceId: string, estimatedFeeRate: number) {
  return requestJson<AccountStudio>(
    `/catalog/accounts/${encodeURIComponent(sourceId)}/estimated-fee-rate`,
    {
      method: 'PUT',
      body: { estimated_fee_rate: estimatedFeeRate },
    },
  )
}

export function saveAccountFeeRates(
  sourceId: string,
  makerFeeRate: number,
  takerFeeRate: number,
  theoreticalTwapFeeRate: number,
  quoteFeeRates: AccountStudio['quote_fee_rates'],
) {
  return requestJson<AccountStudio>(
    `/catalog/accounts/${encodeURIComponent(sourceId)}/fee-rates`,
    {
      method: 'PUT',
      body: {
        maker_fee_rate: makerFeeRate,
        taker_fee_rate: takerFeeRate,
        theoretical_twap_fee_rate: theoreticalTwapFeeRate,
        quote_fee_rates: quoteFeeRates,
      },
    },
  )
}

export function getAccountContractLeverage(sourceId: string, symbol: string) {
  const params = new URLSearchParams({ symbol })
  return requestJson<SavedSymbolContractLeverage>(
    `/catalog/accounts/${encodeURIComponent(sourceId)}/contract-leverage?${params}`,
  )
}

export interface NativeContractRate {
  venue: string
  symbol: string
  observed_at_us: number
  trading_day: string
  fees: Record<'open' | 'close' | 'close_today', { per_lot: number; notional_rate: number }>
  long_margin_rate: number
  short_margin_rate: number
  long_margin_per_lot: number
  short_margin_per_lot: number
}

export interface NativeContractRateLookup {
  source_id: string
  rates: NativeContractRate | null
}

export function getNativeContractRates(sourceId: string, contract: string, signal?: AbortSignal) {
  const [venue, symbol, extra] = contract.trim().split(':')
  if (!venue?.trim() || !symbol?.trim() || extra !== undefined) {
    throw new Error('请输入交易所和原生合约代码，例如 SHFE:cu2612。')
  }
  const params = new URLSearchParams({
    venue: venue.trim().toUpperCase(), symbol: symbol.trim(), at_us: String(serverClock.now() * 1000),
  })
  return requestJson<NativeContractRateLookup>(
    `/native/sources/${encodeURIComponent(sourceId)}/rates?${params}`,
    { signal },
  )
}

/** 停止并清仓 / 恢复 / 删除配置 request for named members of one native strategy group. */
export interface NativeMemberChange {
  event_id: string
  expected_revision: number
  strategy_group: string
  members: string[]
  note: string
}

export interface NativeMemberReceipt {
  kind: 'strategy_stop' | 'strategy_resume' | 'strategy_retire'
  source_id: string
  event_id: string
  revision: number
  batch_id: string
  strategy_group: string
  members: string[]
  stopped: string[]
  retired: string[]
  removed_group?: string
  net_targets: Record<string, number>
}

/** Event ids admit ASCII letters, digits, `_`, `-`, `.` and `:`. */
export function nativeEventId(action: 'stop' | 'resume' | 'retire' | 'readd') {
  return `ui-${action}-${Date.now()}-${Math.random().toString(36).slice(2, 10)}`
}

function postNativeMemberChange(sourceId: string, action: 'stop' | 'resume' | 'retire', change: NativeMemberChange) {
  return requestJson<NativeMemberReceipt>(
    `/native/sources/${encodeURIComponent(sourceId)}/netting/${action}`,
    { method: 'POST', body: change },
  )
}

/** Zeroes the members' targets and issues a new Exec plan at once. */
export function stopNativeStrategies(sourceId: string, change: NativeMemberChange) {
  return postNativeMemberChange(sourceId, 'stop', change)
}

/** Lifts a stop: the members' latest submitted targets apply again at once. */
export function resumeNativeStrategies(sourceId: string, change: NativeMemberChange) {
  return postNativeMemberChange(sourceId, 'resume', change)
}

/** Removes stopped members; Exec closes any lots they still hold. */
export function retireNativeStrategies(sourceId: string, change: NativeMemberChange) {
  return postNativeMemberChange(sourceId, 'retire', change)
}

/** Adds deleted members back to a group of this account at zero targets. */
export function readdNativeStrategies(sourceId: string, change: NativeMemberChange) {
  const { event_id, expected_revision, strategy_group, members, note } = change
  return requestJson<unknown>(
    `/native/sources/${encodeURIComponent(sourceId)}/netting/extend-scope`,
    { method: 'POST', body: { event_id, expected_revision, strategy_group, members, contracts: {}, note } },
  )
}

export function getAccountExecOrderRateLimits(sourceId: string, signal?: AbortSignal) {
  return requestJson<ExecOrderRateLimits>(
    `/catalog/accounts/${encodeURIComponent(sourceId)}/exec-order-rate-limits`,
    { signal },
  )
}

export function saveAccountExecOrderRateLimits(
  sourceId: string,
  limitPerMin: number,
  limit10s: number,
) {
  return requestJson<ExecOrderRateLimits>(
    `/catalog/accounts/${encodeURIComponent(sourceId)}/exec-order-rate-limits`,
    {
      method: 'PUT',
      body: {
        exec_order_rate_limit_per_min: limitPerMin,
        exec_order_rate_limit_10s: limit10s,
      },
    },
  )
}

export function saveAccountContractLeverage(
  sourceId: string,
  symbol: string,
  contractLeverage: number,
) {
  return requestJson<SavedSymbolContractLeverage>(
    `/catalog/accounts/${encodeURIComponent(sourceId)}/contract-leverage`,
    {
      method: 'PUT',
      body: { symbol, contract_leverage: contractLeverage },
    },
  )
}

export function saveAccountBinding(
  sourceId: string,
  bindingName: string,
  positionStrategyName: string,
  orderStrategyName: string,
  shares = 1,
  experimentalAlgorithmToken?: string,
  signal?: AbortSignal,
) {
  return requestJson<AccountStudio>(
    `/catalog/accounts/${encodeURIComponent(sourceId)}/bindings`,
    {
      method: 'POST',
      signal,
      body: {
        binding_name: bindingName,
        position_strategy_name: positionStrategyName,
        order_strategy_name: orderStrategyName,
        shares,
      },
      headers: experimentalAlgorithmToken
        ? { 'X-Experimental-Algorithm-Token': experimentalAlgorithmToken }
        : undefined,
    },
  )
}

export function saveBindingShares(
  sourceId: string,
  bindingName: string,
  shares: number,
  experimentalAlgorithmToken?: string,
) {
  return requestJson<AccountStudio>(
    `/catalog/accounts/${encodeURIComponent(sourceId)}/bindings/${encodeURIComponent(bindingName)}/shares`,
    {
      method: 'PUT',
      body: { shares },
      headers: experimentalAlgorithmToken
        ? { 'X-Experimental-Algorithm-Token': experimentalAlgorithmToken }
        : undefined,
    },
  )
}

export function getAccountSharesHistory(
  sourceId: string,
  cursor: SharesHistoryCursor | null = null,
  signal?: AbortSignal,
) {
  const params = new URLSearchParams({ limit: '50' })
  if (cursor) {
    params.set('before_at_us', String(cursor.at_us))
    params.set('before_id', String(cursor.change_id))
  }
  return requestJson<SharesHistory>(
    `/catalog/accounts/${encodeURIComponent(sourceId)}/shares-history?${params}`,
    { signal },
  )
}

export function deleteAccountBinding(sourceId: string, bindingName: string) {
  return requestJson<void>(
    `/catalog/accounts/${encodeURIComponent(sourceId)}/bindings/${encodeURIComponent(bindingName)}`,
    { method: 'DELETE' },
  )
}

export function publishAccountBinding(sourceId: string, bindingName: string) {
  return requestJson<OrderStrategyView>(
    `/catalog/accounts/${encodeURIComponent(sourceId)}/bindings/${encodeURIComponent(bindingName)}/publish`,
    { method: 'POST' },
  )
}

export function previewAccountBindingTargets(sourceId: string, bindingName: string, signal?: AbortSignal) {
  return requestJson<BindingTargetPreview>(
    `/catalog/accounts/${encodeURIComponent(sourceId)}/bindings/${encodeURIComponent(bindingName)}/target-preview`,
    { signal },
  )
}

export interface BnbSettings {
  enabled: boolean
  dry_run: boolean
  required_bnb: number
  refill_trigger_bnb: number
  refill_target_bnb: number
  futures_trigger_bnb: number
  futures_target_bnb: number
  futures_sweep_bnb: number
  earn_min_bnb: number
  hedge_tolerance_bnb: number
  hedge_min_interval_secs: number
  interval_secs: number
  max_conversion_usdt: number
  max_quote_deviation_bps: number
}
export interface BnbStatus {
  settings: BnbSettings
  balances: null | {
    at_ms: number
    spot_bnb: number
    futures_bnb: number
    earn_bnb: number
    spot_bfusd: number
    futures_bfusd: number
  }
  pending: null | { at_ms: number; action: string }
  refill_target: number | null
  last_result: string | null
  hedge_qty: number | null
  hedge_error: string | null
  hedge_symbol: string
  legacy_hedge_qty: number | null
  audit: { at_ms: number; action: string; result: string }[]
}
const bnbPath = (sourceId: string) => `/catalog/accounts/${encodeURIComponent(sourceId)}/bnb-auto`
export const getBnbSettings = (sourceId: string, signal?: AbortSignal) =>
  requestJson<BnbStatus>(bnbPath(sourceId), { signal })
export const saveBnbSettings = (sourceId: string, settings: BnbSettings) =>
  requestJson<BnbStatus>(bnbPath(sourceId), { method: 'PUT', body: settings })
export const runBnbManagement = (sourceId: string, action: 'preview' | 'run') =>
  requestJson<{ result: string }>(`${bnbPath(sourceId)}/${action}`, { method: 'POST' })
export const acknowledgeBnbOperation = (sourceId: string, pendingAtMs: number) =>
  requestJson<BnbStatus>(`${bnbPath(sourceId)}/acknowledge`, { method: 'POST', body: { pending_at_ms: pendingAtMs, exchange_outcome_verified: true } })

export function listVirtualAccounts(signal?: AbortSignal) {
  return requestJson<VirtualAccount[]>('/catalog/virtual-accounts', { signal })
}

export function listVirtualGrantees(signal?: AbortSignal) {
  return requestJson<{ user_id: number; username: string }[]>('/catalog/virtual-accounts/users', { signal })
}

export function saveVirtualGrants(virtualId: string, userIds: number[]) {
  return requestJson<{ user_id: number; username: string }[]>(`/catalog/virtual-accounts/${encodeURIComponent(virtualId)}/grants`, {
    method: 'PUT', body: JSON.stringify({ user_ids: userIds }),
  })
}

export function createVirtualAccount(name: string, bindings: VirtualBinding[], children?: VirtualChild[]) {
  return requestJson<VirtualAccount>('/catalog/virtual-accounts', {
    method: 'POST', body: { name, bindings, children },
  })
}

export function saveVirtualAccount(virtualId: string, name: string, bindings: VirtualBinding[], children?: VirtualChild[]) {
  return requestJson<VirtualAccount>(`/catalog/virtual-accounts/${encodeURIComponent(virtualId)}`, {
    method: 'PUT', body: { name, bindings, children },
  })
}

export function deleteVirtualAccount(virtualId: string) {
  return requestJson<void>(`/catalog/virtual-accounts/${encodeURIComponent(virtualId)}`, { method: 'DELETE' })
}

export function saveAccountConfiguration(sourceId: string, configuration: AccountConfiguration) {
  return requestJson<AccountStudio>(`/catalog/accounts/${encodeURIComponent(sourceId)}/configuration`, {
    method: 'PUT', body: configuration,
  })
}

export function getAccountFunding(sourceId: string, signal?: AbortSignal) {
  return requestJson<FundingSettings>(`/catalog/accounts/${encodeURIComponent(sourceId)}/funding`, { signal })
}

export function saveAccountFunding(sourceId: string, enabled: boolean, refreshSecs: number, enableToken?: string, signal?: AbortSignal) {
  return requestJson<FundingSettings>(`/catalog/accounts/${encodeURIComponent(sourceId)}/funding`, {
    method: 'PUT', body: { enabled, refresh_secs: refreshSecs, enable_token: enableToken }, signal,
  })
}

export interface PositionReportSettings {
  supported: boolean
  enabled: boolean
  next_report_ms: number | null
  last_report_ms: number | null
  last_position_count: number | null
  last_error: string | null
}

export function getPositionReport(sourceId: string, signal?: AbortSignal) {
  return requestJson<PositionReportSettings>(`/catalog/accounts/${encodeURIComponent(sourceId)}/position-report`, { signal })
}

export function savePositionReport(sourceId: string, enabled: boolean, signal?: AbortSignal) {
  return requestJson<PositionReportSettings>(`/catalog/accounts/${encodeURIComponent(sourceId)}/position-report`, { method: 'PUT', body: { enabled }, signal })
}

export function positionReportUrl(sourceId: string, start: string, end: string) {
  const params = new URLSearchParams()
  if (start) params.set('start_date', start)
  if (end) params.set('end_date', end)
  return `${API_BASE}/catalog/accounts/${encodeURIComponent(sourceId)}/position-report/export?${params}`
}

export function getAccountOverview(date: string, signal?: AbortSignal) {
  return requestJson<AccountOverview>(`/account-overview${date ? `?date=${encodeURIComponent(date)}` : ''}`, { signal })
}

export interface NavMonitor {
  settlement?: NativeSettlementIncome | null
  source_id: string
  start_ms: number | null
  end_ms: number | null
  generated_at_ms: number
  interval_hours: number
  valuation: string
  funding: string
  complete: boolean
  loading: boolean
  unavailable_reason: string | null
  points: { ts_ms: number; pnl_quote: number }[]
}

export function getNavMonitor(sourceId: string, signal?: AbortSignal) {
  return requestJson<NavMonitor>(`/account-overview/nav?sourceId=${encodeURIComponent(sourceId)}`, { signal })
}

export interface ExternalOverviewAccess {
  source_id: string
  account: string
  venue: string
  viewers: number[]
}
export function getExternalOverviewAccess(signal?: AbortSignal) {
  return requestJson<ExternalOverviewAccess[]>('/account-overview/external-access', { signal })
}
export function setExternalOverviewViewers(sourceId: string, viewers: number[]) {
  return requestJson<{ ok: boolean }>(`/account-overview/external-access/${encodeURIComponent(sourceId)}`, { method: 'PUT', body: JSON.stringify({ viewers }) })
}
