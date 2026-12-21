import { useEffect, useState } from 'react'
import { errorText } from '../api'
import { checkPolicy, getPolicy, savePolicy, type FsPolicy, type FsPolicyChange } from '../api/policy'
import { useApp } from '../app'
import { notImplemented } from '../components/notImplemented'
import { useLoad } from '../hooks'
import type { LocationInfo } from '../model/location'
import type { BindingDraft, DraftNote, FsLevelParts, FsLevelSettings, PolicyParts } from '../model/policy'
import { durationText, type Duration } from '../model/units'
import { LoadFailed, Loading } from '../views/parts'
import { PolicyView } from '../views/PolicyView'

/** 没有设置过时的值，和后端的默认一致。 */
const DEFAULTS: FsPolicyChange = { copies: 1, spread: '', minCopies: 1, countBy: '', concurrentCopies: 'all', readCache: '', writeCache: '', cacheTtl: 7 * 24 * 3600, fallback: '' }

const toChange = (p: FsPolicy): FsPolicyChange => ({
  copies: p.copies,
  spread: p.spread ?? '',
  minCopies: p.minCopies,
  countBy: p.countBy ?? '',
  concurrentCopies: p.concurrentCopies,
  readCache: p.readCache ?? '',
  writeCache: p.writeCache ?? '',
  cacheTtl: p.cacheTtl,
  fallback: p.fallback ?? '',
})

/** 秒数写成表单里的“数 + 单位”：能整除就用大的单位。 */
function toDuration(seconds: number): Duration {
  if (seconds % 86400 === 0) return { value: seconds / 86400, unit: 'day' }
  if (seconds % 3600 === 0) return { value: seconds / 3600, unit: 'hour' }
  return { value: Math.max(1, Math.round(seconds / 60)), unit: 'minute' }
}
const toSeconds = (d: Duration) => (d.value ?? 0) * { minute: 60, hour: 3600, day: 86400 }[d.unit]

/** 各部分在表格里的短摘要。 */
function parts(c: FsPolicyChange): FsLevelParts {
  const ttl = durationText(toDuration(c.cacheTtl))
  return {
    placement: `${c.copies} 份，任意存储位置${c.spread ? `，按 ${c.spread} 分散` : ''}`,
    minCopies: `${c.minCopies} 份${c.countBy ? `，按 ${c.countBy} 计` : ''}`,
    read: c.readCache ? `读缓存 ${c.readCache} · ${ttl}` : '不建缓存',
    write:
      (c.concurrentCopies === 'all' ? '同时写全部' : c.concurrentCopies === 0 ? '只写写缓存' : `同时写 ${c.concurrentCopies} 份`) +
      (c.writeCache ? `；写缓存 ${c.writeCache} · ${ttl}` : ''),
  }
}

/** 哪些部分的值和默认一样：后端不记“没有设置过”，值一样就当作用的是内置默认。 */
function fromBuiltin(c: FsPolicyChange): (keyof PolicyParts)[] {
  const out: (keyof PolicyParts)[] = []
  if (c.copies === DEFAULTS.copies && !c.spread) out.push('placement')
  if (c.minCopies === DEFAULTS.minCopies && !c.countBy) out.push('minCopies')
  if (!c.readCache) out.push('read')
  if (c.concurrentCopies === 'all' && !c.writeCache) out.push('write')
  return out
}

/** 条件（逗号分隔的 键=值，全部符合才算）现在匹配到的存储位置；有一段写得不对就什么都不匹配。 */
function matching(selector: string, locations: LocationInfo[]): string[] {
  const conditions = selector.split(',').map((c) => {
    const at = c.indexOf('=')
    return at > 0 ? [c.slice(0, at).trim(), c.slice(at + 1).trim()] : null
  })
  if (!conditions.length || conditions.some((c) => c == null || !c[0])) return []
  return locations.filter((l) => conditions.every((c) => l.tags[c![0]] === c![1])).map((l) => l.name)
}

/** 编辑区的初值：和默认一样的部分开关关着。 */
function toDraft(c: FsPolicyChange): BindingDraft {
  const builtin = fromBuiltin(c)
  return {
    condition: [],
    setPlacement: !builtin.includes('placement'),
    placement: '',
    setMinCopies: !builtin.includes('minCopies'),
    minCopies: c.minCopies,
    countBy: c.countBy,
    setRead: !builtin.includes('read'),
    readCache: '',
    readTtl: toDuration(c.cacheTtl),
    setWrite: !builtin.includes('write'),
    concurrentCopies: c.concurrentCopies,
    writeCache: '',
    writeTtl: toDuration(c.cacheTtl),
    setForm: false,
    objectMax: { value: null, unit: 'MiB' },
    compress: false,
    encrypt: false,
    fallback: c.fallback,
    inline: { copies: c.copies, spreadBy: c.spread, readCache: c.readCache, writeCache: c.writeCache, readCacheMatched: [], writeCacheMatched: [] },
  }
}

