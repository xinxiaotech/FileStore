import { useId, useState, type ReactNode } from 'react'
import { size } from '../format'
import { defaultConfig, LOCAL_CHOICES, type DriverInfo, type DriverSetting } from '../model/driver'
import { CHECK_COST_NOTE, CHECK_OFF_NOTE, checkEveryDays, checkEveryText, daysToCheckEvery, drainOfflineText, namedByRequirement, type CheckEvery, type LocationInfo, type Uncounted } from '../model/location'
import { losesData, type LocationPreview, type PreviewState } from '../model/locationPreview'
import { tagsProblem, type Tag } from '../model/tag'
import { reserveText, type Reserve } from '../model/units'
import { PreviewPanel } from './PreviewPanel'
import { TagsField } from './TagsField'
import { Check, Chip, DesignNote, Dialog, Field, Kv, Note, NumberBox, Pending, ReserveField, Select } from './parts'

/** 唯一副本在某个存储位置上的数据，按目录或文件一行一行列出。 */
export type AffectedData = { what: string; fileCount: number; bytes: number }[]

/** 保存失败的原因，留在对话框里：填的东西还在，改了可以再试。 */
function Failed({ error }: { error?: string }) {
  return error ? <Note kind="bad"><b>失败：</b>{error}</Note> : null
}

/**
 * 下线前的检查：列出唯一副本在这里的数据，由用户确认。
 * affected：这些数据按目录或文件列出；后端还没有时不给，这时只按 l.onlyCopyBytes 说有多少，列表处标“未实现”。
 */
/** 现数的还没有：正在统计，或者没有数出来（可以重新数）。what 是在数什么。 */
function UncountedNote({ u, what, onRecount }: { u: Uncounted; what: string; onRecount?: () => void }) {
  if (u.at === 'counting') return <div role="status"><Note kind="info">{`正在统计${what}…副本很多时要几秒到十几秒。`}</Note></div>
  return (
    <Note kind="bad">
      {`没有数出来：${u.error}`}
      {onRecount && <div style={{ marginTop: 8 }}><button type="button" className="btn small" onClick={onRecount}>重新统计</button></div>}
    </Note>
  )
}

export function TakeOfflineDialog(p: {
  l: LocationInfo
  affected?: AffectedData
  /** 这些数是多久以前数的，例如“3 分钟前”；现数的不给。 */
  countedAgo?: string | null
  /** 还没有数完、或者没有数出来：l 里的数是旧的，不显示。下线随时可以撤回，所以可以不等。 */
  uncounted?: Uncounted
  onRecount?: () => void
  busy?: boolean
  error?: string
  onCancel: () => void
  onConfirm: () => void
}) {
  // 勾的是哪一种：说不等统计的，数完之后不算看过了数字。
  const [ok, setOk] = useState<'blind' | 'seen' | null>(null)
  const ask = p.uncounted ? 'blind' : 'seen'
  const risky = p.uncounted ? true : p.affected ? p.affected.length > 0 : p.l.onlyCopyBytes > 0
  return (
    <Dialog
      title={`下线“${p.l.name}”前的检查`}
      error={p.error && `没有下线：${p.error}`}
      why={risky && ok !== ask ? '先勾选上面那一条' : null}
      tag={p.uncounted ? (p.uncounted.at === 'counting' ? <Chip kind="info">正在统计</Chip> : <Chip kind="warn">没有数出来</Chip>) : risky ? <Chip kind="bad">可能不可读</Chip> : <Chip kind="ok">可以放心下线</Chip>}
      foot={
        <>
          <button type="button" className="btn" onClick={p.onCancel}>取消</button>
          <button type="button" className={risky ? 'btn danger-fill' : 'btn primary'} disabled={p.busy || (risky && ok !== ask)} onClick={p.onConfirm}>{p.busy ? '正在下线…' : '下线'}</button>
        </>
      }
    >
      {p.uncounted ? (
        <UncountedNote u={p.uncounted} what="这里有多少数据没有别处的副本" onRecount={p.onRecount} />
      ) : risky ? (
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
              <Note kind="bad">这里有 <b>{size(p.l.onlyCopyBytes)}</b> 的数据<b>没有别处的副本</b>，下线后在上线前读不到。</Note>
              <div><Pending state="未实现">按目录或文件列出这些数据</Pending></div>
            </>
          )}
        </>
      ) : (
        <Note kind="info">所有数据在别处都有副本，下线不会让任何文件读不到。</Note>
      )}
      {!p.uncounted && p.countedAgo && (
        <Note kind="warn">
          {`副本很多，这是 ${p.countedAgo}数的：那之后写入的数据不在里面。`}
          {p.onRecount && <div style={{ marginTop: 8 }}><button type="button" className="btn small" onClick={p.onRecount}>重新统计</button></div>}
        </Note>
      )}
      <span className="muted">系统会停止读写它，先等进行中的操作结束；等太久会提示你，不会强行中断。</span>
      {risky && (
        <label className="check">
          <input type="checkbox" checked={ok === ask} onChange={(e) => setOk(e.target.checked ? ask : null)} />
          <span>{p.uncounted ? '不等统计，直接下线：我知道可能有数据在上线前不可读' : '我知道这些数据在上线前不可读'}</span>
        </label>
      )}
    </Dialog>
  )
}

