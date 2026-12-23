import { useState } from 'react'
import type { DirEntry, MountForm, MountRow, MountsData } from '../model/mounts'
import { Card, Check, Chip, Dialog, Field, Note, PageHead } from './parts'

export interface MountsViewProps {
  data: MountsData
  /** 正在挂载：等常驻进程回应，“挂载”不能再点。 */
  busy?: boolean
  onForm: (f: MountForm) => void
  onMount: () => void
  onUnmount: (mountpoint: string) => void
  /** 重新挂载一条没有挂着的记录（被外部卸载、没有挂上）。 */
  onRemount: (mountpoint: string) => void
  /** 清除一条没有挂着的记录（被外部卸载、没有挂上）。 */
  onForget: (mountpoint: string) => void
  /** 勾选或取消一个挂载的自动挂载（只改本机配置里的记录，不挂载也不卸载）。 */
  onAutoMount: (mountpoint: string, on: boolean) => void
  onRefresh: () => void
  /** 选中当前目录里的一项（或一个盘符）。 */
  onPick: (name: string) => void
  /** 进入当前目录里的一个子目录。Windows 列的是盘符，不用。 */
  onOpen: (name: string) => void
  /** 回到上一级目录。 */
  onUp: () => void
  /** 在当前浏览的目录里新建一个目录。 */
  onMkdir: () => void
  /** 把选中的那一项填作挂载点。 */
  onChoose: () => void
}

const PLATFORM = { linux: 'Linux', macos: 'macOS', windows: 'Windows' } as const

function entryChip(s: DirEntry['state']) {
  if (s === 'free') return <Chip kind="ok">空目录 · 可用</Chip>
  if (s === 'busy') return <Chip kind="mute">已被占用</Chip>
  if (s === 'notEmpty') return <Chip kind="bad">目录不空</Chip>
  return null
}

/** 一个挂载的选项，一句话（自动挂载另有勾选框）。 */
function optionsText(m: MountRow): string {
  return [m.readOnly ? '只读' : '读写', m.allowOther && '其他用户可访问', m.freshContents && '内容保持最新'].filter(Boolean).join(' · ')
}

function statusCell(m: MountRow) {
  if (m.status === 'mounted') return <Chip kind="ok">已挂载</Chip>
  if (m.status === 'unmounted-externally') return <Chip kind="warn">已被外部卸载</Chip>
  return (
    <span className="stack" style={{ gap: 4 }}>
      <span><Chip kind="bad">没有挂上</Chip></span>
      {m.error && <small className="muted" style={{ overflowWrap: 'anywhere' }}>{m.error}</small>}
    </span>
  )
}

