import { TheoryMode } from './components/TheoryMode'
import { dayQueryEndMs, pairedDayThrough, initialTargetProgress, retryNavGateway, splitDayQuery, usableDayEnd, overlayRetryMs, overlayWindow, strategyTheoryKey, strategyTwapWindows, withTheoryMode } from './lib/navComparison'
import { ExecVizPage } from './pages/ExecVizPage'
import { theoreticalExecutionLabel } from './lib/theoreticalExecution'
import { accountFeeSummary } from './format'
import { serverClock } from './lib/serverClock'
import {
  Activity,
  CalendarRange,
  Check,
  Clock3,
  Coins,
  Database,
  LoaderCircle,
  RefreshCw,
  Search,
  Sigma,
  WalletCards,
} from 'lucide-react'
import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import './nav-dashboard.css'
import type { TimelineQuery } from './api'
import { ApiError, getAccountTimeline, getDashboard, getHealth, getKlineCacheStatus, getTimeline, getTimelineOverlay } from './api'
import { AppShell } from './components/AppShell'
import { AnalysisMetric } from './components/AnalysisMetric'
import { NavMonitorPage } from './pages/NavMonitorPage'
import { WorkspacePage } from './pages/WorkspacePage'
import { AccountsPage } from './pages/AccountsPage'
import { AccountOverviewPage } from './pages/AccountOverviewPage'
import { PositionStrategyPage } from './pages/config/PositionStrategyPage'
import { StrategyAmountsPage } from './pages/config/StrategyAmountsPage'
import { OrderStrategyPage } from './pages/config/OrderStrategyPage'
import { VirtualAccountsPage } from './pages/VirtualAccountsPage'
import { AccountBindingsPage } from './pages/config/AccountBindingsPage'
import { DocsPage } from './pages/DocsPage'
import { AcquisitionCostPage } from './pages/AcquisitionCostPage'
import { AdminPage } from './pages/AdminPage'
import { AutoEarnPage } from './pages/AutoEarnPage'
import { AuthGate } from './components/AuthGate'
import { normalizePath, readSourceId, routes } from './lib/routes'
import { retainedQuickRangeStartMs } from './lib/navRange'
import { activeNavStrategies } from './lib/navStrategies'
import { displayedFunding, usesActualFunding } from './lib/fundingPresentation'
import {
  NavTimelineChart,
  navSeriesMeta,
  navSeriesLabel,
  portfolioComparisonEndUs,
  referenceForSeries,
} from './components/NavTimelineChart'
import { StrategyTwapPanel } from './components/StrategyTwapPanel'
import { PositionLeverageChart } from './components/PositionLeverageChart'
import { ExecutionSlippagePanel } from './components/ExecutionSlippagePanel'
import { FundingPanel } from './components/FundingPanel'
import { marketLabel, nativeContract } from './lib/nativeContract'
import { FundingEstimatePanel } from './components/FundingEstimatePanel'
import {
  fundingMoney,
  formatUniMmr,
  integer,
  isNativeFuturesVenue,
  isOkxVenue,
  isUnifiedVenue,
  liveAccountEquity,
  money,
  moneyWithUnit,
  quantity,
  quoteUnit,
  signedClass,
  strategyLabel,
  timestampUs,
} from './format'
import type {
  AggregateSymbolNavReport,
  DashboardAccount,
  DashboardSnapshot,
  FeeMode,
  HealthResponse,
  NavSeriesKey,
  NavTotals,
  NativeNavFeeEvidence,
  NativeSettlementIncome,
  NativeArchivedIncome,
  SourceNavReport,
  TimelineChartMode,
  TimelineSnapshot,
  TimelineOverlay,
} from './types'

const UI_POLL_MS = 15_000

const rangeOptions = [
  { key: 'ALL', days: null },
  { key: '1D', days: 1 },
  { key: '7D', days: 7 },
  { key: '30D', days: 30 },
  { key: '60D', days: 60 },
  { key: '90D', days: 90 },
] as const

type QuickRange = (typeof rangeOptions)[number]['key']
type PnlMode = 'strategy' | 'account'

const DEFAULT_QUICK_RANGE: QuickRange = '1D'
const DAY_MS = 86_400_000

const seriesOptions: NavSeriesKey[] = [
  'nav_change_before_fee_quote',
  'nav_change_after_fee_quote',
  'theoretical_nav_before_fee_quote',
  'theoretical_nav_after_fee_quote',
  'theoretical_twap3m_before_fee_quote',
  'theoretical_twap3m_after_fee_quote',
  'theoretical_instant_taker_before_fee_quote',
  'theoretical_instant_taker_after_fee_quote',
  'realized_pnl_before_fee_quote',
  'floating_pnl_quote',
  'estimated_trading_fee_quote',
  'funding_income_quote',
  'total_nav_before_fee_quote',
  'total_nav_after_fee_quote',
]

const domesticSeriesOptions: NavSeriesKey[] = [
  'nav_change_after_fee_quote',
  'theoretical_nav_after_fee_quote',
  'theoretical_native_vwap_after_fee_quote',
  'theoretical_native_twap5m_after_fee_quote',
  'theoretical_native_vwap5m_after_fee_quote',
  'interest_cny',
  'fee_rebate_cny',
]

const ZERO_TOTALS: NavTotals = {
  fill_count: 0,
  volume_quote: 0,
  maker_fill_count: 0,
  maker_volume_quote: 0,
  taker_fill_count: 0,
  taker_volume_quote: 0,
  unknown_liquidity_fill_count: 0,
  unknown_liquidity_volume_quote: 0,
  realized_pnl_before_fee_quote: 0,
  estimated_trading_fee_quote: 0,
  realized_pnl_after_fee_quote: 0,
  floating_pnl_quote: 0,
  nav_change_before_fee_quote: 0,
  nav_change_after_fee_quote: 0,
}

function navValue(totals: NavTotals, feeMode: FeeMode) {
  return feeMode === 'after'
    ? totals.nav_change_after_fee_quote
    : totals.nav_change_before_fee_quote
}

function realizedValue(totals: NavTotals, feeMode: FeeMode) {
  return feeMode === 'after'
    ? totals.realized_pnl_after_fee_quote
    : totals.realized_pnl_before_fee_quote
}

function percentage(value: number, total: number) {
  if (total <= 0) return '--'
  return `${((value / total) * 100).toFixed(1)}%`
}

function toDatetimeLocal(ms: number) {
  const date = new Date(ms)
  const local = new Date(ms - date.getTimezoneOffset() * 60_000)
  return local.toISOString().slice(0, 23)
}

function fromDatetimeLocal(value: string) {
  return new Date(value).getTime()
}

function sourceStartMs(
  dashboard: DashboardSnapshot,
  source: SourceNavReport,
  pnlMode: PnlMode,
) {
  const account = (dashboard.accounts ?? []).find(
    (item) => item.source_id === source.source_id,
  )
  const timestamp =
    (pnlMode === 'account'
      ? account?.account_pnl_start_ts_us
      : account?.strategy_pnl_start_ts_us) ??
    source.initial_position_snapshot_ts_us ??
    source.first_fill_ts_us
  return timestamp === null ? null : Math.ceil(timestamp / 1_000)
}

function scopeStartMs(
  dashboard: DashboardSnapshot,
  scope: string,
  fallbackEndMs: number,
  pnlMode: PnlMode,
) {
  const sources = dashboard.report.sources.filter((source) => source.source_id === scope)
  const starts = sources
    .map((source) => sourceStartMs(dashboard, source, pnlMode))
    .filter((value): value is number => value !== null && value <= fallbackEndMs)
  return starts.length === 0 ? fallbackEndMs : Math.min(...starts)
}

function initialScope() {
  return readSourceId()
}

function awaitingMinutePrices(report: TimelineSnapshot['report']) {
  return report.requested_end_ts_us != null && report.source_through_ts_us != null
    && report.end_ts_us < Math.min(report.requested_end_ts_us, report.source_through_ts_us)
}

function defaultPnlMode(dashboard: DashboardSnapshot, sourceId: string): PnlMode {
  const account = dashboard.accounts?.find((item) => item.source_id === sourceId)
  return account?.account_pnl_only || usesActualFunding(account?.funding)
    ? 'account'
    : 'strategy'
}

function recentDayEndMs(dashboard: DashboardSnapshot, sourceId: string, mode: PnlMode) {
  const account = dashboard.accounts?.find(row => row.source_id === sourceId)
  const windows = account?.recent_day
  const end = mode === 'account' ? windows?.account_end_ms : windows?.strategy_end_ms
  return usableDayEnd(end, account?.strategy_twap_enabled === true, serverClock.now())
}

export default function App() {
  return <AuthGate><AuthenticatedApp /></AuthGate>
}

function AuthenticatedApp() {
  const path = normalizePath(window.location.pathname)
  if (path === '/' || path === '/manager/workspace') return <WorkspacePage />
  if (path === '/manager/net-value') return <NavMonitorPage />
  if (path === '/manager/accounts') return <AccountsPage />
  if (path === '/manager/exec') return <ExecVizPage />
  if (path === '/manager/account') return <AccountOverviewPage />
  if (path === '/manager/config') {
    const source = readSourceId()
    window.location.replace(source ? routes.configBindings(source) : routes.configPosition)
    return null
  }
  if (path === '/manager/config/position') return <PositionStrategyPage />
  if (path === '/manager/config/strategy-amounts') return <StrategyAmountsPage />
  if (path === '/manager/config/order') return <OrderStrategyPage />
  if (path === '/manager/virtual') return <VirtualAccountsPage />
  if (path === '/manager/config/virtual') {
    window.location.replace(routes.virtualAccounts)
    return null
  }
  if (path === '/manager/config/bindings') return <AccountBindingsPage />
  if (path === '/manager/docs') return <DocsPage />
  if (path === '/manager/acquisition-cost') return <AcquisitionCostPage />
  if (path === '/manager/admin') return <AdminPage />
  if (path === '/manager/auto-earn') return <AutoEarnPage />
  return <NavPage />
}

