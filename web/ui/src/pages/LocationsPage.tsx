import { useEffect, useMemo, useRef, useState } from 'react'
import { ApiError, errorText, failText } from '../api'
import { bringOnline, cancelDrain, drainLocation, forceRemoveLocation, getFsReserve, mergeLocation, removeLocation, renameLocation, setAutoOnline, setDesired, setLocationCheckEvery, setLocationReserve, setLocationTags, startBenchmark, tagsProblem, tagsQuery, toReserve, onlineRejected, type OnlineRejected, type Removed } from '../api/locations'
import { cancelTask, getPeriodic, getTasks } from '../api/tasks'
import { countedAgo } from '../format'
import { getPolicy } from '../api/policy'
import { getEncryption } from '../api/encryption'
import { getWaiting } from '../api/waiting'
import { takeIntent, useApp } from '../app'
import { AddLocationFlow } from '../components/AddLocationFlow'
import { DeleteNow } from '../components/DeleteNow'
import { DeleteWaiting } from '../components/DeleteWaiting'
import { EnableLocation } from '../components/EnableLocation'
import { notImplemented } from '../components/notImplemented'
import { Overlay } from '../components/Overlay'
import { SwitchEncryption } from '../components/SwitchEncryption'
import { useFreshUsage } from '../components/useFreshUsage'
import { useLocationPreview } from '../components/useLocationPreview'
import { useLoad } from '../hooks'
import { checkEveryText, drainOfflineText, type CheckEvery, type LocationAction, type LocationInfo } from '../model/location'
import type { Tag } from '../model/tag'
import { reserveText, type Reserve } from '../model/units'
import type { WaitingAt } from '../model/waiting'
import { navigate } from '../route'
import { CheckEveryDialog, DrainDialog, EditLocationTagsDialog, ForceRemoveDialog, OnlineRejectedDialog, RemoveDialog, RenameLocationDialog, ReserveDialog, TakeOfflineDialog, type RefusedRemoval } from '../views/LocationDialogs'
import { namedText } from '../views/clause'
import { LocationsView } from '../views/LocationsView'
import { BenchmarkDialog } from '../views/Benchmark'

/** 要先确认的操作。 */
type ConfirmKind = 'take-offline' | 'drain' | 'remove' | 'force-remove'
/** 要填东西的操作：保存失败时对话框不关，原因写在里面。 */
type EditKind = 'rename' | 'edit-tags' | 'set-reserve' | 'set-check-every'

type Open = { kind: 'add' } | { kind: 'toggle-encryption'; id: string } | { kind: ConfirmKind | EditKind | 'enable' | 'benchmark'; id: string } | { kind: 'online-rejected'; id: string; rejected: OnlineRejected }

/** 排空前的确认：先预览。设置了备用存储位置时，对话框问这次排空可不可以用它，所以还要读放置策略。 */
function DrainConfirm({ l, busy, error, onCancel, onConfirm }: { l: LocationInfo; busy: boolean; error?: string; onCancel: () => void; onConfirm: (allowFallback: boolean) => void }) {
  const policy = useLoad(getPolicy, [])
  const [allowFallback, setAllowFallback] = useState(true)
  const { state, again, stop } = useLocationPreview({ name: l.name, change: 'drain', noFallback: !allowFallback })
  if (state == null) return null
  // 读不到放置策略时照样问，对话框里说明读不到。
  return (
    <DrainDialog
      l={l}
      preview={state}
      onAgain={again}
      onStop={stop}
      fallback={policy.data ? (policy.data.fallbackNamed ? namedText(policy.data.fallbackNamed) : policy.data.fallback) : null}
      fallbackMatched={policy.data?.fallbackMatched}
      policyLoading={policy.data == null && policy.error == null}
      policyError={policy.error ?? null}
      allowFallback={allowFallback}
      onFallback={setAllowFallback}
      busy={busy}
      error={error}
      onOpenPolicy={() => navigate('policy')}
      onCancel={onCancel}
      onConfirm={() => onConfirm(allowFallback)}
    />
  )
}

/** 一组标签，和填的先后无关。 */
const sortedTags = (tags: Tag[]) => tagsQuery(tags).split(',').sort().join(',')

