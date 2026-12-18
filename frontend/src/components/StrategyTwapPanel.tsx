import { useMemo, useState } from 'react'
import type { FeeMode, TheoreticalStrategyNav } from '../types'
import { money, signedClass, timestampUs } from '../format'
import { comparisonEntries, selectedBindings } from '../lib/strategyComparison'
import { NavTimelineChart, strategyColor } from './NavTimelineChart'

function Amount({ value, cost = false }: { value: number | null, cost?: boolean }) {
  return <td className={`numeric mono ${value == null ? '' : signedClass(cost ? -value : value)}`}>{value == null ? '—' : money(value)}</td>
}

export function StrategyTwapPanel({ rows, feeMode, embedded = false }: {
  rows: TheoreticalStrategyNav[], feeMode: FeeMode, embedded?: boolean
}) {
  const [selected, setSelected] = useState<Set<string> | null>(null)
  const entries = useMemo(() => comparisonEntries(rows, feeMode), [rows, feeMode])
  const checked = selectedBindings(entries, selected)
  const multiSource = rows.some(row => row.source_id !== rows[0].source_id)
  const visible = entries.filter(item => checked.has(item.key)).map(({ row, reason, colorIndex }) =>
    ({ ...row, colorIndex, actual_points: reason ? [] : row.actual_points }))
  const toggle = (key: string) => {
    const next = new Set(checked)
    if (next.has(key)) next.delete(key)
    else next.add(key)
    setSelected(next)
  }
  const last = rows[0]?.points.at(-1)
  if (!last) return <div className="chart-notice" role="status">暂无可对比的策略净值点</div>
  const fee = feeMode === 'after' ? '费后' : '费前'
  return (
    <section className="twap-comparison" aria-label="分策略理论净值">
      {!embedded && <div className="panel-heading">
        <h2>分策略理论与实际净值</h2>
      </div>}
      <div className="strategy-twap-summary">
        <strong>{fee} · 不含资金费</strong>
        <span className="twap-line">实际</span>
        <span className="twap-line twap-line--dashed">理论 TWAP</span>
        <span>截至 {timestampUs(last.ts_us)}</span>
        <span>按当前下单模板回算，差额为理论减实际。</span>
      </div>
      <div className="chart-body has-picker">
        <div className="chart-stage">
          {visible.length > 0 ? <NavTimelineChart mode="strategies" contributions={visible} feeMode={feeMode}
            points={[]} theoretical={[]} strategyPoints={[]} symbolPoints={[]} visibleSeries={[]} />
            : <div className="chart-empty">勾选策略查看理论与实际净值</div>}
        </div>
        <aside className="symbol-curve-picker" aria-label="分策略 TWAP 曲线选择">
          <div className="symbol-curve-picker__header">
            <strong>策略 {visible.length} / {entries.length}</strong>
            <div className="symbol-curve-picker__actions">
              <button type="button" disabled={visible.length === entries.length}
                onClick={() => setSelected(new Set(entries.map(item => item.key)))}>全选</button>
              <button type="button" disabled={!visible.length} onClick={() => setSelected(new Set())}>全不选</button>
            </div>
          </div>
          <div className="symbol-curve-picker__list">
            {entries.map(({ row, key, colorIndex }) => (
              <label key={key} title={row.source_id}>
                <input type="checkbox" checked={checked.has(key)} onChange={() => toggle(key)} />
                <span className="series-swatch" style={{ backgroundColor: strategyColor(colorIndex) }} />
                <span className="twap-binding">{row.binding_name}
                  <small>{row.twap_minutes.length ? row.twap_minutes.join(' / ') + ' 分钟' : '仅期初持仓'}
                    {multiSource && ' · ' + row.source_id}
                  </small>
                </span>
              </label>
            ))}
          </div>
        </aside>
      </div>
      <div className="table-wrap">
        <table>
          <thead>
            <tr>
              <th>策略绑定</th><th>账户</th><th className="numeric">TWAP（分钟）</th>
              <th className="numeric">理论净值</th><th className="numeric">实际净值</th>
              <th className="numeric">理论 − 实际</th>
              <th className="numeric">理论手续费</th><th className="numeric">实际手续费</th>
            </tr>
          </thead>
          <tbody>
            {entries.map(({ row, key, theory, actual, gap, theoryFee, actualFee, reason }) => (
              <tr key={key}>
                <td><label><input type="checkbox" checked={checked.has(key)} onChange={() => toggle(key)} /> {row.binding_name}</label></td>
                <td>{row.source_id}</td>
                <td className="numeric mono">{row.twap_minutes.join(' / ') || '仅期初持仓'}</td>
                <Amount value={theory} />
                {reason ? <td className="text-muted">{reason}</td> : <Amount value={actual} />}
                <Amount value={gap} cost />
                <Amount value={theoryFee} cost />
                <Amount value={actualFee} cost />
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </section>
  )
}
