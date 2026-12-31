import { Activity, CalendarRange, Coins, Database, HandCoins, LoaderCircle, RefreshCw, Sigma, WalletCards } from 'lucide-react'
import { useCallback, useEffect, useMemo, useState, type ReactNode } from 'react'
import { navSeriesMeta, strategyColor } from '../../src/components/NavTimelineChart'
import { integer, money, signedClass, strategyLabel } from '../../src/format'
import type { ActualNavSeriesKey } from '../../src/types'
import { Chart, type Line } from './Chart'
import { Header } from './Header'
import { Labels } from './Labels'
import type { Session } from './session'
import { fromInput, get, percent, time, toInput, type Account, type NavLabel, type Point, type Series, type Timeline, type Totals } from './data'

const ranges = [['1D', 1], ['7D', 7], ['30D', 30], ['60D', 60], ['90D', 90], ['ALL', null]] as const
type RangeName = (typeof ranges)[number][0]
type Mode = 'portfolio' | 'symbols' | 'strategies' | 'funding'
type Fee = 'after' | 'before'
const DAY_MS = 86_400_000

/** Portfolio curves: series key (labels and colours shared with the online page) and its column in a point. */
const portfolio: [ActualNavSeriesKey, 1 | 2 | 3 | 4 | 5][] = [
  ['nav_change_after_fee_quote', 2],
  ['nav_change_before_fee_quote', 1],
  ['realized_pnl_before_fee_quote', 3],
  ['floating_pnl_quote', 4],
  ['estimated_trading_fee_quote', 5],
]
/** Older trades carry the fee actually charged, so the shared name would be wrong. */
const seriesLabel = (key: ActualNavSeriesKey) => key === 'estimated_trading_fee_quote' ? '手续费' : navSeriesMeta[key].label
const FUNDING = 'funding_income_quote'
const FUNDING_LABEL = '估算资金费（累计）'
// The online colour is too close to realized PnL when both are shown.
const FUNDING_COLOR = '#7c3aed'
const signedMoney = (value: number) => value > 0 ? `+${money(value)}` : money(value)
const defaultHidden = (fee: Fee) => new Set<string>([fee === 'after' ? 'nav_change_before_fee_quote' : 'nav_change_after_fee_quote'])

const nav = ({ summary, funding }: Pick<Timeline, 'summary' | 'funding'>, fee: Fee) =>
  (fee === 'after' ? summary.nav_change_after_fee_quote : summary.nav_change_before_fee_quote) + funding
const realized = (totals: Totals, fee: Fee) =>
  totals.realized_pnl_before_fee_quote - (fee === 'after' ? totals.estimated_trading_fee_quote : 0)

function Segmented<T extends string>({ label, value, options, onChange }: {
  label: string; value: T | null; options: readonly (readonly [T, string])[]; onChange: (value: T) => void
}) {
  return <div className="segmented segmented--compact" role="group" aria-label={label}>
    {options.map(([key, text]) => <button key={key} type="button" className={value === key ? 'is-active' : ''}
      aria-pressed={value === key} onClick={() => onChange(key)}>{text}</button>)}
  </div>
}

function SummaryItem({ icon, label, value, signed = false }: { icon: ReactNode; label: string; value?: number; signed?: boolean }) {
  return <div className="summary-item">
    {icon}
    <div>
      <span>{label}</span>
      <strong className={signed ? signedClass(value ?? 0) : ''}>{money(value)} {value != null && <small>报价币</small>}</strong>
    </div>
  </div>
}

const roles = (totals: Totals) => [
  ['Maker', 'is-maker', totals.maker_fill_count, totals.maker_volume_quote],
  ['Taker', 'is-taker', totals.taker_fill_count, totals.taker_volume_quote],
  ['未判定', 'is-unknown', totals.unknown_liquidity_fill_count, totals.unknown_liquidity_volume_quote],
] as const

function ExecutionMix({ totals }: { totals: Totals }) {
  return <section className="execution-section" aria-labelledby="execution-title">
    <div className="panel-heading">
      <div><p className="eyebrow">EXECUTION MIX</p><h2 id="execution-title">区间成交执行分析</h2></div>
      <span className="generation-time">{integer(totals.fill_count)} 笔 · {money(totals.volume_quote)} 报价币</span>
    </div>
    <div className="liquidity-analysis">
      {roles(totals).map(([label, className, count, volume]) => <div className={`liquidity-role ${className}`} key={label}>
        <div className="liquidity-role__title"><span /><strong>{label}</strong></div>
        <dl>
          <div><dt>成交笔数</dt><dd>{integer(count)} <small>{percent(count, totals.fill_count)}</small></dd></div>
          <div><dt>成交额</dt><dd>{money(volume)} <small>{percent(volume, totals.volume_quote)}</small></dd></div>
        </dl>
      </div>)}
    </div>
  </section>
}

