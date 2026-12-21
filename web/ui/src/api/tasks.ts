import { get, post } from '../api'
import { span } from '../format'

/** 能手动执行的维护任务。 */
export type MaintainTask = 'reconcile' | 'reclaim' | 'evict' | 'check' | 'repair'

/** 谁发起的：manual 手动开始（网页、接口），auto 常驻进程自己发起（定期，或存储位置状态变化时）。 */
export type TaskOrigin = 'manual' | 'auto'

export interface RunningTaskInfo {
  id: number
  task: MaintainTask
  origin: TaskOrigin
  startedAt: number
  /** 进度：已经处理的份数和总数（检查按副本、调和按 object、回收按待删除记录、淘汰按缓存副本）；total 为 0 表示还没有算出总数。 */
  done: number
  total: number
  cancellable: boolean
  cancelling: boolean
}

export interface FinishedTaskInfo {
  id: number
  task: MaintainTask
  origin: TaskOrigin
  startedAt: number
  finishedAt: number
  ok: boolean
  cancelled: boolean
  /** 结果的一句话；失败时是原因。 */
  message: string
}

/** 上次做完的整体检查：前四个数按副本计，lostObjectCount 按 object 计。 */
export interface LastCheckInfo {
  at: number
  repair: boolean
  good: number
  corrupt: number
  missing: number
  unreachable: number
  lostObjectCount: number
  repaired: number
  /** 接入不上的副本所在的存储位置的名字。 */
  unreachableAt: string[]
}

/** 常驻进程定期做的一种任务：多久一次（毫秒），下次什么时候（毫秒时间戳；已经过了表示到期了、在等同种任务结束）。 */
export interface ScheduledTaskInfo {
  task: MaintainTask
  every: number
  nextAt: number
}

export interface TaskList {
  /** 进行中的任务，包括常驻进程自己发起的。 */
  running: RunningTaskInfo[]
  /** 常驻进程启动以来最近结束的任务，旧的在前。 */
  finished: FinishedTaskInfo[]
  scheduled: ScheduledTaskInfo[]
  /** 待删除表里的记录数，到期和没到期的都算。 */
  pendingDeleteCount: number
  lastCheck: LastCheckInfo | null
}

export const getTasks = () => get<TaskList>('/api/tasks')

/** 常驻进程定期做、现在没在做的任务：下次大约什么时候做。 */
export function nextRun(s: ScheduledTaskInfo, now: number): string {
  if (s.nextAt <= now) return '等同种任务结束后就做'
  const left = span(s.nextAt - now)
  return left.startsWith('不到') ? `下次${left}后` : `下次约 ${left}后`
}

/** 概览里一种任务的一句话：在做的给进度（手动开始的注明），没在做的说下次什么时候做。 */
export function taskStateText(list: TaskList, task: MaintainTask, now: number): string {
  const r = list.running.find((t) => t.task === task)
  if (r) return `进行中${r.total > 0 ? ` ${Math.floor((r.done / r.total) * 100)}%` : ''}${r.origin === 'manual' ? '（手动开始）' : ''}`
  const s = list.scheduled.find((t) => t.task === task)
  return s ? `空闲 · ${nextRun(s, now)}` : '空闲'
}

/** 在后台开始一个任务，立刻返回它的编号；同一种任务已经在跑时失败。 */
export const startTask = async (task: MaintainTask) => (await post<{ id: number }>('/api/tasks/start', { task })).id

/** 要求一个进行中的任务停下；各种任务都能取消，在两份之间停下。 */
export const cancelTask = (id: number) => post('/api/tasks/cancel', { id })

/** 常驻进程最近记下的后台事件（启动以来，最多留两百条），一条一句话，带着记下的时间（毫秒），旧的在前。 */
export const getEvents = () => get<{ at: number; text: string }[]>('/api/events')
