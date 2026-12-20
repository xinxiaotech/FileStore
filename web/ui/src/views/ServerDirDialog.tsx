import { useState } from 'react'
import { Dialog, Note } from './parts'

/**
 * 选运行服务的那台机器上的一个目录：服务端列出子目录，一级一级点进去，选的是当前所在的目录。
 * 浏览器自己的文件选择器拿不到服务器上的路径，所以不用它。
 * path 为空串表示在列盘符（Windows），这时不能选、不能新建。dirs 还没读到时不给。
 */
export function ServerDirDialog(p: {
  title: string
  /** 运行服务的机器。 */
  host: string
  path: string
  dirs?: string[]
  /** 列目录或新建目录失败的原因。 */
  error?: string
  /** 能不能回上一级（已经到顶时不能）。 */
  canUp: boolean
  /** 正在新建目录。 */
  busy?: boolean
  chooseLabel?: string
  onUp: () => void
  onOpen: (name: string) => void
  /** 回到服务端的默认目录；列目录失败时给一条出路。 */
  onHome: () => void
  /** 在当前目录里新建一个目录，成功后进入它。 */
  onMkdir: (name: string) => void
  onChoose: (path: string) => void
  onCancel: () => void
}) {
  const [name, setName] = useState('')
  const listed = p.dirs != null
  return (
    <Dialog
      title={p.title}
      foot={
        <>
          <button type="button" className="btn" onClick={p.onCancel}>取消</button>
          <button type="button" className="btn primary" disabled={!listed || !p.path} onClick={() => p.onChoose(p.path)}>{p.chooseLabel ?? '用这个目录'}</button>
        </>
      }
    >
      <span className="muted">由服务端列出 {p.host} 上的目录；浏览器自己的文件选择器拿不到服务器路径。点目录名进入，选的是上面这一行写的目录。</span>
      <div className="picker">
        <div className="picker-head">
          <span className="mono" style={{ overflowWrap: 'anywhere' }}>{p.path || '盘符'}</span>
          <button type="button" className="btn small" onClick={p.onUp} disabled={!p.canUp}>上一级</button>
        </div>
        <ul aria-label={p.path ? `${p.path} 里的目录` : '盘符'} style={{ maxHeight: 264, overflowY: 'auto' }}>
          {!listed && !p.error && <li className="muted" role="status">正在读取目录…</li>}
          {listed && p.dirs!.length === 0 && <li className="muted">这里没有子目录</li>}
          {p.dirs?.map((d) => (
            <li key={d}>
              <button type="button" className="pick" aria-label={`打开 ${d}`} onClick={() => p.onOpen(d)}>
                <span className="mono" style={{ overflowWrap: 'anywhere' }}>{d}</span>
              </button>
              <span className="muted" aria-hidden="true">›</span>
            </li>
          ))}
        </ul>
      </div>
      {p.error && (
        <Note kind="bad">
          {p.error}
          {!listed && <div style={{ marginTop: 8 }}><button type="button" className="btn small" onClick={p.onHome}>回到默认目录</button></div>}
        </Note>
      )}
      {listed && p.path && (
        <form
          className="row"
          style={{ alignItems: 'flex-end', flexWrap: 'nowrap' }}
          onSubmit={(e) => {
            e.preventDefault()
            if (name.trim() && !p.busy) p.onMkdir(name.trim())
          }}
        >
          <label className="field" style={{ flex: 1 }}>
            <span>在这里新建目录</span>
            <input type="text" className="mono" value={name} placeholder="新目录的名字" onChange={(e) => setName(e.target.value)} />
          </label>
          <button type="submit" className="btn" disabled={!name.trim() || p.busy}>新建</button>
        </form>
      )}
    </Dialog>
  )
}