function Breakdown({ id, eyebrow, title, column, rows, fee }: {
  id: string; eyebrow: string; title: string; column: string; rows: Series[]; fee: Fee
}) {
  return <section className="strategy-section" aria-labelledby={id}>
    <div className="panel-heading">
      <div><p className="eyebrow">{eyebrow}</p><h2 id={id}>{title}</h2></div>
      <span className="generation-time">共 {rows.length} 个</span>
    </div>
    <div className="table-wrap"><table className="strategy-table">
      <thead><tr>
        <th>{column}</th>
        {['成交', 'Maker 笔 / 额', 'Taker 笔 / 额', '未判定 笔 / 额', '区间已实现', '区间浮动盈亏', '区间手续费', '估算资金费', '区间净值变化']
          .map(text => <th key={text} className="numeric">{text}</th>)}
      </tr></thead>
      <tbody>{rows.map(({ name, summary, funding }) => <tr key={name}>
        <td className="strategy-cell" title={name}>
          <strong>{strategyLabel(name)}</strong>
          {strategyLabel(name) !== name && <code>{name}</code>}
        </td>
        <td className="numeric mono">{integer(summary.fill_count)}</td>
        {roles(summary).map(([label, , count, volume]) => <td key={label} className="numeric mono liquidity-cell">
          <strong>{integer(count)} 笔</strong><small>{money(volume)} 报价币</small>
        </td>)}
        <td className={`numeric mono ${signedClass(realized(summary, fee))}`}>{money(realized(summary, fee))}</td>
        <td className={`numeric mono ${signedClass(summary.floating_pnl_quote)}`}>{money(summary.floating_pnl_quote)}</td>
        <td className="numeric mono">{money(summary.estimated_trading_fee_quote)}</td>
        <td className={`numeric mono ${signedClass(funding)}`}>{signedMoney(funding)}</td>
        <td className={`numeric mono nav-cell ${signedClass(nav({ summary, funding }, fee))}`}>{money(nav({ summary, funding }, fee))}</td>
      </tr>)}</tbody>
    </table></div>
  </section>
}

