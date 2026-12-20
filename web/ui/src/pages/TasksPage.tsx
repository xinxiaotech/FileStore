import { useSyncExternalStore } from 'react'
import { errorText } from '../api'
import { getEvents, maintain, type MaintainTask } from '../api/tasks'
import { useApp, type App } from '../app'
import { notImplemented } from '../components/notImplemented'
import { useLoad } from '../hooks'
import type { MaintainAction, TasksData } from '../model/tasks'
import { navigate } from '../route'
import { TasksView } from '../views/TasksView'

/** 能在页面上执行的三个操作：接口里的任务名，和报告结果时的说法。 */
const RUN: Partial<Record<MaintainAction, { task: MaintainTask; label: string }>> = {
  check: { task: 'check', label: '检查' },
  reclaim: { task: 'reclaim', label: '回收' },
  replan: { task: 'reconcile', label: '重新规划' },
}

/**
 * 正在执行的操作记在页面之外：请求要等常驻进程做完才返回，这期间切到别的页面再回来，
 * 仍然显示“正在…”，也不能重复提交。刷新网页后就不知道了（后端还没有任务列表）。
 */
let current: MaintainAction | undefined
const watchers = new Set<() => void>()
const setCurrent = (a: MaintainAction | undefined) => {
  current = a
  watchers.forEach((w) => w())
}
const watch = (w: () => void) => {
  watchers.add(w)
  return () => {
    watchers.delete(w)
  }
}

function run(what: MaintainAction, app: Pick<App, 'notify' | 'reload'>, done: () => void) {
  const r = RUN[what]
  if (!r || current) return
  setCurrent(what)
  maintain(r.task)
    .then(
      (message) => app.notify('ok', `${r.label}完成。${message}`),
      (e: unknown) => app.notify('bad', `${r.label}失败：${errorText(e)}`),
    )
    .finally(() => {
      setCurrent(undefined)
      app.reload()
      done()
    })
}

export function TasksPage() {
  const app = useApp()
  const busy = useSyncExternalStore(watch, () => current)
  const events = useLoad(getEvents, [], 5000)

  // 后端现在只有三个手动操作和一份事件记录；任务进度、回收预览、检查结果、被隔离的副本、加速模式、孤儿检查都还没有，不给，视图标“未实现”。
  const data: TasksData = { queued: 0, idle: [], repairPaused: [], events: events.data }

  const onMaintain = (what: MaintainAction) => {
    if (RUN[what]) return run(what, app, events.reload)
    if (what === 'compact') return notImplemented('手动整理', { reason: '整理还不能从网页或命令行手动触发。' })
    if (what === 'shorten-grace') return notImplemented('用更短的宽限期回收', { reason: '网页接口现在只能按设定的宽限期回收。' })
    notImplemented('孤儿与一致性检查')
  }

  return (
    <TasksView
      data={data}
      now={app.now}
      busy={busy}
      onMaintain={onMaintain}
      // 下面这些操作对应的区块现在都标着“未实现”，按钮出不来；留着是为了后端有了之后只改这里。
      onTask={() => notImplemented('暂停或限速后台任务')}
      onPauseAll={() => notImplemented('暂停全部后台任务')}
      onDeleteQuarantined={() => notImplemented('删除被隔离的副本')}
      onResumeRepair={() => notImplemented('恢复自动修复')}
      onBoost={() => notImplemented('加速模式')}
      onOpenFile={(path) => navigate('file', path.split('/').filter(Boolean))}
    />
  )
}