/** 上一次强制移除被拒绝：服务端给的原因，和那次确认的几个数。 */
export interface RefusedRemoval {
  error: string
  lost: number
  unreadable: number
  quarantinedOnly: number
}

/**
 * 强制移除：没有排空就移除。先看过会读不到哪些数据，输入名称；有数据会读不到时再确认一次。
 * 没有算出来、或者算好之后情况变了，都不能移除：说不出会丢失什么时不让人确认。
 * refused：确认之后被拒绝（多半是预览之后会读不到的数据变了），这时重新算，看过新的再确认。
 */
export function ForceRemoveDialog(p: PreviewProps & { l: LocationInfo; refused?: RefusedRemoval; busy?: boolean; onCancel: () => void; onConfirm: () => void }) {
  const [typed, setTyped] = useState('')
  // 勾的是哪一次的数字：重新算出来的要重新勾。
  const [okFor, setOkFor] = useState<LocationPreview | null>(null)
  const plan = p.preview.at === 'ready' && !p.preview.stale ? p.preview.preview : null
  const loses = plan != null && losesData(plan)
  return (
    <Dialog
      title={`强制移除“${p.l.name}”`}
      tag={<Chip kind="bad">不可撤销</Chip>}
      foot={
        <>
          <button type="button" className="btn" onClick={p.onCancel}>取消</button>
          <button type="button" className="btn danger-fill" disabled={plan == null || typed !== p.l.name || (loses && okFor !== plan) || p.busy} onClick={p.onConfirm}>
            强制移除
          </button>
        </>
      }
    >
      <span>系统不再管理它，里面的文件不会被删除。</span>
      {p.refused && <Note kind="bad"><b>刚才没有移除：</b>{refusedText(p.refused, p.preview)}</Note>}
      <PreviewPanel state={p.preview} kind="remove" onAgain={p.onAgain} onStop={p.onStop} />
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
      {loses && (
        <label className="check">
          <input type="checkbox" checked={okFor === plan} onChange={(e) => setOkFor(e.target.checked ? plan : null)} />
          <span>我看过了，知道这些数据会读不到</span>
        </label>
      )}
    </Dialog>
  )
}

/** 被拒绝的原因：重新算出来真的变多了就直接说从多少变成多少，别的原因照服务端说的。 */
function refusedText(r: RefusedRemoval, now: PreviewState): string {
  if (now.at === 'computing') return '正在重新算会读不到哪些数据。'
  if (now.at === 'ready') {
    const { lost, unreadable, quarantinedOnly } = now.preview
    const grew = (what: string, from: number, to: number) => (to > from ? `${what}的从 ${from.toLocaleString()} 个 object 变成了 ${to.toLocaleString()} 个` : '')
    const more = [grew('永久读不到', r.lost, lost.count), grew('暂时读不到', r.unreadable, unreadable.count), grew('不能再从这里恢复', r.quarantinedOnly, quarantinedOnly.count)].filter(Boolean)
    if (more.length > 0) return `你确认之后情况变了，${more.join('，')}。看过下面的数字，再决定要不要移除。`
  }
  return r.error
}

