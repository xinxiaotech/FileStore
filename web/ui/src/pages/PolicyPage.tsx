import { useEffect, useRef, useState } from 'react'
import { ApiError, errorText, failText, NoAnswer } from '../api'
import { getPolicy, previewChange, saveChange, type ApiNamed, type ApiParts, type ApiPolicy, type ApiPreview, type PolicyChange } from '../api/policy'
import { useApp } from '../app'
import { attachRules, deleteRules, listRules } from '../api/rules'
import { listDir } from '../api/files'
import { Overlay } from '../components/Overlay'
import { useSubmit } from '../components/useSubmit'
import { countedAgo, size } from '../format'
import { useLoad } from '../hooks'
import { DESIRED_LABEL, OBSERVED_LABEL, type LocationInfo } from '../model/location'
import { laterText, type BindingDraft, type BindingRow, type DraftNote, type DefaultPolicyParts, type DefaultPolicy, type NamedLocation, type PendingChange, type PolicyParts, type PolicyPreview, type ReplicaRequirement } from '../model/policy'
import { tagsProblem, tagsText } from '../model/tag'
import { durationText, type Duration } from '../model/units'
import { LoadFailed, Loading } from '../views/parts'
import type { PickableLocation } from '../views/LocationSelector'
import { PolicyView, type RequirementPart } from '../views/PolicyView'
import { ReattachRulesDialog } from '../views/FileTagDialogs'
import type { NewFileRules } from '../model/policy'
import type { MovePicker } from '../model/fileOps'
import { openApply, useRuleEditor } from './rulesOps'

const DAY = 24 * 3600

/** 内置默认：文件系统级设置没有设置某一部分时用它，和后端一致。 */
const BUILTIN: DefaultPolicyParts = { durable: '1 份，任意存储位置', minCopies: '1 份', read: '不建缓存', write: '同时写全部' }

/** 秒数写成表单里的“数 + 单位”：能整除就用大的单位。 */
function toDuration(seconds: number): Duration {
  if (seconds % DAY === 0) return { value: seconds / DAY, unit: 'day' }
  if (seconds % 3600 === 0) return { value: seconds / 3600, unit: 'hour' }
  return { value: Math.max(1, Math.round(seconds / 60)), unit: 'minute' }
}
const toSeconds = (d: Duration) => (d.value ?? 0) * { minute: 60, hour: 3600, day: DAY }[d.unit]

/** 各部分在表格里的短摘要；没有给出的部分是 undefined。 */
function summary(p: ApiParts, name: (id: number) => string): PolicyParts {
  const out: PolicyParts = {}
  if (p.durableRequirement != null) out.durable = name(p.durableRequirement)
  if (p.minCopies) out.minCopies = `${p.minCopies.copies} 份${p.minCopies.countBy ? `，按 ${p.minCopies.countBy} 计` : ''}`
  if (p.read) out.read = p.read.cache != null ? `读缓存 ${name(p.read.cache)} · ${durationText(toDuration(p.read.ttl))}` : '不建缓存'
  if (p.write) {
    const c = p.write.concurrentCopies
    out.write =
      (c === 'all' ? '同时写全部' : c === 0 ? '只写写缓存' : `同时写 ${c} 份`) +
      (p.write.cache != null ? `；写缓存 ${name(p.write.cache)} · ${durationText(toDuration(p.write.ttl))}` : '')
  }
  return out
}

/** 按没有转义的逗号分段（`\,` 是逗号本身，`\\` 是反斜杠），和后端的写法一致。 */
function splitConditions(s: string): string[] {
  const out: string[] = []
  let start = 0
  for (let i = 0; i < s.length; i++) {
    if (s[i] === '\\') i++
    else if (s[i] === ',') {
      out.push(s.slice(start, i))
      start = i + 1
    }
  }
  out.push(s.slice(start))
  return out
}

const unescape = (s: string) => s.replace(/\\([\\,])/g, '$1')

