import { useState, type ReactNode } from 'react'
import { size } from '../format'
import type { LocationInfo } from '../model/location'
import { Chip, Note } from './parts'

function Dialog({ title, tag, foot, children }: { title: string; tag?: ReactNode; foot: ReactNode; children: ReactNode }) {
  return (
    <div className="fs">
      <section className="dialog" role="dialog" aria-label={title}>
        <div className="dialog-body">
          <div className="row" style={{ justifyContent: 'space-between', flexWrap: 'nowrap' }}>
            <h2 style={{ fontSize: 16 }}>{title}</h2>
            {tag}
          </div>
          {children}
        </div>
        <div className="dialog-foot">{foot}</div>
      </section>
    </div>
  )
}

/** 下线前的检查：列出唯一副本在这里的数据，由用户确认。 */
export function TakeOfflineDialog(p: {
  l: LocationInfo
  affected: { what: string; files: number; bytes: number }[]
  onCancel: () => void
  onConfirm: () => void
}) {
  const [ok, setOk] = useState(false)
  const risky = p.affected.length > 0
  return (
    <Dialog
      title={`下线“${p.l.name}”前的检查`}
      tag={risky ? <Chip kind="bad">可能不可读</Chip> : <Chip kind="ok">可以放心下线</Chip>}
      foot={
        <>
          <button type="button" className="btn" onClick={p.onCancel}>取消</button>
          <button type="button" className="btn primary" disabled={risky && !ok} onClick={p.onConfirm}>下线</button>
        </>
      }
    >
      {risky ? (
        <>
          <Note kind="bad">下线后这些数据<b>没有别处的副本</b>，在上线前读不到。</Note>
          <table style={{ minWidth: 0 }}>
            <thead><tr><th>位置</th><th>文件</th><th>字节</th></tr></thead>
            <tbody>
              {p.affected.map((a) => (
                <tr key={a.what}><td>{a.what}</td><td>{a.files.toLocaleString()}</td><td>{size(a.bytes)}</td></tr>
              ))}
            </tbody>
          </table>
        </>
      ) : (
        <Note kind="info">所有数据在别处都有副本，下线不会让任何文件读不到。</Note>
      )}
      <span className="muted">系统会停止向它路由读写，等进行中的操作结束；超时会提示，不强行中断。</span>
      {risky && (
        <label className="check">
          <input type="checkbox" checked={ok} onChange={(e) => setOk(e.target.checked)} />
          <span>我知道这些数据在上线前不可读</span>
        </label>
      )}
    </Dialog>
  )
}

/** 强制移除：它还有唯一副本，要输入名称并确认。 */
export function ForceRemoveDialog(p: { l: LocationInfo; onCancel: () => void; onConfirm: () => void }) {
  const [typed, setTyped] = useState('')
  const [ok, setOk] = useState(false)
  return (
    <Dialog
      title={`强制移除“${p.l.name}”`}
      tag={<Chip kind="bad">不可撤销</Chip>}
      foot={
        <>
          <button type="button" className="btn" onClick={p.onCancel}>取消</button>
          <button type="button" className="btn danger-fill" disabled={typed !== p.l.name || !ok} onClick={p.onConfirm}>
            强制移除
          </button>
        </>
      }
    >
      <Note kind="bad">
        它还有 <b>{size(p.l.uniqueBytes)} 唯一副本</b>。强制移除会丢掉这里的副本记录，之后{' '}
        <b>{p.l.uniqueFiles.toLocaleString()} 个文件</b>永久读不到。
      </Note>
      <label className="field">
        <span>输入名称确认</span>
        <input type="text" value={typed} onChange={(e) => setTyped(e.target.value)} placeholder={p.l.name} />
      </label>
      <label className="check">
        <input type="checkbox" checked={ok} onChange={(e) => setOk(e.target.checked)} />
        <span>我明白这些数据将无法找回，已确认备份</span>
      </label>
      <span className="muted">移除不删除这块盘上的文件，只是不再管理它。</span>
    </Dialog>
  )
}
