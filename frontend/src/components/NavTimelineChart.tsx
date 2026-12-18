import { LineChart } from 'echarts/charts'
import {
  DataZoomComponent,
  GridComponent,
  MarkLineComponent,
  TooltipComponent,
} from 'echarts/components'
import * as echarts from 'echarts/core'
import { CanvasRenderer } from 'echarts/renderers'
import { useEffect, useRef } from 'react'
import type {
  ActualNavSeriesKey,
  FeeMode,
  FundingNavPoint,
  FundingNavSeriesKey,
  NativeSettlementIncome,
  NavSeriesKey,
  NavTimelinePoint,
  StrategyNavTimeline,
  StrategyFundingEstimate,
  SymbolNavTimeline,
  TheoreticalNavTimeline,
  TheoreticalStrategyNav,
  TheoreticalExecutionModel,
  TimelineChartMode,
} from '../types'
import { fundingMoney, strategyLabel, UI_FONT_SANS } from '../format'
import { strategyFundingPoints } from '../lib/fundingPresentation'
import { settlementSeries } from '../lib/settlementIncome'
import { clipToComparison, navComparisonEndUs } from '../lib/navComparison'
import { marketLabel } from '../lib/nativeContract'

echarts.use([
  LineChart,
  DataZoomComponent,
  GridComponent,
  MarkLineComponent,
  TooltipComponent,
  CanvasRenderer,
])

interface Props {
  points: NavTimelinePoint[]
  theoretical: TheoreticalNavTimeline[]
  contributions?: (TheoreticalStrategyNav & { colorIndex: number })[]
  fundingPoints?: FundingNavPoint[]
  settlement?: NativeSettlementIncome
  fundingIsEstimate?: boolean
  strategyFunding?: StrategyFundingEstimate[]
  symbolPoints: SymbolNavTimeline[]
  strategyPoints: StrategyNavTimeline[]
  visibleSeries: NavSeriesKey[]
  mode: TimelineChartMode
  feeMode: FeeMode
  native?: boolean
  /** Paper account: no factual curve exists. */
  paper?: boolean
  /** Native futures trading spans; when present, recesses are compressed. */
  tradingSegments?: [number, number][]
}

const symbolPalette = [
  '#176b5b',
  '#2563a7',
  '#b7791f',
  '#c2413b',
  '#7357a3',
  '#2f855a',
  '#9c4f87',
  '#4b6478',
  '#d97706',
  '#0f766e',
  '#4467a8',
  '#a33f55',
]

export function strategyColor(index: number) {
  return symbolPalette[index % symbolPalette.length]
}

export const navSeriesMeta: Record<
  NavSeriesKey,
  { label: string; color: string; lineType?: 'dashed' | 'dotted' }
> = {
  nav_change_before_fee_quote: { label: '费前净值', color: '#2563a7' },
  nav_change_after_fee_quote: { label: '费后净值', color: '#176b5b' },
  funding_income_quote: { label: 'Funding（累计资金费）', color: '#d97706' },
  interest_cny: { label: '累计利息收入', color: '#047e9a' },
  fee_rebate_cny: { label: '累计手续费返还', color: '#ac4f80' },
  total_nav_before_fee_quote: { label: '费前总体净值（含 funding）', color: '#0891b2' },
  total_nav_after_fee_quote: { label: '费后总体净值（含 funding）', color: '#15803d' },
  theoretical_nav_before_fee_quote: {
    label: '理论费前（TWAP，分钟 VWAP）',
    color: '#7357a3',
    lineType: 'dotted',
  },
  theoretical_nav_after_fee_quote: {
    label: '理论费后（TWAP，分钟 VWAP）',
    color: '#a33f55',
    lineType: 'dashed',
  },
  theoretical_native_vwap_after_fee_quote: { label: '1min_vwap', color: '#d97706', lineType: 'dashed' },
  theoretical_native_twap5m_after_fee_quote: { label: '5min_twap', color: '#2563a7', lineType: 'dashed' },
  theoretical_native_vwap5m_after_fee_quote: { label: '5min_vwap', color: '#9c4f87', lineType: 'dotted' },
  theoretical_twap3m_before_fee_quote: { label: '理论3min_twap（费前）', color: '#0891b2', lineType: 'dotted' },
  theoretical_twap3m_after_fee_quote: { label: '理论3min_twap（费后）', color: '#d97706', lineType: 'dashed' },
  theoretical_instant_taker_before_fee_quote: { label: '理论瞬时taker（费前）', color: '#65a30d', lineType: 'dotted' },
  theoretical_instant_taker_after_fee_quote: { label: '理论瞬时taker（费后）', color: '#e11d48', lineType: 'dashed' },
  realized_pnl_before_fee_quote: { label: '已实现盈亏', color: '#b7791f' },
  floating_pnl_quote: {
    label: '浮动盈亏',
    color: '#4b6478',
    lineType: 'dashed',
  },
  estimated_trading_fee_quote: {
    label: '估算手续费',
    color: '#c2413b',
    lineType: 'dashed',
  },
}