/** 条件（逗号分隔的 键=值，全部符合才算）现在匹配到的存储位置；空表示任意存储位置；有一段写得不对就什么都不匹配。 */
function matching(selector: string, locations: LocationInfo[]): string[] {
  if (!selector.trim()) return locations.map((l) => l.name)
  const conditions = splitConditions(selector).map((c) => {
    const at = c.indexOf('=')
    return at > 0 ? [unescape(c.slice(0, at).trim()), unescape(c.slice(at + 1).trim())] : null
  })
  if (conditions.some((c) => c == null || !c[0])) return []
  return locations.filter((l) => conditions.every((c) => l.tags[c![0]] === c![1])).map((l) => l.name)
}

/** 接口里点名的存储位置 → 界面的形状；按标签时不给。 */
const toNamed = (named: ApiNamed[] | null): NamedLocation[] | undefined => named?.map((x) => ({ id: x.id, name: x.name }))

/** 点名时可以勾选的存储位置，不是正常使用着的注明状态。 */
const pickable = (l: LocationInfo): PickableLocation => {
  const note = [l.desired !== 'enabled' && DESIRED_LABEL[l.desired], l.observed !== 'online' && l.desired !== 'offline' && OBSERVED_LABEL[l.observed]].filter(Boolean).join('，')
  return { id: l.id, name: l.name, note: note || undefined }
}

/** 点名的里面还在的存储位置的名字。 */
const present = (named: NamedLocation[], locations: LocationInfo[]) => locations.filter((l) => named.some((x) => x.id === l.id)).map((l) => l.name)

/** 编辑区的初值：没有给出的部分开关关着。 */
function toDraft(p: ApiParts, condition: BindingDraft['condition'], fallback: { selector: string; named?: NamedLocation[] }, name: (id: number) => string): BindingDraft {
  return {
    condition,
    setDurable: p.durableRequirement != null,
    durable: p.durableRequirement != null ? name(p.durableRequirement) : '',
    setMinCopies: p.minCopies != null,
    minCopies: p.minCopies?.copies ?? 1,
    countBy: p.minCopies?.countBy ?? '',
    setRead: p.read != null,
    readCache: p.read?.cache != null ? name(p.read.cache) : '',
    readTtl: toDuration(p.read?.ttl ?? 7 * DAY),
    setWrite: p.write != null,
    concurrentCopies: p.write?.concurrentCopies ?? 'all',
    writeCache: p.write?.cache != null ? name(p.write.cache) : '',
    writeTtl: toDuration(p.write?.ttl ?? 7 * DAY),
    setForm: false,
    objectMax: { value: null, unit: 'MiB' },
    fallback: fallback.selector,
    fallbackNamed: fallback.named,
  }
}

const NO_FALLBACK = { selector: '' }

/** 编辑区填的内容对应的几个部分；填得不完整时给出原因。 */
function fromDraft(d: BindingDraft, id: (name: string) => number | undefined): ApiParts | string {
  const ref = (name: string) => (name ? id(name) ?? null : null)
  if (d.setDurable && ref(d.durable) == null) return '预期位置要选一个副本要求。'
  if (d.setRead && d.readCache && !(toSeconds(d.readTtl) > 0)) return '读缓存的有效期要填一个大于零的数。'
  if (d.setWrite && d.writeCache && !(toSeconds(d.writeTtl) > 0)) return '写缓存的有效期要填一个大于零的数。'
  return {
    durableRequirement: d.setDurable ? ref(d.durable) : null,
    minCopies: d.setMinCopies ? { copies: d.minCopies, countBy: d.countBy.trim() || null } : null,
    read: d.setRead ? { cache: ref(d.readCache), ttl: d.readCache ? toSeconds(d.readTtl) : 7 * DAY } : null,
    write: d.setWrite ? { concurrentCopies: d.concurrentCopies, cache: ref(d.writeCache), ttl: d.writeCache ? toSeconds(d.writeTtl) : 7 * DAY } : null,
  }
}