export default function App({ session }: { session: Session }) {
  const [accounts, setAccounts] = useState<Account[] | null>(null)
  const [sourceId, setSourceId] = useState(() => new URLSearchParams(location.search).get('source'))
  const [range, setRange] = useState<RangeName | null>('30D')
  const [custom, setCustom] = useState<[number, number] | null>(null)
  const [inputs, setInputs] = useState(['', ''])
  const [mode, setMode] = useState<Mode>('portfolio')
  const [fee, setFee] = useState<Fee>('after')
  const [hidden, setHidden] = useState<Set<string>>(() => defaultHidden('after'))
  const [data, setData] = useState<Timeline | null>(null)
  const [loading, setLoading] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [revision, setRevision] = useState(0)
  const [labels, setLabels] = useState<NavLabel[]>([])
  const [labelError, setLabelError] = useState<string | null>(null)
  const [showLabels, setShowLabels] = useState(true)

  useEffect(() => {
    const controller = new AbortController()
    get<Account[]>('/api/accounts', controller.signal).then(rows => { setAccounts(rows); setError(null) })
      .catch((e: Error) => { if (!controller.signal.aborted) setError(e.message) })
    return () => controller.abort()
  }, [revision])

  const account = accounts?.find(row => row.source_id === sourceId) ?? accounts?.[0]
  const id = account?.source_id
  const end = account?.end_ms ?? null

  useEffect(() => {
    if (!id) return
    const url = new URL(location.href)
    url.searchParams.set('source', id)
    history.replaceState(null, '', url)
    setData(null)
    setLabels([])
  }, [id])

  // Labels are apart from the curve: neither failure hides the other.
  const loadLabels = useCallback(async (signal?: AbortSignal) => {
    if (!id) return
    try {
      const rows = await get<NavLabel[]>(`/api/labels?sourceId=${encodeURIComponent(id)}`, signal)
      if (!signal?.aborted) { setLabels(rows); setLabelError(null) }
    } catch (e) {
      if (!signal?.aborted) setLabelError((e as Error).message)
    }
  }, [id])
  useEffect(() => {
    const controller = new AbortController()
    void loadLabels(controller.signal)
    return () => controller.abort()
  }, [loadLabels, revision])

  useEffect(() => {
    if (!id || end == null) return
    const days = ranges.find(([name]) => name === range)?.[1]
    const query = new URLSearchParams({ sourceId: id })
    const [from, to] = custom ?? [days == null ? null : end - days * DAY_MS, end]
    if (from != null) query.set('startMs', String(from))
    query.set('endMs', String(to))
    const controller = new AbortController()
    setLoading(true)
    get<Timeline>(`/api/timeline?${query}`, controller.signal).then(result => {
      setData(result)
      setInputs([toInput(result.start_ms), toInput(result.end_ms)])
      setError(null)
    }).catch((e: Error) => { if (!controller.signal.aborted) { setData(null); setError(e.message) } })
      .finally(() => { if (!controller.signal.aborted) setLoading(false) })
    return () => controller.abort()
  }, [id, end, range, custom, revision])

  function applyCustom() {
    const from = fromInput(inputs[0])
    const to = fromInput(inputs[1])
    if (from == null || to == null || from >= to) { setError('开始时间必须早于结束时间'); return }
    setRange(null)
    setCustom([from, to])
  }

  function show(nextMode: Mode, nextFee: Fee) {
    if (nextMode !== mode || nextMode === 'portfolio') setHidden(nextMode === 'portfolio' ? defaultHidden(nextFee) : new Set())
    setMode(nextMode)
    setFee(nextFee)
  }

  const sorted = useMemo(() => {
    const sort = (list: Series[] = []) => [...list].sort((a, b) => nav(b, fee) - nav(a, fee))
    return { strategies: sort(data?.strategies), symbols: sort(data?.symbols) }
  }, [data, fee])
  const options = useMemo(() => {
    if (mode === 'portfolio') return [
      ...portfolio.map(([key]) => ({ key: key as string, label: seriesLabel(key), color: navSeriesMeta[key].color })),
      { key: FUNDING, label: FUNDING_LABEL, color: FUNDING_COLOR },
    ]
    // Colour follows the name, so sorting or hiding never recolours a curve.
    const rows = (data?.[mode === 'funding' ? 'strategies' : mode] ?? []).map(row => row.name).sort()
      .map((name, index) => ({ key: name, label: strategyLabel(name), color: strategyColor(index) }))
    return mode === 'funding' && data ? [{ key: FUNDING, label: '账户合计', color: FUNDING_COLOR }, ...rows] : rows
  }, [data, mode])
  const shown = useMemo(() => options.filter(option => !hidden.has(option.key)), [options, hidden])
  const lines = useMemo<Line[]>(() => {
    if (!data) return []
    // The two NAV columns include funding.
    const value = (p: Point, column: 1 | 2 | 3 | 4 | 5 | 6) => p[column] + (column <= 2 ? p[6] : 0)
    if (mode === 'portfolio') return [
      ...portfolio.filter(([key]) => !hidden.has(key)).map(([key, column]): Line => ({
        name: seriesLabel(key), color: navSeriesMeta[key].color, width: key === 'nav_change_after_fee_quote' ? 2.4 : 1.6,
        dashed: navSeriesMeta[key].lineType === 'dashed', data: data.points.map(p => [p[0], value(p, column)]),
      })),
      ...(hidden.has(FUNDING) ? [] : [{
        name: FUNDING_LABEL, color: FUNDING_COLOR, width: 1.6, data: data.points.map((p): [number, number] => [p[0], p[6]]),
      }]),
    ]
    const byName = new Map(data[mode === 'funding' ? 'strategies' : mode].map(row => [row.name, row]))
    const column = mode === 'funding' ? 6 : fee === 'after' ? 2 : 1
    return shown.flatMap(({ key, label, color }) => {
      const row = mode === 'funding' && key === FUNDING ? data : byName.get(key)
      return row ? [{ name: label, color, width: key === FUNDING ? 2.4 : 1.7, data: row.points.map((p): [number, number] => [p[0], value(p, column)]) }] : []
    })
  }, [data, mode, fee, hidden, shown])

  const markers = useMemo(() => !data || !showLabels ? []
    : labels.filter(label => label.ts_ms >= data.start_ms && label.ts_ms <= data.end_ms), [data, labels, showLabels])

  const toggle = (name: string) => setHidden(old => {
    const next = new Set(old)
    if (!next.delete(name)) next.add(name)
    return next
  })
  const totals = data?.summary
  const stale = end != null && Date.now() - end > 3 * DAY_MS
  const chartTitle = mode === 'portfolio' ? '组合净值' : mode === 'symbols' ? '分合约净值' : mode === 'funding' ? '资金费（累计估算）' : '分策略 PnL'

  return <div className="min-h-screen bg-canvas">
    <Header session={session}>
      <div className="flex items-center gap-3 rounded-xl border border-border-soft bg-canvas/80 px-3 py-2">
        <span className={`h-2 w-2 shrink-0 rounded-full ${error || stale ? 'bg-amber-500' : account ? 'bg-emerald-500' : 'bg-slate-400'}`} />
        <div className="hidden min-w-0 lg:block">
          <p className="text-xs font-medium text-ink">{error ? '请求失败' : stale ? '数据较旧' : account ? '净值截至' : '加载中'}</p>
          <time className="text-[11px] text-subtle">{time(end)}</time>
        </div>
        <button type="button" title="刷新数据" aria-label="刷新数据" disabled={loading} onClick={() => setRevision(v => v + 1)}
          className="grid h-9 w-9 place-items-center rounded-lg border border-border bg-surface text-muted transition-colors hover:border-brand-ring hover:text-brand disabled:opacity-50">
          <RefreshCw size={16} className={loading ? 'animate-spin-slow' : ''} />
        </button>
      </div>
    </Header>

    <main className="mx-auto w-full max-w-[1240px] px-5 py-6 sm:px-6">
      {error && <div className="error-banner" role="alert">数据请求失败：{error}</div>}
      {accounts?.length === 0 && <div className="warning-banner">还没有导入账户。</div>}
      {account && end == null && <div className="warning-banner">成交已导入，行情尚未下载。</div>}

      {account && end != null && <>
        <section className="pnl-toolbar" aria-label="净值查询范围">
          <form className="date-range" onSubmit={event => { event.preventDefault(); applyCustom() }}>
            <CalendarRange size={18} />
            <label><span>开始</span><input type="datetime-local" value={inputs[0]} onChange={e => setInputs([e.target.value, inputs[1]])} /></label>
            <span className="range-separator">至</span>
            <label><span>结束</span><input type="datetime-local" value={inputs[1]} onChange={e => setInputs([inputs[0], e.target.value])} /></label>
            <button className="refresh-button" type="submit"><RefreshCw size={15} />查询</button>
          </form>
          <Segmented label="快捷时间范围" value={range} options={ranges.map(([name]) => [name, name] as const)}
            onChange={value => { setCustom(null); setRange(value) }} />
        </section>

        <section className="overview" aria-labelledby="overview-title">
          <div className="section-heading">
            <div><p className="eyebrow">ACCOUNT</p><h2 id="overview-title">{account.account}</h2></div>
            <div className="control-row">
              <Segmented label="费率口径" value={fee} options={[['after', '费后'], ['before', '费前']]} onChange={value => show(mode, value)} />
            </div>
          </div>
          <div className="segmented segmented--accounts" role="group" aria-label="账户范围">
            {accounts!.map(row => <button key={row.source_id} type="button" className={row.source_id === id ? 'is-active' : ''} aria-pressed={row.source_id === id}
              onClick={() => { setSourceId(row.source_id); setCustom(null); setRange('30D'); show('portfolio', fee) }}>{row.account}</button>)}
          </div>
          <div className="summary-strip summary-strip--funding">
            <SummaryItem icon={<Sigma size={18} />} label="区间净值变化" value={data ? nav(data, fee) : undefined} signed />
            <SummaryItem icon={<WalletCards size={18} />} label="区间已实现" value={totals && realized(totals, fee)} signed />
            <SummaryItem icon={<Activity size={18} />} label="区间浮动盈亏" value={totals?.floating_pnl_quote} signed />
            <SummaryItem icon={<Coins size={18} />} label="区间手续费" value={totals?.estimated_trading_fee_quote} />
            <SummaryItem icon={<HandCoins size={18} />} label="区间估算资金费" value={data?.funding} signed />
            <SummaryItem icon={<Database size={18} />} label="区间成交额" value={totals?.volume_quote} />
          </div>
        </section>

        {totals && <ExecutionMix totals={totals} />}

        <section className="chart-section" aria-labelledby="chart-title">
          <div className="panel-heading pnl-chart-header">
            <div><p className="eyebrow">NAV TIMELINE</p><h2 id="chart-title">{chartTitle}</h2></div>
            <div className="chart-controls">
              <Segmented label="曲线视图" value={mode} options={[['portfolio', '组合'], ['symbols', '分合约'], ['strategies', '分策略 PnL'], ['funding', '资金费']]} onChange={value => show(value, fee)} />
              {mode !== 'portfolio' && <span className="symbol-series-count">{shown.length} 条{mode === 'symbols' ? '合约' : mode === 'funding' ? '资金费' : '策略'}曲线</span>}
            </div>
          </div>
          <p className="chart-notice">持仓按已完成的 1 分钟收盘价估值；成交价格和数量为真实成交。时间均为上海时间。</p>
          <p className="chart-notice">
            资金费为估算：结算整点前的持仓 × 币安公开费率 × 结算标记价，正数为收入。
            {mode !== 'funding' && '净值已计入，已实现和浮动盈亏不含。'}
          </p>
          {data && data.funding_missing.length > 0 && <p className="chart-notice">
            {data.funding_missing.length} 个合约有部分结算费率尚未取得，资金费只含已知部分：{data.funding_missing.slice(0, 8).join('、')}{data.funding_missing.length > 8 && ' 等'}。
          </p>}
          {data && account.history_end_ms != null && data.start_ms < account.history_end_ms && <p className="chart-notice">
            {time(account.history_end_ms)} 之前的成交来自币安官方导出，没有策略信息，在分策略中计入“未归属成交”；手续费为币安实际收取，此后按 Maker/Taker 和{account.fee_schedule ? '各时段' : '当前'}费率计算。
          </p>}
          <div className="chart-body has-picker">
            <div className="chart-stage">
              <Chart lines={lines} labels={markers} label={`${chartTitle}时间曲线`} />
              {data && !loading && !shown.length && <div className="chart-empty">当前未选择曲线</div>}
              {!data && !loading && <div className="chart-empty">暂无净值时间线</div>}
              {loading && <div className="chart-loading"><LoaderCircle size={20} /><span role="status">计算中</span></div>}
            </div>
            <aside className="symbol-curve-picker" aria-label="曲线选择">
              <div className="symbol-curve-picker__header">
                <strong>{mode === 'portfolio' ? 'PNL' : mode === 'symbols' ? '合约' : '策略'}</strong>
                {mode !== 'portfolio' && <div className="symbol-curve-picker__actions">
                  <button type="button" disabled={shown.length === options.length} onClick={() => setHidden(new Set())}>全选</button>
                  <button type="button" disabled={!shown.length} onClick={() => setHidden(new Set(options.map(o => o.key)))}>全不选</button>
                </div>}
              </div>
              <div className="symbol-curve-picker__list">
                {options.map(({ key, label, color }) => <label key={key} title={key}>
                  <input type="checkbox" checked={!hidden.has(key)} onChange={() => toggle(key)} />
                  <span className="series-swatch" style={{ backgroundColor: color }} />
                  <span>{label}</span>
                </label>)}
              </div>
            </aside>
          </div>
          {data && <div className="chart-foot">
            <span><Database size={13} />{integer(data.summary.fill_count)} fills</span>
            <span>{integer(lines.reduce((count, line) => count + line.data.length, 0))} points</span>
            <span>{time(data.start_ms)} 至 {time(data.end_ms)}</span>
          </div>}
        </section>

        <Labels key={id} sourceId={account.source_id} labels={labels} error={labelError} visible={showLabels} onVisible={setShowLabels} reload={loadLabels} />

        {data && <>
          <Breakdown id="strategies-title" eyebrow="STRATEGY ATTRIBUTION" title="策略盈亏" column="策略" rows={sorted.strategies} fee={fee} />
          <Breakdown id="positions-title" eyebrow="SYMBOL ATTRIBUTION" title="合约盈亏" column="合约" rows={sorted.symbols} fee={fee} />
        </>}

        <section className="sources-section" aria-labelledby="sources-title">
          <div className="panel-heading"><div><p className="eyebrow">SOURCES</p><h2 id="sources-title">账户数据源</h2></div></div>
          <div className="source-list"><div className="source-row">
            <div className="source-identity"><span className="venue-mark">B</span><div><strong>{account.account}</strong><code>{account.source_id}</code></div></div>
            {[['净值起点', time(account.start_ms)], ['净值截至', time(end)], ['成交同步', time(account.exported_at_ms)], ['累计成交', integer(account.fills)]]
              .map(([label, value]) => <div className="source-datum" key={label}><span>{label}</span><strong>{value}</strong></div>)}
          </div></div>
        </section>
      </>}
    </main>
  </div>
}
