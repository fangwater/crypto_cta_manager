import { ArrowDown, ArrowDownUp, ArrowUp, ChevronDown, Filter, LayoutDashboard, RefreshCw, Search, X } from 'lucide-react'
import { useState } from 'react'
import { AppShell } from '../components/AppShell'
import { useAuth } from '../components/AuthGate'
import { Alert } from '../components/ui/Badge'
import { Button } from '../components/ui/Button'
import { useAccountOverview } from '../hooks/useAccountOverview'
import { money } from '../format'
import { routes } from '../lib/routes'
import { accountVenueLabel } from '../lib/workspace'
import { isExternalOverview, nativeSourceStatus, nominalLeveragePair, overviewAlerts, overviewAmounts, type OverviewCoverage, type OverviewRow } from '../lib/accountOverview'
import './workspace.css'

type ValueKey = 'settlement_interest_cny' | 'settlement_fee_rebate_cny' | 'yesterday_equity' | 'equity' | 'today_profit' | 'profit_percent' | 'long_position' | 'short_position' | 'long_leverage' | 'short_leverage' | 'net_position' | 'max_drawdown_15d_percent' | 'nominal_leverage' | 'margin' | 'margin_percent' | 'date_ms' | 'queried_at_ms'
type SortKey = 'account' | ValueKey
type Column = { key: ValueKey; label: string; digits?: number; reason: string }
const accountColumns: Column[] = [
  { key: 'yesterday_equity', label: '昨日权益', reason: '上海时间零点权益尚在按账户净值重算，或账户历史不足' },
  { key: 'equity', label: '权益', reason: '尚未收到账户权益' },
  { key: 'today_profit', label: '今日盈利', reason: '缺少当日或昨日权益，无法计算今日盈利' },
  { key: 'profit_percent', label: '盈亏比例(%)', digits: 4, reason: '缺少权益记录，或昨日权益不大于零' },
  { key: 'long_position', label: '多头持仓', reason: '持仓或报价尚不完整，无法计算多头持仓' },
  { key: 'short_position', label: '空头持仓', reason: '持仓或报价尚不完整，无法计算空头持仓' },
  { key: 'long_leverage', label: '多头杠杆', digits: 4, reason: '缺少有效持仓或正权益' },
  { key: 'short_leverage', label: '空头杠杆', digits: 4, reason: '缺少有效持仓或正权益' },
  { key: 'net_position', label: '轧差', reason: '缺少有效的多空持仓' },
  { key: 'max_drawdown_15d_percent', label: '15日最大回撤(%)', digits: 4, reason: '历史权益记录尚未覆盖15日' },
  { key: 'nominal_leverage', label: '名义杠杆率', reason: '需要开启账户显示、设置每份策略金额，并取得有效的实时权益' },
  { key: 'margin', label: '保证金', reason: '尚未收到交易所初始保证金' },
  { key: 'margin_percent', label: '保证金占比(%)', digits: 4, reason: '缺少保证金或正权益' },
  { key: 'date_ms', label: '日期', reason: '尚未收到权益数据时间' },
  { key: 'queried_at_ms', label: '查询时间', reason: '尚未查询' },
]
function overviewColumns(native: boolean, dated: boolean): Column[] {
  if (!native) return accountColumns
  const period = dated ? '当日' : '累计'
  const reason = dated ? '所选交易日尚无结算单' : '尚无已归档结算单'
  return [...accountColumns.slice(0, 4),
    { key: 'settlement_interest_cny', label: period + '利息收入', reason },
    { key: 'settlement_fee_rebate_cny', label: period + '手续费返还', reason },
    ...accountColumns.slice(4)]
}

function columnValue(row: OverviewRow, key: ValueKey, dated: boolean) {
  if (!dated && key === 'settlement_interest_cny') return row.settlement_archive?.interest_cny
  if (!dated && key === 'settlement_fee_rebate_cny') return row.settlement_archive?.fee_rebate_cny
  return row[key]
}

const dateTime = new Intl.DateTimeFormat('zh-CN', { timeZone: 'Asia/Shanghai', year: 'numeric', month: '2-digit', day: '2-digit', hour: '2-digit', minute: '2-digit', second: '2-digit', hourCycle: 'h23' })
const number = (value: number | null, currency = '') => value === null ? '—' : [money(value), currency].filter(Boolean).join(' ')
const sideClass = (key: SortKey) => key === 'long_position' || key === 'long_leverage' ? 'overview-long' : key === 'short_position' || key === 'short_leverage' ? 'overview-short' : ''

