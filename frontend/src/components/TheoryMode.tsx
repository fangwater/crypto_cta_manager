import { setStrategyTwap } from '../api'
import { useConfigWrite } from '../hooks/useConfigWrite'
import type { DashboardAccount } from '../types'

interface Props {
  account: DashboardAccount
  onChange: (id: string, enabled: boolean) => void
}

export function TheoryMode({ account, onChange }: Props) {
  const { saving, error, withWrite } = useConfigWrite()
  const enabled = account.strategy_twap_enabled
  if (enabled == null) return null
  const editable = account.access_level === 'configure'
  return <div className="flex flex-wrap items-center gap-x-3 gap-y-1 text-xs">
    <label className="flex items-center gap-2 font-medium text-ink">
      理论净值模式
      <select className="h-8 rounded-lg border border-border bg-surface px-2 text-sm disabled:opacity-75"
        value={enabled ? 'aggregate' : 'standard'}
        disabled={saving || !editable}
        onChange={event => {
          const next = event.target.value === 'aggregate'
          void withWrite(async () => {
            await setStrategyTwap(account.source_id, next)
            onChange(account.source_id, next)
          })
        }}>
        <option value="standard">标准模式</option>
        <option value="aggregate">理论净值聚合模式</option>
      </select>
    </label>
    <span className="text-muted" role="status">
      {saving ? '正在保存…' : enabled ? '按当前模板分别回算，叠加为一条曲线' : '使用账户原有的理论参考'}
      {editable ? ' · 全账户生效，仅影响净值分析' : ' · 只读'}
    </span>
    {error && <span role="alert" className="text-rose-700">{error}</span>}
  </div>
}