export function navSeriesLabel(key: NavSeriesKey, model?: TheoreticalExecutionModel | null, native = false, paper = false) {
  // A domestic paper account's main curve is Manager's TWAP/VWAP simulation.
  if (native && paper && key === 'nav_change_after_fee_quote') return '模拟净值（理论 TWAP/VWAP）'
  if (native && key === 'nav_change_after_fee_quote') return '实际净值'
  if (key.startsWith('theoretical_')) {
    const fee = key.endsWith('before_fee_quote') ? '费前' : '费后'
    if (key.startsWith('theoretical_native_')) return navSeriesMeta[key].label
    if (model === 'native_twap') return '1min_twap'
    if (key.startsWith('theoretical_instant_taker_')) return `理论瞬时taker（${fee}）`
    if (key.startsWith('theoretical_twap3m_')) return `理论3min_twap（${fee}）`
    if (model === 'vwap3m') return `理论3min_vwap（${fee}）`
    if (model === 'strategy_twap') return `理论汇总（${fee}）`
    if (model === 'twap5m') return `理论${fee}（5 分钟 TWAP）`
    return `理论${fee}`
  }
  return navSeriesMeta[key].label
}

export function referenceForSeries(key: NavSeriesKey, references: TheoreticalNavTimeline[] = []) {
  if (key.startsWith('theoretical_native_twap5m_')) return references.find(row => row.execution_model === 'native_twap5m')
  if (key.startsWith('theoretical_native_vwap5m_')) return references.find(row => row.execution_model === 'native_vwap5m')
  if (key.startsWith('theoretical_native_vwap_')) return references.find(row => row.execution_model === 'native_vwap')
  if (key.startsWith('theoretical_twap3m_')) return references.find(row => row.execution_model === 'twap3m')
  if (key.startsWith('theoretical_instant_taker_')) return references.find(row => row.execution_model === 'instant_taker')
  return references[0]
}

function isTheoreticalSeries(key: NavSeriesKey) {
  return key.startsWith('theoretical_')
}

/** Theoretical references drawn by the visible portfolio series. */
export function visibleReferences(visibleSeries: NavSeriesKey[], references: TheoreticalNavTimeline[] = []) {
  return [...new Set(visibleSeries.filter(isTheoreticalSeries).map((key) => referenceForSeries(key, references)))]
    .filter((reference): reference is TheoreticalNavTimeline => reference != null)
}

/** Shared actual/theoretical endpoint while a reference curve is drawn. */
export function portfolioComparisonEndUs(
  points: NavTimelinePoint[],
  visibleSeries: NavSeriesKey[],
  references: TheoreticalNavTimeline[] = [],
) {
  return navComparisonEndUs(points, visibleReferences(visibleSeries, references))
}

function money(value: number) {
  return value.toLocaleString('en-US', {
    minimumFractionDigits: 2,
    maximumFractionDigits: 2,
  })
}

/** Visual width of one recess (night, lunch, weekend, holiday) on the session axis. */
const RECESS_MS = 5 * 60_000