/** 编辑标签：停下打字之后，按现在填的标签预览。 */
function TagsEdit({ l, busy, error, onCancel, onSave }: { l: LocationInfo; busy: boolean; error?: string; onCancel: () => void; onSave: (tags: Tag[]) => void }) {
  // 打开时的标签：对话框开着时别处改了也不动正在填的。
  const [before] = useState(() => sortedTags(Object.entries(l.tags).map(([key, value]) => ({ key, value }))))
  const [tags, setTags] = useState<Tag[]>()
  const problem = tags && tagsProblem(tags)
  const unchanged = !problem && (tags == null || sortedTags(tags) === before)
  const { state, again, stop } = useLocationPreview(tags == null || unchanged || problem ? null : { name: l.name, change: 'tags', tags: sortedTags(tags) }, 600)
  return <EditLocationTagsDialog l={l} preview={state} unchanged={unchanged} busy={busy} error={error} onTags={setTags} onAgain={again} onStop={stop} onCancel={onCancel} onSave={onSave} />
}

/** 设置保留空间：对话框里要说明“和整个文件系统一样”时用的是什么，所以先读整个文件系统的设置和内置默认。读不到时照样能设，不说具体的值。 */
function ReserveEdit({ l, busy, error, onCancel, onSave }: { l: LocationInfo; busy: boolean; error?: string; onCancel: () => void; onSave: (setting: Reserve | null) => void }) {
  const fs = useLoad(getFsReserve, [])
  if (fs.data == null && fs.error == null) return null
  const global = fs.data?.setting ? toReserve(fs.data.setting) : null
  return <ReserveDialog l={l} global={global} globalError={fs.error} builtin={fs.data && toReserve(fs.data.builtin)} busy={busy} error={error} onCancel={onCancel} onSave={onSave} />
}

/** 设置定期检查：对话框里要说明“和整个文件系统一样”时用的是什么，所以先读整个文件系统的设置和内置默认。读不到时照样能设，不说具体的值。 */
function CheckEveryEdit({ l, busy, error, onCancel, onSave }: { l: LocationInfo; busy: boolean; error?: string; onCancel: () => void; onSave: (setting: CheckEvery | null) => void }) {
  const fs = useLoad(getPeriodic, [])
  if (fs.data == null && fs.error == null) return null
  return <CheckEveryDialog l={l} global={fs.data?.setting ?? null} globalError={fs.error} builtin={fs.data?.builtin} busy={busy} error={error} onCancel={onCancel} onSave={onSave} />
}

/** 强制移除：说明看过的是哪次预览去移除；被拒绝时留在对话框里，重新算。onRemoved 的 at 是还有好副本、但现在读不到的存储位置。 */
function ForceRemoveConfirm({ l, onCancel, onRemoved }: { l: LocationInfo; onCancel: () => void; onRemoved: (r: Removed, at: string[]) => void }) {
  const { state, again, stop } = useLocationPreview({ name: l.name, change: 'remove' })
  const [busy, setBusy] = useState(false)
  const [refused, setRefused] = useState<RefusedRemoval>()
  if (state == null) return null
  const remove = async () => {
    if (state.at !== 'ready') return
    const { lost, unreadable, quarantinedOnly, confirm } = state.preview
    setBusy(true)
    setRefused(undefined)
    try {
      onRemoved(await forceRemoveLocation(l.name, confirm), unreadable.at)
    } catch (e) {
      setBusy(false)
      setRefused({ error: errorText(e), lost: lost.count, unreadable: unreadable.count, quarantinedOnly: quarantinedOnly.count })
      if (e instanceof ApiError && e.status === 409) again()
    }
  }
  return <ForceRemoveDialog l={l} preview={state} onAgain={again} onStop={stop} refused={refused} busy={busy} onCancel={onCancel} onConfirm={() => void remove()} />
}

/** 下线、移除前的确认：用现数的份数和大小，没有数完时对话框里说明。下线时后端给不出涉及哪些文件，对话框在那里标“未实现”。 */
function CountedConfirm({ kind, l, busy, error, onCancel, onConfirm }: { kind: 'take-offline' | 'remove'; l: LocationInfo; busy: boolean; error?: string; onCancel: () => void; onConfirm: () => void }) {
  const { now } = useApp()
  const { usage, uncounted, again } = useFreshUsage(l.name)
  if (!usage && !uncounted) return null
  const counted: LocationInfo = usage ? { ...l, objectCount: usage.replicaCount, onlyCopyBytes: usage.onlyCopyBytes, quarantinedCount: usage.quarantinedCount } : l
  const common = { l: counted, uncounted, onRecount: again, busy, error, onCancel, onConfirm }
  return kind === 'take-offline' ? <TakeOfflineDialog {...common} countedAgo={countedAgo(usage?.countedAt, now)} /> : <RemoveDialog {...common} pendingDeleteCount={usage?.pendingDeleteCount} />
}

