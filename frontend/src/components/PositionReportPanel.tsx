import { useEffect, useRef, useState } from 'react'
import { getPositionReport, positionReportUrl, savePositionReport, type PositionReportSettings } from '../api'
import { Alert, Badge } from './ui/Badge'
import { Button } from './ui/Button'
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from './ui/Card'
import { Input, Label } from './ui/Field'

const time = new Intl.DateTimeFormat('zh-CN', {
  timeZone: 'Asia/Shanghai', year: 'numeric', month: '2-digit', day: '2-digit', hour: '2-digit', minute: '2-digit', hourCycle: 'h23',
})

export function PositionReportPanel({ sourceId, canConfigure = true }: { sourceId: string; canConfigure?: boolean }) {
  const [settings, setSettings] = useState<PositionReportSettings | null>(null)
  const [start, setStart] = useState('')
  const [end, setEnd] = useState('')
  const [saving, setSaving] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const active = useRef<AbortController | null>(null)

  useEffect(() => {
    const controller = new AbortController()
    active.current = controller
    getPositionReport(sourceId, controller.signal)
      .then(value => { if (!controller.signal.aborted) setSettings(value) })
      .catch((reason: unknown) => {
        if (!controller.signal.aborted) setError(reason instanceof Error ? reason.message : '无法加载持仓报表设置')
      })
    return () => controller.abort()
  }, [sourceId])

  // The first report of an account follows within about a minute of turning it on.
  const waiting = !!settings?.enabled && settings.next_report_ms != null && settings.next_report_ms <= Date.now()
  useEffect(() => {
    if (!waiting) return
    const signal = active.current?.signal
    const timer = setInterval(() => {
      getPositionReport(sourceId, signal).then(value => { if (!signal?.aborted) setSettings(value) }).catch(() => undefined)
    }, 15000)
    return () => clearInterval(timer)
  }, [waiting, sourceId])

  async function save(enabled: boolean) {
    const signal = active.current?.signal
    setSaving(true)
    setError(null)
    try {
      const value = await savePositionReport(sourceId, enabled, signal)
      if (!signal?.aborted) setSettings(value)
    } catch (reason) {
      if (!signal?.aborted) setError(reason instanceof Error ? reason.message : '保存失败')
    } finally {
      if (!signal?.aborted) setSaving(false)
    }
  }

  if (settings && !settings.supported) return null
  const reversed = !!start && !!end && start > end
  return <Card>
    <CardHeader className="flex flex-wrap items-start justify-between gap-3">
      <div>
        <CardTitle>持仓报表</CardTitle>
        <CardDescription>每天上海时间 08:00 保存一次持仓：账户、时间、币种、数量、价格。数量为正是多头、为负是空头，价格为 08:00 的 1 分钟 K 线收盘价。</CardDescription>
      </div>
      {settings && <Badge tone={settings.enabled ? 'success' : 'neutral'}>{settings.enabled ? '已开启' : '未开启'}</Badge>}
    </CardHeader>
    <CardContent className="space-y-4">
      {error && <Alert>{error}</Alert>}
      {!settings ? !error && <p className="text-sm text-muted">加载设置中…</p> : <>
        {settings.enabled && settings.last_error && <Alert tone="warning">最近一次未生成，正在重试：{settings.last_error}</Alert>}
        <p className="text-sm text-muted">
          {settings.last_report_ms == null ? '还没有报表。' : `最近一份：${time.format(settings.last_report_ms)}，${settings.last_position_count ?? 0} 个持仓。`}
          {settings.enabled && settings.next_report_ms != null && (waiting ? ' 正在生成。' : ` 下一份：${time.format(settings.next_report_ms)}。`)}
        </p>
        {canConfigure && <Button variant={settings.enabled ? undefined : 'primary'} disabled={saving} onClick={() => void save(!settings.enabled)}>{settings.enabled ? '关闭每日报表' : '开启每日报表'}</Button>}
        {settings.last_report_ms != null && <div className="flex flex-wrap items-end gap-3 border-t border-border-soft pt-4">
          <Label>开始日期<Input type="date" value={start} onChange={event => setStart(event.target.value)} /></Label>
          <Label>结束日期<Input type="date" value={end} onChange={event => setEnd(event.target.value)} /></Label>
          {reversed ? <p className="text-sm text-muted">开始日期不能晚于结束日期</p>
            : <a className="text-sm font-medium text-brand underline" href={positionReportUrl(sourceId, start, end)} download>导出 CSV{start || end ? '' : '（全部）'}</a>}
        </div>}
      </>}
    </CardContent>
  </Card>
}
