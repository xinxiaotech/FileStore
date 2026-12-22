import { useId, useState, type ReactNode } from 'react'
import { size } from '../format'
import { CHECK_COST_NOTE, CHECK_OFF_NOTE, checkEveryDays, checkEveryText, daysToCheckEvery, drainOfflineText, namedByRequirement, type CheckEvery, type LocationInfo } from '../model/location'
import type { ClauseRef } from '../model/policy'
import type { Tag } from '../model/tag'
import { reserveText, type Reserve } from '../model/units'
import { clauseRefText } from './clause'
import { TagsField } from './TagsField'
import { Check, Chip, DesignNote, Dialog, Field, Kv, Note, NumberBox, Pending, ReserveField, Select } from './parts'

/** 唯一副本在某个存储位置上的数据，按目录或文件一行一行列出。 */
export type AffectedData = { what: string; fileCount: number; bytes: number }[]

/** 保存没有成功的原因，留在对话框里：填的东西还在，改了可以再试。 */
function Failed({ error }: { error?: string }) {
  return error ? <Note kind="bad"><b>没有成功：</b>{error}</Note> : null
}

/**
 * 下线前的检查：列出唯一副本在这里的数据，由用户确认。
 * affected：这些数据按目录或文件列出；后端还没有时不给，这时只按 l.uniqueBytes 说有多少，列表处标“未实现”。
 */