/** 下线、排空、移除、强制移除前的确认。排空和强制移除先预览（预览自己数）。排空时 onConfirm 收到这次排空可不可以用备用存储位置。 */
function ConfirmDialog({ kind, l, busy, error, onCancel, onConfirm, onRemoved }: { kind: ConfirmKind; l: LocationInfo; busy: boolean; error?: string; onCancel: () => void; onConfirm: (allowFallback?: boolean) => void; onRemoved: (r: Removed, at: string[]) => void }) {
  switch (kind) {
    case 'take-offline':
    case 'remove':
      return <CountedConfirm kind={kind} l={l} busy={busy} error={error} onCancel={onCancel} onConfirm={() => onConfirm()} />
    case 'drain':
      return <DrainConfirm l={l} busy={busy} error={error} onCancel={onCancel} onConfirm={onConfirm} />
    case 'force-remove':
      return <ForceRemoveConfirm l={l} onCancel={onCancel} onRemoved={onRemoved} />
  }
}

/** 上线成功之后说明它现在的期望状态：上线要花时间，这期间用户再点的“下线”可能不算数，看得到结果才好再点一次。 */
const BACK = {
  enabled: '现在是启用，系统会读写它。',
  'read-only': '现在是只读，系统只读它、不写新数据。',
  drained: '现在是排空，系统会把上面的数据搬走。',
  offline: '现在是下线，系统不再读写它。',
} as const

/** 从这个页面开始的测速：编号 → 存储位置的名字。记在页面之外，切到别的页面再回来仍然会报告结果。 */
const benchmarks = new Map<number, string>()

/** 正在测速、合并时勤一点重读，看得到进度；这里开始的做完了，在页面顶部报告。 */
function useBenchmarks() {
  const { locations, notify, reload } = useApp()
  const running = locations.some((l) => l.benchmark?.running != null || l.merge?.case === 'running' || l.merge?.case === 'gave_way')
  const [started, setStarted] = useState(benchmarks.size)
  const waiting = running || started > 0
  useEffect(() => {
    if (!waiting) return
    let reading = false
    const t = setInterval(() => {
      reload()
      if (reading || benchmarks.size === 0) return
      reading = true
      getTasks()
        .then((list) => {
          for (const f of list.finished) {
            const name = benchmarks.get(f.id)
            if (name == null) continue
            benchmarks.delete(f.id)
            if (f.interrupted || !f.ok) notify('bad', `“${name}”的测速：${f.message}`)
            else notify('ok', f.cancelled ? `“${name}”的测速已取消，临时数据已经清理。` : `“${name}”测完了，结果在它的详情里。`)
          }
          // 记录已经不在了的不再等。
          const alive = new Set([...list.running, ...list.queued].map((x) => x.id))
          for (const id of [...benchmarks.keys()]) if (!alive.has(id)) benchmarks.delete(id)
          setStarted(benchmarks.size)
        }, () => {})
        .finally(() => {
          reading = false
        })
    }, 1000)
    return () => clearInterval(t)
  }, [waiting, notify, reload])
  return async (l: LocationInfo, acceptTraffic: boolean) => {
    try {
      const { id } = await startBenchmark(l.name, acceptTraffic)
      benchmarks.set(id, l.name)
      setStarted(benchmarks.size)
    } catch (e) {
      notify('bad', errorText(e))
    } finally {
      reload()
    }
  }
}

