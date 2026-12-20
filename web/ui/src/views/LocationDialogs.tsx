import { useState } from 'react'
import { size } from '../format'
import type { LocationInfo } from '../model/location'
import type { ClauseRef } from '../model/policy'
import type { Tag } from '../model/tag'
import { reserveText, type Reserve } from '../model/units'
import { clauseRefText } from './clause'
import { TagsField } from './TagsField'
import { Check, Chip, DesignNote, Dialog, Field, Kv, Note, Pending, ReserveField, Select } from './parts'

/** 下线前的检查：列出唯一副本在这里的数据，由用户确认。 */
export function TakeOfflineDialog(p: {
  l: LocationInfo
  affected: { what: string; fileCount: number; bytes: number }[]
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
          <button type="button" className={risky ? 'btn danger-fill' : 'btn primary'} disabled={risky && !ok} onClick={p.onConfirm}>下线</button>
        </>
      }
    >
      {risky ? (
        <>
          <Note kind="bad">下线后这些数据<b>没有别处的副本</b>，在上线前读不到。</Note>
          <table style={{ minWidth: 0 }}>
            <thead><tr><th>数据</th><th>文件</th><th>字节</th></tr></thead>
            <tbody>
              {p.affected.map((a) => (
                <tr key={a.what}><td>{a.what}</td><td>{a.fileCount.toLocaleString()}</td><td>{size(a.bytes)}</td></tr>
              ))}
            </tbody>
          </table>
        </>
      ) : (
        <Note kind="info">所有数据在别处都有副本，下线不会让任何文件读不到。</Note>
      )}
      <span className="muted">系统会停止读写它，先等进行中的操作结束；等太久会提示你，不会强行中断。</span>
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
/** 强制移除：affected 是唯一副本在这里的数据（和下线前的检查一样按目录或文件列出），移除后读不到。 */
export function ForceRemoveDialog(p: { l: LocationInfo; affected: { what: string; fileCount: number; bytes: number }[]; onCancel: () => void; onConfirm: () => void }) {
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
        它还有 <b>{size(p.l.uniqueBytes)} 唯一副本</b>。强制移除后，系统不再认得这里的数据：存储位置里的文件不会被删除，但{' '}
        <b>{p.l.uniqueFileCount == null ? '这些数据涉及的文件' : `${p.l.uniqueFileCount.toLocaleString()} 个文件`}</b>在 FileStore 里将永久读不到。
      </Note>
      {p.affected.length > 0 && (
        <table style={{ minWidth: 0 }}>
          <thead><tr><th>读不到的数据</th><th>文件</th><th>字节</th></tr></thead>
          <tbody>{p.affected.map((a) => <tr key={a.what}><td>{a.what}</td><td>{a.fileCount.toLocaleString()}</td><td>{size(a.bytes)}</td></tr>)}</tbody>
        </table>
      )}
      {p.l.bytes > p.l.uniqueBytes && <span className="muted">{`其余 ${size(p.l.bytes - p.l.uniqueBytes)} 在别处有副本，移除后按放置策略在其他存储位置补齐。`}</span>}
      <label className="field">
        <span>输入名称确认</span>
        <input type="text" value={typed} onChange={(e) => setTyped(e.target.value)} placeholder={p.l.name} />
      </label>
      <label className="check">
        <input type="checkbox" checked={ok} onChange={(e) => setOk(e.target.checked)} />
        <span>我明白这些数据将无法从 FileStore 找回</span>
      </label>
    </Dialog>
  )
}

const btnCancel = (label: string, onClick: () => void) => (
  <button type="button" className="btn" onClick={onClick}>{label}</button>
)

/** 存储位置标签的写法说明：添加存储位置和编辑标签时都显示。 */
function LocationTagTips() {
  return (
    <Note kind="info">
      标签由你自己填，系统不会自动判断。常用的两个：<br />
      <span className="mono">disk</span>：这是哪一块物理盘。同一块盘上的几个分区填相同的值，“两份不放在同一块盘”才不会落空。例如 <span className="mono">disk=wd8t</span>。<br />
      <span className="mono">media</span>：介质的种类，用来区分快慢和远近。例如 <span className="mono">media=ssd</span>、<span className="mono">media=hdd</span>、<span className="mono">media=cloud</span>。
    </Note>
  )
}

/** 存储位置标签：LocationInfo 里是键到值的表，编辑时按行。 */
const tagRows = (tags: Record<string, string>): Tag[] => Object.entries(tags).map(([key, value]) => ({ key, value }))

