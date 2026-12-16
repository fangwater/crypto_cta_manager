import { useState } from 'react'
import type { NominalLeverageSettings, ShareRollRequest, ShareRollSettings } from '../../api'
import { Alert, Badge } from '../../components/ui/Badge'
import { Button } from '../../components/ui/Button'
import { Input, Label } from '../../components/ui/Field'
import { money } from '../../format'
import { nominalLeveragePair } from '../../lib/accountOverview'

const shanghai = new Intl.DateTimeFormat('zh-CN', {
  timeZone: 'Asia/Shanghai', dateStyle: 'short', timeStyle: 'short', hourCycle: 'h23',
})

type Props = {
  item: NominalLeverageSettings['accounts'][number]
  saving: boolean
  onDisplay: () => void
  onSave: (request: ShareRollRequest) => void
}

export function ShareRollRow({ item, saving, onDisplay, onSave }: Props) {
  const { account, roll } = item
  return <section className="space-y-3 py-4" aria-label={account}>
    <div className="flex flex-wrap items-center justify-between gap-2">
      <div className="flex min-w-0 flex-wrap items-center gap-2">
        <span className="break-all text-sm font-semibold" title={item.source_id}>{account}</span>
        {roll && <Badge>{roll.following ? '跟随 Virtual' : '独立策略'}</Badge>}
        {roll?.pending && <Badge tone="warning">配置待同步</Badge>}
        {roll?.next_roll_ms != null && !roll.partial && <Badge tone={roll.last_error ? 'warning' : 'success'}>{roll.last_error ? '滚仓待重试' : '自动滚仓中'}</Badge>}
      </div>
      <label className="flex items-center gap-2 text-xs text-muted">
        <input type="checkbox" checked={item.enabled} disabled={saving || !item.can_configure}
          aria-label={`${account} 总览显示名义杠杆率`} onChange={onDisplay} />总览显示
      </label>
    </div>
    {roll && <>
      <div className="flex flex-wrap gap-x-5 gap-y-1 text-xs tabular-nums text-muted">
        <span>名义金额 {roll.nominal_usdt == null ? '—' : `${money(roll.nominal_usdt)} USDT`}</span>
        <span>实际 / 目标 {nominalLeveragePair(roll.current_leverage, roll.target_leverage ?? roll.current_leverage)}</span>
        {roll.last_roll_ms != null && <span>上次滚仓 {shanghai.format(roll.last_roll_ms)}（上海）</span>}
        {roll.next_roll_ms != null && <span>下次滚仓 {shanghai.format(roll.next_roll_ms)}（上海）</span>}
      </div>
      {item.can_configure && <RollForm key={`${roll.target_leverage}-${roll.interval_days}-${roll.next_roll_ms}`}
        roll={roll} account={account} saving={saving} onSave={onSave} />}
      {roll.partial ? <Alert role="alert" tone="error" className="break-words text-xs">
        <strong>禁止整户滚仓</strong> · 请补齐所有启用策略的每份金额。
        {roll.missing_strategies?.length > 0 && <span>缺少金额的可见策略有 {roll.missing_strategies.join('、')}。</span>}
        {roll.next_roll_ms != null && '补齐后按原计划恢复，已到期的账户将自动重试。'}
      </Alert> : roll.last_error ? <p className="text-xs text-amber-700">{roll.last_error}，恢复后自动重试。</p>
        : roll.current_leverage == null && <p className="text-xs text-muted">
          {roll.nominal_usdt == null ? '暂无有效的启用份数。' : '等待有效实时权益。'}
        </p>}
    </>}
  </section>
}

function RollForm({ roll, account, saving, onSave }: Pick<Props, 'saving' | 'onSave'> & { roll: ShareRollSettings; account: string }) {
  const [target, setTarget] = useState<string | null>(null)
  const value = target ?? String(roll.target_leverage ?? roll.current_leverage ?? '')
  const [enabled, setEnabled] = useState(roll.next_roll_ms != null)
  return <form onSubmit={event => {
    event.preventDefault()
    const days = Number(new FormData(event.currentTarget).get('days'))
    onSave({ enabled, interval_days: days, target_leverage: Number(value) })
  }}>
    <fieldset disabled={saving} className="grid min-w-0 grid-cols-2 items-end gap-3 lg:grid-cols-[minmax(0,1fr)_8rem_auto_auto]">
      <div className="min-w-0">
        <div className="mb-1.5 flex flex-wrap justify-between gap-x-2 text-xs font-medium text-muted">
          目标名义杠杆率
          {roll.current_leverage != null && <button type="button" className="text-brand hover:underline"
            onClick={() => setTarget(String(roll.current_leverage))}>用当前值</button>}
        </div>
        <Input type="number" step="any" min="0" required placeholder="填写目标" aria-label={`${account} 目标名义杠杆率`}
          value={value} onChange={event => setTarget(event.target.value)} />
      </div>
      <Label className="min-w-0">间隔（天）
        <Input type="number" name="days" min="1" step="1" required defaultValue={roll.interval_days} aria-label={`${account} 滚仓间隔天数`} />
      </Label>
      <label className="flex h-9 items-center gap-2 text-sm">
        <input type="checkbox" checked={enabled} disabled={roll.partial && !enabled} aria-label={`${account} 自动份数滚仓`}
          onChange={event => setEnabled(event.target.checked)} />自动滚仓
      </label>
      <Button type="submit" aria-label={`保存 ${account} 滚仓设置`}
        disabled={!Number.isFinite(Number(value)) || Number(value) <= 0 || (enabled && (roll.partial || roll.current_leverage == null))}>保存设置</Button>
    </fieldset>
  </form>
}