function NavPage() {
  const [dashboard, setDashboard] = useState<DashboardSnapshot | null>(null)
  const [health, setHealth] = useState<HealthResponse | null>(null)
  const [timeline, setTimeline] = useState<TimelineSnapshot | null>(null)
  const [scope, setScope] = useState(initialScope)
  const [pnlMode, setPnlMode] = useState<PnlMode>('strategy')
  const [feePreference, setFeeMode] = useState<FeeMode>('after')
  const [baseChart, setBaseChart] = useState<TimelineChartMode>('portfolio')
  const [twapRequested, setTwapRequested] = useState(
    () => new URLSearchParams(window.location.search).get('view') === 'strategy-twap',
  )
  const focusComparison = useRef(twapRequested)
  function setChartMode(mode: TimelineChartMode) {
    focusComparison.current = false
    setTwapRequested(false)
    setBaseChart(mode)
  }
  const [visibleSeries, setVisibleSeries] = useState<NavSeriesKey[]>([
    ...domesticSeriesOptions,
    'nav_change_before_fee_quote',
    'theoretical_nav_before_fee_quote',
    'theoretical_twap3m_before_fee_quote',
    'theoretical_twap3m_after_fee_quote',
    'theoretical_instant_taker_before_fee_quote',
    'theoretical_instant_taker_after_fee_quote',
    'floating_pnl_quote',
    'funding_income_quote',
    'total_nav_after_fee_quote',
  ])
  const [selectedSymbols, setSelectedSymbols] = useState<string[] | null>(null)
  const [selectedStrategies, setSelectedStrategies] = useState<string[] | null>(null)
  const [query, setQuery] = useState('')
  const [startInput, setStartInput] = useState('')
  const [endInput, setEndInput] = useState('')
  const [startMs, setStartMs] = useState<number | null>(null)
  const [endMs, setEndMs] = useState<number | null>(null)
  const [activeRange, setActiveRange] = useState<QuickRange | null>(DEFAULT_QUICK_RANGE)
  const [retainedRangeAdjusted, setRetainedRangeAdjusted] = useState(false)
  const [loading, setLoading] = useState(true)
  const [pairPreviewUs, setPairPreviewUs] = useState<number | null>(null)
  const [queueNotice, setQueueNotice] = useState<string | null>(null)
  const [timelineLoading, setTimelineLoading] = useState(false)
  const [refreshing, setRefreshing] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [timelineError, setTimelineError] = useState<string | null>(null)
  const [navPricingLoading, setNavPricingLoading] = useState(false)
  const [navHistoryLoading, setNavHistoryLoading] = useState(false)
  const [timelineRevision, setTimelineRevision] = useState(0)
  // Every projection already carries the strategy comparison. Opening it
  // should not discard the current window or restart a pending overlay.
  const timelineView = baseChart === 'strategyFunding' ? 'strategies' : baseChart
  const initialized = useRef(false)
  const scopeReady = Boolean(dashboard?.report.sources.some((source) => source.source_id === scope))
  const selectedSource = useMemo(
    () => dashboard?.report.sources.find((source) => source.source_id === scope),
    [dashboard, scope],
  )
  const scopeAccount = dashboard?.accounts?.find(account => account.source_id === scope)
  const theoryMode = scopeAccount?.strategy_twap_enabled
  const cacheEnd = pnlMode === 'account' ? scopeAccount?.recent_day?.account_end_ms : scopeAccount?.recent_day?.strategy_end_ms
  const cachedDay = activeRange === '1D' && selectedSymbols === null
    && scopeAccount?.recent_day != null
    && (theoryMode == null || usableDayEnd(cacheEnd, theoryMode, serverClock.now(), endMs) != null)
  const native = dashboard?.report.valuation.startsWith('native_') === true || isNativeFuturesVenue(selectedSource?.configured_venue)
  const canCompareTwap = !native && theoryMode === true && scopeAccount?.kind !== 'paper'
  const chartMode = twapRequested && canCompareTwap ? 'strategyTwap' : baseChart
  const currency = quoteUnit(native)
  const feeMode = native ? 'after' : feePreference

  const refreshDashboard = useCallback(
    async (signal?: AbortSignal, manual = false) => {
      if (manual) setRefreshing(true)
      try {
        const [nextDashboard, nextHealth] = await Promise.allSettled([
          getDashboard(signal),
          getHealth(signal),
        ])
        if (signal?.aborted) return
        if (nextHealth.status === 'fulfilled') setHealth(nextHealth.value)
        if (nextDashboard.status === 'rejected') throw nextDashboard.reason
        setDashboard(nextDashboard.value)
        setNavHistoryLoading(false)
        if (nextHealth.status === 'rejected') throw nextHealth.reason
        setError(null)
      } catch (reason: unknown) {
        if (signal?.aborted || (reason instanceof DOMException && reason.name === 'AbortError')) return
        if (reason instanceof ApiError && reason.historyLoading) {
          setNavHistoryLoading(true)
          setError(null)
          return
        }
        setNavHistoryLoading(false)
        setError(reason instanceof Error ? reason.message : String(reason))
      } finally {
        if (!signal?.aborted) {
          setLoading(false)
          if (manual) setRefreshing(false)
        }
      }
    },
    [],
  )

  useEffect(() => {
    const controller = new AbortController()
    void refreshDashboard(controller.signal)
    const timer = window.setInterval(() => void refreshDashboard(controller.signal), UI_POLL_MS)
    return () => {
      controller.abort()
      window.clearInterval(timer)
    }
  }, [refreshDashboard])

  useEffect(() => {
    if (!dashboard || initialized.current || !scopeReady) return
    initialized.current = true
    const nextMode = chartMode === 'strategyTwap' ? 'strategy' : defaultPnlMode(dashboard, scope)
    setPnlMode(nextMode)
    const nextEnd = recentDayEndMs(dashboard, scope, nextMode)
      ?? dayQueryEndMs(serverClock.now(), dashboard.accounts?.find(row => row.source_id === scope)?.strategy_twap_enabled === true)
    const nextStart = Math.max(
      scopeStartMs(dashboard, scope, nextEnd, nextMode),
      nextEnd - DAY_MS,
    )
    setStartInput(toDatetimeLocal(nextStart))
    setEndInput(toDatetimeLocal(nextEnd))
    setStartMs(nextStart)
    setEndMs(nextEnd)
  }, [dashboard, scope, scopeReady, chartMode])

  useEffect(() => {
    if (!dashboard || !scopeReady || !cachedDay) return
    const nextEnd = recentDayEndMs(dashboard, scope, pnlMode)
    if (nextEnd == null || startMs === null || endMs === null || nextEnd === endMs
      || startInput !== toDatetimeLocal(startMs) || endInput !== toDatetimeLocal(endMs)) return
    const nextStart = Math.max(scopeStartMs(dashboard, scope, nextEnd, pnlMode), nextEnd - DAY_MS)
    setStartInput(toDatetimeLocal(nextStart))
    setEndInput(toDatetimeLocal(nextEnd))
    setStartMs(nextStart)
    setEndMs(nextEnd)
  }, [cachedDay, dashboard, endInput, endMs, pnlMode, scope, scopeReady, startInput, startMs])

  useEffect(() => {
    if (!dashboard) return
    const nextScope = dashboard.report.sources.some((source) => source.source_id === scope)
      ? scope
      : dashboard.report.sources[0]?.source_id ?? ''
    if (nextScope !== scope) {
      setScope(nextScope)
      setPnlMode(defaultPnlMode(dashboard, nextScope))
      setChartMode('portfolio')
      setSelectedSymbols(null)
      setSelectedStrategies(null)
      setTimeline(null)
    }
    const url = new URL(window.location.href)
    if (chartMode === 'strategyTwap' && nextScope === scope) url.searchParams.set('view', 'strategy-twap')
    else if (url.searchParams.get('view') === 'strategy-twap') url.searchParams.delete('view')
    if (nextScope) url.searchParams.set('source', nextScope)
    else url.searchParams.delete('source')
    window.history.replaceState(null, '', `${url.pathname}${url.search}${url.hash}`)
  }, [dashboard, scope, chartMode])

  useEffect(() => {
    if (!dashboard || !scopeReady || startMs === null || endMs === null) return
    const earliest = scopeStartMs(dashboard, scope, endMs, pnlMode)
    if (startMs >= earliest) return
    setStartInput(toDatetimeLocal(earliest))
    setStartMs(earliest)
    setTimelineError(null)
  }, [dashboard, endMs, pnlMode, scope, scopeReady, startMs])

  useEffect(() => {
    if (!scopeReady || startMs === null || endMs === null) return
    setQueueNotice(null)
    setPairPreviewUs(null)
    if (selectedSymbols?.length === 0) {
      setTimelineLoading(false)
      setTimelineError(null)
      return
    }
    const controller = new AbortController()
    let retryTimer: number | undefined
    setTimelineLoading(true)
    setNavPricingLoading(false)
    setTimelineError(null)
    setTimeline((previous) => previous?.report.start_ts_us === startMs * 1_000
      && (theoryMode == null || (previous.theoretical[0]?.execution_model === 'strategy_twap') === theoryMode)
      && previous.report.end_ts_us === endMs * 1_000
      && previous.report.selected_source_ids.slice().sort().join(',') === ((dashboard?.accounts?.find(a => a.source_id === scope)?.execution_sources ?? []).map(a => a.source_id).sort().join(',') || scope)
      && (selectedSymbols === null
        ? previous.report.selected_symbols.length === previous.report.available_symbols.length
        : [...previous.report.selected_symbols].sort().join(',') === [...selectedSymbols].sort().join(','))
      ? previous : null)
    const loadTimeline = pnlMode === 'account' ? getAccountTimeline : getTimeline
    const request: TimelineQuery = {
      startMs, endMs, sourceIds: [scope], symbols: selectedSymbols ?? undefined,
      maxPoints: 3_500, view: timelineView, signal: controller.signal, recentDay: cachedDay,
    }
    const aggregateDay = activeRange === '1D' && theoryMode === true && selectedSymbols === null
    let pairThrough: number | null = null
    let previewRequested = false
    let factual: TimelineSnapshot | null = null
    let overlay: TimelineOverlay | null = null
    let overlayStarted = false
    let overlayFailure: { loading: boolean } | null = null
    let usedDayCache = cachedDay
    let gatewayRetries = 0
    let overlayRetries = 0
    const pairedWindow = (selectedSymbols === null || native) && endMs - startMs <= (native ? 31 : 30) * DAY_MS
    let fundingRetry: number | undefined
    const publish = () => {
      if (!factual || controller.signal.aborted) return
      if (aggregateDay) {
        const references = overlay?.theoretical ?? factual.theoretical
        if (pairThrough != null && (overlayFailure?.loading ?? references.some(row => row.loading))) {
          setPairPreviewUs(pairThrough)
          return
        }
        pairThrough = overlayFailure ? null : pairedDayThrough(references, factual.report.end_ts_us)
        setPairPreviewUs(null)
      }
      if (overlayFailure) {
        const { loading } = overlayFailure
        setTimeline({
          ...factual,
          theoretical: factual.theoretical.map(reference => ({
            ...reference, loading, unavailable_reason: loading ? '理论净值仍在加载，10 秒后自动重试' : '理论分析暂不可用，请稍后重试',
          })),
        })
        return
      }
      setTimeline(overlay ? {
        ...factual, theoretical: overlay.theoretical, execution_slippage: overlay.execution_slippage,
        generation_duration_ms: factual.generation_duration_ms + overlay.generation_duration_ms,
      } : factual)
    }
    const adjustRange = (references: TimelineSnapshot['theoretical']) => {
      const nextStart = references.some(reference => reference.points.length > 0) ? startMs
        : retainedQuickRangeStartMs(activeRange, startMs, endMs,
          references[0]?.available_from_us ?? null, references[0]?.execution_window_secs ?? 0)
      if (nextStart === startMs) return false
      setRetainedRangeAdjusted(true)
      setStartInput(toDatetimeLocal(nextStart))
      setStartMs(nextStart)
      return true
    }
    const loadOverlay = async () => {
      try {
        const next = await getTimelineOverlay({ ...request, ...overlayWindow(usedDayCache, factual?.report) }, pnlMode === 'account')
        if (controller.signal.aborted || adjustRange(next.theoretical)) return
        overlayRetries = 0
        overlayFailure = null
        overlay = next
        publish()
        const delay = overlayRetryMs(next.theoretical)
        if (delay !== null) retryTimer = window.setTimeout(() => void loadOverlay(), delay)
      } catch (reason) {
        if (controller.signal.aborted) return
        const gateway = theoryMode === true && reason instanceof ApiError && retryNavGateway(reason.status, overlayRetries)
        if (gateway) overlayRetries++
        const loading = gateway || (reason instanceof ApiError && (reason.historyLoading || reason.navPricing?.loading === true))
        // The overlay can fail before the factual response arrives.
        overlayFailure = { loading }
        publish()
        if (loading) retryTimer = window.setTimeout(() => void loadOverlay(), 10_000)
      }
    }
    const load = async () => {
      try {
        if (!factual && !overlayStarted && !cachedDay && theoryMode === true && activeRange === '1D' && selectedSymbols === null) {
          // A stale cache can still paint both lines while the selected
          // window refreshes. Keep it out of the new report and overlay.
          if (!previewRequested && cacheEnd != null && cacheEnd < endMs) {
            previewRequested = true
            const cached = await loadTimeline({ ...request, recentDay: true, includeTheoretical: true }).catch(() => null)
            if (controller.signal.aborted) return
            if (cached && cached.report.end_ts_us <= endMs * 1000) {
              pairThrough = pairedDayThrough(cached.theoretical, cached.report.end_ts_us)
              if (pairThrough != null) {
                setTimeline(cached)
                setPairPreviewUs(pairThrough)
                setTimelineLoading(false)
              }
            }
          }
          const status = await getKlineCacheStatus(controller.signal).catch(() => null)
          if (controller.signal.aborted) return
          const progress = initialTargetProgress(status?.target_history)
          setQueueNotice(progress ?? '正在加载账户净值，完成后自动显示')
          usedDayCache = progress !== null
        }
        const split = splitDayQuery(theoryMode === true, activeRange === '1D', selectedSymbols === null, usedDayCache)
        const paired = !split && pairedWindow && (!factual || native)
        const pending = loadTimeline({ ...request, recentDay: usedDayCache, includeTheoretical: paired })
        if (split && !overlayStarted) {
          overlayStarted = true
          void loadOverlay()
        }
        const next = await pending
        if (controller.signal.aborted || adjustRange(next.theoretical)) return
        setQueueNotice(null)
        gatewayRetries = 0
        factual = next
        if (paired) {
          overlay = {
            generated_at_us: next.generated_at_us,
            generation_duration_ms: 0,
            theoretical: next.theoretical,
            execution_slippage: next.execution_slippage,
          }
        }
        publish()
        setNavPricingLoading(false)
        setNavHistoryLoading(false)
        setTimelineError(null)
        const delay = overlayRetryMs(next.theoretical)
        if (!overlayStarted && (paired || !pairedWindow) && delay !== null) {
          overlayStarted = true
          if (paired) retryTimer = window.setTimeout(() => void loadOverlay(), delay)
          else void loadOverlay()
        }
        if (!usedDayCache && next.estimated_funding?.loading) fundingRetry = window.setTimeout(() => void load(), 10_000)
        else if (native && awaitingMinutePrices(next.report)) fundingRetry = window.setTimeout(() => void load(), 60_000)
      } catch (reason) {
        if (controller.signal.aborted) return
        if (aggregateDay && reason instanceof ApiError && (reason.status === 401 || reason.status === 403)) {
          pairThrough = null
          setPairPreviewUs(null)
          setTimeline(null)
        }
        if (theoryMode === true && reason instanceof ApiError && retryNavGateway(reason.status, gatewayRetries)) {
          gatewayRetries++
          setQueueNotice('网关暂未返回净值，10 秒后自动重试')
          fundingRetry = window.setTimeout(() => void load(), 10_000)
          return
        }
        if (reason instanceof ApiError && reason.historyLoading) {
          setNavHistoryLoading(true)
          setTimelineError(null)
          fundingRetry = window.setTimeout(() => void load(), 10_000)
          return
        }
        setQueueNotice(null)
        if (reason instanceof ApiError && reason.navPricing) {
          setNavPricingLoading(reason.navPricing.loading)
          const nextStart = native && reason.navPricing.loading ? startMs : retainedQuickRangeStartMs(activeRange, startMs, endMs,
            reason.navPricing.availableFromUs, 300)
          if (nextStart !== startMs) {
            setRetainedRangeAdjusted(true)
            setStartInput(toDatetimeLocal(nextStart))
            setStartMs(nextStart)
            return
          }
          if (reason.navPricing.loading) fundingRetry = window.setTimeout(() => void load(), 10_000)
        }
        setTimelineError(reason instanceof Error ? reason.message : String(reason))
      } finally {
        if (!controller.signal.aborted) setTimelineLoading(false)
      }
    }
    void load()
    return () => {
      controller.abort()
      window.clearTimeout(retryTimer)
      window.clearTimeout(fundingRetry)
    }
  }, [activeRange, cachedDay, endMs, native, pnlMode, scope, scopeReady, selectedSymbols, startMs, theoryMode, timelineRevision, timelineView])
  const availableSymbols = timeline?.report.available_symbols ?? []
  const availableStrategies = useMemo(() => activeNavStrategies(timeline), [timeline])
  const selectedSet = useMemo(
    () =>
      new Set(
        selectedSymbols ??
          timeline?.report.selected_symbols ??
          timeline?.report.available_symbols ??
          [],
      ),
    [selectedSymbols, timeline],
  )
  const visibleRows = useMemo(() => {
    const normalizedQuery = query.trim().toUpperCase()
    const rows = normalizedQuery
      ? (timeline?.report.symbols ?? []).filter((row) =>
          row.symbol.toUpperCase().includes(normalizedQuery),
        )
      : [...(timeline?.report.symbols ?? [])]
    return rows.sort(
      (left, right) =>
        Math.abs(right.nav_change_after_fee_quote) -
          Math.abs(left.nav_change_after_fee_quote) ||
        left.symbol.localeCompare(right.symbol),
    )
  }, [query, timeline])
  const selectedStrategySet = useMemo(
    () => new Set(availableStrategies.filter(name => selectedStrategies === null || selectedStrategies.includes(name))),
    [availableStrategies, selectedStrategies],
  )
  const estimate = timeline?.estimated_funding
  const strategyFunding = useMemo(
    () => new Map((estimate?.strategies ?? []).map((row) => [row.strategy, row])),
    [estimate],
  )
  const visibleStrategyPoints = useMemo(
    () =>
      (timeline?.report.strategy_points ?? [])
        .filter((strategy) => selectedStrategySet.has(strategy.strategy))
        .sort((left, right) => {
          const value = (row: typeof left) => {
            const funding = strategyFunding.get(row.strategy)
            if (chartMode === 'strategyFunding') return funding?.income_quote ?? 0
            return (feeMode === 'after' ? funding?.total_nav_after_fee_quote : funding?.total_nav_before_fee_quote) ?? navValue(row.summary, feeMode)
          }
          return Math.abs(value(right)) - Math.abs(value(left)) || left.strategy.localeCompare(right.strategy)
        }),
    [selectedStrategySet, timeline, strategyFunding, chartMode, feeMode],
  )
  useEffect(() => {
    if (chartMode === 'sectors' && !native) setChartMode('portfolio')
    if (scopeReady && !canCompareTwap) {
      focusComparison.current = false
      setTwapRequested(false)
    }
  }, [chartMode, native, scopeReady, canCompareTwap])
  // The sector view's symbol curves are the server's sector sums.
  const curveSymbolPoints = timeline?.report.symbol_points ?? []
  const noSymbolsSelected = selectedSymbols?.length === 0
  const noStrategiesSelected = selectedStrategySet.size === 0
  const displayed = displayedFunding(pnlMode, timeline?.funding, estimate)
  const usesEstimatedFunding = displayed.kind === 'estimated'
  const fundingValue = displayed.value
  const fundingIncome = displayed.income
  const hasFunding = displayed.kind !== 'unavailable'
  const settlement = native && selectedSymbols === null ? timeline?.report.settlement : null
  const account = scopeAccount
  const strategyChart = chartMode === 'strategies' || chartMode === 'strategyFunding'
  // Paper accounts never trade: their NAV is theoretical TWAP/VWAP execution.
  const paper = account?.kind === 'paper'
  const strategyReference = timeline?.theoretical[0]?.execution_model === 'strategy_twap' ? timeline.theoretical[0] : null
  const twapRows = strategyReference?.strategies ?? []
  const twapWindows = strategyTwapWindows(twapRows)
  useEffect(() => {
    if (!focusComparison.current || chartMode !== 'strategyTwap' || !timeline) return
    focusComparison.current = false
    document.getElementById('chart-title')?.scrollIntoView({ block: 'start' })
  }, [chartMode, timeline])
  const fundingLabel = (key: NavSeriesKey) => {
    const label = navSeriesLabel(key, referenceForSeries(key, timeline?.theoretical)?.execution_model, native, paper)
    return usesEstimatedFunding ? label.replace('Funding', '估算 Funding').replace('funding', '估算 funding') : label
  }
  const availableSeries = (key: NavSeriesKey) => {
    // Crypto paper: only theoretical curves. Domestic paper: the account curve
    // itself is the simulation, labelled as such.
    if (paper && !native && !key.startsWith('theoretical_')) return false
    if (key === 'interest_cny' || key === 'fee_rebate_cny') {
      return pnlMode === 'account' && Boolean(settlement?.days.length)
    }
    if (key.startsWith('theoretical_')) {
      if (strategyReference) return key === strategyTheoryKey(feeMode)
      const reference = referenceForSeries(key, timeline?.theoretical)
      if (native) return Boolean(reference?.points.length)
      if (!key.startsWith('theoretical_nav_')) return Boolean(reference)
    }
    return hasFunding || (key !== 'funding_income_quote' && !key.startsWith('total_nav_'))
  }
  const portfolioSeriesOptions = (native
    ? domesticSeriesOptions
    : selectedSymbols === null
      ? seriesOptions
      : seriesOptions.filter((key) => !key.startsWith('theoretical_'))
  ).filter(availableSeries)
  const selectedPortfolioSeries = visibleSeries.filter((key) => portfolioSeriesOptions.includes(key))
  const portfolioVisibleSeries = paper && selectedPortfolioSeries.length === 0
    ? portfolioSeriesOptions
    : selectedPortfolioSeries
  const chartComparisonEndUs = timeline && chartMode === 'portfolio' && !noSymbolsSelected
    ? portfolioComparisonEndUs(timeline.report.points, portfolioVisibleSeries, timeline.theoretical)
    : null
  const totals = noSymbolsSelected
    ? ZERO_TOTALS
    : (timeline?.report.summary ?? null)
  const leverageEquityQuote = useMemo(() => {
    const accounts = (dashboard?.accounts ?? []).filter(
      (account) =>
        account.enabled &&
        account.source_id === scope &&
        (account.execution_sources?.length ? account.execution_sources.every(leg => (timeline?.report.selected_source_ids ?? []).includes(leg.source_id)) : (timeline?.report.selected_source_ids ?? []).includes(account.source_id)),
    )
    let equity = 0
    for (const account of accounts) {
      const value = liveAccountEquity(account)
      if (account.live_equity_status !== 'ok' || value == null || !Number.isFinite(value) || value <= 0) return null
      equity += value
    }
    return equity > 0 ? equity : null
  }, [dashboard, scope, timeline])
  const effectiveStartMs = dashboard
    ? scopeStartMs(dashboard, scope, endMs ?? serverClock.now(), pnlMode)
    : 0

  function applyRange() {
    if (!dashboard) return
    const nextStart = fromDatetimeLocal(startInput)
    const nextEnd = fromDatetimeLocal(endInput)
    const earliest = scopeStartMs(dashboard, scope, nextEnd, pnlMode)
    if (
      !Number.isFinite(nextStart) ||
      !Number.isFinite(nextEnd) ||
      nextStart < earliest ||
      nextEnd < nextStart
    ) {
      setTimelineError('时间范围无效')
      return
    }
    setActiveRange(null)
    setRetainedRangeAdjusted(false)
    setStartMs(nextStart)
    setEndMs(nextEnd)
  }

  function applyQuickRange(
    key: QuickRange,
    nextScope = scope,
    endOverride?: number,
    mode = pnlMode,
  ) {
    if (!dashboard) return
    const parsedEnd = fromDatetimeLocal(endInput)
    const aggregateDay = key === '1D' && selectedSymbols === null
      && dashboard.accounts?.find(row => row.source_id === nextScope)?.strategy_twap_enabled === true
    const nextEnd = (key === '1D' && selectedSymbols === null ? recentDayEndMs(dashboard, nextScope, mode) : undefined)
      ?? (aggregateDay ? dayQueryEndMs(endOverride ?? serverClock.now(), true)
        : endOverride ?? (Number.isFinite(parsedEnd) ? parsedEnd : serverClock.now()))
    const earliest = scopeStartMs(dashboard, nextScope, nextEnd, mode)
    const days = rangeOptions.find((option) => option.key === key)?.days ?? null
    const requestedStart =
      days === null
        ? earliest
        : Math.max(earliest, nextEnd - days * DAY_MS)
    const nextStart = retainedQuickRangeStartMs(
      key,
      requestedStart,
      nextEnd,
      timeline?.theoretical[0]?.available_from_us ?? null,
      timeline?.theoretical[0]?.execution_window_secs ?? 0,
    )
    setActiveRange(key)
    setRetainedRangeAdjusted(nextStart !== requestedStart)
    setStartInput(toDatetimeLocal(nextStart))
    setEndInput(toDatetimeLocal(nextEnd))
    setStartMs(nextStart)
    setEndMs(nextEnd)
  }

  function selectScope(nextScope: string) {
    if (nextScope === scope || !dashboard) return
    const nextMode = defaultPnlMode(dashboard, nextScope)
    setScope(nextScope)
    setPnlMode(nextMode)
    setChartMode('portfolio')
    const url = new URL(window.location.href)
    url.searchParams.set('source', nextScope)
    window.history.replaceState(null, '', `${url.pathname}${url.search}${url.hash}`)
    setSelectedSymbols(null)
    setSelectedStrategies(null)
    setTimeline(null)
    if (endMs === null) return
    if (activeRange) {
      applyQuickRange(activeRange, nextScope, undefined, nextMode)
      return
    }
    const earliest = scopeStartMs(dashboard, nextScope, endMs, nextMode)
    if (startMs === null || startMs < earliest) {
      setStartInput(toDatetimeLocal(earliest))
      setStartMs(earliest)
    }
  }

  function openStrategyTwap() {
    if (pnlMode !== 'strategy') {
      setPnlMode('strategy')
      setTimeline(null)
      setSelectedStrategies(null)
    }
    setTwapRequested(true)
  }

  function selectPnlMode(nextMode: PnlMode) {
    if (nextMode === pnlMode) return
    setPnlMode(nextMode)
    setTimeline(null)
    setSelectedStrategies(null)
    setChartMode(nextMode === 'account' ? 'portfolio' : 'strategies')
    if (!dashboard) return
    applyQuickRange(DEFAULT_QUICK_RANGE, scope, undefined, nextMode)
  }

  function toggleSymbol(symbol: string) {
    if (selectedSymbols === null) {
      setSelectedSymbols(availableSymbols.filter((item) => item !== symbol))
      return
    }
    const next = selectedSymbols.includes(symbol)
      ? selectedSymbols.filter((item) => item !== symbol)
      : [...selectedSymbols, symbol].sort()
    setSelectedSymbols(next.length === availableSymbols.length ? null : next)
  }

  function toggleSeries(key: NavSeriesKey) {
    setVisibleSeries((current) => {
      if (current.includes(key)) {
        return current.length === 1
          ? current
          : current.filter((item) => item !== key)
      }
      return [...current, key]
    })
  }

  function toggleStrategy(strategy: string) {
    if (selectedStrategies === null) {
      setSelectedStrategies(availableStrategies.filter((item) => item !== strategy))
      return
    }
    const current = [...selectedStrategySet]
    const next = current.includes(strategy)
      ? current.filter((item) => item !== strategy)
      : [...current, strategy].sort()
    setSelectedStrategies(next.length === availableStrategies.length ? null : next)
  }

  async function manualRefresh() {
    await refreshDashboard(undefined, true)
    if (activeRange) applyQuickRange(activeRange, scope, serverClock.now())
    if (!activeRange || cachedDay) {
      setTimelineRevision((current) => current + 1)
    }
  }

  if (loading && !dashboard) return <LoadingScreen />

  return (
    <AppShell
      active="manager"
      title="CTA NAV"
      subtitle="CTA 账户净值"
      icon={Activity}
      className="max-w-[1240px] px-5 sm:px-6"
      actions={
        <div className="flex items-center gap-3 rounded-xl border border-border-soft bg-canvas/80 px-3 py-2">
          <span
            className={`h-2 w-2 shrink-0 rounded-full ${
              health?.status === 'ok' && !navHistoryLoading ? 'bg-emerald-500' : error || health?.status === 'degraded' ? 'bg-amber-500' : 'bg-slate-400'
            }`}
          />
          <div className="hidden min-w-0 sm:block">
            <p className="text-xs font-medium text-ink">
              {navHistoryLoading || health?.status === 'loading' ? '净值加载中' : health ? health.status === 'ok' ? '运行正常' : '数据延迟' : error ? '连接失败' : '检查中'}
            </p>
            <time className="text-[11px] text-subtle">
              {timestampUs(
                timeline?.generated_at_us ?? dashboard?.generated_at_us ?? null,
              )}
            </time>
          </div>
          <button
            type="button"
            className="grid h-9 w-9 place-items-center rounded-lg border border-border bg-surface text-muted transition-colors hover:border-brand-ring hover:text-brand disabled:opacity-50"
            title="刷新数据"
            aria-label="刷新数据"
            disabled={refreshing}
            onClick={() => void manualRefresh()}
          >
            <RefreshCw size={16} className={refreshing ? 'animate-spin-slow' : ''} />
          </button>
        </div>
      }
    >
        {error && <div className="error-banner">数据请求失败：{error}</div>}
        {navHistoryLoading && <div className="chart-notice" role="status">净值历史正在后台加载，完成后自动显示。</div>}
        {timelineError && (
          <div className={navPricingLoading ? 'chart-notice' : 'error-banner'} role="status">
            {navPricingLoading ? '' : '净值重算失败：'}{timelineError}
          </div>
        )}
        {health?.last_refresh_error && (
          <div className="warning-banner">
            最近一次服务端重算失败，当前显示上一份有效数据
          </div>
        )}

        <section className="pnl-toolbar" aria-label="净值查询范围">
          <div className="date-range">
            <CalendarRange size={18} />
            <label>
              <span>开始</span>
              <input
                type="datetime-local"
                step="0.001"
                value={startInput}
                min={effectiveStartMs ? toDatetimeLocal(effectiveStartMs) : undefined}
                max={endInput}
                onChange={(event) => setStartInput(event.target.value)}
              />
            </label>
            <span className="range-separator">至</span>
            <label>
              <span>结束</span>
              <input
                type="datetime-local"
                step="0.001"
                value={endInput}
                min={startInput}
                onChange={(event) => setEndInput(event.target.value)}
              />
            </label>
            <button className="refresh-button" type="button" onClick={applyRange}>
              <RefreshCw size={15} />
              查询
            </button>
          </div>
          <div className="segmented segmented--compact" aria-label="快捷时间范围">
            {rangeOptions.map((option) => (
              <button
                key={option.key}
                type="button"
                className={activeRange === option.key ? 'is-active' : ''}
                onClick={() => applyQuickRange(option.key)}
              >
                {option.key}
              </button>
            ))}
          </div>
          <div className="segmented segmented--compact" aria-label="净值口径">
            <button
              type="button"
              className={pnlMode === 'strategy' ? 'is-active' : ''}
              onClick={() => selectPnlMode('strategy')}
            >
              策略归因
            </button>
            <button
              type="button"
              className={pnlMode === 'account' ? 'is-active' : ''}
              onClick={() => selectPnlMode('account')}
            >
              账户综合 PnL
            </button>
          </div>
        </section>

        {scopeAccount && theoryMode != null && (
          <div className="my-3">
            <TheoryMode key={scope} account={scopeAccount} onChange={(id, enabled) => {
              setDashboard(current => withTheoryMode(current, id, enabled))
            }} />
          </div>
        )}

        {!native && retainedRangeAdjusted && startMs != null && (
          <div className="chart-notice" role="status">
            30D 已按当前可查询范围对齐，实际与理论净值均从 {timestampUs(startMs * 1_000)} 计算。
          </div>
        )}

        <section className="overview" aria-labelledby="overview-title">
          <div className="section-heading">
            <div>
              <p className="eyebrow">ACCOUNT</p>
              <h2 id="overview-title">
                {selectedSource?.account ?? '暂无可查看账户'}
              </h2>
            </div>
            {!native && <div className="control-row">
              <div className="segmented segmented--compact" aria-label="费率口径">
                <button
                  type="button"
                  className={feeMode === 'after' ? 'is-active' : ''}
                  onClick={() => setFeeMode('after')}
                >
                  费后
                </button>
                <button
                  type="button"
                  className={feeMode === 'before' ? 'is-active' : ''}
                  onClick={() => setFeeMode('before')}
                >
                  费前
                </button>
              </div>
            </div>}
          </div>

          <div className="segmented segmented--accounts" role="group" aria-label="账户范围">
            {dashboard?.report.sources.map((source) => (
              <button
                type="button"
                className={scope === source.source_id ? 'is-active' : ''}
                aria-pressed={scope === source.source_id}
                key={source.source_id}
                onClick={() => selectScope(source.source_id)}
              >
                {source.account}
              </button>
            ))}
          </div>

          <div className={`summary-strip${hasFunding ? ' summary-strip--funding' : ''}`}>
            <SummaryItem
              icon={<Sigma size={18} />}
              currency={currency}
              label={hasFunding ? (usesEstimatedFunding ? '区间净值变化（含估算 funding）' : '区间总体净值变化（含 funding）') : '区间净值变化'}
              value={noSymbolsSelected ? 0 : hasFunding && fundingValue
                ? (feeMode === 'after' ? fundingValue.total_nav_after_fee_quote : fundingValue.total_nav_before_fee_quote)
                : totals ? navValue(totals, feeMode) : null}
              signed
            />
            <SummaryItem
              icon={<WalletCards size={18} />}
              currency={currency}
              label="区间已实现"
              value={totals ? realizedValue(totals, feeMode) : null}
              signed
            />
            <SummaryItem
              icon={<Activity size={18} />}
              currency={currency}
              label="区间浮动盈亏"
              value={totals?.floating_pnl_quote ?? null}
              signed
            />
            <SummaryItem
              icon={<Coins size={18} />}
              currency={currency}
              label={native ? '区间手续费' : '区间估算手续费'}
              value={totals?.estimated_trading_fee_quote ?? null}
            />
            <SummaryItem
              icon={<Database size={18} />}
              currency={currency}
              label="区间成交额"
              value={totals?.volume_quote ?? null}
            />
            {hasFunding && (
              <SummaryItem
                icon={<Coins size={18} />}
                currency={currency}
                label={usesEstimatedFunding ? "区间估算 Funding" : "区间 Funding（资金费）"}
                value={noSymbolsSelected ? 0 : fundingIncome ?? null}
                signed
              />
            )}
          </div>
        </section>

        {native && selectedSymbols === null && (settlement || account?.settlement_archive) && <SettlementIncomePanel
          value={settlement} archive={account?.settlement_archive} accountNav={pnlMode === 'account'}
        />}
        {native ? <NativeCommissionAnalysis
          evidence={noSymbolsSelected ? undefined : timeline?.report.fee_evidence}
          funds={account?.account_funds}
        /> : dashboard && <LiquidityExecutionAnalysis totals={totals ?? ZERO_TOTALS} />}
        {!noSymbolsSelected && timeline?.execution_slippage.map((value, index) => <ExecutionSlippagePanel key={index} value={value} model={timeline.theoretical[index]?.execution_model} />)}
        {!native && !noSymbolsSelected && <FundingPanel value={timeline?.funding} accountTotals={pnlMode === 'account'} selectedForNav={displayed.kind === 'actual'} />}
        {!native && !noSymbolsSelected && <FundingEstimatePanel value={estimate} />}

        <section className="chart-section" aria-labelledby="chart-title">
          <div className="panel-heading pnl-chart-header">
            <div>
              <p className="eyebrow">NAV TIMELINE</p>
              <h2 id="chart-title">{chartMode === 'strategyTwap' ? '分策略理论与实际净值' : chartMode === 'strategyFunding' ? '策略 Funding（累计估算资金费）' : '收益曲线'}</h2>
            </div>
            <div className={canCompareTwap ? 'chart-controls has-twap' : 'chart-controls'}>
              <div className="segmented segmented--compact" aria-label="曲线视图">
                <button
                  type="button"
                  className={chartMode === 'portfolio' ? 'is-active' : ''}
                  onClick={() => setChartMode('portfolio')}
                >
                  组合
                </button>
                <button
                  type="button"
                  className={chartMode === 'symbols' ? 'is-active' : ''}
                  onClick={() => setChartMode('symbols')}
                >
                  分合约
                </button>
                {native && <button
                  type="button"
                  className={chartMode === 'sectors' ? 'is-active' : ''}
                  onClick={() => setChartMode('sectors')}
                >
                  分板块
                </button>}
                <button
                  type="button"
                  className={
                    pnlMode === 'strategy' && chartMode === 'strategies'
                      ? 'is-active'
                      : ''
                  }
                  onClick={() => {
                    selectPnlMode('strategy')
                    setChartMode('strategies')
                  }}
                >
                  分策略 PnL
                </button>
                {canCompareTwap && (
                  <button
                    type="button"
                    className={chartMode === 'strategyTwap' ? 'is-active' : ''}
                    aria-pressed={chartMode === 'strategyTwap'}
                    onClick={openStrategyTwap}
                  >
                    分策略 TWAP
                  </button>
                )}
                {!native && <button
                  type="button"
                  className={pnlMode === 'strategy' && chartMode === 'strategyFunding' ? 'is-active' : ''}
                  onClick={() => {
                    selectPnlMode('strategy')
                    setChartMode('strategyFunding')
                  }}
                >
                  策略 Funding
                </button>}
              </div>
              {chartMode === 'symbols' && (
                <span className="symbol-series-count">
                  {selectedSet.size} 条合约曲线
                </span>
              )}
              {chartMode === 'sectors' && (
                <span className="symbol-series-count">
                  {curveSymbolPoints.length} 条板块曲线
                </span>
              )}
              {pnlMode === 'strategy' && strategyChart && (
                <span className="symbol-series-count">
                  {selectedStrategySet.size} 条策略曲线
                </span>
              )}
            </div>
          </div>
          {chartMode === 'strategyFunding' && <p className="chart-notice">每条曲线单独展示一个策略的累计估算 Funding，正数为收入、负数为支出。零线便于观察资金费是否相抵；可在右侧单独选择策略。</p>}
          {chartMode === 'strategyFunding' && estimate?.income_quote == null && <p className="chart-notice" role="status">{estimate?.unavailable_reason ?? '正在加载策略估算 Funding'}</p>}
          {timeline?.report.valuation === 'quantity_fifo_closed_1m_window_delta' && (
            <p className="chart-notice">实际持仓按已完成的 1 分钟收盘价估值；成交价格、数量和交易费按真实成交计算。</p>
          )}
          {timeline?.report.valuation === 'quantity_fifo_window_delta' && (
            <p className="chart-notice">当前区间使用本地成交历史重建：已实现盈亏、数量和手续费按真实成交计算；浮盈及总净值按各合约最近成交价估值，不代表分钟市价。超出 K 线保留范围时，理论净值与滑点不可用。</p>
          )}
          {pairPreviewUs != null && timeline && (
            <div className="chart-notice" role="status">
              {timelineError ? '更新未完成' : '正在刷新'}，当前显示上次缓存的实际与理论净值，对比截至 {timestampUs(chartComparisonEndUs ?? pairPreviewUs)}。
            </div>
          )}
          {strategyReference && chartMode === 'portfolio' && !noSymbolsSelected && (
            <div className="strategy-twap-summary">
              <strong>分策略 TWAP 汇总</strong>
              {twapWindows && <span>{twapWindows}</span>}
              <span>按各策略当前模板回算，合计为一条{feeMode === 'after' ? '费后' : '费前'}理论净值曲线</span>
              {canCompareTwap && twapRows.length > 0 && <button type="button" onClick={openStrategyTwap}>
                查看 {twapRows.length} 个策略对比 →
              </button>}
            </div>
          )}
          {timeline?.theoretical.map((reference, index) => (reference.unavailable_reason || reference.loading) && (
            <div key={index} className="chart-notice" role="status">
              {theoreticalExecutionLabel(reference.execution_model)} · {reference.unavailable_reason ?? '加载中'}
            </div>
          ))}
          {timeline?.theoretical.map((reference, index) => (reference.provisional_window_count ?? 0) > 0 && reference.latest_point_ts_us != null && (
            <div key={index} className="chart-notice" role="status">
              <strong>TWAP 暂估</strong> · 截至 {timestampUs(reference.latest_point_ts_us)}，{reference.provisional_window_count} 个执行窗口按已收盘分钟占计划时长的比例计入数量和手续费。行情补齐后自动校正。
            </div>
          ))}
          {timeline?.theoretical[0]?.latest_point_ts_us != null && !timeline.theoretical[0].loading && timeline.theoretical[0].execution_model !== 'strategy_twap' && timeline.theoretical[0].latest_point_ts_us < timeline.report.end_ts_us && (
            <div className="chart-notice" role="status">{theoreticalExecutionLabel(timeline.theoretical[0].execution_model)} 等待完整执行窗口（最长 {timeline.theoretical[0].execution_window_secs / 60} 分钟），该参考曲线截至 {timestampUs(timeline.theoretical[0].latest_point_ts_us)}。</div>
          )}
          {chartComparisonEndUs != null && timeline && chartComparisonEndUs < timeline.report.end_ts_us && (
            <div className="chart-notice" role="status">理论与实际曲线对比截至 {timestampUs(chartComparisonEndUs)}（两条曲线最后的共同时间点），图中实际曲线同步截止；区间最新实际值见上方汇总。</div>
          )}
          {Boolean(timeline?.theoretical[0]?.zero_volume_skipped_sample_count) && <div className="chart-notice" role="status">跳过 {timeline?.theoretical[0]?.zero_volume_skipped_sample_count} 个无成交分钟样本，{timeline?.theoretical[0]?.execution_model === 'vwap3m' ? '其余分钟按市场成交量占比分配理论数量。' : '其余分钟按账户理论执行规则分配数量。'}</div>}
          {timeline?.theoretical[0]?.execution_model === 'strategy_twap' && Boolean(timeline.theoretical[0].zero_volume_fallback_sample_count) && (
            <div className="chart-notice" role="status">部分策略的执行窗口全部无成交，使用对应分钟的收盘价定价。</div>
          )}
          {timeline?.theoretical[0]?.execution_model === 'twap5m' && Boolean(timeline?.theoretical[0]?.zero_volume_fallback_sample_count) && (
            <div className="chart-notice" role="status">{integer((timeline?.theoretical[0]?.zero_volume_fallback_sample_count ?? 0) / 5)} 个目标的五分钟全部无成交，使用收盘价定价。</div>
          )}
          {chartMode === 'strategyTwap' && selectedSymbols !== null && (
            <div className="strategy-twap-summary">
              <span>分策略 TWAP 需要全部合约的目标与成交记录。</span>
              <button type="button" onClick={() => setSelectedSymbols(null)}>恢复全部合约并查看</button>
            </div>
          )}
          {chartMode === 'strategyTwap' && selectedSymbols === null && !twapRows.length && (
            <div className="chart-notice" role="status">
              {queueNotice ?? (timelineLoading || navHistoryLoading || navPricingLoading || strategyReference?.loading
                ? '正在加载分策略 TWAP，完成后自动显示'
                : '当前区间没有可展示的分策略 TWAP 数据')}
            </div>
          )}
          {chartMode !== 'strategyTwap' && <div className="chart-body has-picker">
            <div className="chart-stage">
              {timeline &&
                !noSymbolsSelected &&
                !(strategyChart && noStrategiesSelected) && (
                <NavTimelineChart
                  points={timeline.report.points}
                  theoretical={timeline.theoretical}
                  fundingPoints={fundingValue?.points}
                  settlement={settlement ?? undefined}
                  fundingIsEstimate={usesEstimatedFunding}
                  strategyFunding={estimate?.strategies}
                  symbolPoints={curveSymbolPoints}
                  strategyPoints={visibleStrategyPoints}
                  visibleSeries={portfolioVisibleSeries}
                  mode={chartMode === 'sectors' ? 'symbols' : chartMode}
                  feeMode={feeMode}
                  native={native}
                  paper={paper}
                  tradingSegments={native ? timeline.report.trading_segments_ms : undefined}
                />
              )}
              {noSymbolsSelected && (
                <div className="chart-empty">当前未选择合约</div>
              )}
              {!noSymbolsSelected &&
                strategyChart &&
                noStrategiesSelected && (
                  <div className="chart-empty">当前未选择策略</div>
                )}
              {!timeline && !timelineLoading && !queueNotice && !navPricingLoading && !navHistoryLoading && (!cachedDay || timelineError) && (
                <div className="chart-empty">暂无净值时间线</div>
              )}
              {(timelineLoading || ((queueNotice || navPricingLoading || navHistoryLoading || (cachedDay && !timelineError)) && !timeline)) && (
                <div className="chart-loading">
                  <LoaderCircle size={20} />
                  <span role="status">{queueNotice ?? (cachedDay ? '加载 1D 缓存' : navHistoryLoading ? '加载净值历史' : navPricingLoading ? '补齐分钟估值价' : '计算中')}</span>
                </div>
              )}
            </div>
            {chartMode === 'portfolio' ? (
              <aside className="symbol-curve-picker" aria-label="净值曲线选择">
                <div className="symbol-curve-picker__header">
                  <strong>PNL</strong>
                </div>
                <div className="symbol-curve-picker__list">
                  {portfolioSeriesOptions.map((key) => (
                    <label key={key}>
                      <input
                        type="checkbox"
                        checked={visibleSeries.includes(key)}
                        onChange={() => toggleSeries(key)}
                      />
                      <span
                        className="series-swatch"
                        style={{ backgroundColor: navSeriesMeta[key].color }}
                      />
                      <span>{fundingLabel(key)}</span>
                    </label>
                  ))}
                </div>
              </aside>
            ) : chartMode === 'symbols' ? (
              <aside className="symbol-curve-picker" aria-label="分合约曲线选择">
                <div className="symbol-curve-picker__header">
                  <strong>合约</strong>
                  <div className="symbol-curve-picker__actions">
                    <button
                      type="button"
                      onClick={() => setSelectedSymbols(null)}
                      disabled={selectedSymbols === null}
                    >
                      全选
                    </button>
                    <button
                      type="button"
                      onClick={() => setSelectedSymbols([])}
                      disabled={noSymbolsSelected}
                    >
                      全不选
                    </button>
                  </div>
                </div>
                <div className="symbol-curve-picker__list">
                  {availableSymbols.map((symbol) => (
                    <label key={symbol}>
                      <input
                        type="checkbox"
                        checked={selectedSet.has(symbol)}
                        onChange={() => toggleSymbol(symbol)}
                      />
                      <ContractName market={symbol} />
                    </label>
                  ))}
                </div>
              </aside>
            ) : chartMode === 'sectors' ? (
              <aside className="symbol-curve-picker" aria-label="分板块汇总">
                <div className="symbol-curve-picker__header">
                  <strong>板块</strong>
                </div>
                <div className="symbol-curve-picker__list">
                  {curveSymbolPoints.map((curve) => {
                    const last = curve.points[curve.points.length - 1]
                    const value = last ? (feeMode === 'after' ? last.nav_change_after_fee_quote : last.nav_change_before_fee_quote) : 0
                    return (
                      <label key={curve.symbol}>
                        <span>{curve.symbol}</span>
                        <span style={{ marginLeft: 'auto' }}>{integer(value)}</span>
                      </label>
                    )
                  })}
                </div>
                <p className="chart-notice">按「分合约」中选中的合约汇总；全商品为化工、黑色、有色、油脂、贵金属、橡胶、硅之和，表外品种计入其他。</p>
              </aside>
            ) : (
              <aside className="symbol-curve-picker" aria-label="分策略曲线选择">
                <div className="symbol-curve-picker__header">
                  <strong>策略</strong>
                  <div className="symbol-curve-picker__actions">
                    <button
                      type="button"
                      onClick={() => setSelectedStrategies(null)}
                      disabled={selectedStrategies === null}
                    >
                      全选
                    </button>
                    <button
                      type="button"
                      onClick={() => setSelectedStrategies([])}
                      disabled={noStrategiesSelected}
                    >
                      全不选
                    </button>
                  </div>
                </div>
                <div className="symbol-curve-picker__list">
                  {availableStrategies.map((strategy) => (
                    <label key={strategy} title={strategy}>
                      <input
                        type="checkbox"
                        checked={selectedStrategySet.has(strategy)}
                        onChange={() => toggleStrategy(strategy)}
                      />
                      <span>{strategyLabel(strategy)}</span>
                    </label>
                  ))}
                </div>
              </aside>
            )}
          </div>}
          {timeline && chartMode !== 'strategyTwap' && (
            <div className="chart-foot">
              <span>
                <Database size={13} />
                {integer(noSymbolsSelected ? 0 : timeline.report.summary.fill_count)} fills
              </span>
              <span>
                {integer(
                  noSymbolsSelected
                    ? 0
                    : chartMode === 'portfolio'
                      ? timeline.report.points.length
                      : chartMode === 'symbols' || chartMode === 'sectors'
                        ? curveSymbolPoints.reduce(
                            (count, item) => count + item.points.length,
                            0,
                          )
                        : visibleStrategyPoints.reduce(
                            (count, item) => count + item.points.length,
                            0,
                          ),
                )}{' '}
                15min ticks
              </span>
              <span>
                {chartMode === 'strategies'
                  ? `${selectedStrategySet.size} strategies`
                  : `${noSymbolsSelected ? 0 : selectedSet.size} symbols`}
              </span>
              <span>{timeline.generation_duration_ms} ms</span>
              {timeline.report.sampled && <span>sampled</span>}
            </div>
          )}
          {(chartMode === 'strategyTwap' || chartMode === 'strategies') && selectedSymbols === null && twapRows.length > 0 && (
            <StrategyTwapPanel rows={twapRows} feeMode={feeMode} key={scope} embedded={chartMode === 'strategyTwap'} />
          )}
        </section>

        <section className="chart-section" aria-labelledby="position-chart-title">
          <div className="panel-heading pnl-chart-header">
            <div>
              <p className="eyebrow">POSITION / LEVERAGE</p>
              <h2 id="position-chart-title">仓位与杠杆率</h2>
            </div>
            <span className="symbol-series-count">
              {chartMode === 'symbols' ? '分合约净仓位' : chartMode === 'sectors' ? '分板块净仓位' : '组合仓位'}
              {leverageEquityQuote === null ? '，权益不可用' : ''}
            </span>
          </div>
          <div className="chart-body">
            <div className="chart-stage">
              {timeline && !noSymbolsSelected && (
                <PositionLeverageChart
                  points={timeline.report.points}
                  symbolPoints={curveSymbolPoints}
                  mode={chartMode === 'symbols' || chartMode === 'sectors' ? 'symbols' : 'portfolio'}
                  equityQuote={leverageEquityQuote}
                  currency={currency}
                />
              )}
              {noSymbolsSelected && <div className="chart-empty">当前未选择合约</div>}
              {!timeline && !timelineLoading && !queueNotice && <div className="chart-empty">暂无仓位时间线</div>}
              {(timelineLoading || (queueNotice && !timeline)) && (
                <div className="chart-loading">
                  <LoaderCircle size={20} />
                  <span>{queueNotice ?? '计算中'}</span>
                </div>
              )}
            </div>
          </div>
        </section>

        {pnlMode === 'strategy' && (
          <section className="strategy-section" aria-labelledby="strategies-title">
          <div className="panel-heading">
            <div>
              <p className="eyebrow">STRATEGY ATTRIBUTION</p>
              <h2 id="strategies-title">策略盈亏</h2>
            </div>
            <span className="generation-time">
              {visibleStrategyPoints.length} / {availableStrategies.length} strategies
            </span>
          </div>
          {estimate?.income_quote != null && <p className="chart-notice">策略净值默认包含估算 Funding；资金费单列，并可在「策略 Funding」视图查看独立曲线。未归属仓位单独核算。</p>}
          <div className="table-wrap">
            <table className="strategy-table">
              <thead>
                <tr>
                  <th>策略</th>
                  {!native && <>
                    <th className="numeric">估算 Funding</th>
                    <th className="numeric">净值变化（含估算 Funding）</th>
                  </>}
                  <th className="numeric">成交</th>
                  {!native && <>
                    <th className="numeric">Maker 笔 / 额</th>
                    <th className="numeric">Taker 笔 / 额</th>
                    <th className="numeric">未判定 笔 / 额</th>
                  </>}
                  <th className="numeric">持仓合约</th>
                  <th className="numeric">期末总敞口</th>
                  <th className="numeric">区间已实现</th>
                  <th className="numeric">区间浮动盈亏</th>
                  <th className="numeric">区间手续费</th>
                  <th className="numeric">订单净值变化</th>
                </tr>
              </thead>
              <tbody>
                {visibleStrategyPoints.map((strategy) => {
                  const funding = strategyFunding.get(strategy.strategy)
                  const totalNav = feeMode === 'after' ? funding?.total_nav_after_fee_quote : funding?.total_nav_before_fee_quote
                  return (
                  <tr key={strategy.strategy}>
                    <td className="strategy-cell" title={strategy.strategy}>
                      <strong>{strategyLabel(strategy.strategy)}</strong>
                      {strategyLabel(strategy.strategy) !== strategy.strategy && (
                        <code>{strategy.strategy}</code>
                      )}
                    </td>
                    {!native && <>
                      <td className={`numeric mono ${signedClass(funding?.income_quote ?? 0)}`} title={funding && Object.entries(funding.income_by_asset).map(([asset, value]) => `${asset} ${fundingMoney(value)}`).join(' / ')}>
                        {funding ? fundingMoney(funding.income_quote) : '—'}
                      </td>
                      <td className={`numeric mono nav-cell ${signedClass(totalNav ?? 0)}`}>
                        {totalNav == null ? '—' : money(totalNav)}
                      </td>
                    </>}
                    <td className="numeric mono">
                      {integer(strategy.summary.fill_count)}
                    </td>
                    {!native && <>
                      <LiquidityTableCell
                        count={strategy.summary.maker_fill_count}
                        volume={strategy.summary.maker_volume_quote}
                      />
                      <LiquidityTableCell
                        count={strategy.summary.taker_fill_count}
                        volume={strategy.summary.taker_volume_quote}
                      />
                      <LiquidityTableCell
                        count={strategy.summary.unknown_liquidity_fill_count}
                        volume={strategy.summary.unknown_liquidity_volume_quote}
                      />
                    </>}
                    <td className="numeric mono">{integer(strategy.symbol_count)}</td>
                    <td className="numeric mono">
                      {money(strategy.gross_position_value_quote)}
                    </td>
                    <td
                      className={`numeric mono ${signedClass(
                        realizedValue(strategy.summary, feeMode),
                      )}`}
                    >
                      {money(realizedValue(strategy.summary, feeMode))}
                    </td>
                    <td
                      className={`numeric mono ${signedClass(
                        strategy.summary.floating_pnl_quote,
                      )}`}
                    >
                      {money(strategy.summary.floating_pnl_quote)}
                    </td>
                    <td className="numeric mono">
                      {money(strategy.summary.estimated_trading_fee_quote)}
                    </td>
                    <td
                      className={`numeric mono ${signedClass(
                        navValue(strategy.summary, feeMode),
                      )}`}
                    >
                      {money(navValue(strategy.summary, feeMode))}
                    </td>
                  </tr>
                  )
                })}
              </tbody>
            </table>
            {visibleStrategyPoints.length === 0 && (
              <div className="empty-state">没有选中的策略</div>
            )}
          </div>
          </section>
        )}

        <section className="positions-section" aria-labelledby="positions-title">
          <div className="panel-heading panel-heading--table">
            <div>
              <p className="eyebrow">WINDOW / END STATE</p>
              <h2 id="positions-title">区间盈亏与期末仓位</h2>
            </div>
            <label className="search-field">
              <Search size={15} aria-hidden="true" />
              <input
                value={query}
                onChange={(event) => setQuery(event.target.value)}
                placeholder="搜索合约"
                aria-label="搜索合约"
              />
            </label>
          </div>
          <div className="table-wrap">
            <table>
              <thead>
                <tr>
                  <th>合约</th>
                  <th className="numeric">{native ? '期末净手数' : '期末净数量'}</th>
                  <th className="numeric">期末净敞口</th>
                  <th className="numeric">区间已实现</th>
                  <th className="numeric">区间浮动盈亏</th>
                  <th className="numeric">区间手续费</th>
                  <th className="numeric">区间净值变化</th>
                </tr>
              </thead>
              <tbody>
                {visibleRows.map((row) => (
                  <SymbolTableRow
                    key={row.symbol}
                    row={row}
                    native={native}
                    feeMode={feeMode}
                    selected={selectedSet.has(row.symbol)}
                    onToggle={() => toggleSymbol(row.symbol)}
                  />
                ))}
              </tbody>
            </table>
            {visibleRows.length === 0 && (
              <div className="empty-state">没有匹配的合约</div>
            )}
          </div>
        </section>

        <section className="sources-section" aria-labelledby="sources-title">
          <div className="panel-heading">
            <div>
              <p className="eyebrow">SOURCES</p>
              <h2 id="sources-title">账户数据源</h2>
            </div>
            <span className="generation-time">
              缓存重算 {dashboard?.generation_duration_ms ?? 0} ms
            </span>
          </div>
          <div className="source-list">
            {dashboard?.report.sources.map((source) => {
              const live = dashboard.accounts?.find(
                (account) => account.source_id === source.source_id,
              )
              const okx = isOkxVenue(source.configured_venue)
              const unified = isUnifiedVenue(source.configured_venue)
              return (
              <div className="source-row" key={source.source_id}>
                <div className="source-identity">
                  <span className="venue-mark">{source.configured_venue === 'ctp' ? 'CTP' : source.configured_venue === 'yida' ? 'YD' : source.configured_venue === 'paper' ? 'PP' : okx ? 'O' : 'B'}</span>
                  <div>
                    <strong>
                      {source.account}
                      {unified ? ' · 统一账户' : ''}
                    </strong>
                    <code>{source.source_id}</code>
                  </div>
                </div>
                <SourceDatum label="场所" value={source.configured_venue} />
                <SourceDatum
                  label="初始快照"
                  value={timestampUs(source.initial_position_snapshot_ts_us)}
                />
                <SourceDatum label="累计成交" value={integer(source.fill_count)} />
                {isNativeFuturesVenue(source.configured_venue)
                  ? <SourceDatum label="手续费口径" value="按合约及开平" />
                  : <SourceDatum label="Maker / Taker 费率" value={accountFeeSummary(source)} />}
                <SourceDatum
                  label="累计费后净值"
                  value={moneyWithUnit(source.nav_change_after_fee_quote, quoteUnit(isNativeFuturesVenue(source.configured_venue)))}
                  tone={signedClass(source.nav_change_after_fee_quote)}
                />
                {unified && (
                  <SourceDatum
                    label="UniMMR"
                    value={
                      live?.uni_mmr_status === 'stale'
                        ? `${formatUniMmr(live.uni_mmr)} 延迟`
                        : formatUniMmr(live?.uni_mmr)
                    }
                    tone={
                      live?.uni_mmr != null && live.uni_mmr <= 1.5 ? 'number-negative' : ''
                    }
                  />
                )}
              </div>
              )
            })}
          </div>
        </section>
    </AppShell>
  )
}

