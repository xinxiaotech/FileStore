import type { ReactNode } from 'react'
import { dateTime } from '../format'
import { canEnable, stoppedNotes, type DriverInfo, type DriversData, type DriverUse } from '../model/driver'
import { Card, Chip, Dialog, Kv, Note, PageHead } from './parts'

export interface DriversViewProps {
  data: DriversData
  /** 全部存储位置：用驱动的那些现在怎样。 */
  locations: DriverUse[]
  onRefresh: () => void
  /** 打开启用（或重新启用）前的说明。 */
  onEnable: (d: DriverInfo) => void
  onDisable: (d: DriverInfo) => void
  /** 到存储位置页看用它的那一个。 */
  onOpenLocation: (name: string) => void
}

function StateChip({ d }: { d: DriverInfo }) {
  if (d.state === 'enabled') return <Chip kind="ok">已启用</Chip>
  if (d.state === 'disabled') return <Chip kind="mute">没有启用</Chip>
  if (d.state === 'changed') return <Chip kind="warn">程序变了，要重新启用</Chip>
  if (d.state === 'broken') return <Chip kind="bad">用不了</Chip>
  return <Chip kind="bad">没有装</Chip>
}

function UsedBy({ d, onOpenLocation }: { d: DriverInfo; onOpenLocation: (name: string) => void }) {
  if (d.usedBy.length === 0) return <span className="muted">没有</span>
  return (
    <span className="row" style={{ gap: 6 }}>
      {d.usedBy.map((n) => <button key={n} type="button" className="btn small" onClick={() => onOpenLocation(n)}>{n}</button>)}
    </span>
  )
}

function DriverCard({ d, p }: { d: DriverInfo; p: DriversViewProps }) {
  const stopped = stoppedNotes(d, p.locations)
  return (
    <Card title={<>{d.title}{d.version && <span className="muted" style={{ fontWeight: 400 }}>{` ${d.version}`}</span>}</>} right={<StateChip d={d} />}>
      <div className="stack" style={{ gap: 14 }}>
        {d.description && <p style={{ margin: 0 }}>{d.description}</p>}
        {d.problem && <Note kind={d.state === 'broken' ? 'bad' : 'warn'}>{d.problem}。{d.state === 'changed' && '重新启用之前不会再启动它；是你更新的，就重新启用。'}</Note>}
        {d.state === 'missing' && <Note kind="bad">{`${p.data.host} 上没有名为 ${d.name} 的驱动。`}</Note>}
        {stopped.length > 0 && (
          <Note kind="warn">
            <span className="stack" style={{ gap: 4 }}>{stopped.map((t) => <span key={t}>{t}</span>)}</span>
          </Note>
        )}
        <Kv
          label={150}
          rows={[
            ['驱动 id', <span key="id" className="mono">{d.name}</span>],
            ...(d.dir ? [['程序所在的目录', <span key="dir" className="mono" style={{ overflowWrap: 'anywhere' }}>{d.dir}</span>] as [string, ReactNode]] : []),
            ['在用它的存储位置', <UsedBy key="used" d={d} onOpenLocation={p.onOpenLocation} />],
            ...(d.lastError ? [['最近一次出错', <span key="err" style={{ overflowWrap: 'anywhere' }}>{d.lastError.message}<span className="muted">{`（${dateTime(d.lastError.at)}）`}</span></span>] as [string, ReactNode]] : []),
          ]}
        />
        {(canEnable(d) || d.state === 'enabled') && (
          <div className="row">
            {canEnable(d) ? (
              <button type="button" className="btn primary" onClick={() => p.onEnable(d)}>{d.state === 'changed' ? '重新启用…' : '启用…'}</button>
            ) : (
              <button type="button" className="btn" onClick={() => p.onDisable(d)}>停用…</button>
            )}
          </div>
        )}
      </div>
    </Card>
  )
}

/** 驱动页：这台机器上有哪些驱动、能不能用、谁在用。 */
export function DriversView(p: DriversViewProps) {
  const d = p.data
  const builtin = d.drivers.filter((x) => x.builtin)
  const external = d.drivers.filter((x) => !x.builtin)
  return (
    <div className="fs">
      <PageHead title="驱动" lead="驱动决定一个存储位置的数据怎样存、存到哪里。内置的能存到本机的目录；别的（例如网盘）由外部驱动来做：你自己装的程序，启用之后才运行。">
        <button type="button" className="btn" onClick={p.onRefresh}>刷新</button>
      </PageHead>
      <div className="stack">
        {d.problem && <Note kind="bad"><b>读不了驱动目录：</b>{d.problem}</Note>}
        {external.map((x) => <DriverCard key={x.name} d={x} p={p} />)}
        <Card title="装一个驱动">
          <div className="stack" style={{ gap: 10 }}>
            {external.length === 0 && !d.problem && <p style={{ margin: 0 }}>{`${d.host} 上还没有装外部驱动。`}</p>}
            {d.dir ? (
              <p style={{ margin: 0 }}>
                {`把驱动的目录放进 ${d.host} 的 `}<span className="mono" style={{ overflowWrap: 'anywhere' }}>{d.dir}</span>
                {'，一个驱动一个子目录，里面有它的程序和 driver.json，再点“刷新”。删掉子目录就是卸掉它。更新了程序的要重新启用。'}
              </p>
            ) : (
              <p style={{ margin: 0 }}>{`${d.host} 上找不到放本机配置的目录，装不了外部驱动。`}</p>
            )}
            <span className="muted">驱动只能手工放进去：FileStore 不从网上下载、安装驱动。装着的驱动各台机器分别启用，不随元数据库走。</span>
          </div>
        </Card>
        <Card title="内置">
          <Kv label={150} rows={builtin.map((x) => [<span key="n" className="mono">{x.name}</span>, <span key="d" className="stack" style={{ gap: 6 }}><span>{x.description}</span><span className="row"><span className="muted">在用它的存储位置</span><UsedBy d={x} onOpenLocation={p.onOpenLocation} /></span></span>])} />
        </Card>
      </div>
    </div>
  )
}

