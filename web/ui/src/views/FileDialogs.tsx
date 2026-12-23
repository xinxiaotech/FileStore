import { useState, type ReactNode } from 'react'
import { dateTime, size } from '../format'
import type { DeleteTarget, DownloadProblem, MovePicker, UploadConflict, UploadItem } from '../model/fileOps'
import { Card, Chip, Dialog, Field, Kv, Note, Pending } from './parts'

const base = (path: string) => path.slice(path.lastIndexOf('/') + 1) || path
const joinPath = (parts: string[]) => '/' + parts.join('/')

/** 名字能不能用：空、含“/”、和同一目录里已有的重名，都不行。返回不能用的原因。 */
function nameProblem(name: string, siblings: string[], unchanged?: string): string | null {
  const n = name.trim()
  if (!n) return '名字不能为空'
  if (n.includes('/')) return '名字里不能有 /'
  if (n === '.' || n === '..') return '不能用 . 或 .. 作名字'
  if (n !== unchanged && siblings.includes(n)) return '这个目录里已经有叫这个名字的文件或目录'
  return null
}

const UPLOAD_STATE: Record<UploadItem['state'], { kind: 'ok' | 'info' | 'warn' | 'bad' | 'mute'; text: string }> = {
  queued: { kind: 'mute', text: '等待' },
  uploading: { kind: 'info', text: '上传中' },
  done: { kind: 'ok', text: '已完成' },
  exists: { kind: 'warn', text: '已存在' },
  skipped: { kind: 'mute', text: '已跳过' },
  failed: { kind: 'bad', text: '失败' },
}

/**
 * 上传队列：每个文件的进度和结果。同名的先停下等用户决定（覆盖要确认），失败的说明原因、可以重试。
 * 队列在网页里，切到别的页面照常上传；关掉或刷新网页会中断还没传完的。
 */
export function UploadPanel(p: {
  items: UploadItem[]
  onCancel: (id: string | 'all') => void
  onRetry: (id: string) => void
  /** 打开同名文件的确认对话框。 */
  onResolve: () => void
  onClear: () => void
  /**
   * 后端还做不到“先写临时名、传完再改名”时给 true：这时中断、取消或失败会留下没传完的文件，
   * 覆盖时旧内容一开始就没了；在说“保持原样”的地方标“未实现”。
   */
}) {
  const active = p.items.filter((i) => i.state === 'queued' || i.state === 'uploading')
  const exists = p.items.filter((i) => i.state === 'exists')
  const failed = p.items.filter((i) => i.state === 'failed')
  const finished = p.items.filter((i) => i.state === 'done' || i.state === 'skipped').length
  const total = p.items.reduce((n, i) => n + i.size, 0)
  const sent = p.items.reduce((n, i) => n + (i.state === 'done' ? i.size : i.sent), 0)
  return (
    <Card
      title="上传"
      right={
        <>
          <span className="muted">{`${finished} / ${p.items.length} 个完成 · ${size(sent)} / ${size(total)}`}</span>
          {active.length > 0 ? (
            <button type="button" className="btn small" onClick={() => p.onCancel('all')}>全部取消</button>
          ) : (
            <button type="button" className="btn small" onClick={p.onClear}>清除列表</button>
          )}
        </>
      }
    >
      <div className="stack" style={{ gap: 12 }}>
        {exists.length > 0 && (
          <Note kind="warn">
            {`${exists.length} 个文件在目标目录里已经有同名的，先停下没有上传。`}
            <div style={{ marginTop: 8 }}><button type="button" className="btn small" onClick={p.onResolve}>选择覆盖还是跳过…</button></div>
          </Note>
        )}
        {active.length > 0 && <span className="muted">切到别的页面照常上传；关掉或刷新这个网页，还没传完的文件会中断，已有的同名文件保持原样。</span>}
        <div>
          {p.items.map((i) => {
            const st = UPLOAD_STATE[i.state]
            return (
              <div className="progress-row" key={i.id}>
                <div style={{ minWidth: 0 }}>
                  <div style={{ overflowWrap: 'anywhere' }}>{i.name}</div>
                  <div className="muted">{`${i.dir} · ${size(i.size)}`}</div>
                  {i.error && <div style={{ color: 'var(--bad)', fontSize: 12, marginTop: 2 }}>{i.error}</div>}
                </div>
                {i.state === 'uploading' ? (
                  <div className="progress" role="progressbar" aria-label={`${i.name} 的上传进度`} aria-valuemin={0} aria-valuemax={i.size} aria-valuenow={i.sent}>
                    <div className="bar"><b style={{ width: `${i.size ? Math.round((i.sent / i.size) * 100) : 0}%` }} /></div>
                    <span className="muted">{`${size(i.sent)} / ${size(i.size)}`}</span>
                  </div>
                ) : (
                  <span><Chip kind={st.kind}>{st.text}</Chip></span>
                )}
                <span className="row" style={{ gap: 6, flexWrap: 'nowrap' }}>
                  {(i.state === 'queued' || i.state === 'uploading') && <button type="button" className="btn small" onClick={() => p.onCancel(i.id)}>取消</button>}
                  {i.state === 'failed' && <button type="button" className="btn small" onClick={() => p.onRetry(i.id)}>重试</button>}
                </span>
              </div>
            )
          })}
        </div>
        {failed.length > 0 && active.length === 0 && <span className="muted">失败的文件没有改动：新文件没有建出来，同名的旧文件保持原样。</span>}
      </div>
    </Card>
  )
}