function SettlementIncomePanel({ value, archive, accountNav }: {
  value?: NativeSettlementIncome | null; archive?: NativeArchivedIncome | null; accountNav: boolean
}) {
  return <section className="chart-section" aria-label="账户结算收入">
    <div className="panel-heading">
      <h2>账户结算收入</h2>
      {archive && <span className="generation-time">累计至交易日 {archive.through_day}</span>}
    </div>
    <div className="summary-strip nav-analysis-stats">
      <AnalysisMetric label="累计利息收入" value={moneyWithUnit(archive?.interest_cny, 'CNY')} detail={`所选区间 ${moneyWithUnit(value?.interest_cny, 'CNY')}`} />
      <AnalysisMetric label="累计手续费返还" value={moneyWithUnit(archive?.fee_rebate_cny, 'CNY')} detail={`所选区间 ${moneyWithUnit(value?.fee_rebate_cny, 'CNY')}`} />
    </div>
    <p className="chart-notice">{accountNav ? '所选区间内已入账的收入计入账户净值。' : '两项收入归账户所有，策略收益单独计算。'}日结金额按交易日北京时间 18:00 展示。</p>
    {!!value?.missing_weekdays.length && <p className="chart-notice" role="status">以下工作日尚无结算单，区间金额仅含已归档记录。{value.missing_weekdays.join('、')}</p>}
    {!!value?.unclassified_days.length && <p className="chart-notice" role="status">以下交易日仍有待核实款项。{value.unclassified_days.join('、')}</p>}
  </section>
}

