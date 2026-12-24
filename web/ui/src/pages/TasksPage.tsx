import { useCallback, useEffect, useRef, useState } from 'react'
import { failText } from '../api'
import { cancelTask, deleteQuarantined, limitable, pauseAllTasks, pauseTask, setTaskLimit, getEvents, getPeriodic, getQuarantine, getTasks, releaseRecoveryHold, nextRun, resumeRepair, setPeriodic, startTask, startedHere, taskGroup, type FinishedTaskInfo, type MaintainTask, type QueuedTaskInfo, type RunningTaskInfo, type ScheduledTaskInfo, type Submitted, type TaskList } from '../api/tasks'
import { getWaiting } from '../api/waiting'
import { useApp } from '../app'
import { DeleteNow } from '../components/DeleteNow'
import { DeleteWaiting } from '../components/DeleteWaiting'
import { notImplemented } from '../components/notImplemented'
import { Overlay } from '../components/Overlay'
import { dateTime, size, span } from '../format'
import { useLoad } from '../hooks'
import { checkEveryText, type CheckEvery, type LocationInfo } from '../model/location'
import type { PendingDeleteAt } from '../model/pendingDelete'
import { summarize, type MaintainAction, type PeriodicCheckInfo, type QueuedTask, type RunningTask, type TasksData } from '../model/tasks'
import type { WaitingAt } from '../model/waiting'
import { navigate } from '../route'
import { DeleteQuarantinedDialog, ReleaseRecoveryHoldDialog, PeriodicCheckDialog, TaskLimitDialog, TasksView } from '../views/TasksView'

/**
 * 各任务在页面上的名字和一句说明；action 是页面上开始它的那个按钮，unit 是进度的说法。
 * auto 是常驻进程自己发起时的名字和说明（every 是它多久做一次）。
 */
const TASKS: Record<MaintainTask, { name: string; desc: string; action?: MaintainAction; unit: (done: string, total: string) => string; auto?: { name: string; desc: (every: string) => string } }> = {
  check: { name: '完整性检查', desc: '逐个副本读出并核对大小和校验和', action: 'check', unit: (d, t) => `已核对 ${d} / ${t} 份副本` },
  reconcile: {
    name: '重新规划',
    desc: '让每个 object 的副本符合放置策略：补缺的，满足后清多余的',
    action: 'replan',
    unit: (d, t) => `已调和 ${d} / ${t} 个 object`,
    auto: { name: '调和', desc: (every) => `常驻进程自己发起（存储位置状态有变化时，另外每 ${every}一次）：补缺的副本，满足后清多余的` },
  },
  reclaim: { name: '回收', desc: '物理删除已到期的旧数据', action: 'reclaim', unit: (d, t) => `已处理 ${d} / ${t} 项到期的待删除`, auto: { name: '回收', desc: (every) => `常驻进程每 ${every}一次：物理删除已到期的旧数据` } },
  evict: { name: '淘汰缓存', desc: '移走过期的缓存副本，和触到保留空间的存储位置上可淘汰的缓存副本', unit: (d, t) => `已处理 ${d} / ${t} 份缓存副本`, auto: { name: '淘汰缓存', desc: (every) => `常驻进程每 ${every}一次（存储位置新触到保留空间时马上一次）：移走过期的缓存副本，和触到保留空间的存储位置上可淘汰的缓存副本` } },
  recheck: { name: '读到损坏之后的核对', desc: '读取时读到了损坏的副本：核对那些 object 的每份副本，按检查的规则修复', unit: (d, t) => `已核对 ${d} / ${t} 份副本` },
  'periodic-check': { name: '定期检查', desc: '常驻进程按轮核对最后核对时间早于周期的副本，做完自动修复', unit: (d, t) => `已核对 ${d} / ${t} 份副本` },
  compact: { name: '整理', desc: '看遍所有 tile，碎片化、相互遮蔽的 slice 达到触发条件的合并成完整的 object（刷出之后也会顺带整理刚写的 tile）', action: 'compact', unit: (d, t) => `已看 ${d} / ${t} 个 tile` },
  'apply-rules': { name: '对已有文件应用新文件规则', desc: '按新文件规则重算一个目录下已有的文件的标签，只改确认页里选中的；和列出时不同的文件跳过', unit: (d, t) => `已处理 ${d} / ${t} 个文件` },
  snapshot: {
    name: '元数据库快照',
    desc: '取一份元数据库的一致快照，放到每个能接收新数据的存储位置，读回核对，再清理更早的快照',
    unit: (d, t) => `已处理 ${d} / ${t} 个存储位置`,
    auto: { name: '元数据库快照', desc: (every) => `常驻进程每 ${every}一次：取一份元数据库的一致快照，放到每个能接收新数据的存储位置` },
  },
  'delete-waiting': { name: '不等了，直接删', desc: '不等一个离线的存储位置上线，把等它确认的副本删掉；在线的副本照样先读出来核对', unit: (d, t) => `已处理 ${d} / ${t} 个 object` },
  'benchmark': { name: '测速', desc: '在一个存储位置上写、读一些临时数据，看它大约有多快；测完删掉', unit: (d, t) => `已做 ${d} / ${t} 步` },
  rewrite: { name: '重写副本', desc: '启用、停用加密或换了密钥之后，把以前写的副本一份份换过来；新的读回核对过，旧的才删', unit: (d, t) => `已处理 ${d} / ${t} 份副本` },
  'resume-repair': { name: '继续修复', desc: '重新读一遍暂停了自动修复的存储位置上没有隔离的副本，仍有问题、别处有好副本的隔离', unit: (d, t) => `已处理 ${d} / ${t} 份暂缓修复的副本` },
}

