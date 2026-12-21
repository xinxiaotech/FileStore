import { useCallback, useEffect, useRef, useState } from 'react'
import { errorText } from '../api'
import { cancelTask, deleteQuarantined, getEvents, getQuarantine, getTasks, startTask, type FinishedTaskInfo, type MaintainTask, type RunningTaskInfo, type TaskList } from '../api/tasks'
import { useApp } from '../app'
import { notImplemented } from '../components/notImplemented'
import { Overlay } from '../components/Overlay'
import { dateTime, size } from '../format'
import { useLoad } from '../hooks'
import { summarize, type MaintainAction, type RunningTask, type TasksData } from '../model/tasks'
import { navigate } from '../route'
import { DeleteQuarantinedDialog, TasksView } from '../views/TasksView'

/** 各任务在页面上的名字和一句说明；action 是页面上开始它的那个按钮。 */
const TASKS: Record<MaintainTask, { name: string; desc: string; action?: MaintainAction }> = {
  check: { name: '完整性检查', desc: '逐个副本读出并核对大小和校验和', action: 'check' },
  repair: { name: '检查并修复', desc: '逐个副本核对，隔离另有好副本的有问题的副本' },
  reconcile: { name: '重新规划', desc: '让每个 object 的副本符合放置策略：补缺的，满足后清多余的', action: 'replan' },
  reclaim: { name: '回收', desc: '物理删除已到期的旧数据', action: 'reclaim' },
  evict: { name: '淘汰缓存', desc: '移走过期的缓存副本' },
}

const TASK_OF: Partial<Record<MaintainAction, MaintainTask>> = { check: 'check', reclaim: 'reclaim', replan: 'reconcile' }

/**
 * 这个网页开始的任务的编号：它们结束时在页面顶部报告结果。记在页面之外，
 * 这样切到别的页面再回来仍然会报告；别处（另一个网页、脚本）开始的任务只在列表和事件里看得到。
 */
const mine = new Set<number>()

function toRunning(t: RunningTaskInfo): RunningTask {
  const about = TASKS[t.task]
  return {
    id: String(t.id),
    name: about.name,
    desc: about.desc,
    percent: t.total > 0 ? (t.done / t.total) * 100 : null,
    state: t.total > 0 ? `已核对 ${t.done.toLocaleString()} / ${t.total.toLocaleString()} 份副本` : `进行中，${dateTime(t.startedAt)} 开始`,
    paused: false,
    cancellable: t.cancellable,
    cancelling: t.cancelling,
  }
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

export function TasksPage() {
  const app = useApp()
  const events = useLoad(getEvents, [], 5000)
  const quarantine = useLoad(getQuarantine, [], 15000)
  // 正在确认删除的被隔离的副本：选中的几份，或者全部。
  const [deleting, setDeleting] = useState<{ which: string[] | 'all'; busy?: boolean; error?: string } | null>(null)
  // 开始任务的请求发出去、还没出现在列表里的那一小会儿，按钮也不能再点。
  const [starting, setStarting] = useState<MaintainAction[]>([])

  const report = (t: FinishedTaskInfo) => {
    const name = TASKS[t.task].name
    if (!t.ok) app.notify('bad', `${name}失败：${t.message}`)
    else app.notify('ok', t.cancelled ? `${name}：${t.message}` : `${name}完成。${t.message}`)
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
  })

  const list = tasks.data
  const busy = [...starting, ...(list?.running ?? []).flatMap((t) => TASKS[t.task].action ?? [])]
  const last = list?.lastCheck
  const data: TasksData = {
    // 任务列表读到之前不给，免得先闪一下“没有进行中的任务”。
    running: list?.running.map(toRunning),
    manualOnly: true,
    queued: 0,
    idle: [],
    repairPaused: [],
    events: events.data,
    // 读到之前（或读不到时）当作没有，不显示这一块。
    quarantined: quarantine.data?.copies ?? [],
    quarantineTotal: quarantine.data?.total,
    // 检查只报告，修复要用户要求（命令行或接口的 repair 任务），给不出受影响的文件。回收预览、加速模式、孤儿检查都还没有，不给，视图标“未实现”。
    check: list && {
      good: last?.good ?? 0,
      corrupt: last?.corrupt ?? 0,
      missing: last?.missing ?? 0,
      unreachable: last?.unreachable ?? 0,
      lostObjects: last?.lostObjectCount ?? 0,
      at: last?.at ?? null,
      // 上次检查要求了修复时，它隔离的份数。
      quarantinedNow: last?.repair ? last.repaired : 0,
      unreachableLocations: last?.unreachableAt ?? [],
      autoRepair: false,
    },
  }

  const start = (what: MaintainAction, task: MaintainTask) => {
    if (busy.includes(what)) return
    setStarting((s) => [...s, what])
    startTask(task)
      .then(
        (id) => {
          mine.add(id)
          tasks.reload()
        },
        (e: unknown) => app.notify('bad', `没能开始${TASKS[task].name}：${errorText(e)}`),
      )
      .finally(() => setStarting((s) => s.filter((a) => a !== what)))
  }

  const onMaintain = (what: MaintainAction) => {
    const task = TASK_OF[what]
    if (task) return start(what, task)
    if (what === 'compact') return notImplemented('手动整理', { reason: '整理还不能从网页或命令行手动触发。' })
    if (what === 'shorten-grace') return notImplemented('用更短的宽限期回收', { reason: '网页接口现在只能按设定的宽限期回收。' })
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
          app.notify('ok', `已删除 ${r.deleted.toLocaleString()} 份被隔离的副本${r.files > 0 ? `：${r.files.toLocaleString()} 个文件（${size(r.bytes)}）交给待删除，过了宽限期删掉` : ''}${r.deleted > r.files ? `${r.files > 0 ? '；' : '：'}${(r.deleted - r.files).toLocaleString()} 份丢失的副本只删了记录` : ''}。`)
        },
        (e: unknown) => setDeleting({ which, error: `删除失败：${errorText(e)}` }),
      )
      .finally(() => {
        quarantine.reload()
        app.reload()
        events.reload()
      })
  }
  const deletingSummary = deleting && quarantine.data && (deleting.which === 'all' ? quarantine.data.total : summarize(quarantine.data.copies.filter((q) => deleting.which.includes(q.id))))

  const onTask = (id: string, action: 'pause' | 'limit' | 'cancel') => {
    if (action !== 'cancel') return notImplemented('暂停或限速后台任务')
    cancelTask(Number(id)).then(tasks.reload, (e: unknown) => {
      app.notify('bad', `取消失败：${errorText(e)}`)
      tasks.reload()
    })
  }

  return (
    <>
    <TasksView
      data={data}
      now={app.now}
      busy={busy}
      onMaintain={onMaintain}
      onTask={onTask}
      // 下面这些操作对应的区块现在都标着“未实现”或“待决定”，按钮出不来；留着是为了后端有了之后只改这里。
      onPauseAll={() => notImplemented('暂停全部后台任务')}
      onDeleteQuarantined={(which) => setDeleting({ which })}
      onResumeRepair={() => notImplemented('恢复自动修复')}
      onBoost={() => notImplemented('加速模式')}
      onOpenFile={(path) => navigate('file', path.split('/').filter(Boolean))}
    />
    {deleting && deletingSummary && (
      <Overlay onClose={() => setDeleting(null)}>
        <DeleteQuarantinedDialog summary={deletingSummary} busy={deleting.busy} error={deleting.error} onCancel={() => setDeleting(null)} onConfirm={confirmDelete} />
      </Overlay>
    )}
    </>
  )
}