/** 上传时遇到同名文件：逐个勾选要覆盖的，其余跳过。覆盖找不回原来的内容，要明确选。 */
export function UploadConflictDialog(p: {
  dir: string
  conflicts: UploadConflict[]
  onSkipAll: () => void
  onOverwrite: (ids: string[]) => void
}) {
  const [picked, setPicked] = useState<Set<string>>(new Set())
  const all = picked.size === p.conflicts.length
  const toggle = (id: string, on: boolean) => setPicked((s) => { const t = new Set(s); if (on) t.add(id); else t.delete(id); return t })
  return (
    <Dialog
      title={`${p.conflicts.length} 个文件已存在`}
      foot={
        <>
          <button type="button" className="btn" onClick={p.onSkipAll}>全部跳过</button>
          <button type="button" className="btn danger-fill" disabled={picked.size === 0} onClick={() => p.onOverwrite([...picked])}>{picked.size ? `覆盖选中的 ${picked.size} 个` : '覆盖选中的'}</button>
        </>
      }
    >
      <span className="muted">{`${p.dir} 里已经有这些名字。勾选的会被覆盖，没勾选的跳过。`}</span>
      <div className="table-wrap">
        {/* 对话框窄，表格不设最小宽度：四列都要直接看得到，才好比较已有的和要上传的。 */}
        <table style={{ minWidth: 0 }}>
          <thead>
            <tr>
              <th><input type="checkbox" aria-label="全选" checked={all} onChange={(e) => setPicked(new Set(e.target.checked ? p.conflicts.map((c) => c.id) : []))} /></th>
              <th>名称</th><th>已有的</th><th>要上传的</th>
            </tr>
          </thead>
          <tbody>
            {p.conflicts.map((c) => (
              <tr key={c.id}>
                <td><input type="checkbox" aria-label={`覆盖 ${c.name}`} checked={picked.has(c.id)} onChange={(e) => toggle(c.id, e.target.checked)} /></td>
                <td style={{ overflowWrap: 'anywhere' }}>{c.name}</td>
                <td><div>{size(c.existing.size)}</div><div className="muted">{dateTime(c.existing.mtime)}</div></td>
                <td><div>{size(c.incoming.size)}</div><div className="muted">{dateTime(c.incoming.mtime)}</div></td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
      <Note kind="bad">覆盖后原来的内容找不回来。上传没传完时，旧文件保持原样。</Note>
    </Dialog>
  )
}

/**
 * 删除文件或目录。没有回收站：删除后找不回来，占用的空间过了宽限期由回收释放。
 * 非空目录会连同里面的一切删除，要输入目录名确认。
 */
export function DeleteDialog(p: { t: DeleteTarget; busy?: boolean; error?: string; onCancel: () => void; onConfirm: () => void }) {
  const name = base(p.t.path)
  const [typed, setTyped] = useState('')
  // 各层的统计后端还没有时，只知道空不空：非空的照样要输入目录名。
  const counted = p.t.fileCount != null && p.t.dirCount != null
  const tree = p.t.kind === 'dir' && (counted ? p.t.fileCount! + p.t.dirCount! > 0 : !p.t.empty)
  return (
    <Dialog
      title={`删除“${name}”`}
      error={p.error}
      why={tree && typed !== name ? '先输入目录名' : null}
      foot={
        <>
          <button type="button" className="btn" onClick={p.onCancel}>取消</button>
          <button type="button" className="btn danger-fill" disabled={p.busy || (tree && typed !== name)} onClick={p.onConfirm}>{p.busy ? '正在删除…' : '删除'}</button>
        </>
      }
    >
      <Kv
        label={72}
        rows={[
          ['位于', <span className="mono" key="p">{p.t.path}</span>],
          ...(p.t.kind === 'dir'
            ? [['里面有', !tree ? '空目录' : counted ? `${p.t.fileCount!.toLocaleString()} 个文件、${p.t.dirCount!.toLocaleString()} 个子目录，共 ${size(p.t.bytes)}` : <span key="n">不是空的 <Pending state="未实现">里面的文件数和总大小</Pending></span>] as [string, ReactNode]]
            : [['大小', size(p.t.bytes)] as [string, ReactNode]]),
        ]}
      />
      <Note kind="bad">没有回收站，删除后找不回来。{p.t.bytes !== 0 && '不再用的数据过了宽限期由回收删掉，空间那时才腾出来。'}</Note>
      {p.t.offline && (
        <span className="muted">{`其中 ${p.t.offline.fileCount.toLocaleString()} 个文件的数据只在离线的 ${p.t.offline.location} 上：现在就会从目录里消失，那里的数据等它上线后再清理。`}</span>
      )}
      {tree && <Field label={`会连同里面的一切删除。输入目录名“${name}”确认`} value={typed} onChange={setTyped} />}
    </Dialog>
  )
}

/** 新建目录。rulesFrom：上级（或更上级）目录设了新文件规则时，新目录里新建的文件也按它打标签。 */
export function MkdirDialog(p: { parent: string; siblings: string[]; rulesFrom?: string; busy?: boolean; error?: string; onCancel: () => void; onCreate: (name: string) => void }) {
  const [name, setName] = useState('')
  const problem = name.trim() ? nameProblem(name, p.siblings) : null
  return (
    <Dialog
      title="新建目录"
      error={p.error}
      why={!name.trim() ? '先填目录名' : null}
      foot={
        <>
          <button type="button" className="btn" onClick={p.onCancel}>取消</button>
          <button type="button" className="btn primary" disabled={p.busy || !name.trim() || !!problem} onClick={() => p.onCreate(name.trim())}>{p.busy ? '正在新建…' : '新建'}</button>
        </>
      }
    >
      <span className="muted">{`建在 ${p.parent} 里。`}</span>
      <Field label="目录名" value={name} onChange={setName} error={problem} />
      {p.rulesFrom && <span className="muted">{`${p.rulesFrom} 设了新文件规则，在新目录里新建的文件也会按它自动加标签。`}</span>}
    </Dialog>
  )
}

/** 改名（同一目录里）。只改名字，不搬数据，标签和放置策略不变。 */
export function RenameDialog(p: { name: string; kind: 'file' | 'dir'; siblings: string[]; busy?: boolean; error?: string; onCancel: () => void; onSave: (name: string) => void }) {
  const [name, setName] = useState(p.name)
  const problem = nameProblem(name, p.siblings, p.name)
  return (
    <Dialog
      title={`改名“${p.name}”`}
      error={p.error}
      why={name.trim() === p.name ? '名字还没有改' : null}
      foot={
        <>
          <button type="button" className="btn" onClick={p.onCancel}>取消</button>
          <button type="button" className="btn primary" disabled={p.busy || !!problem || name.trim() === p.name} onClick={() => p.onSave(name.trim())}>{p.busy ? '正在保存…' : '保存'}</button>
        </>
      }
    >
      <Field label="新名字" value={name} onChange={setName} error={problem} />
      <span className="muted">{`只改名字，不搬数据；${p.kind === 'dir' ? '里面文件的' : ''}标签和放置策略都不变。`}</span>
    </Dialog>
  )
}

/**
 * 移动到别的目录：在文件系统里逐层选目标目录。不能移到原来的目录，也不能把目录移进它自己里面；
 * 目标目录里有同名的，不覆盖，要先改名。移动不搬数据、不改标签。
 */
export function MoveDialog(p: {
  /** 要移动的文件或目录的完整路径。 */
  from: string
  kind: 'file' | 'dir'
  picker: MovePicker
  /** 目标目录里已有同名的（移动时服务端拒绝后告诉用户）。 */
  conflict?: boolean
  busy?: boolean
  error?: string
  onOpen: (dir: string) => void
  onUp: () => void
  onCancel: () => void
  onMove: () => void
}) {
  const name = base(p.from)
  const here = joinPath(p.picker.path)
  const fromDir = p.from.slice(0, p.from.lastIndexOf('/')) || '/'
  const problem =
    here === fromDir ? '这就是它现在所在的目录' : p.kind === 'dir' && (here === p.from || here.startsWith(p.from + '/')) ? '不能把目录移进它自己里面' : null
  return (
    <Dialog
      title={`移动“${name}”`}
      error={p.error}
      foot={
        <>
          <button type="button" className="btn" onClick={p.onCancel}>取消</button>
          <button type="button" className="btn primary" disabled={p.busy || !!problem} onClick={p.onMove}>{p.busy ? '正在移动…' : `移到 ${here}`}</button>
        </>
      }
    >
      <span className="muted">{`现在在 ${fromDir}。选一个目标目录：`}</span>
      <div className="picker">
        <div className="picker-head">
          <span className="mono">{here}</span>
          <button type="button" className="btn small" onClick={p.onUp} disabled={p.busy || p.picker.path.length === 0}>上一级</button>
        </div>
        <ul aria-label={`${here} 里的目录`}>
          {p.picker.dirs.length === 0 && <li className="muted">没有子目录</li>}
          {p.picker.dirs.map((d) => (
            <li key={d}>
              <span className="mono">{d}</span>
              <button type="button" className="btn small" aria-label={`打开 ${d}`} disabled={p.busy} onClick={() => p.onOpen(d)}>打开</button>
            </li>
          ))}
        </ul>
      </div>
      {problem && <span className="muted">{problem}。</span>}
      {p.conflict && <Note kind="warn">{`${here} 里已经有叫“${name}”的文件或目录。移动不会覆盖它，先把其中一个改名。`}</Note>}
      <span className="muted">移动不搬数据，也不改标签：放置策略按标签算，移动后不变。目标目录的新文件规则只对新建的文件起作用，不会给移进来的加标签。</span>
    </Dialog>
  )
}

/** 下载前检查发现数据读不到：说明原因，而不是让浏览器存下一个错误页。 */
export function DownloadFailedDialog(p: { x: DownloadProblem; onClose: () => void; onGoLocations: () => void }) {
  return (
    <Dialog
      title={`下载不了“${p.x.name}”`}
      foot={
        <>
          <button type="button" className="btn" onClick={p.onClose}>关闭</button>
          {p.x.locations.length > 0 && <button type="button" className="btn primary" onClick={p.onGoLocations}>去存储位置</button>}
        </>
      }
    >
      <span>{p.x.reason}</span>
      {p.x.locations.length > 0 && <span className="muted">{`让 ${p.x.locations.join('、')} 恢复可用（接回并上线，或重新登录）后就能下载。`}</span>}
    </Dialog>
  )
}