/**
 * Futures session axis: trading spans laid end to end, each recess shrunk to
 * RECESS_MS, so flat non-trading time takes almost no width. Monotonic both
 * ways; times inside a recess map proportionally into its short gap.
 */
export function sessionAxis(segments?: [number, number][]) {
  if (!segments?.length) return null
  const starts: number[] = []
  let offset = 0
  for (const [start, end] of segments) {
    starts.push(offset)
    offset += end - start + RECESS_MS
  }
  const last = segments.length - 1
  const segmentAt = (t: number) => {
    let lo = 0
    let hi = last
    let found = -1
    while (lo <= hi) {
      const mid = (lo + hi) >> 1
      if (segments[mid][0] <= t) {
        found = mid
        lo = mid + 1
      } else hi = mid - 1
    }
    return found
  }
  const toX = (t: number) => {
    const i = segmentAt(t)
    if (i < 0) return 0
    const [start, end] = segments[i]
    if (t <= end) return starts[i] + (t - start)
    const gapEnd = i < last ? segments[i + 1][0] : end
    const fraction = gapEnd > end ? Math.min(1, (t - end) / (gapEnd - end)) : 0
    return starts[i] + (end - start) + fraction * RECESS_MS
  }
  const toTime = (x: number) => {
    let i = last
    while (i > 0 && starts[i] > x) i -= 1
    const [start, end] = segments[i]
    const inside = x - starts[i]
    if (inside <= end - start) return start + inside
    const gapEnd = i < last ? segments[i + 1][0] : end
    return end + Math.min(1, (inside - (end - start)) / RECESS_MS) * (gapEnd - end)
  }
  return { toX, toTime, max: offset - RECESS_MS }
}

function chartTime(value: number) {
  const date = new Date(value)
  const month = String(date.getMonth() + 1).padStart(2, '0')
  const day = String(date.getDate()).padStart(2, '0')
  const hour = String(date.getHours()).padStart(2, '0')
  const minute = String(date.getMinutes()).padStart(2, '0')
  return `${month}-${day}\n${hour}:${minute}`
}

