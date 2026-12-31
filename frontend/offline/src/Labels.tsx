import { useState, type FormEvent } from 'react'
import { Alert } from '../../src/components/ui/Badge'
import { Button } from '../../src/components/ui/Button'
import { Input, Label, Select } from '../../src/components/ui/Field'
import { fromInput, labelKinds, send, time, toInput, type LabelKind, type NavLabel } from './data'

const kinds = Object.entries(labelKinds) as [LabelKind, { name: string; color: string }][]

/** The account's labels. The parent mounts it anew for each account. */
export function Labels({ sourceId, labels, error, visible, onVisible, reload }: {
  sourceId: string; labels: NavLabel[]; error: string | null; visible: boolean; onVisible: (visible: boolean) => void; reload: () => Promise<void>
}) {
  const [editing, setEditing] = useState<number | null>(null)
  const [at, setAt] = useState('')
  const [kind, setKind] = useState<LabelKind>('strategy')
  const [text, setText] = useState('')
  const [busy, setBusy] = useState(false)
  const [failure, setFailure] = useState<string | null>(null)

  const clear = () => { setEditing(null); setText('') }
  async function run(work: () => Promise<unknown>) {
    setBusy(true)
    setFailure(null)
    try {
      await work()
      clear()
      await reload()
    } catch (e) {
      setFailure((e as Error).message)
    } finally {
      setBusy(false)
    }
  }
  function save(event: FormEvent) {
    event.preventDefault()
    const ts = fromInput(at)
    if (ts == null) { setFailure('请选择标签时间'); return }
    const draft = { source_id: sourceId, ts_ms: ts, kind, text }
    void run(() => editing == null ? send('POST', '/api/labels', draft) : send('PUT', `/api/labels/${editing}`, draft))
  }
  function edit(label: NavLabel) {
    setEditing(label.id)
    setAt(toInput(label.ts_ms))
    setKind(label.kind)
    setText(label.text)
    setFailure(null)
  }

  return <section className="strategy-section" aria-labelledby="labels-title">
    <div className="panel-heading">
      <div><p className="eyebrow">LABELS</p><h2 id="labels-title">净值标签</h2></div>
      <label className="flex items-center gap-2 text-xs text-muted">
        <input type="checkbox" checked={visible} onChange={event => onVisible(event.target.checked)} />在曲线上显示（{labels.length}）
      </label>
    </div>
    <div className="space-y-3 px-5 py-4">
      <form className="grid gap-3 md:grid-cols-[200px_140px_minmax(0,1fr)_auto] md:items-end" onSubmit={save}>
        <Label>时间（上海）<Input type="datetime-local" value={at} onChange={event => setAt(event.target.value)} required /></Label>
        <Label>类型<Select value={kind} onChange={event => setKind(event.target.value as LabelKind)}>
          {kinds.map(([key, { name }]) => <option key={key} value={key}>{name}</option>)}</Select></Label>
        <Label>内容<Input value={text} maxLength={200} placeholder="例如：切换到 xxx 策略" onChange={event => setText(event.target.value)} required /></Label>
        <div className="flex gap-2">
          <Button type="submit" variant="primary" disabled={busy}>{editing == null ? '添加标签' : '保存修改'}</Button>
          {editing != null && <Button type="button" disabled={busy} onClick={clear}>取消</Button>}
        </div>
      </form>
      {(failure ?? error) && <Alert tone="error">{failure ?? error}</Alert>}
    </div>
    {labels.length > 0 && <div className="table-wrap"><table className="strategy-table label-table">
      <thead><tr><th>时间</th><th>类型</th><th>内容</th><th>添加人</th><th className="numeric">操作</th></tr></thead>
      <tbody>{labels.map(label => <tr key={label.id}>
        <td className="mono">{time(label.ts_ms)}</td>
        <td><span className="label-kind" style={{ color: labelKinds[label.kind].color }}>{labelKinds[label.kind].name}</span></td>
        <td className="label-text">{label.text}</td>
        <td>{label.created_by}</td>
        <td className="numeric"><span className="inline-flex gap-2">
          <Button size="sm" disabled={busy} onClick={() => edit(label)}>编辑</Button>
          <Button size="sm" variant="danger" disabled={busy} onClick={() => {
            if (confirm(`删除标签“${label.text}”？`)) void run(() => send('DELETE', `/api/labels/${label.id}`))
          }}>删除</Button>
        </span></td>
      </tr>)}</tbody>
    </table></div>}
  </section>
}
