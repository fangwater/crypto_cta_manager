import { useEffect, useState } from 'react'
import { getNominalLeverageSettings, setAccountNominalLeverage, setStrategyNominalAmount, type NominalLeverageSettings } from '../../api'
import { useAuth } from '../../components/AuthGate'
import { ConfigShell } from '../../components/ConfigShell'
import { Badge } from '../../components/ui/Badge'
import { Button } from '../../components/ui/Button'
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from '../../components/ui/Card'
import { Input } from '../../components/ui/Field'
import { useConfigWrite } from '../../hooks/useConfigWrite'

export function StrategyAmountsPage() {
  const { nominalLeverageAvailable } = useAuth()
  const [settings, setSettings] = useState<NominalLeverageSettings | null>(null)
  const [loadError, setLoadError] = useState<string | null>(null)
  const [search, setSearch] = useState('')
  const { saving, error, notice, withWrite } = useConfigWrite()

  useEffect(() => {
    if (!nominalLeverageAvailable) return
    const controller = new AbortController()
    void getNominalLeverageSettings(controller.signal).then(setSettings).catch((reason: unknown) => {
      if (!controller.signal.aborted) setLoadError(String(reason))
    })
    return () => controller.abort()
  }, [nominalLeverageAvailable])

  const strategies = settings?.strategies.filter(item =>
    item.strategy_name.toLowerCase().includes(search.trim().toLowerCase()),
  )

  return <ConfigShell
    section="nominal-leverage"
    title="策略金额"
    description="名义杠杆率 = 各已配置策略的份数 × 每份金额之和 ÷ 当前账户权益。"
    saving={saving}
    error={loadError ?? error}
    notice={notice}
  >
    {!nominalLeverageAvailable ? <p className="text-sm text-muted">当前服务未提供策略金额配置。</p>
      : !settings ? !loadError && <p role="status" className="text-sm text-muted">正在加载策略金额配置…</p>
      : <>
        <Card>
          <CardHeader>
            <CardTitle>每份策略金额（USDT）</CardTitle>
            <CardDescription>留空并保存可清除金额。账户包含未配置金额的启用策略时，总览会标记「部分策略」。</CardDescription>
          </CardHeader>
          <CardContent>
            <Input className="mb-3 max-w-sm" type="search" aria-label="搜索策略" placeholder="搜索策略" value={search} onChange={event => setSearch(event.target.value)} />
            <div className="divide-y divide-border-soft">
              {strategies?.map(item => <form key={item.strategy_name} className="grid gap-2 py-2 sm:grid-cols-[minmax(0,1fr)_minmax(13rem,auto)] sm:items-center" onSubmit={event => {
                event.preventDefault()
                const value = String(new FormData(event.currentTarget).get('amount') ?? '').trim()
                const amount = value ? Number(value) : null
                void withWrite(async () => {
                  await setStrategyNominalAmount(item.strategy_name, amount)
                  setSettings(current => current && ({ ...current, strategies: current.strategies.map(strategy =>
                    strategy.strategy_name === item.strategy_name ? { ...strategy, amount_per_share_usdt: amount } : strategy,
                  ) }))
                  return `${item.strategy_name} 已保存`
                })
              }}>
                <span className="break-all text-sm font-medium">{item.strategy_name}</span>
                {item.can_configure ? <div className="flex items-center gap-2">
                  <Input className="max-w-44" name="amount" type="number" min="0" step="any" aria-label={`${item.strategy_name} 每份金额（USDT）`}
                    defaultValue={item.amount_per_share_usdt ?? ''} placeholder="—" disabled={saving} />
                  <Button type="submit" size="sm" disabled={saving} aria-label={`保存 ${item.strategy_name} 金额`}>保存</Button>
                </div> : <span className="text-sm tabular-nums text-muted">{item.amount_per_share_usdt ?? '—'}</span>}
              </form>)}
              {strategies?.length === 0 && <p className="py-4 text-sm text-muted">没有匹配的策略</p>}
            </div>
          </CardContent>
        </Card>
        <Card>
          <CardHeader>
            <CardTitle>账户显示</CardTitle>
            <CardDescription>开启后，账户监控总览会显示该账户的名义杠杆率。</CardDescription>
          </CardHeader>
          <CardContent className="grid gap-x-5 sm:grid-cols-2">
            {settings.accounts.map(item => <div key={item.source_id} className="flex items-center justify-between gap-2 border-b border-border-soft py-2">
              <span className="min-w-0 break-words text-sm" title={item.source_id}>{item.account}</span>
              <div className="flex shrink-0 items-center gap-2">
                <Badge tone={item.enabled ? 'success' : 'neutral'}>{item.enabled ? '已开启' : '已关闭'}</Badge>
                {item.can_configure && <Button type="button" size="sm" disabled={saving} aria-label={`${item.enabled ? '关闭' : '开启'} ${item.account} 名义杠杆率`} onClick={() => {
                  const enabled = !item.enabled
                  void withWrite(async () => {
                    await setAccountNominalLeverage(item.source_id, enabled)
                    setSettings(current => current && ({ ...current, accounts: current.accounts.map(account =>
                      account.source_id === item.source_id ? { ...account, enabled } : account,
                    ) }))
                    return `${item.account} 名义杠杆率已${enabled ? '开启' : '关闭'}`
                  })
                }}>{item.enabled ? '关闭' : '开启'}</Button>}
              </div>
            </div>)}
            {settings.accounts.length === 0 && <p className="text-sm text-muted">没有可用账户</p>}
          </CardContent>
        </Card>
      </>}
  </ConfigShell>
}