/** 任务在页面上的名字：常驻进程自己发起的调和叫“调和”，手动开始的叫“重新规划”；继续修复带上存储位置。 */
const taskName = (task: MaintainTask, origin: 'manual' | 'auto', target?: string | null) => ((origin === 'auto' && TASKS[task].auto?.name) || TASKS[task].name) + (target ? ` ${target}` : '')


/** 限速作用的那种任务的名字：限速按任务种类记，调和的限速对常驻进程发起的调和和手动开始的重新规划都起作用。 */
const limitName = (task: MaintainTask) => (task === 'reconcile' ? '调和和重新规划' : TASKS[task].name)

/** 定期检查的卡片上要说明正在进行的那一轮：到期的份数里就有它正在读的。 */
const withRound = (p: PeriodicCheckInfo, round: RunningTaskInfo | undefined): PeriodicCheckInfo => (round ? { ...p, running: { done: round.done, total: round.total } } : p)

const TASK_OF: Partial<Record<MaintainAction, MaintainTask>> = { check: 'check', reclaim: 'reclaim', replan: 'reconcile', compact: 'compact' }

const mine = startedHere

function toRunning(t: RunningTaskInfo, scheduled: ScheduledTaskInfo[]): RunningTask {
  const about = TASKS[t.task]
  const every = scheduled.find((s) => s.task === t.task)?.every
  return {
    id: String(t.id),
    name: taskName(t.task, t.origin, t.target),
    desc: t.origin === 'auto' && about.auto && every != null ? about.auto.desc(span(every)) : about.desc,
    percent: t.total > 0 ? (t.done / t.total) * 100 : null,
    state: [
      t.total > 0 ? about.unit(t.done.toLocaleString(), t.total.toLocaleString()) : `进行中，${dateTime(t.startedAt)} 开始`,
      t.moved > 0 ? `已读写 ${size(t.moved)}` : null,
      t.limit != null ? `限速 ${size(t.limit)}/s` : null,
    ].filter(Boolean).join(' · '),
    paused: t.paused,
    pausing: t.paused && !t.pauseReached,
    cancellable: t.cancellable,
    cancelling: t.cancelling,
    limitable: limitable(t.task),
  }
}