/** 后端的预览整理成视图的形状。 */
function toPreview(v: ApiPreview): PolicyPreview {
  const short = v.short.map((s) => `${s.location} 要放 ${size(s.need)}，${s.room == null ? '不知道还剩多少' : `只剩 ${size(s.room)}`}`)
  const notes = [...v.conflicts]
  if (v.orphanBlobCount > 0) notes.push(`另有 ${v.orphanBlobCount.toLocaleString()} 份不属于任何文件的数据（例如等着回收的）规划也会变。`)
  return {
    fileCount: v.fileCount,
    copyBytes: v.copyBytes,
    moves: v.routes.map((r) => `${r.from ?? '现在读不到的副本'} → ${r.to}（${size(r.bytes)}）`),
    reclaimBytes: v.reclaimBytes,
    reclaimFrom: v.reclaimFrom.map((r) => r.location),
    fewerCopies: v.fewer ? `这 ${v.fewer.files.toLocaleString()} 个文件的持久副本会从 ${v.fewer.from} 份减到 ${v.fewer.to} 份${v.reclaimBytes > 0 ? '，多出的会被回收' : ''}。` : undefined,
    later: v.later ? laterText(v.later) : undefined,
    space: short.length ? { ok: false, text: `不足 · ${short.join('；')}` } : v.copyBytes ? { ok: true, text: '够' } : null,
    conflict: notes.length ? notes.join(' ') : undefined,
  }
}

/** 一次预览的结果，连同算它时设置的版本号：保存时带上，保存的就是预览过的那一份。 */
interface Previewed {
  key: string
  version: string
  preview?: PolicyPreview
  /** 改的是副本要求时，每个条目凑不凑得满。 */
  canFill?: boolean[]
  error?: string
}

/** 改动稍停一下后让后端预览（不保存）。新的结果回来之前留着上一次的，免得每敲一个字就闪一下。 */
function usePreview(change: PolicyChange | string | undefined, version: string | undefined): Previewed | undefined {
  const key = typeof change === 'object' && version !== undefined ? JSON.stringify([change, version]) : undefined
  const [state, setState] = useState<Previewed>()
  useEffect(() => {
    if (!key) return
    const [c, v] = JSON.parse(key) as [PolicyChange, string]
    let stale = false
    const timer = setTimeout(() => {
      previewChange(c).then(
        (p) => !stale && setState({ key, version: v, preview: toPreview(p), canFill: p.canFill ?? undefined }),
        (e: unknown) => !stale && setState({ key, version: v, error: errorText(e) }),
      )
    }, 300)
    return () => {
      stale = true
      clearTimeout(timer)
    }
  }, [key])
  // 填得不完整：不用问后端。
  if (typeof change === 'string' && version !== undefined) return { key: 'local', version, error: change }
  if (!key) return undefined
  // 还没算完时给出上一次的结果，但标出不是这一份（保存要等这一份）。
  return state && { ...state, key: state.key === key ? key : '' }
}

type Target = { kind: 'fs' } | { kind: 'new' } | { kind: 'binding'; id: number; number: number }