function NativeCommissionAnalysis({ evidence, funds }: { evidence?: NativeNavFeeEvidence; funds?: DashboardAccount['account_funds'] }) {
  const amount = (count: number, total: number) => count > 0 ? `${money(total)} CNY` : '—'
  const commission = funds?.trading_day ? funds.trading_day_commission_cny : null
  if (!evidence && commission == null) return null
  return (
    <section className="execution-section" aria-labelledby="execution-title">
      <div className="panel-heading">
        <h2 id="execution-title">手续费</h2>
        {evidence && <span className="generation-time">区间 {integer(evidence.fill_count)} 笔 · {money(evidence.volume_cny)} CNY</span>}
      </div>
      <div className="summary-strip nav-analysis-stats">
        {commission != null && funds?.trading_day && <AnalysisMetric label="柜台交易日手续费" value={`${money(commission)} CNY`} detail={`交易日 ${funds.trading_day} · ${timestampUs(funds.observed_us)}`} />}
        {evidence && evidence.actual_count > 0 && <AnalysisMetric label="区间逐笔实收" value={amount(evidence.actual_count, evidence.actual_known_cny)} detail={`${integer(evidence.actual_count)} 笔有柜台费用依据`} />}
        {evidence && evidence.estimated_count > 0 && <AnalysisMetric label="区间暂估入账" value={amount(evidence.estimated_count, evidence.estimated_known_cny)} detail={`${integer(evidence.estimated_count)} 笔成交按暂估费用计入净值`} />}
        {evidence && <AnalysisMetric label="区间费率估算" value={amount(evidence.rate_count ?? 0, evidence.rate_known_cny ?? 0)} detail={`${integer(evidence.rate_count ?? 0)} 笔按合约和开平费率估算，供对照`} />}
        {evidence && evidence.missing_count > 0 && <AnalysisMetric label="缺少费用依据" value={`${integer(evidence.missing_count)} 笔`} />}
      </div>
    </section>
  )
}

