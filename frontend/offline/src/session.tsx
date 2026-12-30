import { LogIn } from 'lucide-react'
import { useEffect, useState, type FormEvent } from 'react'
import { Alert } from '../../src/components/ui/Badge'
import { Button } from '../../src/components/ui/Button'
import { Card, CardContent } from '../../src/components/ui/Card'
import { Input, Label } from '../../src/components/ui/Field'
import App from './App'
import Config from './Config'
import { get, send, setSignedOutHandler } from './data'

export type View = 'nav' | 'config'
const readView = (): View => location.hash === '#config' ? 'config' : 'nav'

export interface Session { username: string; view: View; logout: () => void }

export default function Root() {
  const [username, setUsername] = useState<string | null | undefined>(undefined)
  const [error, setError] = useState<string | null>(null)
  const [view, setView] = useState(readView)

  useEffect(() => {
    setSignedOutHandler(() => setUsername(null))
    get<{ username: string }>('/api/session').then(user => setUsername(user.username))
      .catch((e: Error) => setError(e.message))
    const change = () => setView(readView())
    addEventListener('hashchange', change)
    return () => removeEventListener('hashchange', change)
  }, [])

  if (username === null) return <Login onLogin={name => { setError(null); setUsername(name) }} />
  if (username === undefined) return <div className="grid min-h-screen place-items-center bg-canvas text-sm text-muted">{error ? `连接失败：${error}` : '加载中'}</div>
  const session: Session = {
    username, view,
    logout: () => { send('POST', '/api/logout').finally(() => setUsername(null)) },
  }
  return view === 'config' ? <Config session={session} /> : <App session={session} />
}

function Login({ onLogin }: { onLogin: (username: string) => void }) {
  const [username, setUsername] = useState('')
  const [password, setPassword] = useState('')
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)

  async function submit(event: FormEvent) {
    event.preventDefault()
    setBusy(true)
    setError(null)
    try {
      await send('POST', '/api/login', { username: username.trim(), password })
      onLogin(username.trim())
    } catch (e) {
      setError((e as Error).message)
      setBusy(false)
    }
  }

  return <div className="grid min-h-screen place-items-center bg-canvas px-5 py-10">
    <Card className="w-full max-w-md"><CardContent className="p-7 sm:p-9">
      <div className="mb-7 flex items-center gap-3">
        <div className="grid h-11 w-11 place-items-center rounded-xl bg-brand-soft text-brand"><LogIn size={22} /></div>
        <div><h1 className="text-xl font-semibold text-ink">CTA NAV · 离线</h1><p className="mt-1 text-xs text-muted">登录后查看账户净值</p></div>
      </div>
      {error && <Alert tone="error" className="mb-4">{error}</Alert>}
      <form className="space-y-4" onSubmit={submit}>
        <Label>账号<Input name="username" autoComplete="username" value={username} onChange={e => setUsername(e.target.value)} required /></Label>
        <Label>密码<Input name="password" type="password" autoComplete="current-password" value={password} onChange={e => setPassword(e.target.value)} required /></Label>
        <Button className="w-full" variant="primary" size="lg" disabled={busy} type="submit">{busy ? '登录中…' : '登录'}</Button>
      </form>
    </CardContent></Card>
  </div>
}
