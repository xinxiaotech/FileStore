import { useState } from 'react'
import type { DirEntry, MountForm, MountRow, MountsData } from '../model/mounts'
import { ExposedNote, WebCard, WebdavCard } from './AccessCards'
import { Card, Check, Chip, Dialog, Field, Note, PageHead } from './parts'

export interface MountsViewProps {
  data: MountsData
  /** 正在挂载：等常驻进程回应，“挂载”不能再点。 */
  busy?: boolean
  /** 上次没有挂上的原因，写在“挂载”按钮上面。 */
  error?: string
  /** 正在开关 WebDAV；没有开成或没有记下来的原因。 */
  webdavBusy?: boolean
  webdavError?: string
  /** 新建挂载的表单一开始展开着；不给时没有挂载才展开。 */
  defaultFormOpen?: boolean
  onWebdav: (on: boolean) => void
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

/** 访问方式页：挂载在前，然后是 WebDAV 和网页的地址、谁能连、登录。 */
export function MountsView({ data: d, busy, error, webdavBusy, webdavError, defaultFormOpen, onWebdav, onForm, onMount, onUnmount, onRemount, onForget, onAutoMount, onRefresh, onPick, onOpen, onUp, onMkdir, onChoose }: MountsViewProps) {
  const win = d.platform === 'windows'
  const f = d.form
  const set = <K extends keyof MountForm>(k: K, v: MountForm[K]) => onForm({ ...f, [k]: v })
  // 还没有挂载时直接给出表单；有了就收起来，页面下面的 WebDAV 和网页才看得到。
  const [opened, setOpened] = useState(defaultFormOpen)
  const formOpen = opened ?? d.mounts.length === 0
  const access = (
    <div className="grid2">
      <WebdavCard a={d.access} busy={webdavBusy} error={webdavError} onSwitch={onWebdav} />
      <WebCard a={d.access} />
    </div>
  )
  const head = <PageHead title="访问方式" lead="用到这些文件的几种办法：挂载成目录或盘符，用 WebDAV 连，或者在网页里。" />
  if (d.unavailable) {
    return (
      <div className="fs">
        {head}
        <div className="stack">
          <ExposedNote a={d.access} />
          <Card title="挂载">
            {d.unavailable === 'unsupported' ? (
              <Note kind="warn">
                <b>这个版本在这个系统上不能挂载。</b>
                {d.platform === 'windows' ? 'Windows 上挂载需要先安装 WinFsp，并使用带 WinFsp 特性的版本。' : '请换用带挂载功能的版本。'}也可以不挂载，用下面的 WebDAV。
              </Note>
            ) : (
              <Note kind="warn">
                <b>没有设置登录时，只有本机能管理挂载和浏览服务器上的目录。</b>
                在 {d.host} 上打开这个页面；或者设置环境变量 <span className="mono">FILESTORE_AUTH=用户名:密码</span> 后重新启动服务。
              </Note>
            )}
          </Card>
          {access}
        </div>
      </div>
    )
  }
  const selected = d.picker.entries.find((e) => e.name === d.picker.selected)
  return (
    <div className="fs">
      {head}
      <div className="stack">
        <ExposedNote a={d.access} />
        <Card
          title="挂载"
          right={
            <>
              <button type="button" className="btn small" onClick={onRefresh}>刷新</button>
              {d.mounts.length > 0 && <button type="button" className="btn small" aria-expanded={formOpen} onClick={() => setOpened(!formOpen)}>{formOpen ? '收起新建挂载' : '新建挂载…'}</button>}
            </>
          }
        >
          <p style={{ margin: '0 0 12px' }}>
            挂载后，文件系统在 <b>{d.host}</b>（{PLATFORM[d.platform]}，运行服务的机器）上就是{win ? '一个盘符或目录' : '一个目录'}，那台机器上的程序都能用。
            {d.mounts.length === 0 && '现在还没有挂载，在下面新建一个。'}
          </p>
          {d.mounts.length > 0 && (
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
          {d.configError ? (
            <div style={{ marginTop: 12 }}>
              <Note kind="bad"><b>自动挂载和 WebDAV 开关的记录现在用不了：</b>{d.configError}。这次运行里挂上的，常驻进程退出时卸载，下次不会自动挂上。</Note>
            </div>
          ) : (
            <p className="muted" style={{ margin: '12px 0 0' }}>
              勾了“自动挂载”的，常驻进程每次启动时挂上；没勾的只在这次运行里有效。常驻进程退出时全部卸载。要开机就挂上，还要让常驻进程随系统启动。
              {d.configFile && <>自动挂载记在 <span className="mono" style={{ overflowWrap: 'anywhere' }}>{d.configFile}</span>。</>}
            </p>
          )}
        </Card>
        {formOpen && (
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
              {error && <Note kind="bad">{error}</Note>}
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
        )}
        {access}
      </div>
    </div>
  )
}

/** 确认卸载：正在用它的程序会出错。autoMount：它是自动挂载的，卸载会一并去掉记录。 */
export function UnmountDialog(p: { mountpoint: string; host: string; autoMount?: boolean; busy?: boolean; error?: string; onCancel: () => void; onConfirm: () => void }) {
  return (
    <Dialog
      title="卸载"
      error={p.error}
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
export function NewMountDirDialog(p: { host: string; parent: string; siblings: string[]; busy?: boolean; error?: string; onCancel: () => void; onCreate: (name: string) => void }) {
  const [name, setName] = useState('')
  const n = name.trim()
  const problem = !n ? null : /[/\\]/.test(n) ? '名字里不能有 / 或 \\' : n === '.' || n === '..' ? '不能用 . 或 .. 作名字' : p.siblings.includes(n) ? '这个目录里已经有叫这个名字的目录' : null
  return (
    <Dialog
      title="新建目录"
      error={p.error}
      why={!n ? '先填目录名' : null}
      foot={
        <>
          <button type="button" className="btn" onClick={p.onCancel}>取消</button>
          <button type="button" className="btn primary" disabled={p.busy || !n || !!problem} onClick={() => p.onCreate(n)}>{p.busy ? '正在新建…' : '新建'}</button>
        </>
      }
    >
      <span className="muted">建在 {p.host} 上的 <span className="mono">{p.parent}</span> 里，不是文件系统里的目录。</span>
      <Field label="目录名" value={name} onChange={setName} error={problem} />
    </Dialog>
  )
}