function LiquidityExecutionAnalysis({ totals }: { totals: NavTotals }) {
  const rows = [
    {
      label: 'Maker',
      count: totals.maker_fill_count,
      volume: totals.maker_volume_quote,
      className: 'is-maker',
    },
    {
      label: 'Taker',
      count: totals.taker_fill_count,
      volume: totals.taker_volume_quote,
      className: 'is-taker',
    },
    {
      label: '未判定',
      count: totals.unknown_liquidity_fill_count,
      volume: totals.unknown_liquidity_volume_quote,
      className: 'is-unknown',
    },
  ]

  return (
    <section className="execution-section" aria-labelledby="execution-title">
      <div className="panel-heading">
        <div>
          <p className="eyebrow">EXECUTION MIX</p>
          <h2 id="execution-title">区间成交执行分析</h2>
        </div>
        <span className="generation-time">
          {integer(totals.fill_count)} 笔 · {money(totals.volume_quote)} 报价币
        </span>
      </div>
      <div className="liquidity-analysis">
        {rows.map((row) => (
          <div className={`liquidity-role ${row.className}`} key={row.label}>
            <div className="liquidity-role__title">
              <span />
              <strong>{row.label}</strong>
            </div>
            <dl>
              <div>
                <dt>成交笔数</dt>
                <dd>
                  {integer(row.count)} <small>{percentage(row.count, totals.fill_count)}</small>
                </dd>
              </div>
              <div>
                <dt>成交额</dt>
                <dd>
                  {money(row.volume)} <small>{percentage(row.volume, totals.volume_quote)}</small>
                </dd>
              </div>
            </dl>
          </div>
        ))}
      </div>
    </section>
  )
}