export function TakeOfflineDialog(p: {
  l: LocationInfo
  affected?: AffectedData
  onCancel: () => void
  onConfirm: () => void
}) {
  const [ok, setOk] = useState(false)
  const risky = p.affected ? p.affected.length > 0 : p.l.uniqueBytes > 0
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
          {p.affected ? (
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
            <>
              <Note kind="bad">这里有 <b>{size(p.l.uniqueBytes)}</b> 的数据<b>没有别处的副本</b>，下线后在上线前读不到。</Note>
              <div><Pending state="未实现">按目录或文件列出这些数据</Pending></div>
            </>
          )}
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

/**
 * 强制移除：没有排空就移除。要输入名称；它还有唯一副本时再确认一次。
 * affected 是唯一副本在这里的数据（和下线前的检查一样按目录或文件列出），移除后读不到；后端还没有时不给，列表处标“未实现”。
 */
export function ForceRemoveDialog(p: { l: LocationInfo; affected?: AffectedData; onCancel: () => void; onConfirm: () => void }) {
  const [typed, setTyped] = useState('')
  const [ok, setOk] = useState(false)
  const unique = p.l.uniqueBytes > 0
  return (
    <Dialog
      title={`强制移除“${p.l.name}”`}
      tag={<Chip kind="bad">不可撤销</Chip>}
      foot={
        <>
          <button type="button" className="btn" onClick={p.onCancel}>取消</button>
          <button type="button" className="btn danger-fill" disabled={typed !== p.l.name || (unique && !ok)} onClick={p.onConfirm}>
            强制移除
          </button>
        </>
      }
    >
      {unique ? (
        <Note kind="bad">
          它还有 <b>{size(p.l.uniqueBytes)} 唯一副本</b>。强制移除后，系统不再认得这里的数据：存储位置里的文件不会被删除，但{' '}
          <b>{p.l.uniqueFileCount == null ? '这些数据涉及的文件' : `${p.l.uniqueFileCount.toLocaleString()} 个文件`}</b>在 FileStore 里将永久读不到。
        </Note>
      ) : (
        <Note kind="warn">
          它没有排空。这里没有唯一副本，强制移除不会让文件读不到；系统不再管理它，存储位置里的文件不会被删除。
        </Note>
      )}
      {unique && p.affected == null && <div><Pending state="未实现">按目录或文件列出读不到的数据</Pending></div>}
      {p.affected != null && p.affected.length > 0 && (
        <table style={{ minWidth: 0 }}>
          <thead><tr><th>读不到的数据</th><th>文件</th><th>字节</th></tr></thead>
          <tbody>{p.affected.map((a) => <tr key={a.what}><td>{a.what}</td><td>{a.fileCount.toLocaleString()}</td><td>{size(a.bytes)}</td></tr>)}</tbody>
        </table>
      )}
      {p.l.bytes > p.l.uniqueBytes && <span className="muted">{`${unique ? '其余' : '这里的'} ${size(p.l.bytes - p.l.uniqueBytes)} 在别处有副本，移除后按放置策略在其他存储位置补齐${namedByRequirement(p.l) ? '；点名它的条目只在它点名的别的存储位置里补' : ''}。`}</span>}
      {(p.l.quarantinedCount ?? 0) > 0 && <span className="muted">{`这里还有 ${p.l.quarantinedCount!.toLocaleString()} 份被隔离的副本：它们的记录一并丢掉，文件留在存储位置里。`}</span>}
      {(p.l.namedBy?.length ?? 0) > 0 && (
        <Note kind="warn">
          <b>还有设置点名它：</b>{p.l.namedBy!.join('、')}。{forcedNamingText(p.l)}最好先到放置策略页改掉它们。
        </Note>
      )}
      <span className="muted">{SNAPSHOTS_STAY}</span>
      <label className="field">
        <span>输入名称确认</span>
        <input type="text" value={typed} onChange={(e) => setTyped(e.target.value)} placeholder={p.l.name} />
      </label>
      {unique && (
        <label className="check">
          <input type="checkbox" checked={ok} onChange={(e) => setOk(e.target.checked)} />
          <span>我明白这些数据将无法从 FileStore 找回</span>
        </label>
      )}
    </Dialog>
  )
}

/** 强制移除之后，点名它的设置会怎样：副本要求的条目和备用存储位置不一样。 */
function forcedNamingText(l: LocationInfo): string {
  const shown = '移除后它们显示“已移除的存储位置”，'
  if (!namedByRequirement(l)) return `${shown}这里不再接下副本；没有点名别的存储位置时等于没有备用存储位置。`
  return `${shown}预期位置里点名它的条目只看点名的里面剩下的：凑得满份数照常算达成，凑不满的、要求每个各一份的算未达成，不会换到没有点名的存储位置；点名的里面没有别的可放时，凑不够保底份数的新写入会失败。`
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

/** 改存储位置的名字。busy：正在保存；error：上一次保存没成功的原因。 */
export function RenameLocationDialog(p: { l: LocationInfo; busy?: boolean; error?: string; onCancel: () => void; onSave: (name: string) => void }) {
  const [name, setName] = useState(p.l.name)
  return (
    <Dialog
      title={`改名“${p.l.name}”`}
      foot={<>{btnCancel('取消', p.onCancel)}<button type="button" className="btn primary" disabled={!name.trim() || name.trim() === p.l.name || p.busy} onClick={() => p.onSave(name.trim())}>保存</button></>}
    >
      <Field label="名称" value={name} onChange={setName} />
      <Failed error={p.error} />
    </Dialog>
  )
}

/**
 * 编辑存储位置标签。affected：按改后的标签，匹配会变的条目，由调用方按当前输入算出，没有变化就是空；
 * 后端还没有这个预览时不给，这时在那里标“未实现”。plan：由此要搬的数据，
 * 'computing' 表示还在算，null 表示匹配变了但不用搬数据。会引起迁移的改动先给出计划再保存。
 * busy：正在保存；error：上一次保存没成功的原因。
 */
export function EditLocationTagsDialog(p: {
  l: LocationInfo
  affected?: string[]
  plan?: { objectCount: number; bytes: number; moves: string[] } | null | 'computing'
  busy?: boolean
  error?: string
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
      foot={<>{btnCancel('取消', p.onCancel)}<button type="button" className="btn primary" disabled={(changed && p.plan === 'computing') || p.busy} onClick={() => p.onSave(tags)}>{moving ? '保存并搬动数据' : '保存'}</button></>}
    >
      <TagsField label="存储位置标签" tags={tags} onChange={(v) => { setTags(v); p.onTags?.(v) }} />
      <Failed error={p.error} />
      {p.affected == null && (
        <div className="muted">
          保存后立即生效。放置策略按标签挑存储位置：匹配变了的话，已有的数据会按新的匹配搬动。{' '}
          <Pending state="未实现">保存前预览哪些条目的匹配会变、要搬多少数据</Pending>
        </div>
      )}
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

/**
 * 添加存储位置的四步：做完的和快速开始一样用“完成”的样子，当前一步高亮，没到的灰。
 * enablesNow：没有最后一步（见 AddLocationDialog），那一步的地方标“未实现”。
 */
function AddSteps({ current, enablesNow }: { current: number; enablesNow?: boolean }) {
  return (
    <ol className="row steps" style={{ gap: 6 }}>
      {['选驱动', '配置', '名称与标签', '启用'].map((s, i) => (
        <li key={s} aria-current={i === current ? 'step' : undefined}>
          {enablesNow && i === 3 ? <Pending state="未实现">④ 启用前预览</Pending> : <Chip kind={i < current ? 'ok' : i === current ? 'info' : 'mute'}>{`${'①②③④'[i]} ${s}`}</Chip>}
        </li>
      ))}
    </ol>
  )
}

/** 添加存储位置对话框右上角的标记：添加后处于什么期望状态。 */
const addTag = (enablesNow?: boolean) => (enablesNow ? <Chip kind="info">添加后立即启用</Chip> : <Chip kind="mute">待启用</Chip>)

/**
 * 添加存储位置：选驱动、填配置。配置项由驱动自己声明，表单按它生成。
 * systemDisk：服务端判断目录在系统盘上时为真，显示提醒；目录改了会回调 onDir，由调用方重新判断。后端还没有这个判断时不给，在那里标“未实现”。
 * enablesNow：后端还没有“待启用”和启用前预览时为真，添加完立即启用；对话框里照实说，最后一步标“未实现”。
 * busy：正在检查填的配置；error：这一步没通过的原因。
 */
export function AddLocationDialog(p: {
  drivers: { value: string; label: string }[]
  initialDriver?: string
  initialDir?: string
  systemDisk?: boolean
  enablesNow?: boolean
  busy?: boolean
  error?: string
  onDir?: (dir: string) => void
  onCancel: () => void
  onNext: (v: { driver: string; dir: string }) => void
  /** 打开由服务器列出目录的选择器；带上现在选的驱动和填的目录，选完回来时接着用。 */
  onBrowse: (v: { driver: string; dir: string }) => void
}) {
  const [driver, setDriver] = useState(p.initialDriver ?? p.drivers[0]?.value ?? '')
  const [dir, setDir] = useState(p.initialDir ?? '')
  return (
    <Dialog
      title="添加存储位置"
      tag={addTag(p.enablesNow)}
      foot={<>{btnCancel('取消', p.onCancel)}<button type="button" className="btn primary" disabled={p.busy} onClick={() => p.onNext({ driver, dir })}>下一步</button></>}
    >
      <AddSteps current={0} enablesNow={p.enablesNow} />
      <Select label="驱动" value={driver} options={p.drivers} onChange={setDriver} />
      <div>
        <div className="row" style={{ alignItems: 'flex-end', flexWrap: 'nowrap' }}>
          <div style={{ flex: 1 }}><Field label="目录" mono value={dir} onChange={(v) => { setDir(v); p.onDir?.(v) }} /></div>
          <button type="button" className="btn" onClick={() => p.onBrowse({ driver, dir })}>浏览…</button>
        </div>
        <small className="hint">这是运行服务的那台机器上的路径；点“浏览”由服务器列出子目录。</small>
      </div>
      <Failed error={p.error} />
      {p.systemDisk == null && <div><Pending state="未实现">目录在系统盘上时，提醒设置保留空间</Pending></div>}
      {p.systemDisk && <Note kind="warn">这个目录在系统盘上。建议设置保留空间，避免写满系统盘。</Note>}
      <DesignNote>配置表单由驱动自己声明的配置项生成。</DesignNote>
      <Note kind="info">目录里会写入一个身份标记。若目录已有标记，说明它属于另一个文件系统，添加会被拒绝。</Note>
    </Dialog>
  )
}

/**
 * 添加存储位置的第三步：名称和标签。标签全由用户填，这里用例子说明两个最常用的键。
 * enablesNow：没有后面的启用前预览（见 AddLocationDialog），这一步就是最后一步，按钮写“添加并启用”。
 * busy：正在添加；error：没添加成的原因。回上一步时带上已经填的，回来接着填。
 */
export function NameTagsDialog(p: {
  suggestedName: string
  suggestedTags: Tag[]
  enablesNow?: boolean
  busy?: boolean
  error?: string
  onCancel: () => void
  onBack: (v: { name: string; tags: Tag[] }) => void
  onNext: (v: { name: string; tags: Tag[] }) => void
}) {
  const [name, setName] = useState(p.suggestedName)
  const [tags, setTags] = useState(p.suggestedTags)
  return (
    <Dialog
      title="添加存储位置"
      tag={addTag(p.enablesNow)}
      foot={<>{btnCancel('取消', p.onCancel)}{btnCancel('上一步', () => p.onBack({ name, tags }))}<button type="button" className="btn primary" disabled={p.busy} onClick={() => p.onNext({ name, tags })}>{p.enablesNow ? (p.busy ? '正在添加…' : '添加并启用') : '下一步'}</button></>}
    >
      <AddSteps current={2} enablesNow={p.enablesNow} />
      <Field label="名称" value={name} onChange={setName} />
      <TagsField label="存储位置标签" tags={tags} onChange={setTags} hint="放置策略按标签挑存储位置。可以先不填，之后再改。" />
      <Failed error={p.error} />
      {p.enablesNow && <Note kind="warn">添加后这个存储位置<b>立即启用</b>，开始接收新数据；有副本要求匹配到它时，也会马上开始向它复制已有的数据。先添加为“待启用”、启用前预览要复制多少数据，还没有实现。</Note>}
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

/**
 * 排空预览：搬到哪里。有搬不了的部分时说明原因，仍然可以开始：能搬的先搬，排空保持未完成。
 * targets：各去向和搬不了的部分；后端还没有这个预览时不给，这时只说这里有多少要搬，去向处标“未实现”。
 * fallback：文件系统设置的备用存储位置（选择器的写法，或者点名的存储位置的名字）；设置了、这里又有副本时问这次排空可不可以用它，默认勾上；没有设置或没有副本时不问。
 * fallbackMatched：备用存储位置现在匹配到的存储位置的名字；不给时不说。一个也没有（不算排空的这个）时提醒放不下。
 * policyError：读不到放置策略时的原因；这时不知道有没有设置备用存储位置，照样问，并说明读不到。
 * 还有设置点名它（l.namedBy）时先说明：用作预期位置的副本要求没有别的存储位置可选时排空完不成；onOpenPolicy 到放置策略页。
 * onConfirm 收到的是这次排空可不可以用备用存储位置（不问时是 true）。
 */
export function DrainDialog(p: {
  l: LocationInfo
  targets?: { name: string; objectCount: number | null; text: string }[]
  problem: string | null
  fallback: string | null
  fallbackMatched?: string[]
  policyError?: string | null
  onOpenPolicy: () => void
  onCancel: () => void
  onConfirm: (allowFallback: boolean) => void
}) {
  const [allowFallback, setAllowFallback] = useState(true)
  const hasReplicas = p.l.objectCount > 0
  const unknown = p.policyError != null
  const ask = hasReplicas && (p.fallback != null || unknown)
  const useFallback = !ask || allowFallback
  const matched = p.fallbackMatched?.filter((n) => n !== p.l.name)
  const where = p.fallback == null
    ? '设置了备用存储位置时，保底份数需要、别处放不下的副本放到那里'
    : `备用存储位置是 ${p.fallback}${matched?.length ? `（现在符合的：${matched.join('、')}）` : ''}。保底份数需要、别处放不下的副本放到那里`
  return (
    <Dialog
      title={`排空“${p.l.name}”`}
      tag={p.targets ? <Chip kind="info">预览</Chip> : undefined}
      foot={<>{btnCancel('取消', p.onCancel)}<button type="button" className="btn primary" onClick={() => p.onConfirm(useFallback)}>{p.problem ? '先搬能搬的' : '开始排空'}</button></>}
    >
      {p.targets ? (
        <table style={{ minWidth: 0 }}>
          <thead><tr><th>去向</th><th>object</th><th>数据量</th></tr></thead>
          <tbody>{p.targets.map((t) => <tr key={t.name}><td>{t.name}</td><td>{t.objectCount?.toLocaleString() ?? '—'}</td><td>{t.text}</td></tr>)}</tbody>
        </table>
      ) : (
        <>
          <div>
            {p.l.objectCount > 0
              ? <>排空后不再往这里放新数据，这里的 <b>{p.l.objectCount.toLocaleString()} 个 object（{size(p.l.bytes)}）</b>会按放置策略搬到别的存储位置{p.l.observed === 'offline' ? '' : '；搬完之前照常可读'}。</>
              : `这里现在没有副本，不用搬数据。排空后不再往这里放新数据${p.l.namedBy?.length ? '' : '，可以移除'}。`}
          </div>
          {hasReplicas && <div className="muted">别处按策略放不下的副本留在这里，排空不会完成{p.fallback == null && !unknown ? '；设置了备用存储位置时，其中保底份数需要的可以放到那里' : ''}。</div>}
          {p.l.objectCount > 0 && <div><Pending state="未实现">预览搬到哪些存储位置、有没有搬不了的部分</Pending></div>}
        </>
      )}
      {drainOfflineText(p.l) && <Note kind="warn">{drainOfflineText(p.l)}</Note>}
      {(p.l.namedBy?.length ?? 0) > 0 && (
        <Note kind="warn">
          <b>点名它的设置：</b>{p.l.namedBy!.join('、')}。{hasReplicas && namedByRequirement(p.l) ? '其中用作预期位置的副本要求，没有别的存储位置可选时，这里的副本搬不走：到放置策略页换成或加上别的存储位置，排空才能完成。移除之前也要先改掉它们。' : '移除之前要先到放置策略页改掉它们。'}
          <div style={{ marginTop: 8 }}><button type="button" className="btn small" onClick={p.onOpenPolicy}>到放置策略页</button></div>
        </Note>
      )}
      {ask && unknown && <Note kind="warn">读不到放置策略，不知道有没有设置备用存储位置：{p.policyError}。下面这一项照样记下，设置了备用存储位置时按它做。</Note>}
      {ask && (
        <Check
          label="保底份数需要、别处放不下的副本放到备用存储位置"
          checked={allowFallback}
          onChange={setAllowFallback}
          hint={allowFallback
            ? `${where}，那里放得下（在线、有空间）时，这部分不挡着排空完成；预期位置之后能放下时，它们从备用存储位置上淘汰。保底份数不缺的副本不放过去。`
            : `这样的副本留在“${p.l.name}”上，排空不会完成，它一直停在排空中，也不能移除。`}
        />
      )}
      {ask && allowFallback && matched?.length === 0 && <Note kind="warn">现在没有别的存储位置符合 {p.fallback}，这样的副本放不下，会留在“{p.l.name}”上，排空不会完成。</Note>}
      {p.problem && <Note kind="warn"><b>有一部分现在搬不了：</b>{p.problem}<br />可以先开始，能搬的先搬。这部分搬走之前排空不会完成，“{p.l.name}”会一直停在排空中，也不能移除。</Note>}
      <span className="muted">取消排空后，已搬走的数据不会搬回。</span>
    </Dialog>
  )
}

/** 移除之后元数据库快照也留在存储位置里：它们没有加密。 */
const SNAPSHOTS_STAY = '里面的元数据库快照（metadata/ 目录，没有加密，含全部文件名和目录）也留着：盘要给别人用时，先删掉它们。'

/**
 * 移除（已排空，或者已下线并且这里没有副本）：输入名称确认。
 * pendingDeleteCount：这里还等着回收的文件数（已经搬走或删掉、过了宽限期才真正删除的旧文件）；还有的时候不能移除，说明原因。
 * 还有副本要求或备用存储位置点名它（l.namedBy）时也不能移除，列出是哪些。
 * 这里还有被隔离的副本（l.quarantinedCount）时照样能移除，先说明有几份：它们的记录随之丢掉，文件留在存储位置里。
 */
export function RemoveDialog(p: { l: LocationInfo; pendingDeleteCount?: number; onCancel: () => void; onConfirm: () => void }) {
  const [typed, setTyped] = useState('')
  const quarantined = p.l.quarantinedCount ?? 0
  const waiting = (p.pendingDeleteCount ?? 0) > 0
  const named = p.l.namedBy ?? []
  return (
    <Dialog
      title={`移除“${p.l.name}”`}
      foot={<>{btnCancel('取消', p.onCancel)}<button type="button" className="btn danger-fill" disabled={typed !== p.l.name || waiting || named.length > 0} onClick={p.onConfirm}>移除</button></>}
    >
      <span className="muted">{`“${p.l.name}”${p.l.desired === 'drained' ? '已排空' : '上没有副本'}。移除只是不再管理它，存储位置里的文件不会被删除。`}{SNAPSHOTS_STAY}</span>
      {named.length > 0 && (
        <Note kind="warn">
          <b>现在还不能移除：</b>还有设置点名它：{named.join('、')}。先到放置策略页，在这些设置里去掉或换掉它（没有被引用的副本要求可以删掉），再来移除。
        </Note>
      )}
      {quarantined > 0 && (
        <Note kind="warn">
          这里还有 <b>{quarantined.toLocaleString()} 份被隔离的副本</b>（检查时发现损坏或丢失的，已经不算副本）。移除时它们的记录随之丢掉，文件留在存储位置里，之后不会再被 FileStore 列出或删除。
        </Note>
      )}
      {(p.pendingDeleteCount ?? 0) > 0 && (
        <Note kind="warn">
          <b>现在还不能移除：</b>这里还有 {p.pendingDeleteCount!.toLocaleString()} 个已经不用的旧文件等着回收（过了宽限期才真正删除，一般几分钟）。回收完这里会自动更新，到时再移除。
        </Note>
      )}
      <Field label="输入名称确认" value={typed} onChange={setTyped} placeholder={p.l.name} />
    </Dialog>
  )
}

/** 上线被拒绝：身份标记不符，多半是接错了盘。actual.name 是读到的标记属于的存储位置，不认识时不给；dir 是配置里的目录，驱动没有时不给。 */
export function OnlineRejectedDialog(p: {
  expected: { name: string; id: string }
  actual: { name?: string; id: string }
  dir?: string
  /** 换回正确的盘之后会自动恢复（不是用户下线的，自动恢复开着）。 */
  autoBack?: boolean
  onClose: () => void
  onRetry: () => void
}) {
  return (
    <Dialog
      title="上线被拒绝"
      foot={<>{btnCancel('关闭', p.onClose)}<button type="button" className="btn primary" onClick={p.onRetry}>重试</button></>}
    >
      <Note kind="bad">{p.actual.name ? <>身份标记不符：这块盘看起来是“{p.actual.name}”，不是“{p.expected.name}”。接错盘了吗？</> : <>身份标记不符：这块盘不是“{p.expected.name}”，也不是这个文件系统里别的存储位置。接错盘了吗？</>}</Note>
      <Kv label={130} rows={[['应有的存储位置 ID', <span className="mono" key="a">{p.expected.id}</span>], ['实际读到', <span className="mono" key="b">{p.actual.id}</span>], ...(p.dir ? [['目录', <span className="mono" key="c">{p.dir}</span>] as [ReactNode, ReactNode]] : [])]} />
      <span className="muted">“{p.expected.name}”保持离线；{p.autoBack ? '换回正确的盘后过一会儿会自动恢复，也可以点“上线”或“重试”。' : '系统不会自动恢复：换回正确的盘后再点“上线”或“重试”。'}</span>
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

/**
 * 设置这个存储位置自己的保留空间，或沿用文件系统级设置。onSave 的 null 表示沿用。
 * global：文件系统级设置，null 表示它也没设置、用内置默认；builtin：内置默认值，不知道时不给。
 * globalError：读文件系统级设置没有成功的原因，这时不知道沿用的是什么，照实说。
 * busy：正在保存；error：上一次保存没成功的原因。
 */
export function ReserveDialog(p: { l: LocationInfo; global: Reserve | null; globalError?: string; builtin?: Reserve; busy?: boolean; error?: string; onCancel: () => void; onSave: (setting: Reserve | null) => void }) {
  const [inherit, setInherit] = useState(p.l.reserveSetting == null)
  const [r, setR] = useState<Reserve>(p.l.reserveSetting ?? p.global ?? { size: { value: 20, unit: 'GiB' }, percent: null })
  const builtin = p.builtin ? `用内置默认 ${reserveText(p.builtin)}` : '用内置默认'
  return (
    <Dialog
      title={`设置“${p.l.name}”的保留空间`}
      foot={<>{btnCancel('取消', p.onCancel)}<button type="button" className="btn primary" disabled={p.busy} onClick={() => p.onSave(inherit ? null : r)}>保存</button></>}
    >
      <span className="muted">剩余可用空间到了保留空间时，不再往这里放新数据，并淘汰这里可淘汰的缓存副本；读、删除、回收、往外搬不受影响。</span>
      <Check label={p.globalError ? `沿用文件系统级设置（读不到它现在的值：${p.globalError}）` : p.global ? `沿用文件系统级设置（${reserveText(p.global)}）` : `沿用文件系统级设置（它没有设置，${builtin}）`} checked={inherit} onChange={setInherit} />
      {!inherit && <ReserveField label="这个存储位置的保留空间" value={r} onChange={setR} />}
      <Failed error={p.error} />
    </Dialog>
  )
}

/** 这个存储位置现在到期多少副本（按现在生效的周期）：设置周期时要知道一轮大约读多少。 */
function dueLine(l: LocationInfo) {
  if (l.checkDue === undefined) return <span className="row"><span className="muted">这里现在到期的副本</span><Pending state="未实现" /></span>
  if (l.checkEvery == null || l.checkEvery === 'off') return null
  if (l.checkDue === null) return <span className="muted">这里现在到期多少副本没能读出来。</span>
  const now = `按现在生效的周期（${checkEveryText(l.checkEvery)}），这里现在到期 ${l.checkDue.count.toLocaleString()} 份副本、共 ${size(l.checkDue.bytes)}`
  const offline = l.observed === 'offline' ? '（它现在离线，上线之后再查）' : ''
  return <span>{l.checkDue.count > 0 ? `${now}：下一轮要读这么多${offline}。改了周期，到期的份数跟着变。` : `${now}。改了周期，到期的份数跟着变。`}</span>
}

/**
 * 设置这个存储位置自己的定期检查周期，或跟随文件系统级设置。onSave 的 null 表示跟随。
 * global：文件系统级设置，null 表示它也没设置、用内置默认；builtin：内置默认，不知道时不给。
 * globalError：读文件系统级设置没有成功的原因，这时不知道跟随的是什么，照实说。
 */
export function CheckEveryDialog(p: { l: LocationInfo; global: CheckEvery | null; globalError?: string; builtin?: CheckEvery; busy?: boolean; error?: string; onCancel: () => void; onSave: (setting: CheckEvery | null) => void }) {
  const own = p.l.checkEverySetting ?? null
  const [inherit, setInherit] = useState(own == null)
  const [off, setOff] = useState(own === 'off')
  const [days, setDays] = useState<number | null>(checkEveryDays(own ?? p.global ?? p.builtin))
  const name = useId()
  const valid = inherit || off || (days != null && Number.isInteger(days) && days >= 1)
  const builtin = p.builtin ? `用内置默认 ${checkEveryText(p.builtin)}` : '用内置默认'
  // 跟随文件系统级设置、而它是不定期检查：开销的说明不适用，说明后果。读不到它时不知道，照常说明开销。
  const followsOff = inherit && !p.globalError && p.global === 'off'
  const followed = p.globalError ? `跟随文件系统级设置（读不到它现在的值：${p.globalError}）` : p.global ? `跟随文件系统级设置（${checkEveryText(p.global)}）` : `跟随文件系统级设置（它没有设置，${builtin}）`
  return (
    <Dialog
      title={`设置“${p.l.name}”的定期检查`}
      foot={<>{btnCancel('取消', p.onCancel)}<button type="button" className="btn primary" disabled={!valid || p.busy} onClick={() => p.onSave(inherit ? null : off ? 'off' : daysToCheckEvery(days ?? 1))}>保存</button></>}
    >
      <span className="muted">这里的副本最后核对之后过了这么久，下一轮定期检查就把它读出来核对。这里的设置整体替换文件系统级设置，包括不定期检查。</span>
      <Check label={followed} checked={inherit} onChange={setInherit} />
      {!inherit && (
        <div role="radiogroup" aria-label={`${p.l.name} 的定期检查周期`}>
          <label className="radio"><input type="radio" name={name} checked={!off} onChange={() => setOff(false)} /><span>按周期检查</span></label>
          {!off && (
            <div className="row" style={{ alignItems: 'center', gap: 8, margin: '4px 0 8px 28px' }}>每<NumberBox label="周期（天）" width={72} min={1} value={days} onChange={setDays} />天</div>
          )}
          <label className="radio"><input type="radio" name={name} checked={off} onChange={() => setOff(true)} /><span>不定期检查</span></label>
        </div>
      )}
      {dueLine(p.l)}
      {!followsOff && !(!inherit && off) && <Note kind="info">{CHECK_COST_NOTE}</Note>}
      {!inherit && off && <Note kind="warn">{CHECK_OFF_NOTE}</Note>}
      {followsOff && <Note kind="warn">{`跟随的文件系统级设置是不定期检查。${CHECK_OFF_NOTE}`}</Note>}
      <Failed error={p.error} />
    </Dialog>
  )
}