export function MountsView({ data: d, busy, onForm, onMount, onUnmount, onRemount, onForget, onAutoMount, onRefresh, onPick, onOpen, onUp, onMkdir, onChoose }: MountsViewProps) {
  const win = d.platform === 'windows'
  const f = d.form
  const set = <K extends keyof MountForm>(k: K, v: MountForm[K]) => onForm({ ...f, [k]: v })
  const head = <PageHead title="挂载" lead="把文件系统的全部或一棵子树挂载成本机的目录或盘符。挂载发生在运行服务的那台机器上，不是你现在用的这台。" />
  const where = <Note kind="info">当前操作的服务运行在 <b>{d.host}</b>（{PLATFORM[d.platform]}）。{d.unavailable ? '挂载要在这台机器上做。' : '下面列出的挂载点是这台机器上的路径。'}</Note>
  if (d.unavailable) {
    const webdav = d.webdav ? <>也可以不挂载：在系统里用“连接到服务器”或“映射网络驱动器”连接 WebDAV 地址 <span className="mono">{d.webdav}</span>。</> : <>也可以不挂载：启动服务时加 <span className="mono">--webdav</span>，再在系统里用“连接到服务器”或“映射网络驱动器”连接它的 WebDAV 地址。</>
    return (
      <div className="fs">
        {head}
        <div className="stack">
          {where}
          {d.unavailable === 'unsupported' ? (
            <Note kind="warn">
              <b>这个版本在这个系统上不能挂载。</b>
              {d.platform === 'windows' ? 'Windows 上挂载需要先安装 WinFsp，并使用带 WinFsp 特性的版本。' : '请换用带挂载功能的版本。'}
              <br />{webdav}
            </Note>
          ) : (
            <Note kind="warn">
              <b>没有设置登录时，只有本机能管理挂载和浏览服务器上的目录。</b>
              要从别的机器管理，请设置环境变量 <span className="mono">FILESTORE_AUTH=用户名:密码</span> 后重新启动服务；或者在 {d.host} 上打开这个页面。
              <br />{webdav}
            </Note>
          )}
        </div>
      </div>
    )
  }
  const selected = d.picker.entries.find((e) => e.name === d.picker.selected)
  return (
    <div className="fs">
      {head}
      <div className="stack">
        {where}
        <Card title="当前挂载" right={<button type="button" className="btn small" onClick={onRefresh}>刷新</button>}>
          {d.mounts.length === 0 ? (
            <p style={{ margin: 0 }}>还没有挂载。在下面新建一个，之后可以在 {d.host} 上像普通目录一样使用。</p>
          ) : (
            <div className="table-wrap">
              <table className="narrow" style={{ minWidth: 720 }}>
                <thead><tr><th>挂载点</th><th>挂载的子目录</th><th>选项</th><th>状态</th><th /></tr></thead>
                <tbody>
                  {d.mounts.map((m) => (
                    <tr key={m.mountpoint}>
                      <td className="mono">{m.mountpoint}</td>
                      <td data-label="子目录">{m.subtree === '/' ? '整个文件系统（根目录）' : m.subtree}</td>
                      <td data-label="选项">
                        <span className="stack" style={{ gap: 4 }}>
                          <span>{optionsText(m)}</span>
                          <label className="row" style={{ gap: 6, flexWrap: 'nowrap' }}>
                            <input type="checkbox" checked={m.autoMount} disabled={m.thisRunOnly || (!!d.configError && !m.autoMount)} onChange={(e) => onAutoMount(m.mountpoint, e.target.checked)} />
                            <span>自动挂载</span>
                          </label>
                          {m.thisRunOnly && <small className="muted">前台运行的 mount 在命令行上给的，只在这次运行里有效</small>}
                        </span>
                      </td>
                      <td data-label="状态">{statusCell(m)}</td>
                      <td>
                        {m.status === 'mounted' ? (
                          <button type="button" className="btn small" onClick={() => onUnmount(m.mountpoint)}>卸载</button>
                        ) : (
                          <span className="row" style={{ gap: 6, flexWrap: 'nowrap' }}>
                            <button type="button" className="btn small" onClick={() => onRemount(m.mountpoint)}>重新挂载</button>
                            <button type="button" className="btn small" onClick={() => onForget(m.mountpoint)}>清除记录</button>
                          </span>
                        )}
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          )}
          {d.configError && (
            <div style={{ marginTop: 12 }}>
              <Note kind="bad"><b>自动挂载现在用不了：</b>{d.configError}</Note>
            </div>
          )}
          <p className="muted" style={{ margin: '12px 0 0' }}>
            状态以系统里实际的挂载为准；在终端里卸载后，刷新即可更新，这样的挂载留在列表里，可以重新挂载或清除记录。
            {d.configError ? (
              <>自动挂载现在用不了（见上面的说明）：这次运行里挂上的都不会记进本机配置，常驻进程退出时卸载。</>
            ) : (
              <>
                勾了“自动挂载”的记在 {d.host} 的本机配置里{d.configFile && <>（<span className="mono" style={{ overflowWrap: 'anywhere' }}>{d.configFile}</span>）</>}，不进元数据库；常驻进程（serve 或 mount）每次启动时挂上它们，没挂上的写明原因，可以重新挂载。
                没勾的只在这次运行里有效。卸载或清除记录会一并去掉自动挂载；常驻进程退出时卸载全部挂载，自动挂载的记录留着。
                要开机就挂上，需要让常驻进程随系统启动（在系统里自己设置）。
              </>
            )}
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
              {!win && <Check label="允许其他用户访问" hint="需要系统允许（Linux：user_allow_other）" checked={f.allowOther} onChange={(v) => set('allowOther', v)} />}
              {d.platform === 'linux' && (
                <Check
                  label="内容保持最新"
                  hint={f.readOnly ? '只读的挂载总是这样' : '一直打开着的文件在别处改了内容，也马上读得到。边写边读同一个文件（例如数据库）会慢很多'}
                  checked={f.freshContents || f.readOnly}
                  onChange={f.readOnly ? undefined : (v) => set('freshContents', v)}
                />
              )}
              <Check
                label="常驻进程启动时自动挂载"
                hint={d.configError ? '本机配置用不了，见上面的说明' : '记在这台机器上；常驻进程（serve 或 mount）每次启动时挂上。随系统启动要另外设置'}
                checked={f.autoMount && !d.configError}
                onChange={d.configError ? undefined : (v) => set('autoMount', v)}
              />
              <div className="row"><button type="button" className="btn primary" disabled={busy || !f.mountpoint.trim()} onClick={onMount}>{busy ? '正在挂载…' : '挂载'}</button></div>
            </div>
          </Card>
          <Card title="选择挂载点">
            <div className="stack" style={{ gap: 12 }}>
              <span className="muted">由服务端列出 {d.host} 上的{win ? '空闲盘符' : '目录'}；浏览器自己的文件选择器拿不到服务器路径。</span>
              <div className="picker">
                <div className="picker-head">
                  <span className="mono" style={{ overflowWrap: 'anywhere' }}>{d.picker.path}</span>
                  {!win && <button type="button" className="btn small" onClick={onUp} disabled={d.picker.path === '/' || d.picker.path === ''}>上一级</button>}
                </div>
                {d.picker.error && <div style={{ padding: 12 }}><Note kind="bad"><b>读不了这个目录：</b>{d.picker.error}</Note></div>}
                {d.picker.entries.length === 0 && !d.picker.error && (
                  <div className="muted" style={{ padding: 12 }} role="status">
                    {d.picker.loading ? '正在读取…' : win ? '没有空闲的盘符。可以在左边直接填一个还不存在的目录。' : '这里没有子目录。可以新建一个；要用这个目录本身，回到上一级再选它。'}
                  </div>
                )}
                <ul aria-label={win ? '可用盘符' : `${d.picker.path} 里的目录`}>
                  {d.picker.entries.map((e) => {
                    const on = e.name === d.picker.selected
                    return (
                      <li key={e.name} className={on ? 'on' : ''}>
                        <button type="button" className="pick" aria-pressed={on} onClick={() => onPick(e.name)}>
                          <span className="mark" aria-hidden="true">{on ? '✓' : ''}</span>
                          <span className="mono">{e.name}</span>
                        </button>
                        <span className="row" style={{ gap: 6, flexWrap: 'nowrap' }}>
                          {entryChip(e.state)}
                          {!win && <button type="button" className="btn small" aria-label={`打开 ${e.name}`} onClick={() => onOpen(e.name)}>打开</button>}
                        </span>
                      </li>
                    )
                  })}
                </ul>
              </div>
              <div className="row">
                {!win && <button type="button" className="btn" onClick={onMkdir}>新建目录</button>}
                <button type="button" className="btn primary" onClick={onChoose} disabled={!selected || selected.state === 'busy' || selected.state === 'notEmpty'}>{`用选中的${win ? '盘符' : '目录'}作挂载点`}</button>
              </div>
              {selected?.state === 'notEmpty' && <span className="muted">选中的目录里有东西，不能作挂载点：挂上去会盖住里面原来的内容。</span>}
              {selected?.state === 'busy' && <span className="muted">选中的目录已经是一个挂载点。</span>}
              <Note kind="warn">
                <b>常见失败的原因与办法</b><br />
                {d.platform === 'windows' && <>没有安装 WinFsp：先安装，并使用带 WinFsp 特性的版本。<br />没有权限：以管理员身份运行服务。<br />盘符或目录已被占用：换一个空闲盘符，或一个还不存在的目录。</>}
                {d.platform === 'macos' && <>没有安装 macFUSE：先安装，并在系统设置里允许它。<br />挂载点不空：换一个空目录。</>}
                {d.platform === 'linux' && <>没有安装 FUSE：先安装。<br />没有权限：把用户加入 fuse 组，或用 sudo 启动服务。<br />挂载点不空：换一个空目录。</>}
              </Note>
            </div>
          </Card>
        </div>
      </div>
    </div>
  )
}

/** 确认卸载：正在用它的程序会出错。autoMount：它是自动挂载的，卸载会一并去掉记录。 */
export function UnmountDialog(p: { mountpoint: string; host: string; autoMount?: boolean; busy?: boolean; onCancel: () => void; onConfirm: () => void }) {
  return (
    <Dialog
      title="卸载"
      foot={
        <>
          <button type="button" className="btn" onClick={p.onCancel}>取消</button>
          <button type="button" className="btn danger-fill" disabled={p.busy} onClick={p.onConfirm}>{p.busy ? '正在卸载…' : '卸载'}</button>
        </>
      }
    >
      <div>卸载 {p.host} 上的 <span className="mono">{p.mountpoint}</span>？</div>
      <Note kind="warn">正在使用这个挂载点的程序会出错；有文件开着时可能卸载不掉，要先关掉它们。文件系统里的数据不受影响。</Note>
      {p.autoMount && <Note kind="info">它是自动挂载的：卸载之后自动挂载的记录一起去掉，常驻进程下次启动时不再挂它。以后还要自动挂载，就重新挂载并勾上“自动挂载”。</Note>}
    </Dialog>
  )
}

/** 选挂载点时顺手在服务器上新建一个目录。siblings：这个目录里已有的子目录名。 */
export function NewMountDirDialog(p: { host: string; parent: string; siblings: string[]; onCancel: () => void; onCreate: (name: string) => void }) {
  const [name, setName] = useState('')
  const n = name.trim()
  const problem = !n ? null : /[/\\]/.test(n) ? '名字里不能有 / 或 \\' : n === '.' || n === '..' ? '不能用 . 或 .. 作名字' : p.siblings.includes(n) ? '这个目录里已经有叫这个名字的目录' : null
  return (
    <Dialog
      title="新建目录"
      foot={
        <>
          <button type="button" className="btn" onClick={p.onCancel}>取消</button>
          <button type="button" className="btn primary" disabled={!n || !!problem} onClick={() => p.onCreate(n)}>新建</button>
        </>
      }
    >
      <span className="muted">建在 {p.host} 上的 <span className="mono">{p.parent}</span> 里，不是文件系统里的目录。</span>
      <Field label="目录名" value={name} onChange={setName} hint={problem ?? undefined} />
    </Dialog>
  )
}