function toQueued(t: QueuedTaskInfo, running: RunningTaskInfo[], now: number): QueuedTask {
  const before = running.find((r) => taskGroup(r.task) === taskGroup(t.task))
  const ago = span(Math.max(0, now - t.queuedAt))
  return {
    id: String(t.id),
    name: taskName(t.task, t.origin, t.target),
    desc: TASKS[t.task].desc,
    state: `排队：等${before ? taskName(before.task, before.origin, before.target) : '同组的任务'}结束后开始（${ago.startsWith('不到') ? ago : `约 ${ago}`}前交来）`,
  }
}

/** 交来任务之后的一句话：排着的说等谁；马上开始的不说，进度看“后台任务”。 */
function submittedNote(s: Submitted, name: string): string | null {
  if (s.merged) return `${name}已经排着，这次并进那一次。`
  if (s.queued) return `${name}排在同组的任务后面，等它结束后开始；排着时可以取消。`
  return null
}

/** 任务列表：有任务在跑时每秒读一次，否则五秒一次；每次读到都交给 onData（报告结束的任务）。 */
function useTasks(onData: (list: TaskList) => void): { data?: TaskList; reload: () => void } {
  const [data, setData] = useState<TaskList>()
  const [turn, setTurn] = useState(0)
  const onDataRef = useRef(onData)
  useEffect(() => {
    onDataRef.current = onData
  })
  useEffect(() => {
    let stopped = false
    let timer: ReturnType<typeof setTimeout> | undefined
    const tick = () => {
      getTasks().then(
        (list) => {
          if (stopped) return
          setData(list)
          onDataRef.current(list)
          timer = setTimeout(tick, list.running.length > 0 ? 1000 : 5000)
        },
        () => {
          if (!stopped) timer = setTimeout(tick, 5000)
        },
      )
    }
    tick()
    return () => {
      stopped = true
      clearTimeout(timer)
    }
  }, [turn])
  const reload = useCallback(() => setTurn((t) => t + 1), [])
  return { data, reload }
}

/** 各存储位置上等着删除的旧数据，任务页的表用。 */
const pendingDeletes = (locations: LocationInfo[]): PendingDeleteAt[] =>
  locations.flatMap((l) => (l.pendingDelete ? [{ ...l.pendingDelete, locationId: l.id, location: l.name, offline: l.observed === 'offline' }] : []))