export function WorkspacePage() {
  const [date, setDate] = useState('')
  const { data, error, refreshing, autoRefresh, setAutoRefresh, countdown, refresh } = useAccountOverview(date)
  const { user, nominalLeverageAvailable } = useAuth()
  const [search, setSearch] = useState('')
  const [venue, setVenue] = useState('all')
  const [kind, setKind] = useState('all')
  const [filterOpen, setFilterOpen] = useState(false)
  const [hidden, setHidden] = useState<Set<string>>(new Set())
  const [sort, setSort] = useState<{ key: SortKey; descending: boolean }>({ key: 'account', descending: false })
  const accounts = data?.accounts ?? []
  const columns = overviewColumns(accounts.some(row => row.quote_currency === 'CNY'), Boolean(date))
    .filter(column => nominalLeverageAvailable || column.key !== 'nominal_leverage')
  const venues = [...new Set(accounts.map(account => account.venue))].sort()
  const rows = accounts.filter(account => !hidden.has(account.source_id)
    && (kind === 'all' || (account.account_kind || 'cta') === kind)
    && (venue === 'all' || account.venue === venue)
    && `${account.account} ${account.source_id}`.toLowerCase().includes(search.trim().toLowerCase()))
    .sort((a, b) => {
      const value = (row: OverviewRow) => sort.key === 'account' ? row.account : columnValue(row, sort.key, Boolean(date))
      const av = value(a), bv = value(b)
      if (av == null) return bv == null ? 0 : 1
      if (bv == null) return -1
      const comparison = typeof av === 'string' && typeof bv === 'string' ? av.localeCompare(bv, 'zh-CN', { numeric: true }) : Number(av) - Number(bv)
      return sort.descending ? -comparison : comparison
    })
  function sortColumn(key: SortKey, label: string) {
    const active = sort.key === key
    const Icon = active ? sort.descending ? ArrowDown : ArrowUp : ArrowDownUp
    return <th scope="col" key={key} className={sideClass(key)} aria-sort={active ? sort.descending ? 'descending' : 'ascending' : 'none'}><button type="button" className="overview-sort" onClick={() => setSort({ key, descending: active ? !sort.descending : key !== 'account' })}>{key === 'nominal_leverage' ? <span>{label}<small>实际 / 目标</small></span> : label}<Icon size={12} /></button></th>
  }
  const blocked = !date && nominalLeverageAvailable ? rows.filter(row => row.nominal_leverage_partial) : []
  const externalIssues = data?.external_status?.some(status => status.status !== 'live')
  const externalPending = !!externalIssues && !accounts.some(isExternalOverview)
  const coverage = { rows: rows.length, pending: externalPending }
  const currency = rows.length > 0 && rows.every(row => row.quote_currency === 'CNY') ? 'CNY' : ''
  return <AppShell active="workspace" title="CTA 管理平台" subtitle="账户监控总览" icon={LayoutDashboard} wide className="overview-page">
    <section className="overview-toolbar" aria-label="总览筛选与统计">
      <div className="overview-filters">
        <label>账户类别<select aria-label="账户类别" value={kind} onChange={event => setKind(event.target.value)}><option value="all">全部账户</option><option value="cta">CTA</option><option value="fr">FR</option><option value="mm">MM</option></select></label>
        <label>账户类型<select aria-label="账户类型" value={venue} onChange={event => setVenue(event.target.value)}><option value="all">全部类型</option>{venues.map(value => <option key={value} value={value}>{accountVenueLabel(value)}</option>)}</select></label>
        <label title="每日以上海时间 00:00 为结算边界，表内时间均为上海时间">日期（上海时间）<select aria-label="日期" value={date} onChange={event => setDate(event.target.value)}><option value="">最新</option>{[...new Set([...(date ? [date] : []), ...(data?.dates ?? [])])].sort().reverse().map(value => <option key={value} value={value}>{value}</option>)}</select></label>
        <label className="overview-auto"><input type="checkbox" checked={autoRefresh} onChange={event => setAutoRefresh(event.target.checked)} />自动刷新<span>{refreshing ? '更新中' : autoRefresh ? `${countdown} 秒` : '已暂停'}</span></label>
      </div>
      <div className="overview-stats" aria-live="polite">
        <Summary label="账户数" value={data ? String(rows.length) : '—'} />
        <CoverageSummary {...coverage} label="总权益" partialLabel="权益小计" metric={data ? overviewAmounts(rows, 'equity') : null} format={value => number(value, currency)} title="当前筛选账户中有有效权益的账户合计" />
        <CoverageSummary {...coverage} label="今日总盈利" partialLabel="今日盈利小计" metric={data ? overviewAmounts(rows, 'today_profit') : null} format={value => number(value, currency)} title="CTA 使用权益变化，FR/MM 使用已实现净收益" />
        <CoverageSummary {...coverage} label="杠杆告警" partialLabel="已确认杠杆告警" metric={data ? overviewAlerts(rows, 'leverage_alert') : null} title={data?.alerts.long_leverage_limit == null || data?.alerts.short_leverage_limit == null ? '尚未提供杠杆告警阈值' : `多头 > ${data.alerts.long_leverage_limit}，空头 > ${data.alerts.short_leverage_limit}`} alert />
        <CoverageSummary {...coverage} label="超时告警" partialLabel="已确认超时告警" metric={data ? overviewAlerts(rows, 'timeout_alert') : null} title={data?.alerts.timeout_secs == null ? '尚未提供超时告警阈值' : `权益数据超过 ${data.alerts.timeout_secs} 秒未更新`} alert />
      </div>
    </section>
    {error && <Alert tone="error" className="mb-4">更新失败：{error}。{data ? '当前保留上次数据。' : '请刷新重试。'}</Alert>}
    {blocked.length > 0 && <Alert role="alert" tone="error" className="mb-4 break-words">
      <strong>禁止滚仓</strong> · {blocked.map(row => row.account).join('、')} 有启用策略缺少每份金额。
      <a href={routes.configNominalLeverage} className="ml-2 underline">查看并补齐策略金额</a>
    </Alert>}
    {externalIssues && <Alert tone="warning" className="mb-4">外部账户正在同步或数据已过期。顶部小计仅计入有有效数据的账户。</Alert>}
    {rows.some(row => row.account_kind === 'fr' || row.account_kind === 'mm') && <p className="mb-4 text-sm text-muted">FR/MM 今日盈利 = 已实现交易盈亏 + 实际资金费 − 手续费 − 借贷利息，约每 5 分钟更新。{rows.some(row => row.account_kind === 'fr') && 'FR 减仓留下的单腿盈亏，按数量计入两腿平仓或恢复对冲的当天。'}权益及权益回撤反映账户净值。</p>}
    <section className="overview-panel" aria-labelledby="overview-table-title">
      <div className="overview-table-toolbar">
        <div className="overview-table-title"><h2 id="overview-table-title">账户监控</h2><span>{user.username}</span></div>
        <div className="overview-table-actions">
          <label className="overview-search"><Search size={16} /><input type="search" aria-label="搜索账户" placeholder="搜索账户" value={search} onChange={event => setSearch(event.target.value)} /></label>
          <Button type="button" onClick={() => setFilterOpen(value => !value)} aria-expanded={filterOpen} aria-controls="overview-account-filter"><Filter size={14} />账户筛选<ChevronDown size={13} /></Button>
          <Button type="button" onClick={() => void refresh()} disabled={refreshing} aria-label="刷新数据"><RefreshCw size={14} /></Button>
        </div>
      </div>
      {filterOpen && <div id="overview-account-filter" className="overview-account-filter">
        <div><strong>选择展示的账户</strong><button type="button" onClick={() => setHidden(new Set())}>全选</button><button type="button" onClick={() => setHidden(new Set(accounts.map(account => account.source_id)))}>全不选</button><button type="button" aria-label="收起账户筛选" onClick={() => setFilterOpen(false)}><X size={16} /></button></div>
        <fieldset><legend className="sr-only">展示账户</legend>{accounts.map(account => <label key={account.source_id}><input type="checkbox" checked={!hidden.has(account.source_id)} onChange={() => setHidden(previous => { const next = new Set(previous); if (next.has(account.source_id)) next.delete(account.source_id); else next.add(account.source_id); return next })} />{account.account}</label>)}</fieldset>
      </div>}
      <div className="overview-table-scroll" tabIndex={0} role="region" aria-label="账户监控数据表，可横向滚动" aria-busy={refreshing || data?.loading}>
        <table className="overview-table">
          <thead><tr><th scope="col" className="overview-index">#</th>{sortColumn('account', '账号')}{columns.map(column => sortColumn(column.key, column.label))}</tr></thead>
          <tbody>{!data && !error ? Array.from({ length: 6 }, (_, index) => <tr key={index} className="overview-skeleton" aria-hidden="true">{Array.from({ length: columns.length + 2 }, (_, col) => <td key={col}><span /></td>)}</tr>) : rows.map((row, index) => <AccountRow key={row.source_id} row={row} index={index} columns={columns} dated={Boolean(date)} />)}</tbody>
        </table>
        {data && rows.length === 0 && <div className="overview-empty">没有匹配的账户</div>}
      </div>
    </section>
  </AppShell>
}