/** 改存储位置的名字。 */
export function RenameLocationDialog(p: { l: LocationInfo; onCancel: () => void; onSave: (name: string) => void }) {
  const [name, setName] = useState(p.l.name)
  return (
    <Dialog
      title={`改名“${p.l.name}”`}
      foot={<>{btnCancel('取消', p.onCancel)}<button type="button" className="btn primary" disabled={!name.trim() || name === p.l.name} onClick={() => p.onSave(name.trim())}>保存</button></>}
    >
      <Field label="名称" value={name} onChange={setName} />
    </Dialog>
  )
}

/** 编辑存储位置标签。affected：按改动后的标签，哪些副本要求的条目匹配会变；由调用方按当前输入算出，没有变化就是空。 */
/**
 * 编辑存储位置标签。affected：按改后的标签，匹配会变的条目；plan：由此要搬的数据，
 * 'computing' 表示还在算，null 表示匹配变了但不用搬数据。会引起迁移的改动先给出计划再保存。
 */
export function EditLocationTagsDialog(p: {
  l: LocationInfo
  affected?: string[]
  plan?: { objectCount: number; bytes: number; moves: string[] } | null | 'computing'
  onTags?: (tags: Tag[]) => void
  onCancel: () => void
  onSave: (tags: Tag[]) => void
}) {
  const [tags, setTags] = useState(tagRows(p.l.tags))
  const changed = (p.affected?.length ?? 0) > 0
  const moving = changed && p.plan != null && p.plan !== 'computing'
  return (
    <Dialog
      title={`编辑“${p.l.name}”的标签`}
      foot={<>{btnCancel('取消', p.onCancel)}<button type="button" className="btn primary" disabled={changed && p.plan === 'computing'} onClick={() => p.onSave(tags)}>{moving ? '保存并搬动数据' : '保存'}</button></>}
    >
      <TagsField label="存储位置标签" tags={tags} onChange={(v) => { setTags(v); p.onTags?.(v) }} />
      {changed && (
        <Note kind="warn">
          <b>这些条目匹配到的存储位置会变：</b>
          <br />
          {p.affected!.join('；')}
          <br />
          {p.plan === 'computing'
            ? '正在算要搬的数据…'
            : p.plan == null
              ? '不用搬数据。'
              : `已有的数据会按新的匹配搬动：${p.plan.objectCount.toLocaleString()} 个 object，${size(p.plan.bytes)}，${p.plan.moves.join('；')}。`}
        </Note>
      )}
      <LocationTagTips />
    </Dialog>
  )
}

/** 添加存储位置的四步：做完的和快速开始一样用“完成”的样子，当前一步高亮，没到的灰。 */
function AddSteps({ current }: { current: number }) {
  return (
    <ol className="row steps" style={{ gap: 6 }}>
      {['选驱动', '配置', '名称与标签', '启用'].map((s, i) => (
        <li key={s} aria-current={i === current ? 'step' : undefined}>
          <Chip kind={i < current ? 'ok' : i === current ? 'info' : 'mute'}>{`${'①②③④'[i]} ${s}`}</Chip>
        </li>
      ))}
    </ol>
  )
}

/**
 * 添加存储位置：选驱动、填配置。配置项由驱动自己声明，表单按它生成。
 * systemDisk：服务端判断目录在系统盘上时为真，显示提醒；目录改了会回调 onDir，由调用方重新判断。
 */
export function AddLocationDialog(p: {
  drivers: { value: string; label: string }[]
  initialDir?: string
  systemDisk: boolean
  onDir?: (dir: string) => void
  onCancel: () => void
  onNext: (v: { driver: string; dir: string }) => void
  /** 打开由服务器列出目录的选择器。 */
  onBrowse: () => void
}) {
  const [driver, setDriver] = useState(p.drivers[0]?.value ?? '')
  const [dir, setDir] = useState(p.initialDir ?? '')
  return (
    <Dialog
      title="添加存储位置"
      tag={<Chip kind="mute">待启用</Chip>}
      foot={<>{btnCancel('取消', p.onCancel)}<button type="button" className="btn primary" onClick={() => p.onNext({ driver, dir })}>下一步</button></>}
    >
      <AddSteps current={0} />
      <Select label="驱动" value={driver} options={p.drivers} onChange={setDriver} />
      <div>
        <div className="row" style={{ alignItems: 'flex-end', flexWrap: 'nowrap' }}>
          <div style={{ flex: 1 }}><Field label="目录" mono value={dir} onChange={(v) => { setDir(v); p.onDir?.(v) }} /></div>
          <button type="button" className="btn" onClick={p.onBrowse}>浏览…</button>
        </div>
        <small className="hint">这是运行服务的那台机器上的路径；点“浏览”由服务器列出子目录。</small>
      </div>
      {p.systemDisk && <Note kind="warn">这个目录在系统盘上。建议设置保留空间，避免写满系统盘。</Note>}
      <DesignNote>配置表单由驱动自己声明的配置项生成。</DesignNote>
      <Note kind="info">目录里会写入一个身份标记。若目录已有标记，说明它属于另一个文件系统，添加会被拒绝。</Note>
    </Dialog>
  )
}