/** 启用前的说明。cannotEnable：从这个浏览器不能启用的原因，这时只给出要在那台机器上运行的命令。 */
export function EnableDriverDialog(p: { d: DriverInfo; host: string; cannotEnable: string | null; busy?: boolean; error?: string; onCancel: () => void; onConfirm: () => void }) {
  const again = p.d.state === 'changed'
  const verb = again ? '重新启用' : '启用'
  return (
    <Dialog
      title={`${verb}驱动“${p.d.title}”`}
      foot={
        <>
          <button type="button" className="btn" onClick={p.onCancel}>{p.cannotEnable ? '关闭' : '取消'}</button>
          {!p.cannotEnable && <button type="button" className="btn primary" disabled={p.busy} onClick={p.onConfirm}>{p.busy ? '正在启用…' : `信得过它，${verb}`}</button>}
        </>
      }
    >
      <Note kind="warn">
        <b>启用就是让这个程序在{` ${p.host} `}上运行。</b>
        它有运行 FileStore 的那个用户的全部权限，能读写那个用户能读写的一切，并看得到交给它的全部数据（FileStore 现在不加密）。只启用信得过的来源。
      </Note>
      {p.d.problem && <Note kind="warn">{p.d.problem}。不是你改的就不要启用，先查清楚。</Note>}
      <Kv
        label={110}
        rows={[
          ['将要运行', <span key="c" className="mono" style={{ overflowWrap: 'anywhere' }}>{p.d.command}</span>],
          ['所在的目录', <span key="d" className="mono" style={{ overflowWrap: 'anywhere' }}>{p.d.dir}</span>],
          ['版本', p.d.version ?? '没有写'],
          ['文件的指纹', <span key="f" className="mono" style={{ overflowWrap: 'anywhere' }}>{p.d.fingerprint}</span>],
        ]}
      />
      <span className="muted">以后这个目录里的文件变了，就不再运行它，要重新启用。</span>
      {p.cannotEnable && (
        <Note kind="info">
          <b>在这里不能启用：</b>{p.cannotEnable}。能打开这个网页的人不一定能让那台机器运行程序，所以要在 {p.host} 的终端里运行：
          <div className="mono" style={{ marginTop: 8, overflowWrap: 'anywhere' }}>{`filestore driver enable ${p.d.name}`}</div>
        </Note>
      )}
      {p.error && <Note kind="bad"><b>没有启用：</b>{p.error}</Note>}
    </Dialog>
  )
}

/** 停用。inUse：还没有下线的、用它的存储位置；有的话不能停用，说明先做什么。 */
export function DisableDriverDialog(p: { d: DriverInfo; inUse: string[]; busy?: boolean; error?: string; onCancel: () => void; onConfirm: () => void; onOpenLocation: (name: string) => void }) {
  const blocked = p.inUse.length > 0
  return (
    <Dialog
      title={`停用驱动“${p.d.title}”`}
      foot={
        <>
          <button type="button" className="btn" onClick={p.onCancel}>{blocked ? '关闭' : '取消'}</button>
          {!blocked && <button type="button" className="btn primary" disabled={p.busy} onClick={p.onConfirm}>{p.busy ? '正在停用…' : '停用'}</button>}
        </>
      }
    >
      {blocked ? (
        <Note kind="warn">
          <b>还不能停用：</b>{'这些存储位置还在用它。先把它们下线（还没有启用的移除），再停用。'}
          <div className="row" style={{ gap: 6, marginTop: 8 }}>
            {p.inUse.map((n) => <button key={n} type="button" className="btn small" onClick={() => p.onOpenLocation(n)}>{n}</button>)}
          </div>
        </Note>
      ) : (
        <p style={{ margin: 0 }}>
          停用之后不再运行它，它的文件不动，以后可以再启用。
          {p.d.usedBy.length > 0 && `已经下线的 ${p.d.usedBy.join('、')} 要再上线，得先启用它。`}
        </p>
      )}
      {p.error && <Note kind="bad"><b>没有停用：</b>{p.error}</Note>}
    </Dialog>
  )
}
