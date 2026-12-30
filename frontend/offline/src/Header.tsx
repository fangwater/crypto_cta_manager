import { Activity, LogOut, Settings } from 'lucide-react'
import type { ReactNode } from 'react'
import { cn } from '../../src/lib/cn'
import type { Session } from './session'

const tabs = [
  { id: 'nav', href: '#', label: '净值', icon: Activity },
  { id: 'config', href: '#config', label: '配置', icon: Settings },
] as const

export function Header({ session, children }: { session: Session; children?: ReactNode }) {
  return <header className="sticky top-0 z-40 border-b border-border bg-surface/90 backdrop-blur-md">
    <div className="mx-auto flex w-full max-w-7xl flex-wrap items-center justify-between gap-x-6 gap-y-2 px-4 py-3 sm:px-6 lg:px-8">
      <div className="flex min-w-0 items-center gap-3">
        <div className="grid h-10 w-10 shrink-0 place-items-center rounded-xl border border-brand-ring/50 bg-brand-soft text-brand"><Activity size={18} strokeWidth={2.2} /></div>
        <div className="min-w-0">
          <h1 className="truncate text-base font-semibold tracking-tight text-ink">CTA NAV · 离线</h1>
          <p className="truncate text-xs text-muted">CTA 账户净值离线分析</p>
        </div>
      </div>
      <div className="flex min-w-0 items-center gap-2 sm:gap-3">
        <nav className="flex items-center gap-1 rounded-xl border border-border bg-canvas/80 p-1" aria-label="主导航">
          {tabs.map(({ id, href, label, icon: Icon }) => <a key={id} href={href} aria-current={session.view === id ? 'page' : undefined}
            className={cn('inline-flex shrink-0 items-center gap-1.5 rounded-lg px-3 py-2 text-sm font-medium transition-colors',
              session.view === id ? 'bg-surface text-brand shadow-sm' : 'text-muted hover:bg-surface/70 hover:text-ink')}>
            <Icon size={15} strokeWidth={2.1} />{label}
          </a>)}
        </nav>
        {children}
        <button type="button" title={`退出 ${session.username}`} aria-label="退出登录" onClick={session.logout}
          className="grid h-9 w-9 shrink-0 place-items-center rounded-lg border border-border bg-surface text-muted transition-colors hover:border-brand-ring hover:text-brand"><LogOut size={16} /></button>
      </div>
    </div>
  </header>
}