function Summary({ label, value, title, note, warn }: { label: string; value: string; title?: string; note?: string; warn?: boolean }) {
  return <div className={`overview-stat ${warn ? 'warn' : ''}`} title={title}><p>{label}</p><strong>{value}</strong>{note && <small>{note}</small>}</div>
}

function CoverageSummary({ label, partialLabel, metric, rows, pending, format = String, title, alert }: {
  label: string
  partialLabel: string
  metric: OverviewCoverage | null
  rows: number
  pending: boolean
  format?: (value: number) => string
  title: string
  alert?: boolean
}) {
  const incomplete = metric != null && (metric.covered < rows || pending)
  const note = incomplete ? `${metric.covered}/${rows} 个账户${pending ? ' · 外部数据待同步' : ''}` : undefined
  const value = metric?.value
  return <Summary label={incomplete && value != null ? partialLabel : label} value={value == null ? '—' : format(value)} title={title} note={note} warn={!!alert && (value ?? 0) > 0} />
}

function AccountRow({ row, index, columns, dated }: { row: OverviewRow; index: number; columns: Column[]; dated: boolean }) {
  const unpricedAssets = row.position_unpriced_assets ?? []
  const status = row.venue === 'ctp' || row.venue === 'yida'
    ? nativeSourceStatus(row.collection_status === 'historical' ? { collection_status: 'historical' } : row)
    : null
  const positionNotice = unpricedAssets.length > 0
    ? `仓位、杠杆和轧差仅包含已定价持仓；未计入缺价资产：${unpricedAssets.join('、')}。缺价资产金额未知，未按零估值。`
    : undefined
  return <tr data-source={row.source_id}>
    <td className="overview-index">{index + 1}</td>
    <th scope="row" className="overview-account-cell">
      <a href={isExternalOverview(row) ? row.detail_url ?? undefined : routes.nav(row.source_id)} title={[`查看 ${row.account} 的净值`, status?.title].filter(Boolean).join(' · ')}>{row.account}</a>
      {isExternalOverview(row) && <span className="ml-2 text-[10px] text-muted">{row.account_kind?.toUpperCase()}{row.collection_status === 'stale' ? ' · 已过期' : row.collection_status === 'loading' ? ' · 同步中' : row.collection_status === 'unavailable' ? ' · 暂不可用' : ''}</span>}
      {positionNotice && <details className="text-xs font-normal text-amber-700"><summary className="cursor-pointer">部分估值</summary><span>{positionNotice}</span></details>}
    </th>
    {columns.map(column => {
      const indicativeEquity = column.key === 'equity' && row.equity == null && row.sdk_market_value != null
      const value = indicativeEquity ? row.sdk_market_value : columnValue(row, column.key, dated)
      const time = column.key === 'date_ms' || column.key === 'queried_at_ms'
      const profit = column.key === 'today_profit' || column.key === 'profit_percent'
      const partialPosition = positionNotice && ['long_position', 'short_position', 'long_leverage', 'short_leverage', 'net_position'].includes(column.key)
      const alert = column.key === 'date_ms' && (row.timeout_alert || row.collection_status === 'stale') || (column.key === 'long_leverage' || column.key === 'short_leverage') && row.leverage_alert
      const className = alert ? 'overview-stale' : profit && value != null && value !== 0 ? value > 0 ? 'overview-positive' : 'overview-negative' : time ? 'overview-time' : column.key === 'equity' ? 'overview-equity' : ''
      const side = sideClass(column.key)
      const nominal = column.key === 'nominal_leverage'
      const formatted = nominal ? (dated ? '—' : nominalLeveragePair(value, row.target_nominal_leverage))
        : value == null ? '—' : time ? dateTime.format(value) : column.digits != null ? value.toFixed(column.digits) : number(value, row.quote_currency ?? '')
      const fundsDate = column.key === 'date_ms' && row.funds_as_of_ms != null && value === row.funds_as_of_ms
      const historicalFunds = row.funds_status === 'historical' && (fundsDate || column.key === 'equity' || column.key === 'margin')
      const dailyFundsMissing = row.quote_currency === 'CNY' && value == null && ['yesterday_equity', 'today_profit', 'profit_percent'].includes(column.key)
      const cnTradingDayNote = row.quote_currency !== 'CNY' ? undefined
        : ['yesterday_equity', 'today_profit', 'profit_percent'].includes(column.key) && value != null
          ? `交易日 ${row.funds_trading_day ?? ''}（夜盘归下一交易日）：昨日权益为柜台上一交易日结算权益；今日盈利 = 权益 − 昨日权益 − 入金 + 出金`
          : column.key === 'max_drawdown_15d_percent'
            ? value == null ? '需连续 15 个交易日的柜台资金记录；缺少任一工作日（含节假日）时不计算' : '最近 15 个交易日按柜台结算权益逐日收益计算，扣除出入金'
            : undefined
      const reconstructed = row.history_rebuilt_at_ms != null && ['yesterday_equity', 'today_profit', 'profit_percent', 'max_drawdown_15d_percent'].includes(column.key)
      const ltpMargin = row.margin_kind === 'ltp_frozen' && ['margin', 'margin_percent'].includes(column.key)
      const updated = row.history_rebuilt_at_ms == null ? '' : `；更新时间 ${dateTime.format(row.history_rebuilt_at_ms)} 上海时间`
      const sdkNote = indicativeEquity ? [
        'SDK 估值', '行情时间未核验', row.funds_trading_day ? `交易日 ${row.funds_trading_day}` : undefined,
        historicalFunds ? row.funds_historical_reason ?? '历史资金观察' : undefined,
      ].filter(Boolean).join(' · ') : undefined
      const positionCell = row.position_status && ['long_position', 'short_position', 'long_leverage', 'short_leverage', 'net_position'].includes(column.key)
      const positionTitle = positionCell && row.position_as_of_ms != null
        ? [`持仓截至 ${dateTime.format(row.position_as_of_ms)}`, row.position_historical_reason,
          value == null ? '估值不可用' : undefined].filter(Boolean).join(' · ')
        : undefined
      const nominalTitle = nominal ? dated ? '名义杠杆率仅提供最新值'
        : value == null ? column.reason : '实际 / 目标。实际名义杠杆率 = Σ（策略份数 × 每份金额）÷ 当前账户权益' + (row.nominal_leverage_partial ? '，仅计入已配置金额的策略' : '')
        : undefined
      const title = nominalTitle ?? sdkNote ?? positionTitle ?? (historicalFunds ? row.funds_historical_reason ?? '历史资金观察'
        : fundsDate ? '柜台资金观察时间（上海时间）'
        : dailyFundsMissing ? '缺少柜台上一交易日结算权益（按交易日，夜盘归下一交易日）'
        : cnTradingDayNote ? cnTradingDayNote
        : ltpMargin ? 'LTP 实际冻结／占用保证金；占比 = 占用保证金 ÷ 实时权益 × 100%' : partialPosition ? positionNotice : (row.account_kind === 'fr' || row.account_kind === 'mm') && profit
        ? value == null ? 'FR/MM 已实现收益历史尚不可用，或缺少正的零点权益以计算收益率' : `FR/MM 按当日已实现交易盈亏 + 实际资金费 − 手续费 − 借贷利息计算，不含未平仓浮盈亏；盈亏比例以零点权益为分母${updated}`
        : value == null ? column.reason : time ? '上海时间' : reconstructed
          ? row.account_kind === 'fr' || row.account_kind === 'mm' ? `按事实权益与 NAV 总盈亏重建，包含浮盈亏${updated}` : `按账户费后净值（含账户当前选择的资金费口径）倒算，每日重算${updated}`
          : undefined)
      return <td key={column.key} className={className} title={title}>
        {side && value != null ? <span className={`overview-side-value ${side}`}>{formatted}</span> : formatted}
        {nominal && !dated && row.nominal_leverage_partial && <small className="block text-rose-700">{value != null ? '部分策略 · ' : '缺金额 · '}禁止滚仓</small>}
        {!dated && column.key.startsWith('settlement_') && row.settlement_archive && <small className="block text-muted">结算至 {row.settlement_archive.through_day}</small>}
        {ltpMargin && column.key === 'margin' && value != null && <span className="block text-[10px] text-muted">LTP 占用</span>}
        {partialPosition && value != null && <sup aria-label="仅已定价持仓">*</sup>}
      </td>
    })}
  </tr>
}