/** 编辑区填的内容对应要保存的各项：开关关着的部分用默认值。 */
function fromDraft(d: BindingDraft, saved: FsPolicyChange): FsPolicyChange {
  const i = d.inline!
  const readCache = d.setRead ? i.readCache.trim() : ''
  const writeCache = d.setWrite ? i.writeCache.trim() : ''
  return {
    copies: d.setPlacement ? i.copies : DEFAULTS.copies,
    spread: d.setPlacement ? i.spreadBy.trim() : '',
    minCopies: d.setMinCopies ? d.minCopies : DEFAULTS.minCopies,
    countBy: d.setMinCopies ? d.countBy.trim() : '',
    concurrentCopies: d.setWrite ? d.concurrentCopies : 'all',
    readCache,
    writeCache,
    // 两个缓存都不用时有效期不起作用，留着原来的。
    cacheTtl: readCache || writeCache ? toSeconds(d.readTtl) : saved.cacheTtl,
    fallback: d.fallback.trim(),
  }
}

/**
 * 编辑区按当前存储位置算出的提示：每次改动后稍等一下，让后端核对一遍（不保存）。
 * 新的结果回来之前留着上一次的，免得每敲一个字提示就闪一下；保存时后端还会再核对。
 */
function useDraftNotes(change: FsPolicyChange | undefined): DraftNote[] | undefined {
  const key = change && JSON.stringify(change)
  const [state, setState] = useState<{ key: string; notes: DraftNote[] }>()
  useEffect(() => {
    if (!key) return
    let stale = false
    const c = JSON.parse(key) as FsPolicyChange
    const timer = setTimeout(() => {
      const done = (notes: DraftNote[]) => !stale && setState({ key, notes })
      if (!(c.cacheTtl > 0)) return done([{ kind: 'bad', text: '缓存有效期要填一个大于零的数。' }])
      checkPolicy(c).then(
        (p) => done(p.warnings.map((w) => ({ kind: 'warn', text: w.text }))),
        (e: unknown) => done([{ kind: 'bad', text: errorText(e) }]),
      )
    }, 300)
    return () => {
      stale = true
      clearTimeout(timer)
    }
  }, [key])
  return key ? state?.notes : undefined
}

export function PolicyPage() {
  const app = useApp()
  const policy = useLoad(getPolicy, [], 10_000)
  const [draft, setDraft] = useState<BindingDraft>()
  const [saving, setSaving] = useState(false)

  const saved = policy.data && toChange(policy.data)
  const change = draft && saved ? fromDraft(draft, saved) : undefined
  const draftNotes = useDraftNotes(change)

  if (!policy.data || !saved) {
    return <div className="fs">{policy.error ? <LoadFailed what="放置策略" error={policy.error} onRetry={policy.reload} /> : <Loading what="放置策略" />}</div>
  }

  // 后端只有文件系统级设置和备用存储位置：绑定、起了名字的副本要求、新文件规则、存储形态、文件数都不给，视图标“未实现”。
  const data = policy.data
  const fsLevel: FsLevelSettings = {
    parts: parts(saved),
    fromBuiltin: fromBuiltin(saved),
    builtin: parts(DEFAULTS),
    fallback: { selector: data.fallback ?? '', matched: data.fallbackMatched },
    onFallback: data.fallbackObjectCount > 0 ? { objectCount: data.fallbackObjectCount, bytes: data.fallbackBytes } : null,
  }
  const shown = draft?.inline && {
    ...draft,
    inline: { ...draft.inline, readCacheMatched: matching(draft.inline.readCache, app.locations), writeCacheMatched: matching(draft.inline.writeCache, app.locations) },
  }

  const save = () => {
    if (!change || saving) return
    setSaving(true)
    savePolicy(change)
      .then(
        (p) => {
          setDraft(undefined)
          app.notify('ok', p.warnings.length ? `文件系统级设置已保存。注意：${p.warnings.map((w) => w.text).join(' ')}` : '文件系统级设置已保存。')
          policy.reload()
          app.reload()
        },
        (e: unknown) => app.notify('bad', `保存失败：${errorText(e)}`),
      )
      .finally(() => setSaving(false))
  }

  const noRequirements = () => notImplemented('起了名字的副本要求', { reason: '后端还没有。', alternative: '预期位置、读缓存、写缓存现在直接在文件系统级设置里填。' })
  const noRules = () => notImplemented('新文件规则', { reason: '文件标签还没有实现。' })

  return (
    <PolicyView
      fsLevel={fsLevel}
      notes={draft ? undefined : policy.data.warnings.map((w) => ({ kind: 'warn', text: w.text }))}
      draft={shown || undefined}
      draftTarget="fs"
      draftId="fs"
      draftNotes={draftNotes}
      fallbackMatched={draft ? matching(draft.fallback, app.locations) : undefined}
      onDraft={setDraft}
      onEdit={() => setDraft(toDraft(saved))}
      onSave={save}
      onCancel={() => setDraft(undefined)}
      onNewBinding={() => notImplemented('按文件标签绑定策略', { reason: '文件标签还没有实现。', alternative: '现在所有文件都用文件系统级设置，点它那一行的“编辑”修改。' })}
      onMove={() => notImplemented('按文件标签绑定策略')}
      onNewReplicaRequirement={noRequirements}
      onNewReplicaRequirementFor={noRequirements}
      onEditReplicaRequirement={noRequirements}
      onReplicaRequirementDraft={noRequirements}
      onSaveReplicaRequirement={noRequirements}
      onCancelReplicaRequirement={noRequirements}
      onEditRules={noRules}
      onApplyRules={noRules}
      onDeleteRules={noRules}
      onReattachRules={noRules}
    />
  )
}