/** 存储位置页：列表和选中那个的详情，各个操作接到接口上；后端还没有的操作弹“未实现”的说明。 */
export function LocationsPage({ selectedId }: { selectedId?: string }) {
  const { status, locations, now, notify, reload } = useApp()
  // 从别的页面点“添加存储位置”过来的：一进来就打开添加。
  const [open, setOpen] = useState<Open | null>(() => (takeIntent('add-location') ? { kind: 'add' } : null))
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string>()
  const waiting = useLoad(getWaiting, [], 10_000)
  // 换加密的方式时还剩多少：列表里没有，另外读；读到之前不说。
  const encryption = useLoad(getEncryption, [], 5000).data
  const shown = useMemo(() => locations.map((l) => ({ ...l, encryptionLeft: encryption?.locations.find((e) => e.id === l.id)?.leftCount })), [locations, encryption])
  const [dropping, setDropping] = useState<WaitingAt>()
  const [deletingNow, setDeletingNow] = useState<LocationInfo>()
  const benchmark = useBenchmarks()

  // 每次打开或关掉对话框加一：晚到的结果只管自己那个对话框。
  const turn = useRef(0)
  const show = (o: Open | null) => {
    turn.current++
    setBusy(false)
    setError(undefined)
    setOpen(o)
  }

  /** 做一件不用再填东西的事，在页面顶部报告结果。 */
  const run = async (what: string, fn: () => Promise<unknown>, done: string) => {
    try {
      await fn()
      notify('ok', done)
    } catch (e) {
      notify('bad', failText(`${what}失败`, e))
    } finally {
      reload()
    }
  }

  /** 改了一个离线的存储位置的期望状态：报告里接着说明它还是离线，不能让人以为已经能用了。 */
  const stillOffline = (l: LocationInfo) => (l.observed !== 'offline' ? '' : l.autoBack ? '它现在离线，恢复之后才能使用。' : '它现在离线，点“上线”之后才能使用。')

  /** 移除之后报告结果，并离开它的详情。 */
  const removed = (l: LocationInfo, r: Removed, at: string[] = []) => {
    const lost = r.lost > 0 ? `有 ${r.lost.toLocaleString()} 个 object 别处没有好的副本，这些数据从此读不到。` : ''
    const unreadable = r.unreadable > 0 ? `有 ${r.unreadable.toLocaleString()} 个 object 的好副本都在现在读不到的${at.length > 0 ? ` ${at.join('、')} ` : '存储位置'}上，等它们上线才读得到。` : ''
    const q = r.quarantined > 0 ? `${r.quarantined.toLocaleString()} 份被隔离的副本的记录一并丢掉了。` : ''
    const named = r.namedBy.length > 0 ? `还点名它的设置：${r.namedBy.join('、')}，到放置策略页去掉或换掉它。` : ''
    notify(lost || unreadable ? 'bad' : 'ok', `已移除“${l.name}”。${lost}${unreadable}${q}${named}存储位置里的文件没有删除。`)
    if (selectedId === l.id) navigate('locations')
    reload()
  }

  /** 取消排空：回到排空之前的期望状态（启用或只读）。 */
  const cancel = async (l: LocationInfo) => {
    try {
      const { desired } = await cancelDrain(l.name)
      notify('ok', `已取消排空“${l.name}”，它${desired === 'read-only' ? '回到排空之前的只读' : '恢复启用'}；已经搬走的数据不会搬回。${stillOffline(l)}`)
    } catch (e) {
      notify('bad', failText(`取消排空“${l.name}”失败`, e))
    } finally {
      reload()
    }
  }

  /** 上线：后端重新接入并核对身份标记。身份标记不符时打开说明的对话框，别的原因在页面顶部报告。 */
  const online = async (l: LocationInfo) => {
    try {
      const { already, desired } = await bringOnline(l.name)
      if (already) notify('ok', `“${l.name}”本来就在线。`)
      else notify('ok', `“${l.name}”已上线：身份标记核对一致，${BACK[desired ?? 'enabled']}要停用它，请点“下线”。`)
      show(null)
    } catch (e) {
      const rejected = onlineRejected(e)
      if (rejected) show({ kind: 'online-rejected', id: l.id, rejected })
      else {
        show(null)
        notify('bad', failText(`上线“${l.name}”失败`, e))
      }
    } finally {
      reload()
    }
  }

  const confirmed = (kind: Exclude<ConfirmKind, 'force-remove'>, l: LocationInfo, allowFallback = true) => {
    switch (kind) {
      case 'take-offline':
        return void save(() => setDesired(l.name, 'offline'), `“${l.name}”已下线：系统不再读写它，进行中的读写结束后放开它（包括它目录里的锁文件）。记录和数据都保留，随时可以上线。拔出前请先在操作系统中卸载。`)
      case 'drain':
        return void save(
          () => drainLocation(l.name, allowFallback),
          `“${l.name}”开始排空：不再往里放新数据，已有的数据陆续搬到别的存储位置，进度在它的详情里。${drainOfflineText(l) ?? ''}${allowFallback ? '' : '保底份数需要、别处放不下的副本不放到备用存储位置，会留在这里，排空不会完成。'}`,
        )
      case 'remove':
        return void save(() => removeLocation(l.name), (r) => removed(l, r))
    }
  }

  const onAction = (a: LocationAction, l: LocationInfo) => {
    switch (a) {
      case 'read-only':
        return void run(`把“${l.name}”设为只读`, () => setDesired(l.name, 'read-only'), l.observed === 'offline' ? `“${l.name}”已设为只读。${stillOffline(l)}` : `“${l.name}”已设为只读：不再放入新数据，已有数据照常可读。`)
      case 'read-write':
        return void run(`恢复“${l.name}”读写`, () => setDesired(l.name, 'enabled'), l.observed === 'offline' ? `“${l.name}”的期望状态改回启用。${stillOffline(l)}` : `“${l.name}”已恢复读写。`)
      case 'cancel-drain':
        return void cancel(l)
      case 'online':
        // 下线的和意外离线的都一样：重新接入、核对身份标记。
        return void online(l)
      case 'toggle-auto-online':
        return void run(
          `改“${l.name}”的自动上线`,
          () => setAutoOnline(l.name, !l.autoOnline),
          l.autoOnline ? `“${l.name}”离线后不再自动上线：又能访问之后等你点“上线”。` : `“${l.name}”离线后会自动上线：又能访问、确认还是原来那块盘，过一会儿就恢复使用。`,
        )
      case 'merge':
        return void run(`合并“${l.name}”`, () => mergeLocation(l.name), `“${l.name}”开始合并，进度在它的详情和任务页里。`)
      case 'benchmark':
        // 占用流量的先问。
        return l.benchmark?.network ? show({ kind: 'benchmark', id: l.id }) : void benchmark(l, false)
      case 'cancel-benchmark': {
        const id = l.benchmark?.running?.id
        if (id != null) cancelTask(id).then(reload, (e: unknown) => notify('bad', failText('取消测速失败', e)))
        return
      }
      case 'enable':
      case 'take-offline':
      case 'drain':
      case 'remove':
      case 'force-remove':
      case 'rename':
      case 'edit-tags':
      case 'set-reserve':
      case 'set-check-every':
      case 'toggle-encryption':
        return show({ kind: a, id: l.id })
      case 'resolve':
        return notImplemented(`处理“${l.name}”`, { reason: '驱动还不能声明自己的处理办法（例如网盘重新登录），后端也还不会报告“需要处理”这个观察状态。' })
    }
  }

  /** 对话框里确认的事：成功就关掉并报告，失败时原因留在对话框里；对话框已经关掉的，在页面顶部报告。 */
  const save = async <T,>(fn: () => Promise<T>, done: string | ((r: T) => void)) => {
    const mine = turn.current
    setBusy(true)
    setError(undefined)
    try {
      const r = await fn()
      if (mine === turn.current) show(null)
      if (typeof done === 'string') notify('ok', done)
      else done(r)
    } catch (e) {
      if (mine === turn.current) {
        setBusy(false)
        setError(errorText(e))
      } else notify('bad', failText('失败', e))
    } finally {
      reload()
    }
  }

  const rename = (l: LocationInfo, name: string) => void save(() => renameLocation(l.name, name), `“${l.name}”已改名为“${name}”。`)

  const saveTags = (l: LocationInfo, tags: Tag[]) => {
    const problem = tagsProblem(tags)
    if (problem) return setError(problem)
    void save(() => setLocationTags(l.name, tags), `“${l.name}”的标签已更新。`)
  }

  const saveReserve = (l: LocationInfo, setting: Reserve | null) =>
    void save(
      () => setLocationReserve(l.name, setting),
      setting == null ? `“${l.name}”的保留空间改为和整个文件系统一样。` : reserveText(setting) === '不保留' ? `“${l.name}”不再保留空间。` : `“${l.name}”的保留空间设为 ${reserveText(setting)}。`,
    )

  const saveCheckEvery = (l: LocationInfo, setting: CheckEvery | null) =>
    void save(
      () => setLocationCheckEvery(l.name, setting),
      setting == null ? `“${l.name}”的定期检查改为和整个文件系统一样。` : setting === 'off' ? `“${l.name}”改为不定期检查。` : `“${l.name}”的定期检查改为${checkEveryText(setting)}。`,
    )

  const close = () => show(null)
  // 对话框开着的时候，它说的那个存储位置被移除了（例如在别的窗口里）：对话框跟着消失。
  const target = open && open.kind !== 'add' ? locations.find((l) => l.id === open.id) : undefined

  const dialogFor = (o: Exclude<Open, { kind: 'add' | 'toggle-encryption' }>, l: LocationInfo) => {
    const kind = o.kind
    if (kind === 'online-rejected') {
      const r = (o as { rejected: OnlineRejected }).rejected
      return <OnlineRejectedDialog expected={{ name: l.name, id: r.expectedId }} actual={{ name: r.foundName ?? undefined, id: r.foundId }} dir={r.path ?? undefined} autoBack={l.autoBack != null} onClose={close} onRetry={() => void online(l)} />
    }
    if (kind === 'benchmark') {
      const start = () => {
        close()
        void benchmark(l, true)
      }
      return <BenchmarkDialog l={l} maxBytes={l.benchmark?.maxBytes ?? 0} onCancel={close} onConfirm={start} />
    }
    if (kind === 'enable') return <EnableLocation name={l.name} onCancel={close} onEnabled={close} />
    if (kind === 'rename') return <RenameLocationDialog l={l} taken={locations.filter((x) => x.id !== l.id).map((x) => x.name)} busy={busy} error={error} onCancel={close} onSave={(name) => rename(l, name)} />
    if (kind === 'edit-tags') return <TagsEdit l={l} busy={busy} error={error} onCancel={close} onSave={(tags) => saveTags(l, tags)} />
    if (kind === 'set-check-every') return <CheckEveryEdit l={l} busy={busy} error={error} onCancel={close} onSave={(setting) => saveCheckEvery(l, setting)} />
    if (kind === 'set-reserve') return <ReserveEdit l={l} busy={busy} error={error} onCancel={close} onSave={(setting) => saveReserve(l, setting)} />
    return (
      <ConfirmDialog
        kind={kind}
        l={l}
        busy={busy}
        error={error}
        onCancel={close}
        onConfirm={(allowFallback) => kind !== 'force-remove' && confirmed(kind, l, allowFallback)}
        onRemoved={(r, at) => {
          show(null)
          removed(l, r, at)
        }}
      />
    )
  }

  return (
    <>
      <LocationsView
        locations={shown}
        selectedId={selectedId}
        now={now}
        onSelect={(id) => navigate('locations', [id])}
        onAction={onAction}
        onAdd={() => show({ kind: 'add' })}
        onOpenRequirement={() => navigate('policy')}
        onOpenPolicy={() => navigate('policy')}
        onOpenSegments={(l) => navigate('locations', [l.id, 'segments'])}
        graceMs={status.reclaimGrace}
        held={status.recoveryHold != null}
        onDeleteNow={setDeletingNow}
        waiting={waiting.data?.locations}
        onDeleteWaiting={setDropping}
      />
      {deletingNow?.pendingDelete && <DeleteNow location={deletingNow.name} count={deletingNow.pendingDelete.count} until={deletingNow.pendingDelete.lastDueAt} onClose={() => setDeletingNow(undefined)} />}
      {dropping && (
        <DeleteWaiting
          w={dropping}
          onClose={() => setDropping(undefined)}
          onStarted={() => {
            setDropping(undefined)
            void waiting.reload()
          }}
          onForceRemove={() => {
            setDropping(undefined)
            show({ kind: 'force-remove', id: dropping.locationId })
          }}
        />
      )}
      {open?.kind === 'add' && <AddLocationFlow onAdded={(id) => id && navigate('locations', [id])} onClose={close} />}
      {open?.kind === 'toggle-encryption' && target && <SwitchEncryption name={target.name} on={!target.encrypted} onDone={close} onClose={close} />}
      {open && open.kind !== 'add' && open.kind !== 'toggle-encryption' && target && <Overlay onClose={close}>{dialogFor(open, target)}</Overlay>}
    </>
  )
}