/** 添加存储位置的第三步：名称和标签。标签全由用户填，这里用例子说明两个最常用的键。 */
export function NameTagsDialog(p: { suggestedName: string; suggestedTags: Tag[]; onCancel: () => void; onBack: () => void; onNext: (v: { name: string; tags: Tag[] }) => void }) {
  const [name, setName] = useState(p.suggestedName)
  const [tags, setTags] = useState(p.suggestedTags)
  return (
    <Dialog
      title="添加存储位置"
      tag={<Chip kind="mute">待启用</Chip>}
      foot={<>{btnCancel('取消', p.onCancel)}{btnCancel('上一步', p.onBack)}<button type="button" className="btn primary" onClick={() => p.onNext({ name, tags })}>下一步</button></>}
    >
      <AddSteps current={2} />
      <Field label="名称" value={name} onChange={setName} />
      <TagsField label="存储位置标签" tags={tags} onChange={setTags} hint="放置策略按标签挑存储位置。可以先不填，之后再改。" />
      <LocationTagTips />
    </Dialog>
  )
}

/** 启用前预览：会向它复制多少数据，用户确认后才生效。 */
export function EnablePreviewDialog(p: {
  l: LocationInfo
  rows: { ref: ClauseRef; objectCount: number; bytes: number }[]
  sources: string
  estimate: string
  onCancel: () => void
  /** limit：复制时限速，不占满带宽。 */
  onConfirm: (v: { limit: boolean }) => void
}) {
  const [limit, setLimit] = useState(true)
  const objects = p.rows.reduce((a, r) => a + r.objectCount, 0)
  const bytes = p.rows.reduce((a, r) => a + r.bytes, 0)
  return (
    <Dialog
      title="启用前预览"
      foot={<>{btnCancel('取消', p.onCancel)}<button type="button" className="btn primary" onClick={() => p.onConfirm({ limit })}>确认并启用</button></>}
    >
      <span className="muted">启用“{p.l.name}”后，这些副本要求会向它复制数据：</span>
      <table style={{ minWidth: 0 }}>
        <thead><tr><th>副本要求</th><th>object</th><th>数据量</th></tr></thead>
        <tbody>{p.rows.map((r) => <tr key={clauseRefText(r.ref)}><td>{clauseRefText(r.ref)}</td><td>{r.objectCount.toLocaleString()}</td><td>{size(r.bytes)}</td></tr>)}</tbody>
      </table>
      <Kv label={70} rows={[['合计', <b key="t">{objects.toLocaleString()} 个 object · {size(bytes)}</b>], ['来源', p.sources], ['预计耗时', <span className="muted" key="e">{p.estimate}</span>]]} />
      <Check label="复制期间限速到 80 MiB/s" checked={limit} onChange={setLimit} hint={<Pending state="待设计">后台任务的限速</Pending>} />
    </Dialog>
  )
}

/** 排空预览：搬到哪里。有搬不了的部分时说明原因，仍然可以开始：能搬的先搬，排空保持未完成。 */
export function DrainDialog(p: {
  l: LocationInfo
  targets: { name: string; objectCount: number | null; text: string }[]
  problem: string | null
  onCancel: () => void
  onConfirm: () => void
}) {
  return (
    <Dialog
      title={`排空“${p.l.name}”`}
      tag={<Chip kind="info">预览</Chip>}
      foot={<>{btnCancel('取消', p.onCancel)}<button type="button" className="btn primary" onClick={p.onConfirm}>{p.problem ? '先搬能搬的' : '开始排空'}</button></>}
    >
      <table style={{ minWidth: 0 }}>
        <thead><tr><th>去向</th><th>object</th><th>数据量</th></tr></thead>
        <tbody>{p.targets.map((t) => <tr key={t.name}><td>{t.name}</td><td>{t.objectCount?.toLocaleString() ?? '—'}</td><td>{t.text}</td></tr>)}</tbody>
      </table>
      {p.problem && <Note kind="warn"><b>有一部分现在搬不了：</b>{p.problem}<br />可以先开始，能搬的先搬。这部分搬走之前排空不会完成，“{p.l.name}”会一直停在排空中，也不能移除。</Note>}
      <span className="muted">取消排空后，已搬走的数据不会搬回。</span>
    </Dialog>
  )
}

