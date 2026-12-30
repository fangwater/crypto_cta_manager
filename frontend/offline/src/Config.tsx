import { useCallback, useEffect, useState, type FormEvent } from 'react'
import { Alert } from '../../src/components/ui/Badge'
import { Button } from '../../src/components/ui/Button'
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from '../../src/components/ui/Card'
import { Input, Label, Select } from '../../src/components/ui/Field'
import { get, send, time, toInput, type Account } from './data'
import { Header } from './Header'
import type { Session } from './session'

const HOUR_MS = 3_600_000
const frequencies: [number, string][] = [[1, '每 1 小时'], [2, '每 2 小时'], [3, '每 3 小时'], [6, '每 6 小时'], [12, '每 12 小时'], [24, '每天'], [0, '暂停同步']]
type Message = { tone: 'error' | 'success'; text: string } | null

/** Whole hours only, always Asia/Shanghai. */
const parts = (ms: number) => { const text = toInput(ms); return [text.slice(0, 10), text.slice(11, 13)] as const }
const joinParts = (date: string, hour: string) => Date.parse(`${date}T${hour}:00:00+08:00`)

function useAction(done: () => Promise<void> | void) {
  const [busy, setBusy] = useState(false)
  const [message, setMessage] = useState<Message>(null)
  const run = async (work: () => Promise<unknown>, success: string) => {
    setBusy(true)
    setMessage(null)
    try {
      await work()
      await done()
      setMessage({ tone: 'success', text: success })
    } catch (e) {
      setMessage({ tone: 'error', text: (e as Error).message })
    } finally {
      setBusy(false)
    }
  }
  return { busy, message, setMessage, run }
}

function syncText({ sync, sync_hours: hours, next_sync_ms: next }: Account) {
  const last = !sync ? '尚未同步' : sync.finished_ms == null ? `${time(sync.started_ms)} 开始，进行中或已中断`
    : `${time(sync.finished_ms)} ${sync.ok ? '成功' : '失败，保留上一份数据'}`
  return [last, hours === 0 ? '已暂停' : next == null || next <= Date.now() ? '5 分钟内' : `约 ${time(next)}`]
}

function AccountCard({ account, reload }: { account: Account; reload: () => Promise<void> }) {
  const earliest = account.data_start_ms == null ? null : Math.ceil(account.data_start_ms / HOUR_MS) * HOUR_MS
  const configured = account.start_ms !== account.data_start_ms ? account.start_ms : null
  const [custom, setCustom] = useState(configured != null)
  const [[date, hour], setStart] = useState(() => parts(configured ?? earliest ?? 0))
  const [hours, setHours] = useState(account.sync_hours)
  const { busy, message, setMessage, run } = useAction(reload)
  const [last, next] = syncText(account)
  const options = frequencies.some(([value]) => value === hours) ? frequencies : [[hours, `每 ${hours} 小时`] as [number, string], ...frequencies]

  function save(event: FormEvent) {
    event.preventDefault()
    const start = custom ? joinParts(date, hour) : null
    if (start != null && !Number.isFinite(start)) { setMessage({ tone: 'error', text: '请选择开始日期' }); return }
    void run(() => send('PUT', `/api/accounts/${encodeURIComponent(account.source_id)}/settings`, { start_ms: start, sync_hours: hours }), '已保存')
  }

  return <Card>
    <CardHeader><CardTitle>{account.account}</CardTitle><CardDescription>{account.source_id} · 上次同步 {last} · 下次 {next}</CardDescription></CardHeader>
    <CardContent>
      <form className="grid gap-4 md:grid-cols-[180px_180px_160px_110px_auto] md:items-end md:justify-start" onSubmit={save}>
        <Label>同步频率<Select value={hours} onChange={e => setHours(Number(e.target.value))}>
          {options.map(([value, text]) => <option key={value} value={value}>{text}</option>)}</Select></Label>
        <Label>净值开始时间<Select value={custom ? 'custom' : 'earliest'} onChange={e => setCustom(e.target.value === 'custom')}>
          <option value="earliest">最早的数据</option><option value="custom">指定时间</option></Select></Label>
        <Label>日期<Input type="date" value={date} disabled={!custom} min={earliest == null ? undefined : parts(earliest)[0]} max={account.end_ms == null ? undefined : parts(account.end_ms)[0]}
          onChange={e => setStart([e.target.value, hour])} /></Label>
        <Label>小时<Select value={hour} disabled={!custom} onChange={e => setStart([date, e.target.value])}>
          {Array.from({ length: 24 }, (_, i) => String(i).padStart(2, '0')).map(h => <option key={h} value={h}>{h}:00</option>)}</Select></Label>
        <Button type="submit" variant="primary" disabled={busy}>{busy ? '保存中…' : '保存'}</Button>
      </form>
      <p className="mt-3 text-xs text-subtle">净值从开始时间的 0 起算，此前的盈亏不计入。可选范围：{time(earliest)} 至 {time(account.end_ms)}（上海时间）。</p>
      {message && <Alert tone={message.tone} className="mt-3">{message.text}</Alert>}
    </CardContent>
  </Card>
}