export function NavTimelineChart({
  points,
  theoretical,
  contributions,
  fundingPoints,
  settlement,
  fundingIsEstimate,
  strategyFunding,
  symbolPoints,
  strategyPoints,
  visibleSeries,
  mode,
  feeMode,
  native = false,
  paper = false,
  tradingSegments,
}: Props) {
  const containerRef = useRef<HTMLDivElement>(null)

  useEffect(() => {
    if (!containerRef.current) return

    const chart = echarts.init(containerRef.current, undefined, {
      renderer: 'canvas',
    })
    const fundingOnly = mode === 'strategyFunding'
    const plottedStrategyPaths = new Set<string>()
    // With a reference curve, every portfolio line ends at the same timestamp so
    // the visible gap never includes price moves after the last complete window.
    const comparisonEnd = mode === 'portfolio' ? portfolioComparisonEndUs(points, visibleSeries, theoretical) : null
    const actualPoints = clipToComparison(points, comparisonEnd)
    const series = contributions
      ? contributions.flatMap(row => {
          const color = strategyColor(row.colorIndex)
          const name = `${row.binding_name} · ${row.source_id}`
          const minutes = (row.twap_minutes.length ? row.twap_minutes : row.opening_twap_minutes)?.join('/')
          const line = (samples: TheoreticalStrategyNav['points'], actual: boolean) => ({
            name: `${name} · ${actual ? '实际' : minutes ? minutes + ' 分钟 TWAP' : '理论'}`,
            type: 'line' as const,
            data: samples.map(point => [point.ts_us / 1000, feeMode === 'after' ? point.nav_change_after_fee_quote : point.nav_change_before_fee_quote]),
            showSymbol: false,
            step: 'end' as const,
            lineStyle: { color, width: actual ? 2 : 1.8, type: actual ? 'solid' as const : 'dashed' as const },
            itemStyle: { color },
            emphasis: { focus: 'series' as const },
          })
          const lines = row.actual_points?.length ? [line(row.actual_points, true)] : []
          if (row.points.length) lines.push(line(row.points, false))
          return lines
        })
      : mode === 'portfolio'
        ? visibleSeries.map((key) => {
            const reference = referenceForSeries(key, theoretical)
            const meta = { ...navSeriesMeta[key], label: navSeriesLabel(key, reference?.execution_model, native, paper) }
            const isTheoretical = isTheoreticalSeries(key)
            const isSettlement = key === 'interest_cny' || key === 'fee_rebate_cny'
            const data = isSettlement
              ? settlementSeries(key, settlement?.days ?? [], (actualPoints[0]?.ts_us ?? 0) / 1000, (actualPoints.at(-1)?.ts_us ?? 0) / 1000)
              : isTheoretical
              ? clipToComparison(reference?.points ?? [], comparisonEnd).map((point) => [
                  point.ts_us / 1_000,
                  key.endsWith('after_fee_quote')
                    ? point.nav_change_after_fee_quote
                    : point.nav_change_before_fee_quote,
                ])
              : key === 'funding_income_quote' || key.startsWith('total_nav_')
                ? clipToComparison(fundingPoints ?? [], comparisonEnd).map((point) => [point.ts_us / 1_000, point[key as FundingNavSeriesKey]])
                : actualPoints.map((point) => [
                  point.ts_us / 1_000,
                  point[key as ActualNavSeriesKey],
                ])
            return {
              name: fundingIsEstimate && (key === 'funding_income_quote' || key.startsWith('total_nav_')) ? meta.label.replace('Funding', '估算 Funding').replace('funding', '估算 funding') : meta.label,
              type: 'line' as const,
              data,
              showSymbol: false,
              sampling: 'lttb' as const,
              connectNulls: true,
              step: isSettlement || isTheoretical || key === 'funding_income_quote' ? ('end' as const) : undefined,
              lineStyle: {
                width:
                  key === 'nav_change_after_fee_quote' ||
                  key === 'funding_income_quote' ||
                  key === 'total_nav_after_fee_quote' ||
                  key.endsWith('after_fee_quote')
                    ? 2.4
                    : 1.6,
                color: meta.color,
                type: meta.lineType ?? ('solid' as const),
              },
              itemStyle: { color: meta.color },
              emphasis: { focus: 'series' as const },
            }
          })
        : (mode === 'symbols' ? symbolPoints : strategyPoints).map((item, index) => {
            const color = symbolPalette[index % symbolPalette.length]
            const key =
              feeMode === 'after'
                ? 'nav_change_after_fee_quote'
                : 'nav_change_before_fee_quote'
            const funding = mode !== 'symbols' ? strategyFunding?.find((row) => row.strategy === (item as StrategyNavTimeline).strategy) : undefined
            const data = mode !== 'symbols' ? strategyFundingPoints(item as StrategyNavTimeline, funding, feeMode, fundingOnly)
              : item.points.map((point) => [point.ts_us / 1_000, point[key]])
            const distinguishOverlap = native && mode === 'strategies'
            const path = distinguishOverlap ? JSON.stringify(data) : ''
            const overlaps = distinguishOverlap && plottedStrategyPaths.has(path)
            if (distinguishOverlap) plottedStrategyPaths.add(path)
            return {
              name:
                mode === 'symbols'
                  ? marketLabel((item as SymbolNavTimeline).symbol)
                  : strategyLabel((item as StrategyNavTimeline).strategy),
              type: 'line' as const,
              z: overlaps ? 4 : undefined,
              data,
              showSymbol: false,
              sampling: 'lttb' as const,
              connectNulls: true,
              step: fundingOnly ? ('end' as const) : undefined,
              markLine: fundingOnly && funding && index === 0 ? {
                silent: true,
                symbol: 'none',
                label: { show: false },
                lineStyle: { color: '#8993a4', type: 'dashed' as const },
                data: [{ yAxis: 0 }],
              } : undefined,
              lineStyle: { width: overlaps ? 1.4 : distinguishOverlap ? 2.4 : 1.7, color, type: overlaps ? 'dashed' as const : undefined },
              itemStyle: { color },
              emphasis: { focus: 'series' as const },
            }
          })

    // Futures: place every point on the session axis (time axis otherwise).
    const axis = native ? sessionAxis(tradingSegments) : null
    if (axis) {
      for (const item of series) {
        item.data = (item.data as unknown[][]).map((row) =>
          [axis.toX(Number(row[0])), ...row.slice(1)],
        ) as typeof item.data
      }
    }
    const timeLabel = (value: number) => chartTime(axis ? axis.toTime(value) : value)

    chart.setOption(
      {
        animation: false,
        textStyle: { fontFamily: UI_FONT_SANS },
        color:
          mode === 'portfolio'
            ? visibleSeries.map((key) => navSeriesMeta[key].color)
            : symbolPalette,
        grid: { left: fundingOnly ? 100 : 70, right: 24, top: 20, bottom: 74 },
        tooltip: {
          trigger: 'axis',
          confine: true,
          backgroundColor: 'rgba(255,255,255,0.97)',
          borderColor: '#d7dbe2',
          textStyle: { color: '#20252d', fontSize: 12 },
          valueFormatter: (value: unknown) =>
            (fundingOnly || mode === 'portfolio' && visibleSeries.includes('funding_income_quote') ? fundingMoney : money)(typeof value === 'number' ? value : Number(value)),
          axisPointer: {
            type: 'line',
            lineStyle: { color: '#8993a4', type: 'dashed' },
          },
        },
        xAxis: {
          type: axis ? 'value' : 'time',
          boundaryGap: false,
          ...(axis ? { min: 0, max: axis.max } : {}),
          axisLine: { lineStyle: { color: '#d7dbe2' } },
          axisTick: { show: false },
          axisLabel: {
            color: '#697386',
            hideOverlap: true,
            formatter: (value: number) => timeLabel(value),
          },
          axisPointer: { label: { formatter: (params: { value: unknown }) => timeLabel(Number(params.value)) } },
          splitLine: { show: false },
        },
        yAxis: {
          type: 'value',
          scale: !fundingOnly,
          axisLine: { show: false },
          axisTick: { show: false },
          axisLabel: {
            color: '#697386',
            formatter: (value: number) => fundingOnly ? fundingMoney(value) : money(value),
          },
          splitLine: { lineStyle: { color: '#edf0f4' } },
        },
        dataZoom: [
          { type: 'inside', filterMode: 'none' },
          {
            type: 'slider',
            height: 24,
            bottom: 20,
            borderColor: '#dfe3e8',
            backgroundColor: '#f5f6f8',
            fillerColor: 'rgba(31, 122, 104, 0.12)',
            handleStyle: { color: '#ffffff', borderColor: '#1f7a68' },
            moveHandleStyle: { color: '#8ab7ad' },
            dataBackground: {
              lineStyle: { color: '#9aa4b2' },
              areaStyle: { color: '#dfe3e8' },
            },
            selectedDataBackground: {
              lineStyle: { color: '#1f7a68' },
              areaStyle: { color: '#b9d9d1' },
            },
            textStyle: { color: '#697386', fontSize: 10 },
          },
        ],
        series,
      },
      true,
    )

    const observer = new ResizeObserver(() => chart.resize())
    observer.observe(containerRef.current)
    return () => {
      observer.disconnect()
      chart.dispose()
    }
  }, [
    feeMode,
    native,
    paper,
    mode,
    points,
    strategyPoints,
    symbolPoints,
    theoretical,
    contributions,
    fundingPoints,
    settlement,
    fundingIsEstimate,
    strategyFunding,
    visibleSeries,
    tradingSegments,
  ])

  return (
    <div
      ref={containerRef}
      className="pnl-chart"
      aria-label={
        mode === 'portfolio'
          ? '组合净值时间曲线'
          : mode === 'symbols'
            ? '分币净值时间曲线'
            : mode === 'strategyFunding'
              ? '分策略累计估算资金费时间曲线'
              : '分策略净值时间曲线'
      }
    />
  )
}