/** 强制移除之后，点名它的设置会怎样：副本要求的条目和备用存储位置不一样。 */
function forcedNamingText(l: LocationInfo): string {
  const shown = '移除后它们显示“已移除的存储位置”，'
  if (!namedByRequirement(l)) return `${shown}这里不再接下副本；没有点名别的存储位置时等于没有备用存储位置。`
  return `${shown}持久副本要求里点名它的条目只看点名的里面剩下的：凑得满份数照常算达成，凑不满的、要求每个各一份的算未达成，不会换到没有点名的存储位置；点名的里面没有别的可放时，凑不够保底份数的新写入会失败。`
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

/** 名称已经有别的存储位置用了。 */
const takenProblem = (name: string, taken?: string[]) => (taken?.includes(name.trim()) ? `已有名为“${name.trim()}”的存储位置，换一个名称` : null)

/** 改存储位置的名字。taken：别的存储位置的名字；busy：正在保存；error：上一次保存没成功的原因。 */
export function RenameLocationDialog(p: { l: LocationInfo; taken?: string[]; busy?: boolean; error?: string; onCancel: () => void; onSave: (name: string) => void }) {
  const [name, setName] = useState(p.l.name)
  const problem = takenProblem(name, p.taken)
  return (
    <Dialog
      title={`改名“${p.l.name}”`}
      why={!name.trim() ? '先填名称' : name.trim() === p.l.name ? '名称还没有改' : null}
      foot={<>{btnCancel('取消', p.onCancel)}<button type="button" className="btn primary" disabled={!name.trim() || name.trim() === p.l.name || !!problem || p.busy} onClick={() => p.onSave(name.trim())}>保存</button></>}
    >
      <Field label="名称" value={name} onChange={setName} error={problem} />
      <Failed error={p.error} />
    </Dialog>
  )
}

/**
 * 编辑存储位置标签。按改后的标签挑存储位置，已有的数据可能要搬，所以先预览再保存。
 * preview：按现在填的标签算的预览；没有改、或者填的还写不进去时为 null。
 * unchanged：和原来一样，没有可保存的。busy：正在保存；error：上一次保存没成功的原因。
 */
export function EditLocationTagsDialog(p: Omit<PreviewProps, 'preview'> & {
  l: LocationInfo
  preview: PreviewState | null
  unchanged?: boolean
  busy?: boolean
  error?: string
  onTags?: (tags: Tag[]) => void
  onCancel: () => void
  onSave: (tags: Tag[]) => void
}) {
  const [tags, setTags] = useState(tagRows(p.l.tags))
  const plan = p.preview?.at === 'ready' ? p.preview.preview : null
  const problem = tagsProblem(tags, 'location')
  const moving = plan != null && plan.copy.count + plan.reclaim.count > 0
  return (
    <Dialog
      title={`编辑“${p.l.name}”的标签`}
      why={problem ? '有标签写得不对，见上面' : p.unchanged ? '标签还没有改' : p.preview?.at === 'computing' ? '正在算要搬多少数据' : null}
      foot={<>{btnCancel('取消', p.onCancel)}<button type="button" className="btn primary" disabled={!!problem || p.unchanged || p.preview?.at === 'computing' || p.busy} onClick={() => p.onSave(tags)}>{moving ? '保存并搬动数据' : '保存'}</button></>}
    >
      <TagsField label="存储位置标签" kind="location" tags={tags} onChange={(v) => { setTags(v); p.onTags?.(v) }} />
      <Failed error={p.error} />
      {p.preview ? <PreviewPanel state={p.preview} kind="tags" onAgain={p.onAgain} onStop={p.onStop} /> : <span className="muted">放置策略按标签挑存储位置：改了标签，已有的数据可能要搬，保存之前会先说明。</span>}
      <LocationTagTips />
    </Dialog>
  )
}

/**
 * 添加存储位置的四步：做完的和快速开始一样用“完成”的样子，当前一步高亮，没到的灰。
 * firstData：文件系统里还没有数据，添加完就启用，没有第四步。
 */
function AddSteps({ current, firstData }: { current: number; firstData?: boolean }) {
  return (
    <ol className="row steps" style={{ gap: 6 }}>
      {['选驱动', '配置', '名称与标签', ...(firstData ? [] : ['启用'])].map((s, i) => (
        <li key={s} aria-current={i === current ? 'step' : undefined}>
          <Chip kind={i < current ? 'ok' : i === current ? 'info' : 'mute'}>{`${'①②③④'[i]} ${s}`}</Chip>
        </li>
      ))}
    </ol>
  )
}

/** 可以选的驱动，和它声明的配置项。 */
export type DriverChoice = Pick<DriverInfo, 'name' | 'title' | 'description' | 'builtin' | 'settings' | 'network' | 'unknownSpace'>

/** 驱动声明的一个配置项。路径可以让服务器列出目录来选。 */
function SettingField({ s, value, onChange, onBrowse }: { s: DriverSetting; value: string; onChange: (v: string) => void; onBrowse: () => void }) {
  const label = s.required ? s.label : `${s.label}（可以不填）`
  if (s.kind === 'choice') {
    const options = s.choices.map((c) => ({ value: c, label: c }))
    return <Select label={label} value={value} options={s.required ? options : [{ value: '', label: '（不填）' }, ...options]} onChange={onChange} hint={s.help || undefined} />
  }
  if (s.kind !== 'path') return <Field label={label} value={value} secret={s.kind === 'secret'} onChange={onChange} hint={s.help || undefined} />
  return (
    <div>
      <div className="row" style={{ alignItems: 'flex-end', flexWrap: 'nowrap' }}>
        <div style={{ flex: 1 }}><Field label={label} mono value={value} onChange={onChange} /></div>
        <button type="button" className="btn" onClick={onBrowse}>浏览…</button>
      </div>
      <small className="hint">{s.help && `${s.help.replace(/。$/, '')}。`}这是运行服务的那台机器上的路径；点“浏览”由服务器列出子目录。</small>
    </div>
  )
}

const SEGMENTS = 'local-segments'
const LOCAL_DRIVERS = ['local-dir', SEGMENTS]

/** 本机的目录用哪种存法：添加之后不能换，所以在这里帮着选。segments：现在选的是段文件的。 */
function LocalChoice({ segments }: { segments: boolean }) {
  return (
    <>
      {segments && <Note kind="warn"><b>试验性，坏一个文件也丢得更多：</b>还没有在真的机械硬盘、exFAT 盘上长期用过；一个段文件里最多有约 1 GiB 的 object。重要的数据另放一份在别的存储位置上。</Note>}
      <details>
        <summary>本地目录有两种存法，用哪一种？</summary>
        <p className="muted" style={{ margin: '8px 0 0' }}>一种是每个 object 一个文件；另一种把很多 object 依次写进一个约 1 GiB 的大文件，写满再换下一个，这种文件叫<b>段文件</b>（segment）。变的只是 object 在盘上怎么放，你的文件看起来都一样。</p>
        <table className="narrow" style={{ minWidth: 0, marginTop: 8 }}>
          <thead><tr><th>情况</th><th>用</th><th>原因</th></tr></thead>
          <tbody>
            {LOCAL_CHOICES.map((c) => <tr key={c.when}><td data-label="情况">{c.when}</td><td data-label="用">{c.use}</td><td data-label="原因" className="muted">{c.why}</td></tr>)}
          </tbody>
        </table>
        <p className="muted" style={{ margin: '8px 0 0' }}>添加之后不能换。要换就新加一个存储位置，把旧的排空过来。</p>
      </details>
    </>
  )
}

/**
 * 添加存储位置：选驱动、填配置。配置项由驱动自己声明，表单按它生成；只列能用的驱动，notEnabled 是装着、还不能用的，说明到驱动页启用。
 * systemDisk：服务端判断目录在系统盘上时为真，显示提醒；目录改了会回调 onDir，由调用方重新判断。后端还没有这个判断时不给，在那里标“未实现”。只问本地目录。
 * firstData：文件系统里还没有数据，见 NameTagsDialog。busy：正在检查填的配置；error：这一步没通过的原因。
 */
export function AddLocationDialog(p: {
  drivers: DriverChoice[]
  notEnabled?: string[]
  initialDriver?: string
  initialConfig?: Record<string, string>
  /** 用户选过要不要加密；没有选过时不给，按驱动是不是经过网络。 */
  initialEncrypt?: boolean
  /** 还没有备份过主密钥：选了加密时下一步先备份。 */
  needsBackup?: boolean
  systemDisk?: boolean
  firstData?: boolean
  busy?: boolean
  error?: string
  onDir?: (dir: string) => void
  onCancel: () => void
  onNext: (v: { driver: string; config: Record<string, string>; encrypt: boolean }) => void
  /** 给配置项 key 打开由服务器列出目录的选择器；带上现在选的驱动和填的配置，选完回来时接着用。 */
  onBrowse: (v: { driver: string; config: Record<string, string>; encrypt?: boolean; key: string }) => void
  onOpenDrivers?: () => void
}) {
  const [driver, setDriver] = useState(p.initialDriver ?? p.drivers[0]?.name ?? '')
  const d = p.drivers.find((x) => x.name === driver)
  // 没有选过时，经过网络的默认加密。
  const [picked, setPicked] = useState(p.initialEncrypt)
  const encrypt = picked ?? d?.network ?? false
  // 每个驱动填过的各记各的：换过去再换回来还在。
  const [filled, setFilled] = useState<Record<string, Record<string, string>>>(p.initialConfig ? { [driver]: p.initialConfig } : {})
  const config = { ...defaultConfig(d?.settings ?? []), ...filled[driver] }
  const set = (key: string, v: string) => {
    setFilled({ ...filled, [driver]: { ...config, [key]: v } })
    if (d?.builtin && key === 'path') p.onDir?.(v)
  }
  return (
    <Dialog
      title="添加存储位置"
      foot={<>{btnCancel('取消', p.onCancel)}<button type="button" className="btn primary" disabled={p.busy} onClick={() => p.onNext({ driver, config, encrypt })}>下一步</button></>}
    >
      <AddSteps current={0} firstData={p.firstData} />
      <Select label="驱动" value={driver} options={p.drivers.map((x) => ({ value: x.name, label: x.title }))} onChange={setDriver} hint={d?.description} />
      {LOCAL_DRIVERS.includes(driver) && LOCAL_DRIVERS.every((n) => p.drivers.some((x) => x.name === n)) && <LocalChoice segments={driver === SEGMENTS} />}
      {p.notEnabled && p.notEnabled.length > 0 && (
        <span className="muted">
          {`${p.notEnabled.join('、')} 装着，还没有启用。`}
          {p.onOpenDrivers && <button type="button" className="btn small" style={{ marginLeft: 6 }} onClick={p.onOpenDrivers}>到驱动页</button>}
        </span>
      )}
      {d?.settings.map((s) => <SettingField key={`${driver} ${s.key}`} s={s} value={config[s.key]} onChange={(v) => set(s.key, v)} onBrowse={() => p.onBrowse({ driver, config, encrypt: picked, key: s.key })} />)}
      {d && (
        <Check
          label="加密"
          checked={encrypt}
          onChange={setPicked}
          hint={encrypt ? `拿到${d.network ? '这个账号' : '这块盘'}的人看不到文件内容和文件名。打开它要用主密钥${p.needsBackup ? '，下一步先备份它' : ''}。` : `拿到${d.network ? '这个账号' : '这块盘'}的人看得到文件内容。以后也可以启用，但删掉的旧内容可能被恢复工具找回来，所以最好一开始就决定。`}
        />
      )}
      <Failed error={p.error} />
      {d?.builtin && p.systemDisk == null && <div><Pending state="未实现">目录在系统盘上时，提醒设置保留空间</Pending></div>}
      {d?.builtin && p.systemDisk && <Note kind="warn">这个目录在系统盘上。建议设置保留空间，避免写满系统盘。</Note>}
      {d && !d.builtin && (
        <Note kind="warn">
          {encrypt ? `写进去的内容和文件名都加密${d.network ? '，网盘服务商看不到' : ''}。驱动本身是在这台机器上运行的程序，要信得过。` : '不加密时，这个驱动看得到放进去的全部数据。'}
          {d.network && '它的存储位置在网络上，读写都占流量，可能按次计费。'}
          {d.unknownSpace && '它给不出剩余空间，保留空间对它不起作用。'}
        </Note>
      )}
      <Note kind="info">{d && !d.builtin ? '那里' : '目录里'}会写入一个身份标记。已经有标记的，说明它属于另一个文件系统，添加会被拒绝。</Note>
    </Dialog>
  )
}

/**
 * 添加存储位置的第三步：名称和标签。标签全由用户填，这里用例子说明两个最常用的键。
 * 添加之后是待启用，接着预览启用会复制什么：没有要复制的就直接启用，有的下一步再问；firstData：文件系统里还没有数据，没有什么可预览的，这一步就是最后一步，按钮写“添加并启用”。
 * busy：正在添加；error：没添加成的原因。回上一步时带上已经填的，回来接着填。
 */
export function NameTagsDialog(p: {
  suggestedName: string
  suggestedTags: Tag[]
  firstData?: boolean
  /** 已经有的存储位置的名字。 */
  taken?: string[]
  busy?: boolean
  error?: string
  onCancel: () => void
  onBack: (v: { name: string; tags: Tag[] }) => void
  onNext: (v: { name: string; tags: Tag[] }) => void
}) {
  const [name, setName] = useState(p.suggestedName)
  const [tags, setTags] = useState(p.suggestedTags)
  const nameProblem = takenProblem(name, p.taken)
  const tagProblem = tagsProblem(tags, 'location')
  return (
    <Dialog
      title="添加存储位置"
      why={!name.trim() ? '先填名称' : tagProblem ? '有标签写得不对，见上面' : null}
      foot={<>{btnCancel('取消', p.onCancel)}{btnCancel('上一步', () => p.onBack({ name, tags }))}<button type="button" className="btn primary" disabled={p.busy || !name.trim() || !!nameProblem || !!tagProblem} onClick={() => p.onNext({ name, tags })}>{p.busy ? '正在添加…' : p.firstData ? '添加并启用' : '添加'}</button></>}
    >
      <AddSteps current={2} firstData={p.firstData} />
      <Field label="名称" value={name} onChange={setName} error={nameProblem} />
      <TagsField label="存储位置标签" kind="location" tags={tags} onChange={setTags} hint="放置策略按标签挑存储位置。可以先不填，之后再改。" />
      <Failed error={p.error} />
      {!p.firstData && <span className="muted">添加之后先看启用会不会往这里复制已有的数据：没有要复制的就直接启用，有的话先告诉你要复制多少，由你决定。</span>}
      <LocationTagTips />
    </Dialog>
  )
}

/** 对话框里的预览：算到哪里了，重新算，不等了。 */
export interface PreviewProps {
  preview: PreviewState
  onAgain: () => void
  onStop: () => void
}

/**
 * 启用前预览：会向它复制多少数据，确认后才启用。
 * adding：添加存储位置的最后一步，这时它已经添加好了，不启用就留在待启用。
 * auto：算出来没有要复制的、也没有要提醒的时，调用方直接启用，算的时候先说明。
 * warning：前面的步骤里没有做成的事（例如标签没有设上）。busy：正在启用；error：没启用成的原因。
 */
export function EnablePreviewDialog(p: PreviewProps & { name: string; adding?: boolean; auto?: boolean; warning?: string; busy?: boolean; error?: string; onCancel: () => void; onConfirm: () => void }) {
  return (
    <Dialog
      title={p.adding ? '添加存储位置' : `启用“${p.name}”`}
      foot={<>{btnCancel(p.adding ? '以后再启用' : '取消', p.onCancel)}<button type="button" className="btn primary" disabled={p.busy || p.preview.at === 'computing'} onClick={p.onConfirm}>启用</button></>}
    >
      {p.adding && <AddSteps current={3} />}
      {p.adding && <span>“{p.name}”已经添加。启用之前，系统不往那里放任何数据。{p.auto && p.preview.at === 'computing' && '没有要复制的数据的话，算完就直接启用。'}</span>}
      {p.warning && <Note kind="warn">{p.warning}</Note>}
      <PreviewPanel state={p.preview} kind="enable" onAgain={p.onAgain} onStop={p.onStop} />
      <Failed error={p.error} />
    </Dialog>
  )
}

/**
 * 排空：开始之前先说清搬到哪里、什么搬不走。有搬不走的仍然可以开始：能搬的先搬，排空保持未完成。
 * fallback：文件系统设置的备用存储位置（选择器的写法，或者点名的存储位置的名字）；设置了、这里又有副本时问这次排空可不可以用它，默认可以；没有设置或没有副本时不问。
 * fallbackMatched：备用存储位置现在匹配到的存储位置的名字；不给时不说。一个也没有（不算排空的这个）时提醒放不下。
 * policyLoading：还在读放置策略，不知道要不要问，这时还不能开始。policyError：读不到放置策略时的原因；这时不知道有没有设置备用存储位置，照样问，并说明读不到。
 * allowFallback、onFallback：这次排空可不可以用备用存储位置；改了要重新预览，所以由调用方拿着。
 * 还有设置点名它（l.namedBy）时先说明：持久副本要求没有别的存储位置可选时排空完不成；onOpenPolicy 到放置策略页。
 */
export function DrainDialog(p: PreviewProps & {
  l: LocationInfo
  fallback: string | null
  fallbackMatched?: string[]
  policyLoading?: boolean
  policyError?: string | null
  allowFallback: boolean
  onFallback: (allow: boolean) => void
  busy?: boolean
  error?: string
  onOpenPolicy: () => void
  onCancel: () => void
  onConfirm: () => void
}) {
  const hasReplicas = p.l.objectCount > 0
  const unknown = p.policyError != null
  const ask = hasReplicas && (p.fallback != null || unknown)
  const matched = p.fallbackMatched?.filter((n) => n !== p.l.name)
  const plan = p.preview.at === 'ready' ? p.preview.preview : null
  const partly = plan != null && plan.stuck.length > 0 && plan.copy.count + plan.reclaim.count > 0
  return (
    <Dialog
      title={`排空“${p.l.name}”`}
      error={p.error && `没有排空：${p.error}`}
      foot={<>{btnCancel('取消', p.onCancel)}<button type="button" className="btn primary" disabled={p.busy || p.preview.at === 'computing' || p.policyLoading} onClick={p.onConfirm}>{partly ? '先搬能搬的' : '开始排空'}</button></>}
    >
      <span>
        {hasReplicas
          ? <>排空后不再往这里放新数据，这里的 <b>{p.l.objectCount.toLocaleString()} 份副本</b>按放置策略搬到别处。</>
          : `排空后不再往这里放新数据${p.l.namedBy?.length ? '' : '，可以移除'}。`}
      </span>
      {drainOfflineText(p.l) && <Note kind="warn">{drainOfflineText(p.l)}</Note>}
      <PreviewPanel state={p.preview} kind="drain" noFallback={ask && !p.allowFallback} onAgain={p.onAgain} onStop={p.onStop} />
      {p.policyLoading && hasReplicas && <span className="muted" role="status">正在看有没有设置备用存储位置…</span>}
      {ask && unknown && <Note kind="warn">读不到放置策略，不知道有没有设置备用存储位置：{p.policyError}。下面这一项照样记下，设置了备用存储位置时按它做。</Note>}
      {ask && (
        <Check
          label="保底份数需要、别处放不下的副本放到备用存储位置"
          checked={p.allowFallback}
          onChange={p.onFallback}
          hint={!p.allowFallback
            ? '不勾：这样的副本留在这里，排空不会完成，也不能移除它。'
            : p.fallback != null && `备用存储位置是 ${p.fallback}${matched?.length ? `（现在符合的：${matched.join('、')}）` : ''}。`}
        />
      )}
      {ask && p.allowFallback && matched?.length === 0 && <Note kind="warn">现在没有别的存储位置符合 {p.fallback}，这样的副本会留在这里，排空不会完成。</Note>}
      {(p.l.namedBy?.length ?? 0) > 0 && (
        <Note kind="warn">
          <b>点名它的设置：</b>{p.l.namedBy!.join('、')}。{hasReplicas && namedByRequirement(p.l) ? '到放置策略页换成或加上别的存储位置，不然只能放在这里的搬不走；移除之前也要先改掉它们。' : '移除之前要先到放置策略页改掉它们。'}
          <div style={{ marginTop: 8 }}><button type="button" className="btn small" onClick={p.onOpenPolicy}>到放置策略页</button></div>
        </Note>
      )}
      {hasReplicas && <span className="muted">{p.l.observed === 'offline' ? '' : '搬完之前照常可读。'}可以随时取消排空，已经搬走的不会搬回。</span>}
    </Dialog>
  )
}

/** 移除之后元数据库快照也留在存储位置里。 */
const SNAPSHOTS_STAY = '里面的元数据库快照（metadata/ 目录）也留着：没有启用过加密的话，里面看得到全部文件名和目录。盘要给别人用时，先删掉它们。'

/**
 * 移除（已排空，或者已下线并且这里没有副本）：输入名称确认。
 * pendingDeleteCount：这里还等着回收的文件数（已经搬走或删掉、过了宽限期才真正删除的旧文件）；还有的时候不能移除，说明原因。
 * 还有副本要求或备用存储位置点名它（l.namedBy）时也不能移除，列出是哪些。
 * 这里还有被隔离的副本（l.quarantinedCount）时照样能移除，先说明有几份：它们的记录随之丢掉，文件留在存储位置里。
 */
/** 移除：移除时被隔离的副本的记录会丢掉，所以没有数完（uncounted）时不能移除，也不显示旧的数。 */
export function RemoveDialog(p: { l: LocationInfo; pendingDeleteCount?: number; uncounted?: Uncounted; onRecount?: () => void; busy?: boolean; error?: string; onCancel: () => void; onConfirm: () => void }) {
  const [typed, setTyped] = useState('')
  const quarantined = p.uncounted ? 0 : (p.l.quarantinedCount ?? 0)
  // 打开之前看到的是没有副本，现数的却有：例如排空取消了，又写了数据。
  const left = p.uncounted ? 0 : p.l.objectCount
  const waiting = (p.pendingDeleteCount ?? 0) > 0
  const named = p.l.namedBy ?? []
  return (
    <Dialog
      title={`移除“${p.l.name}”`}
      error={p.error && `没有移除：${p.error}`}
      why={typed !== p.l.name ? '先输入名称' : null}
      foot={<>{btnCancel('取消', p.onCancel)}<button type="button" className="btn danger-fill" disabled={p.busy || typed !== p.l.name || p.uncounted != null || left > 0 || waiting || named.length > 0} onClick={p.onConfirm}>移除</button></>}
    >
      <span className="muted">{`${p.uncounted || left > 0 ? '' : `“${p.l.name}”${p.l.desired === 'drained' ? '已排空' : '上没有副本'}。`}移除只是不再管理它，存储位置里的文件不会被删除。`}{SNAPSHOTS_STAY}</span>
      {p.uncounted && <UncountedNote u={p.uncounted} what="这里还有没有副本、等待删除的旧数据和被隔离的副本" onRecount={p.onRecount} />}
      {left > 0 && <Note kind="warn"><b>现在还不能移除：</b>{`这里还有 ${left.toLocaleString()} 份副本。先排空，搬完再来移除。`}</Note>}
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
          <b>现在还不能移除：</b>这里还有 {p.pendingDeleteCount!.toLocaleString()} 份旧数据等待删除{p.l.pendingDelete?.problem ? `，${p.l.pendingDelete.problem.text}。` : '（过了宽限期才真的删，一般几分钟）。删完这里会自动更新，到时再移除；不想等，关掉这个对话框，在详情里点“现在就删…”。'}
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
  /** 换回正确的盘之后会自动上线（不是用户下线的，自动上线开着）。 */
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
      <span className="muted">“{p.expected.name}”保持离线；{p.autoBack ? '换回正确的盘后过一会儿会自动上线，也可以点“上线”或“重试”。' : '系统不会自动上线：换回正确的盘后再点“上线”或“重试”。'}</span>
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
 * 设置这个存储位置自己的保留空间，或和整个文件系统一样。onSave 的 null 表示和它一样。
 * global：整个文件系统的设置，null 表示它也没设置、用内置默认；builtin：内置默认值，不知道时不给。
 * globalError：读整个文件系统的设置失败的原因，这时不知道它是什么，照实说。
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
      <Check label={p.globalError ? `和整个文件系统一样（读不到它现在的值：${p.globalError}）` : p.global ? `和整个文件系统一样（${reserveText(p.global)}）` : `和整个文件系统一样（它没有设置，${builtin}）`} checked={inherit} onChange={setInherit} />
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
 * 设置这个存储位置自己的定期检查周期，或和整个文件系统一样。onSave 的 null 表示和它一样。
 * global：整个文件系统的设置，null 表示它也没设置、用内置默认；builtin：内置默认，不知道时不给。
 * globalError：读整个文件系统的设置失败的原因，这时不知道它是什么，照实说。
 */
export function CheckEveryDialog(p: { l: LocationInfo; global: CheckEvery | null; globalError?: string; builtin?: CheckEvery; busy?: boolean; error?: string; onCancel: () => void; onSave: (setting: CheckEvery | null) => void }) {
  const own = p.l.checkEverySetting ?? null
  const [inherit, setInherit] = useState(own == null)
  const [off, setOff] = useState(own === 'off')
  const [days, setDays] = useState<number | null>(checkEveryDays(own ?? p.global ?? p.builtin))
  const name = useId()
  const valid = inherit || off || (days != null && Number.isInteger(days) && days >= 1)
  const builtin = p.builtin ? `用内置默认 ${checkEveryText(p.builtin)}` : '用内置默认'
  // 和整个文件系统一样、而它是不定期检查：开销的说明不适用，说明后果。读不到它时不知道，照常说明开销。
  const followsOff = inherit && !p.globalError && p.global === 'off'
  const followed = p.globalError ? `和整个文件系统一样（读不到它现在的值：${p.globalError}）` : p.global ? `和整个文件系统一样（${checkEveryText(p.global)}）` : `和整个文件系统一样（它没有设置，${builtin}）`
  return (
    <Dialog
      title={`设置“${p.l.name}”的定期检查`}
      foot={<>{btnCancel('取消', p.onCancel)}<button type="button" className="btn primary" disabled={!valid || p.busy} onClick={() => p.onSave(inherit ? null : off ? 'off' : daysToCheckEvery(days ?? 1))}>保存</button></>}
    >
      <span className="muted">这里的副本最后核对之后过了这么久，下一轮定期检查就把它读出来核对。这里的设置整体替换整个文件系统的设置，包括不定期检查。</span>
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
      {followsOff && <Note kind="warn">{`整个文件系统设的是不定期检查。${CHECK_OFF_NOTE}`}</Note>}
      <Failed error={p.error} />
    </Dialog>
  )
}
