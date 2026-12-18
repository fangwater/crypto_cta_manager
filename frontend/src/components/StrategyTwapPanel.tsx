import { useMemo, useState } from 'react'
import type { FeeMode, TheoreticalStrategyNav } from '../types'
import { money, signedClass, timestampUs } from '../format'
import { strategyComparison } from '../lib/strategyComparison'
import { NavTimelineChart } from './NavTimelineChart'

const keyOf = (row: TheoreticalStrategyNav) => JSON.stringify([row.source_id, row.binding_name])

function Amount({ value, cost = false }: { value: number | null, cost?: boolean }) {
  return <td className={`numeric mono ${value == null ? '' : signedClass(cost ? -value : value)}`}>{value == null ? '—' : money(value)}</td>
}

export function StrategyTwapPanel({ rows, feeMode, compare }: {
  rows: TheoreticalStrategyNav[], feeMode: FeeMode, compare: boolean
}) {
  const [selected, setSelected] = useState<Set<string> | null>(null)
  const entries = useMemo(() => rows.map(row => ({
    row, key: keyOf(row), ...strategyComparison(row, feeMode),
  })), [rows, feeMode])
  const first = entries.find(item => item.actual != null) ?? entries[0]
  const checked = (key: string) => selected?.has(key) ?? key === first?.key
  const visible = entries.filter(item => checked(item.key)).map(({ row, reason }) =>
    compare && !reason ? row : { ...row, actual_points: [] })
  const last = rows[0]?.points.at(-1)
  if (!last) return null
  const fee = feeMode === 'after' ? '费后' : '费前'
  return (
    <section className="strategy-section" aria-label="分策略理论净值">
      <div className="panel-heading">
        <div>
          <p className="eyebrow">TWAP</p>
          <h2>{compare ? '分策略理论与实际净值' : '分策略理论净值'} · {fee}</h2>
        </div>
        <span className="generation-time">截至 {timestampUs(last.ts_us)}</span>
      </div>
      <p className="chart-notice">
        按当前下单模板回算历史，勾选策略可叠加曲线。{compare
          ? '同色实线为实际，虚线为理论。差额按理论减实际计算，正值表示实际落后。两边均不含资金费。'
          : '切换到策略净值可与实际成交对比。理论净值不含资金费。'}
      </p>
      {visible.length > 0 && <NavTimelineChart mode="strategies" contributions={visible} feeMode={feeMode}
        points={[]} theoretical={[]} strategyPoints={[]} symbolPoints={[]} visibleSeries={[]} />}
      <div className="table-wrap">
        <table>
          <thead>
            <tr>
              <th>策略绑定</th><th>账户</th><th className="numeric">TWAP（分钟）</th>
              <th className="numeric">理论净值</th>
              {compare && <><th className="numeric">实际净值</th><th className="numeric">理论 − 实际</th></>}
              <th className="numeric">理论手续费</th>
              {compare && <th className="numeric">实际手续费</th>}
            </tr>
          </thead>
          <tbody>
            {entries.map(({ row, key, theory, actual, gap, theoryFee, actualFee, reason }) => (
              <tr key={key}>
                <td><label><input type="checkbox" checked={checked(key)} onChange={() => {
                  const next = new Set(selected ?? [first.key])
                  if (next.has(key)) next.delete(key)
                  else next.add(key)
                  setSelected(next)
                }} /> {row.binding_name}</label></td>
                <td>{row.source_id}</td>
                <td className="numeric mono">{row.twap_minutes.join(' / ') || '仅期初持仓'}</td>
                <Amount value={theory} />
                {compare && <>
                  {reason ? <td className="text-muted">{reason}</td> : <Amount value={actual} />}
                  <Amount value={gap} cost />
                </>}
                <Amount value={theoryFee} cost />
                {compare && <Amount value={actualFee} cost />}
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </section>
  )
}