export function TasksPage() {
  const app = useApp()
  const events = useLoad(getEvents, [], 5000)
  const quarantine = useLoad(getQuarantine, [], 15000)
  const periodic = useLoad(getPeriodic, [], 15000)
  const waiting = useLoad(getWaiting, [], 10_000)
  const [dropping, setDropping] = useState<WaitingAt>()
  // 点“现在就全部删”时列着的：几份，最晚什么时候到期。之后才等着删的不在里面。
  const [deletingNow, setDeletingNow] = useState<{ count: number; until: number }>()
  // 设置一种任务限速的对话框：开着时是哪种任务和它的状态。
  const [limitEdit, setLimitEdit] = useState<{ task: MaintainTask; name: string; busy?: boolean; error?: string } | null>(null)
  // 设置整个文件系统定期检查周期的对话框：开着时是它的状态。
  const [periodicEdit, setPeriodicEdit] = useState<{ busy?: boolean; error?: string } | null>(null)
  // 正在确认删除的被隔离的副本：选中的几份，或者全部。
  const [deleting, setDeleting] = useState<{ which: string[] | 'all'; busy?: boolean; error?: string } | null>(null)
  // 确认解除恢复后保护的对话框：开着时是它的状态。
  const [lifting, setLifting] = useState<{ busy?: boolean; error?: string } | null>(null)
  const confirmLift = () => {
    setLifting({ busy: true })
    releaseRecoveryHold().then(
      () => {
        setLifting(null)
        app.notify('ok', '恢复后保护已解除：照常回收和移除多余的副本。')
        app.reload()
        events.reload()
      },
      (e: unknown) => setLifting({ error: failText('没能解除', e) }),
    )
  }
  // 开始任务的请求发出去、还没出现在列表里的那一小会儿，按钮也不能再点。
  const [starting, setStarting] = useState<MaintainAction[]>([])

  const report = (t: FinishedTaskInfo) => {
    const name = taskName(t.task, t.origin, t.target)
    if (t.interrupted) app.notify('bad', `${name}：${t.message}`)
    else if (!t.ok) app.notify('bad', `${name}失败：${t.message}`)
    else if (t.task === 'snapshot' || t.task === 'apply-rules' || (t.task === 'delete-waiting' && !t.cancelled)) app.notify('ok', t.message)
    else {
      // 有的结果自己就以任务的名字开头：前面已经写了名字，不重复。
      const result = t.message.replace(/^(已取消，)?(调和|整理|继续修复|重写副本)：/, '$1')
      app.notify('ok', t.cancelled ? `${name}：${result}` : `${name}完成。${result}`)
    }
  }
  const tasks = useTasks((list) => {
    const done = list.finished.filter((t) => mine.has(t.id))
    if (done.length === 0) return
    for (const t of done) {
      mine.delete(t.id)
      report(t)
    }
    app.reload()
    events.reload()
    quarantine.reload()
    periodic.reload()
    waiting.reload()
  })

  const list = tasks.data
  const busy = starting
  // 手动开始、排着的操作：按钮显示已排队。
  const queuedActions = (list?.queued ?? []).filter((t) => t.origin === 'manual').flatMap((t) => TASKS[t.task].action ?? [])
  const last = list?.lastCheck
  const data: TasksData = {
    // 任务列表读到之前不给，免得先闪一下“没有进行中的任务”。
    running: list?.running.map((t) => toRunning(t, list.scheduled)),
    queued: (list?.queued ?? []).map((t) => toQueued(t, list?.running ?? [], app.now)),
    // 常驻进程定期做、现在没在做的任务，各一句下次什么时候做。
    idle: (list?.scheduled ?? []).filter((s) => !list?.running.some((t) => t.task === s.task)).map((s) => `${taskName(s.task, 'auto')}：${nextRun(s, app.now)}`),
    repairPaused: (list?.repairPaused ?? []).map((p) => ({ location: p.location, missing: p.missing, corrupt: p.corrupt })),
    recoveryHold: app.status.recoveryHold ?? undefined,
    checking: !!list && (list.running.some((t) => t.task === 'check') || list.queued.some((t) => t.task === 'check')),
    events: events.data,
    // 读到之前（或读不到时）当作没有，不显示这一块。
    quarantined: quarantine.data?.copies ?? [],
    quarantineTotal: quarantine.data?.total,
    waiting: waiting.data?.locations,
    unread: waiting.data?.unread,
    pendingDeletes: pendingDeletes(app.locations),
    graceMs: app.status.reclaimGrace,
    // 检查做完就修复；给不出受影响的文件。加速模式、孤儿检查都还没有，不给，视图标“未实现”。
    periodic: periodic.data && withRound(periodic.data, list?.running.find((t) => t.task === 'periodic-check')),
    check: list && {
      good: last?.good ?? 0,
      corrupt: last?.corrupt ?? 0,
      missing: last?.missing ?? 0,
      unreachable: last?.unreachable ?? 0,
      lostObjects: last?.lostObjectCount ?? 0,
      at: last?.at ?? null,
      quarantinedNow: last?.quarantinedCount ?? 0,
      unreachableLocations: last?.unreachableAt ?? [],
    },
  }

  const start = (what: MaintainAction, task: MaintainTask) => {
    if (busy.includes(what)) return
    setStarting((s) => [...s, what])
    startTask(task)
      .then(
        (s) => {
          mine.add(s.id)
          const note = submittedNote(s, TASKS[task].name)
          if (note) app.notify('ok', note)
          tasks.reload()
        },
        (e: unknown) => app.notify('bad', failText(`没能开始${TASKS[task].name}`, e)),
      )
      .finally(() => setStarting((s) => s.filter((a) => a !== what)))
  }

  const onMaintain = (what: MaintainAction) => {
    const task = TASK_OF[what]
    if (task) return start(what, task)
    notImplemented('孤儿与一致性检查')
  }

  const confirmDelete = () => {
    const list = quarantine.data
    if (!deleting || !list) return
    const which = deleting.which
    if (which === 'all' && list.latestAt == null) return setDeleting(null)
    setDeleting({ which, busy: true })
    deleteQuarantined(which === 'all' ? { until: list.latestAt! } : { ids: which })
      .then(
        (r) => {
          setDeleting(null)
          app.notify('ok', `已删除 ${r.deleted.toLocaleString()} 份被隔离的副本${r.files > 0 ? `：${r.files.toLocaleString()} 个文件（${size(r.bytes)}）交给待删除，过了宽限期删掉` : ''}${r.deleted > r.files ? `${r.files > 0 ? '；' : '：'}${(r.deleted - r.files).toLocaleString()} 份丢失的副本只删了记录` : ''}。${r.kept > 0 ? `${r.kept.toLocaleString()} 份没有删：它们的 object 已经没有别的好副本，这一份是最后的指望。` : ''}`)
        },
        (e: unknown) => setDeleting({ which, error: failText('删除失败', e) }),
      )
      .finally(() => {
        quarantine.reload()
        app.reload()
        events.reload()
      })
  }
  const deletingSummary = deleting && quarantine.data && (deleting.which === 'all' ? quarantine.data.total : summarize(quarantine.data.copies.filter((q) => deleting.which.includes(q.id))))

  // 继续修复：请求发出去、任务还没出现在列表里时不重复发。
  const resuming = useRef(new Set<string>())
  const onResumeRepair = (location: string) => {
    if (resuming.current.has(location)) return
    resuming.current.add(location)
    resumeRepair(location)
      .then(
        (s) => {
          mine.add(s.id)
          const note = submittedNote(s, `继续修复 ${location}`)
          if (note) app.notify('ok', note)
          tasks.reload()
        },
        (e: unknown) => app.notify('bad', failText(`没能继续修复 ${location}`, e)),
      )
      .finally(() => resuming.current.delete(location))
  }

  const savePeriodic = (setting: CheckEvery | null) => {
    setPeriodicEdit({ busy: true })
    setPeriodic(setting).then(
      () => {
        setPeriodicEdit(null)
        app.notify('ok', setting == null ? '整个文件系统的定期检查改为内置默认。' : setting === 'off' ? '整个文件系统改为不定期检查：没有另设周期的存储位置不再定期检查。' : `整个文件系统的定期检查改为${checkEveryText(setting)}。`)
        periodic.reload()
        tasks.reload()
      },
      (e: unknown) => setPeriodicEdit({ error: failText('保存失败', e) }),
    )
  }

  const onTask = (id: string, action: 'pause' | 'limit' | 'cancel') => {
    const t = list?.running.find((r) => String(r.id) === id)
    if (action === 'limit') {
      if (t) setLimitEdit({ task: t.task, name: limitName(t.task) })
      return
    }
    const failed = (what: string) => (e: unknown) => {
      app.notify('bad', failText(`${what}失败`, e))
      tasks.reload()
    }
    if (action === 'pause') {
      if (t) pauseTask(t.id, !t.paused).then(tasks.reload, failed(t.paused ? '继续' : '暂停'))
      return
    }
    cancelTask(Number(id)).then(tasks.reload, failed('取消'))
  }

  const onPauseAll = () => {
    const running = list?.running ?? []
    const pause = !(running.length > 0 && running.every((t) => t.paused))
    pauseAllTasks(pause).then(tasks.reload, (e: unknown) => app.notify('bad', failText(`${pause ? '全部暂停' : '全部继续'}失败`, e)))
  }

  const saveLimit = (bytesPerSec: number | null) => {
    if (!limitEdit) return
    const { task, name } = limitEdit
    setLimitEdit({ ...limitEdit, busy: true, error: undefined })
    setTaskLimit(task, bytesPerSec).then(
      () => {
        setLimitEdit(null)
        app.notify('ok', bytesPerSec == null ? `${name}不再限速。` : `${name}限速每秒 ${size(bytesPerSec)}，以后的${name}也按它。`)
        tasks.reload()
      },
      (e: unknown) => setLimitEdit({ task, name, error: failText('保存失败', e) }),
    )
  }

  return (
    <>
    <TasksView
      data={data}
      now={app.now}
      busy={busy}
      queuedActions={queuedActions}
      onMaintain={onMaintain}
      onTask={onTask}
      onDeleteQuarantined={(which) => setDeleting({ which })}
      onDeleteWaiting={setDropping}
      onDeleteNow={() => {
        const online = data.pendingDeletes.filter((p) => !p.offline)
        setDeletingNow({ count: online.reduce((n, p) => n + p.count, 0), until: Math.max(...online.map((p) => p.lastDueAt)) })
      }}
      onResumeRepair={onResumeRepair}
      onLiftHold={() => setLifting({})}
      // 下面这些操作对应的区块现在都标着“未实现”或“待决定”，按钮出不来；留着是为了后端有了之后只改这里。
      onPauseAll={onPauseAll}
      onBoost={() => notImplemented('加速模式')}
      onOpenFile={(path) => navigate('file', path.split('/').filter(Boolean))}
      onSetPeriodic={() => setPeriodicEdit({})}
    />
    {deletingNow && <DeleteNow {...deletingNow} onClose={() => setDeletingNow(undefined)} onStarted={tasks.reload} />}
    {dropping && (
      <DeleteWaiting
        w={dropping}
        onClose={() => setDropping(undefined)}
        onStarted={() => {
          setDropping(undefined)
          tasks.reload()
          waiting.reload()
        }}
        onForceRemove={() => navigate('locations', [dropping.locationId])}
      />
    )}
    {limitEdit && list && (
      <Overlay onClose={() => setLimitEdit(null)}>
        <TaskLimitDialog kindName={limitEdit.name} limit={list.limits.find((l) => l.task === limitEdit.task)?.bytesPerSec ?? null} busy={limitEdit.busy} error={limitEdit.error} onCancel={() => setLimitEdit(null)} onSave={saveLimit} />
      </Overlay>
    )}
    {periodicEdit && periodic.data && (
      <Overlay onClose={() => setPeriodicEdit(null)}>
        <PeriodicCheckDialog setting={periodic.data.setting} builtin={periodic.data.builtin} busy={periodicEdit.busy} error={periodicEdit.error} onCancel={() => setPeriodicEdit(null)} onSave={savePeriodic} />
      </Overlay>
    )}
    {lifting && app.status.recoveryHold && (
      <Overlay onClose={() => setLifting(null)}>
        <ReleaseRecoveryHoldDialog missing={app.status.recoveryHold.missing} busy={lifting.busy} error={lifting.error} onCancel={() => setLifting(null)} onConfirm={confirmLift} />
      </Overlay>
    )}
    {deleting && deletingSummary && (
      <Overlay onClose={() => setDeleting(null)}>
        <DeleteQuarantinedDialog summary={deletingSummary} busy={deleting.busy} error={deleting.error} onCancel={() => setDeleting(null)} onConfirm={confirmDelete} />
      </Overlay>
    )}
    </>
  )
}
