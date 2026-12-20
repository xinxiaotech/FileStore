import type { DirEntry, MountForm, MountsData } from '../model/mounts'
import { Card, Check, Chip, Field, Note, PageHead, Pending } from './parts'

export interface MountsViewProps {
  data: MountsData
  onForm: (f: MountForm) => void
  onMount: () => void
  onUnmount: (mountpoint: string) => void
  onRefresh: () => void
  onPick: (name: string) => void
  /** 在当前浏览的目录里新建一个目录。 */
  onMkdir: () => void
  /** 把当前浏览的目录（或盘符）填作挂载点。 */
  onChoose: () => void
}

const PLATFORM = { linux: 'Linux', macos: 'macOS', windows: 'Windows' } as const

function entryChip(s: DirEntry['state']) {
  if (s === 'free') return <Chip kind="ok">空目录 · 可用</Chip>
  if (s === 'busy') return <Chip kind="mute">已被占用</Chip>
  if (s === 'notEmpty') return <Chip kind="bad">目录不空</Chip>
  return null
}

export function MountsView({ data: d, onForm, onMount, onUnmount, onRefresh, onPick, onMkdir, onChoose }: MountsViewProps) {
  const win = d.platform === 'windows'
  const f = d.form
  const set = <K extends keyof MountForm>(k: K, v: MountForm[K]) => onForm({ ...f, [k]: v })
  return (
    <div className="fs">
      <PageHead title="挂载" lead="把文件系统的全部或一棵子树挂载成本机的目录或盘符。挂载发生在运行服务的那台机器上，不是你现在用的这台。" />
      <div className="stack">
        <Note kind="info">当前操作的服务运行在 <b>{d.host}</b>（{PLATFORM[d.platform]}）。下面列出的挂载点是这台机器上的路径。</Note>
        <Card title="当前挂载" right={<button type="button" className="btn small" onClick={onRefresh}>刷新</button>}>
          {d.mounts.length === 0 ? (
            <p style={{ margin: 0 }}>还没有挂载。在下面新建一个，之后可以在 {d.host} 上像普通目录一样使用。</p>
          ) : (
            <div className="table-wrap">
              <table style={{ minWidth: 720 }}>
                <thead><tr><th>挂载点</th><th>挂载的子目录</th><th>选项</th><th>状态</th><th /></tr></thead>
                <tbody>
                  {d.mounts.map((m) => (
                    <tr key={m.mountpoint}>
                      <td className="mono">{m.mountpoint}</td>
                      <td>{m.subtree === '/' ? '整个文件系统（根目录）' : m.subtree}</td>
                      <td>
                        <span className="row" style={{ gap: 6 }}>
                          <Chip kind={m.readOnly ? 'info' : 'mute'}>{m.readOnly ? '只读' : '读写'}</Chip>
                          {m.allowOthers && <Chip kind="mute">其他用户可访问</Chip>}
                          {m.autoMount && <Chip kind="mute">开机自动挂载</Chip>}
                          {!m.dfMinusReserve && <Chip kind="mute">剩余空间不扣保留空间</Chip>}
                          {m.boost && <Chip kind="warn">{`加速模式 ${m.boost}`}</Chip>}
                        </span>
                      </td>
                      <td>{m.status === 'mounted' ? <Chip kind="ok">已挂载</Chip> : <Chip kind="warn">已被外部卸载</Chip>}</td>
                      <td>
                        <button type="button" className="btn small" onClick={() => onUnmount(m.mountpoint)}>
                          {m.status === 'mounted' ? '卸载' : '清除记录'}
                        </button>
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          )}
          <p className="muted" style={{ margin: '12px 0 0' }}>
            列表以系统里实际的挂载状态为准；在终端里卸载或进程被杀后，刷新即可更新。挂载列表存在这台机器的本机配置里，用于开机自动挂载，不进元数据库。
          </p>
        </Card>
        <div className="grid2">
          <Card title="新建挂载">
            <div className="stack" style={{ gap: 14 }}>
              <Field
                label="挂载点"
                value={f.mountpoint}
                mono
                onChange={(v) => set('mountpoint', v)}
                hint={win ? '未被占用的盘符（如 Z:）或不存在的目录。' : '必须是已存在的空目录。'}
              />
              <Field label="只挂载子目录" value={f.subtree} onChange={(v) => set('subtree', v)} hint="这个目录在挂载点上就是根目录，.. 走不出去。留空挂载整个文件系统。" />
              <Check label="只读" checked={f.readOnly} onChange={(v) => set('readOnly', v)} />
              {!win && <Check label="允许其他用户访问" hint="需要系统允许（Linux：user_allow_other）" checked={f.allowOthers} onChange={(v) => set('allowOthers', v)} />}
              <Check label="开机时自动挂载" checked={f.autoMount} onChange={(v) => set('autoMount', v)} />
              <Check label="按“扣掉保留空间”报告剩余空间（df）" hint={<Pending state="待决定">是否扣掉保留空间（倾向扣掉），离线的存储位置是否计入</Pending>} checked={f.dfMinusReserve} onChange={(v) => set('dfMinusReserve', v)} />
              <div className="row"><button type="button" className="btn primary" onClick={onMount}>挂载</button></div>
            </div>
          </Card>
          <Card title="选择挂载点">
            <div className="stack" style={{ gap: 12 }}>
              <span className="muted">由服务端列出 {d.host} 上的{win ? '空闲盘符' : '目录'}；浏览器自己的文件选择器拿不到服务器路径。</span>
              <div className="picker" role="listbox" aria-label="挂载点">
                <div><span className="mono">{d.picker.path}</span></div>
                {d.picker.entries.map((e) => (
                  <div key={e.name} className={e.name === d.picker.selected ? 'on' : ''}>
                    <button type="button" className="btn small" style={{ border: 0, background: 'none' }} onClick={() => onPick(e.name)}>
                      <span className="mono">{e.name}</span>
                    </button>
                    {entryChip(e.state)}
                  </div>
                ))}
              </div>
              <div className="row">
                {!win && <button type="button" className="btn" onClick={onMkdir}>新建目录</button>}
                <button type="button" className="btn primary" onClick={onChoose}>选择此{win ? '盘符' : '目录'}</button>
              </div>
              <Note kind="warn">
                <b>常见失败的原因与办法</b><br />
                没有安装 {win ? 'WinFsp' : 'FUSE'}：先安装{win ? '，并使用带 WinFsp 特性的版本' : ''}。<br />
                没有权限：{win ? '以管理员身份运行服务' : '把用户加入 fuse 组，或用 sudo 启动服务'}。<br />
                挂载点不空：换一个空目录。
              </Note>
            </div>
          </Card>
        </div>
      </div>
    </div>
  )
}