export function PolicyPage() {
  const app = useApp()
  const policy = useLoad(getPolicy, [], 10_000)
  const [draft, setDraft] = useState<{ target: Target; d: BindingDraft }>()
  const [req, setReq] = useState<{ id?: number; d: ReplicaRequirement; fillsIn?: RequirementPart }>()
  const [pending, setPending] = useState<{ title: string; change: PolicyChange; version: string; preview?: PolicyPreview; error?: string }>()
  const [saving, setSaving] = useState(false)
  /** 离开了这一页的，没有保存成要在页面顶部说。 */
  const left = useRef(false)
  useEffect(() => {
    left.current = false
    return () => {
      left.current = true
    }
  }, [])
  /** 上次没有保存成的原因，写在那一处的按钮上面。 */
  const [failed, setFailed] = useState<{ at: 'draft' | 'requirement' | 'pending'; text: string }>()
  const rules = useLoad(listRules, [], 10_000)
  const ruleEditor = useRuleEditor(rules.reload)
  // 正在重新设到别的目录的失效规则，和选目录的状态。
  const [reattach, setReattach] = useState<{ rules: NewFileRules; picker: MovePicker; taken?: boolean }>()
  const attaching = useSubmit(rules.reload)

  const data = policy.data
  const name = (id: number) => data?.requirements.find((r) => r.id === id)?.name ?? `（不存在的副本要求 ${id}）`
  const idOf = (n: string) => data?.requirements.find((r) => r.name === n)?.id

  // 编辑区对应的改动；填得不完整时是原因。
  let change: PolicyChange | string | undefined
  if (draft) {
    const parts = fromDraft(draft.d, idOf)
    const t = draft.target
    const condition = draft.d.condition
    const bindingProblem =
      t.kind === 'fs' ? undefined
      : condition.length === 0 ? '绑定要有至少一个文件标签条件。'
      : condition.some((c) => !c.key.trim()) ? '文件标签条件的键不能为空。'
      : new Set(condition.map((c) => c.key.trim())).size < condition.length ? '文件标签条件里一个键只能写一次。'
      : tagsProblem(condition, 'file') ?? undefined
    change =
      typeof parts === 'string' ? parts
      : bindingProblem ? bindingProblem
      : t.kind === 'fs' && draft.d.fallbackNamed?.length === 0 ? '备用存储位置点名时至少选一个；不用备用存储位置就换成按标签、留空。'
      : t.kind === 'fs' ? { op: 'set_default_policy', parts, fallback: draft.d.fallbackNamed ? '' : draft.d.fallback.trim(), fallbackNamed: draft.d.fallbackNamed?.map((x) => x.id) ?? [] }
      : t.kind === 'new' ? { op: 'add_binding', condition: tagsText(draft.d.condition), parts }
      : { op: 'update_binding', id: t.id, condition: tagsText(draft.d.condition), parts }
  }
  const clauses = req?.d.clauses.map((c) => ({ count: c.n, selector: c.named ? '' : c.selector.trim(), named: c.named?.map((x) => x.id) ?? [], spreadBy: c.spreadBy.trim() }))
  const reqChange: PolicyChange | string | undefined =
    req && clauses && (!req.d.name.trim() ? '副本要求要起一个名字。' : req.d.clauses.some((c) => c.named?.length === 0) ? '点名存储位置的条目至少要选一个存储位置。' : req.id === undefined ? { op: 'create_requirement', name: req.d.name.trim(), clauses } : { op: 'update_requirement', id: req.id, name: req.d.name.trim(), clauses })
  const draftPreview = usePreview(change, data?.version)
  const reqPreview = usePreview(reqChange, data?.version)

  if (!data) {
    return <div className="fs">{policy.error ? <LoadFailed what="放置策略" error={policy.error} onRetry={policy.reload} /> : <Loading what="放置策略" />}</div>
  }
  if (!rules.data) {
    return <div className="fs">{rules.error ? <LoadFailed what="新文件规则" error={rules.error} onRetry={rules.reload} /> : <Loading what="新文件规则" />}</div>
  }
  const ruleList = rules.data

  /** 选目录：列出 path 里的子目录，并看它是否已经有自己的规则。 */
  const openPicker = (r: NewFileRules, path: string[]) => {
    // 换了目录，上次没有设成的原因就不对了。
    attaching.reset()
    const at = '/' + path.join('/')
    listDir(path).then(
      (l) => {
        const picker = { path, dirs: l.entries.filter((e) => e.kind === 'dir').map((e) => e.name) }
        const taken = ruleList.some((x) => x.rules.orphanedAt === undefined && x.rules.dir === at)
        setReattach((cur) => (cur?.rules.id === r.id ? { ...cur, picker, taken } : cur))
      },
      (e: unknown) => app.notify('bad', `读取 ${at} 失败：${errorText(e)}`),
    )
  }
  const closeReattach = () => {
    attaching.reset()
    setReattach(undefined)
  }
  const attach = () => {
    if (!reattach || attaching.sending.current) return
    const at = '/' + reattach.picker.path.join('/')
    const r = reattach.rules
    attaching.submit(attachRules(r.id, at), `没有设到 ${at}`, (_, shown) => {
      if (shown) closeReattach()
      app.notify('ok', `已把原来 ${r.dir} 的新文件规则设到 ${at}。已有的文件不变，要按规则补上，用“对已有文件应用”。`)
      rules.reload()
    })
  }

  const fsParts = summary(data.defaultPolicy, name)
  const defaultPolicy: DefaultPolicy = {
    parts: { ...BUILTIN, ...fsParts },
    fromBuiltin: (['durable', 'minCopies', 'read', 'write'] as const).filter((k) => fsParts[k] === undefined),
    builtin: BUILTIN,
    fileCount: data.defaultPolicyFileCount,
    filesAgo: countedAgo(data.filesCountedAt, app.now),
    fallback: { selector: data.fallback ?? '', named: toNamed(data.fallbackNamed), matched: data.fallbackMatched },
    onFallback: data.fallbackObjectCount > 0 ? { objectCount: data.fallbackObjectCount, bytes: data.fallbackBytes, ago: countedAgo(data.fallbackCountedAt, app.now) } : null,
  }
  const bindings: BindingRow[] = data.bindings.map((b) => ({ id: String(b.id), condition: b.condition, parts: summary(b.parts, name), fileCount: b.fileCount }))
  const requirements: ReplicaRequirement[] = data.requirements.map((r) => ({
    name: r.name,
    usedBy: r.usedBy,
    clauses: r.clauses.map((c) => ({ n: c.count, selector: c.selector ?? '', named: toNamed(c.named), spreadBy: c.spreadBy ?? '', matched: c.matched, canFill: c.canFill })),
  }))

  /** 保存一次改动；version 是预览时的版本号。成功后重新读出设置。 */
  const commit = (at: 'draft' | 'requirement' | 'pending', c: PolicyChange, version: string, done: string, after?: (p: { newId: number | null; policy: ApiPolicy }) => void) => {
    if (saving) return
    setSaving(true)
    setFailed(undefined)
    saveChange(c, version)
      .then(
        (r) => {
          after?.(r)
          app.notify('ok', `${done}。已有的文件会尽快按新的设置调和。`)
          policy.reload()
          app.reload()
        },
        (e: unknown) => {
          const text = failText('没有保存', e)
          if (left.current) app.notify('bad', text)
          else setFailed({ at, text })
          if (e instanceof NoAnswer || (e instanceof ApiError && e.status === 409)) policy.reload()
        },
      )
      .finally(() => setSaving(false))
  }

  /** 点了就要做的改动：先预览，确认后保存。 */
  const ask = (title: string, c: PolicyChange) => {
    const version = data.version
    setFailed(undefined)
    setPending({ title, change: c, version })
    previewChange(c).then(
      (p) => setPending((x) => (x?.change === c ? { ...x, preview: toPreview(p) } : x)),
      (e: unknown) => setPending((x) => (x?.change === c ? { ...x, error: errorText(e) } : x)),
    )
  }

  const draftReady = draftPreview && draftPreview.key !== '' && draftPreview.preview
  const save = () => {
    if (!draft || !change || typeof change === 'string') return
    if (!draftReady) return
    const what = draft.target.kind === 'fs' ? '文件系统级设置已保存' : draft.target.kind === 'new' ? '绑定已添加' : `第 ${draft.target.number} 条绑定已保存`
    commit('draft', change, draftPreview.version, what, () => setDraft(undefined))
  }

  const saveRequirement = () => {
    if (!req || !reqChange || typeof reqChange === 'string') return
    // 新建的不影响任何文件，用现在的版本号；改已有的要等预览算完。
    const ready = reqPreview && reqPreview.key !== '' && reqPreview.preview
    if (req.id !== undefined && !ready) return
    const n = req.d.name.trim()
    commit('requirement', reqChange, ready ? reqPreview.version : data.version, `副本要求“${n}”已保存`, () => {
      if (req.fillsIn && draft) setDraft({ ...draft, d: { ...draft.d, [req.fillsIn]: n } })
      setReq(undefined)
    })
  }

  const blankRequirement = (): ReplicaRequirement => ({ name: '', clauses: [{ n: 1, selector: '', spreadBy: '', matched: [] }], usedBy: [] })
  // 凑不凑得满等后端按改成的样子算完再说；这之前是上一份的，不能用。
  const canFill = reqPreview?.key ? reqPreview.canFill : undefined
  const shownReq = req && { ...req.d, clauses: req.d.clauses.map((c, i) => ({ ...c, canFill: canFill?.[i], matched: c.named ? present(c.named, app.locations) : matching(c.selector, app.locations) })) }
  const draftNotes: DraftNote[] | undefined = draftPreview?.error ? [{ kind: 'bad', text: draftPreview.error }] : draft ? [] : undefined
  const reqNotes: DraftNote[] | undefined = reqPreview?.error ? [{ kind: 'bad', text: reqPreview.error }] : undefined
  const editing = draft?.target
  const pendingView: PendingChange | undefined = pending && { title: pending.title, preview: pending.preview, error: pending.error }

  return (
    <>
    <PolicyView
      bindings={bindings}
      defaultPolicy={defaultPolicy}
      notes={draft ? undefined : data.warnings.map((w) => ({ kind: 'warn', text: w.text }))}
      replicaRequirements={requirements}
      draft={draft?.d}
      draftTarget={editing?.kind === 'fs' ? 'fs' : 'binding'}
      draftLabel={editing?.kind === 'binding' ? `第 ${editing.number} 条` : undefined}
      draftId={editing?.kind === 'fs' ? 'fs' : editing?.kind === 'binding' ? String(editing.id) : undefined}
      draftNotes={draftNotes}
      preview={draftPreview?.preview}
      previewLoading={!!draft && !draftPreview?.error && !draftReady}
      locations={app.locations.map(pickable)}
      notEncrypted={app.locations.some((l) => l.encrypted) ? app.locations.filter((l) => l.encrypted === false).map((l) => l.name) : undefined}
      fallbackMatched={draft ? (draft.d.fallback.trim() ? matching(draft.d.fallback, app.locations) : []) : undefined}
      pending={pendingView}
      failed={failed}
      saving={saving}
      onConfirmPending={() => pending && commit('pending', pending.change, pending.version, `${pending.title}：已保存`, () => setPending(undefined))}
      onCancelPending={() => {
        setFailed(undefined)
        setPending(undefined)
      }}
      onDraft={(d) => {
        setFailed(undefined)
        if (draft) setDraft({ ...draft, d })
      }}
      onNewBinding={() => {
        setFailed(undefined)
        setPending(undefined)
        setDraft({ target: { kind: 'new' }, d: toDraft({ durableRequirement: null, minCopies: null, read: null, write: null }, [], NO_FALLBACK, name) })
      }}
      onEdit={(id) => {
        setFailed(undefined)
        setPending(undefined)
        if (id === 'fs') return setDraft({ target: { kind: 'fs' }, d: toDraft(data.defaultPolicy, [], { selector: data.fallback ?? '', named: toNamed(data.fallbackNamed) }, name) })
        const i = data.bindings.findIndex((b) => String(b.id) === id)
        const b = data.bindings[i]
        if (b) setDraft({ target: { kind: 'binding', id: b.id, number: i + 1 }, d: toDraft(b.parts, b.condition, NO_FALLBACK, name) })
      }}
      onMove={(id, by) => {
        const order = data.bindings.map((b) => b.id)
        const i = order.findIndex((x) => String(x) === id)
        if (i < 0 || i + by < 0 || i + by >= order.length) return
        ;[order[i], order[i + by]] = [order[i + by], order[i]]
        setDraft(undefined)
        ask(`第 ${i + 1} 条${by < 0 ? '上移' : '下移'}`, { op: 'reorder_bindings', order })
      }}
      onSave={save}
      onCancel={() => {
        setFailed(undefined)
        setDraft(undefined)
      }}
      onDelete={
        editing?.kind === 'binding'
          ? () => {
              setDraft(undefined)
              ask(`删除第 ${editing.number} 条绑定`, { op: 'delete_binding', id: editing.id })
            }
          : undefined
      }
      onNewReplicaRequirement={() => setReq({ d: blankRequirement() })}
      onNewReplicaRequirementFor={(part) => setReq({ d: blankRequirement(), fillsIn: part })}
      replicaRequirementFor={req?.fillsIn}
      onEditReplicaRequirement={(n) => {
        const r = data.requirements.find((x) => x.name === n)
        const shown = requirements.find((x) => x.name === n)
        if (r && shown) setReq({ id: r.id, d: shown })
      }}
      replicaRequirementDraft={shownReq}
      replicaRequirementNotes={reqNotes}
      // 新建的副本要求还没有被引用，不影响任何文件，不给预览。
      replicaRequirementPreview={req?.id !== undefined && reqPreview?.key ? reqPreview.preview : undefined}
      replicaRequirementPreviewLoading={req?.id !== undefined && !reqPreview?.error && !(reqPreview?.key && reqPreview.preview)}
      onReplicaRequirementDraft={(d) => {
        setFailed(undefined)
        if (req) setReq({ ...req, d })
      }}
      onSaveReplicaRequirement={saveRequirement}
      onCancelReplicaRequirement={() => {
        setFailed(undefined)
        setReq(undefined)
      }}
      onDeleteReplicaRequirement={
        req?.id !== undefined
          ? () => {
              // 还被引用的不能删（按钮不可点）；没被引用的删了不影响任何文件，直接删。
              const id = req.id!
              commit('requirement', { op: 'delete_requirement', id }, data.version, `副本要求“${req.d.name}”已删除`, () => setReq(undefined))
            }
          : undefined
      }
      newFileRules={ruleList.map((r) => r.rules)}
      onEditRules={(r) => ruleEditor.edit(r.dir, ruleList.find((x) => x.rules.id === r.id))}
      onApplyRules={(r) => openApply(r.dir)}
      onDeleteRules={(r) => {
        if (saving) return
        setSaving(true)
        deleteRules(r.id)
          .then(
            (n) => {
              app.notify('ok', `已删除原来 ${r.dir} 的新文件规则。` + (n > 0 ? `${n.toLocaleString()} 个文件带着它打的标签，标签保留，来源显示为“规则已删除”。` : ''))
              rules.reload()
            },
            (e: unknown) => app.notify('bad', failText('删除规则失败', e)),
          )
          .finally(() => setSaving(false))
      }}
      onReattachRules={(r) => {
        setReattach({ rules: r, picker: { path: [], dirs: [] } })
        openPicker(r, [])
      }}
    />
    {ruleEditor.dialogs}
    {reattach && (
      <Overlay onClose={closeReattach}>
        <ReattachRulesDialog
          rules={reattach.rules}
          picker={reattach.picker}
          taken={reattach.taken}
          busy={attaching.busy}
          error={attaching.error}
          onOpen={(d) => openPicker(reattach.rules, [...reattach.picker.path, d])}
          onUp={() => openPicker(reattach.rules, reattach.picker.path.slice(0, -1))}
          onCancel={closeReattach}
          onAttach={attach}
        />
      </Overlay>
    )}
    </>
  )
}
