import { useEffect, useState } from 'react'
import { getNominalLeverageSettings, setAccountNominalLeverage, setAccountShareRoll, setStrategyNominalAmount, type NominalLeverageSettings } from '../../api'
import { useAuth } from '../../components/AuthGate'
import { ConfigShell } from '../../components/ConfigShell'
import { ShareRollRow } from './ShareRollRow'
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
            <div className="flex flex-wrap items-center justify-between gap-2">
              <CardTitle>账户名义杠杆率与自动份数滚仓</CardTitle>
              <Button type="button" size="sm" disabled={saving} onClick={() => void withWrite(async () => {
                setSettings(await getNominalLeverageSettings())
                return '账户数据已刷新'
              })}>刷新账户数据</Button>
            </div>
            <CardDescription>目标默认取当前名义杠杆率。开启后从保存时起计时，默认每 7 天按实时权益 × 目标杠杆率调整一次。</CardDescription>
            <CardDescription>按当前配比缩放 Virtual 跟随倍率或独立策略份数，向下保留两位小数。低于 0.01 将调至 0 并停止对应贡献。关闭总览显示不会暂停滚仓。</CardDescription>
          </CardHeader>
          <CardContent className="divide-y divide-border-soft">
            {settings.accounts.map(item => <ShareRollRow key={item.source_id} item={item} saving={saving}
              onDisplay={() => void withWrite(async () => {
                const enabled = !item.enabled
                await setAccountNominalLeverage(item.source_id, enabled)
                setSettings(current => current && ({ ...current, accounts: current.accounts.map(account =>
                  account.source_id === item.source_id ? { ...account, enabled } : account,
                ) }))
                return `${item.account} 名义杠杆率已${enabled ? '显示' : '隐藏'}`
              })}
              onSave={request => void withWrite(async () => {
                await setAccountShareRoll(item.source_id, request)
                setSettings(await getNominalLeverageSettings())
                return `${item.account} 已保存，自动滚仓${request.enabled ? '已开启' : '已关闭'}`
              })}
            />)}
            {settings.accounts.length === 0 && <p className="text-sm text-muted">没有可用账户</p>}
          </CardContent>
        </Card>
        <Card>
          <CardHeader>
            <CardTitle>每份策略金额（USDT）</CardTitle>
            <CardDescription>留空并保存可清除金额。任一启用策略缺少金额，整个账户将触发告警并禁止滚仓。</CardDescription>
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
                  setSettings(await getNominalLeverageSettings())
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
      </>}
  </ConfigShell>
}