/** 移除（已排空）：输入名称确认。 */
export function RemoveDialog(p: { l: LocationInfo; onCancel: () => void; onConfirm: () => void }) {
  const [typed, setTyped] = useState('')
  return (
    <Dialog
      title={`移除“${p.l.name}”`}
      foot={<>{btnCancel('取消', p.onCancel)}<button type="button" className="btn danger-fill" disabled={typed !== p.l.name} onClick={p.onConfirm}>移除</button></>}
    >
      <span className="muted">{`“${p.l.name}”已排空。移除只是不再管理它，存储位置里的文件不会被删除。`}</span>
      <Field label="输入名称确认" value={typed} onChange={setTyped} placeholder={p.l.name} />
    </Dialog>
  )
}

/** 上线被拒绝：身份标记不符，多半是接错了盘。 */
export function OnlineRejectedDialog(p: {
  expected: { name: string; id: string }
  actual: { name: string; id: string }
  dir: string
  onClose: () => void
  onRetry: () => void
}) {
  return (
    <Dialog
      title="上线被拒绝"
      foot={<>{btnCancel('关闭', p.onClose)}<button type="button" className="btn primary" onClick={p.onRetry}>重试</button></>}
    >
      <Note kind="bad">身份标记不符：这块盘看起来是“{p.actual.name}”，不是“{p.expected.name}”。接错盘了吗？</Note>
      <Kv label={130} rows={[['应有的存储位置 ID', <span className="mono" key="a">{p.expected.id}</span>], ['实际读到', <span className="mono" key="b">{p.actual.id}</span>], ['目录', <span className="mono" key="c">{p.dir}</span>]]} />
      <span className="muted">不会自动恢复；换回正确的盘后再点“上线”。</span>
    </Dialog>
  )
}

/** 需要处理：驱动自己声明的操作（例如网盘重新登录）。 */
export function NeedsActionDialog(p: { l: LocationInfo; onAuth: () => void; onScan: () => void; onLater: () => void; onCheck: () => void }) {
  return (
    <Dialog
      title={`“${p.l.name}”需要处理`}
      foot={btnCancel('稍后', p.onLater)}
    >
      <Note kind="warn">{p.l.lastError ?? '需要处理'}，系统无法访问它。授权前，它上面的副本记为暂不可用。</Note>
      <div className="row">
        <button type="button" className="btn primary" onClick={p.onAuth}>用浏览器授权</button>
        <button type="button" className="btn" onClick={p.onScan}>扫码登录</button>
        <button type="button" className="btn" onClick={p.onCheck}>处理完了，检查连接</button>
      </div>
      <DesignNote>这类驱动特定的操作由驱动声明，在存储位置详情里出现。</DesignNote>
    </Dialog>
  )
}

/** 设置这个存储位置自己的保留空间，或沿用全局。onSave 的 null 表示沿用全局。 */
/** global：全局设置，null 表示全局也没设置、用内置默认。 */
export function ReserveDialog(p: { l: LocationInfo; global: Reserve | null; onCancel: () => void; onSave: (setting: Reserve | null) => void }) {
  const [inherit, setInherit] = useState(p.l.reserveSetting == null)
  const [r, setR] = useState<Reserve>(p.l.reserveSetting ?? p.global ?? { size: { value: 20, unit: 'GiB' }, percent: null })
  return (
    <Dialog
      title={`设置“${p.l.name}”的保留空间`}
      foot={<>{btnCancel('取消', p.onCancel)}<button type="button" className="btn primary" onClick={() => p.onSave(inherit ? null : r)}>保存</button></>}
    >
      <span className="muted">剩余可用空间低于保留空间时，不再往这里放新数据；读、删除、回收、往外搬不受影响。</span>
      <Check label={p.global ? `沿用全局设置（${reserveText(p.global)}）` : '沿用全局设置（全局没设置，用内置默认）'} checked={inherit} onChange={setInherit} />
      {!inherit && <ReserveField label="这个存储位置的保留空间" value={r} onChange={setR} />}
    </Dialog>
  )
}