function LiquidityTableCell({ count, volume }: { count: number; volume: number }) {
  return (
    <td className="numeric mono liquidity-cell">
      <strong>{integer(count)} 笔</strong>
      <small>{money(volume)} 报价币</small>
    </td>
  )
}

function SummaryItem({
  icon,
  label,
  value,
  currency,
  signed = false,
}: {
  icon: React.ReactNode
  label: string
  value: number | null
  currency: string
  signed?: boolean
}) {
  return (
    <div className="summary-item">
      {icon}
      <div>
        <span>{label}</span>
        <strong className={signed && value !== null ? signedClass(value) : ''}>
          {value === null ? '--' : money(value)}{' '}
          {value !== null && <small>{currency}</small>}
        </strong>
      </div>
    </div>
  )
}

/** Domestic contracts show the Viz Chinese name and code, without the venue. */
function ContractName({ market }: { market: string }) {
  const contract = nativeContract(market)
  if (!contract) return <span>{market}</span>
  return <span title={market}>{contract.name} <span className="symbol-quote">{contract.code}</span></span>
}

function SymbolName({ market, native }: { market: string; native: boolean }) {
  if (!native) {
    const quote = /^.+(USDT|USDC|USD)$/.exec(market)?.[1]
    return <><strong className="symbol-name">{quote ? market.slice(0, -quote.length) : market}</strong>{quote && <span className="symbol-quote">/{quote}</span>}</>
  }
  const contract = nativeContract(market)
  if (!contract) return <><strong className="symbol-name">{market}</strong><span className="symbol-quote">/CNY</span></>
  return <><strong className="symbol-name" title={market}>{contract.name}</strong> <span className="symbol-quote">{contract.code}</span></>
}