function Users({ session }: { session: Session }) {
  const [users, setUsers] = useState<string[]>([])
  const [name, setName] = useState('')
  const [password, setPassword] = useState('')
  const [target, setTarget] = useState(session.username)
  const [next, setNext] = useState('')
  const [repeat, setRepeat] = useState('')
  const reload = useCallback(async () => setUsers(await get<string[]>('/api/users')), [])
  const { busy, message, setMessage, run } = useAction(reload)
  useEffect(() => { reload().catch((e: Error) => setMessage({ tone: 'error', text: e.message })) }, [reload, setMessage])

  return <Card>
    <CardHeader><CardTitle>登录账号</CardTitle><CardDescription>所有账号权限相同，都能查看净值和修改配置。密码至少 6 位。</CardDescription></CardHeader>
    <CardContent className="space-y-5">
      <ul className="divide-y divide-border-soft rounded-lg border border-border-soft">
        {users.map(user => <li key={user} className="flex items-center justify-between gap-3 px-4 py-2 text-sm text-ink">
          <span>{user}{user === session.username && <small className="ml-2 text-subtle">当前登录</small>}</span>
          {user !== session.username && <Button size="sm" variant="danger" disabled={busy} onClick={() => {
            if (confirm(`删除账号 ${user}？`)) void run(async () => { await send('DELETE', `/api/users/${encodeURIComponent(user)}`); if (target === user) setTarget(session.username) }, `已删除 ${user}`)
          }}>删除</Button>}
        </li>)}
      </ul>
      <form className="grid gap-4 md:grid-cols-[180px_180px_180px_auto] md:items-end md:justify-start" onSubmit={event => {
        event.preventDefault()
        if (next !== repeat) { setMessage({ tone: 'error', text: '两次输入的密码不一致' }); return }
        void run(async () => { await send('PUT', '/api/users', { username: target, password: next }); setNext(''); setRepeat('') }, `已修改 ${target} 的密码`)
      }}>
        <Label>修改密码<Select value={target} onChange={e => setTarget(e.target.value)}>{users.map(user => <option key={user}>{user}</option>)}</Select></Label>
        <Label>新密码<Input type="password" autoComplete="new-password" value={next} onChange={e => setNext(e.target.value)} required minLength={6} /></Label>
        <Label>确认新密码<Input type="password" autoComplete="new-password" value={repeat} onChange={e => setRepeat(e.target.value)} required minLength={6} /></Label>
        <Button type="submit" disabled={busy}>修改密码</Button>
      </form>
      <form className="grid gap-4 md:grid-cols-[180px_180px_auto] md:items-end md:justify-start" onSubmit={event => {
        event.preventDefault()
        void run(async () => { await send('POST', '/api/users', { username: name.trim(), password }); setName(''); setPassword('') }, `已添加 ${name.trim()}`)
      }}>
        <Label>新账号<Input autoComplete="off" value={name} onChange={e => setName(e.target.value)} required minLength={3} /></Label>
        <Label>密码<Input type="password" autoComplete="new-password" value={password} onChange={e => setPassword(e.target.value)} required minLength={6} /></Label>
        <Button type="submit" disabled={busy}>添加账号</Button>
      </form>
      {message && <Alert tone={message.tone}>{message.text}</Alert>}
    </CardContent>
  </Card>
}

export default function Config({ session }: { session: Session }) {
  const [accounts, setAccounts] = useState<Account[] | null>(null)
  const [error, setError] = useState<string | null>(null)
  const reload = useCallback(async () => setAccounts(await get<Account[]>('/api/accounts')), [])
  useEffect(() => { reload().catch((e: Error) => setError(e.message)) }, [reload])

  return <div className="min-h-screen bg-canvas">
    <Header session={session} />
    <main className="mx-auto w-full max-w-[1240px] space-y-5 px-5 py-6 sm:px-6">
      {error && <Alert tone="error">{error}</Alert>}
      <h2 className="text-lg font-semibold text-ink">账户同步与净值</h2>
      {accounts?.map(account => <AccountCard key={account.source_id} account={account} reload={reload} />)}
      <h2 className="pt-2 text-lg font-semibold text-ink">账号密码</h2>
      <Users session={session} />
    </main>
  </div>
}