function SymbolTableRow({
  row,
  native,
  feeMode,
  selected,
  onToggle,
}: {
  row: AggregateSymbolNavReport
  native: boolean
  feeMode: FeeMode
  selected: boolean
  onToggle: () => void
}) {
  return (
    <tr className={selected ? 'is-selected' : ''}>
      <td>
        <button
          className={`symbol-check ${selected ? 'is-checked' : ''}`}
          type="button"
          onClick={onToggle}
          title={selected ? '移出组合' : '加入组合'}
          aria-label={`${selected ? '移出' : '加入'} ${marketLabel(row.symbol)}`}
        >
          {selected && <Check size={13} />}
        </button>
        <SymbolName market={row.symbol} native={native} />
      </td>
      <td className={`numeric mono ${signedClass(row.net_quantity)}`}>
        {quantity(row.net_quantity)}
      </td>
      <td className={`numeric mono ${signedClass(row.net_position_value_quote)}`}>
        {money(row.net_position_value_quote)}
      </td>
      <td className={`numeric mono ${signedClass(realizedValue(row, feeMode))}`}>
        {money(realizedValue(row, feeMode))}
      </td>
      <td className={`numeric mono ${signedClass(row.floating_pnl_quote)}`}>
        {money(row.floating_pnl_quote)}
      </td>
      <td className="numeric mono">{money(row.estimated_trading_fee_quote)}</td>
      <td className={`numeric mono nav-cell ${signedClass(navValue(row, feeMode))}`}>
        {money(navValue(row, feeMode))}
      </td>
    </tr>
  )
}

function SourceDatum({
  label,
  value,
  tone = '',
}: {
  label: string
  value: string
  tone?: string
}) {
  return (
    <div className="source-datum">
      <span>{label}</span>
      <strong className={tone}>{value}</strong>
    </div>
  )
}

function LoadingScreen() {
  return (
    <div className="grid min-h-screen place-items-center bg-canvas px-6">
      <div className="w-full max-w-sm rounded-2xl border border-border bg-surface p-8 shadow-card">
        <div className="flex items-center gap-3 text-brand">
          <Activity size={22} strokeWidth={2.2} />
          <strong className="text-lg font-semibold text-ink">CTA NAV</strong>
        </div>
        <div className="mt-6 space-y-3">
          <div className="h-2 animate-pulse rounded-full bg-border-soft" />
          <div className="h-2 w-2/3 animate-pulse rounded-full bg-border-soft" />
        </div>
        <p className="mt-6 flex items-center gap-2 text-sm text-muted">
          <Clock3 size={16} />
          正在加载净值数据…
        </p>
      </div>
    </div>
  )
}
