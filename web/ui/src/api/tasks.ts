import { get, post } from '../api'

/** 能手动执行的维护任务。 */
export type MaintainTask = 'reconcile' | 'reclaim' | 'evict' | 'check' | 'repair'

export interface RunningTaskInfo {
  id: number
  task: MaintainTask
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

export interface TaskList {
  running: RunningTaskInfo[]
  /** 常驻进程启动以来最近结束的任务，旧的在前。 */
  finished: FinishedTaskInfo[]
  lastCheck: LastCheckInfo | null
}

export const getTasks = () => get<TaskList>('/api/tasks')

/** 在后台开始一个任务，立刻返回它的编号；同一种任务已经在跑时失败。 */
export const startTask = async (task: MaintainTask) => (await post<{ id: number }>('/api/tasks/start', { task })).id

/** 要求一个进行中的任务停下；各种任务都能取消，在两份之间停下。 */
export const cancelTask = (id: number) => post('/api/tasks/cancel', { id })

/** 常驻进程最近记下的后台事件（启动以来，最多留两百条），一条一句话，带着记下的时间（毫秒），旧的在前。 */
export const getEvents = () => get<{ at: number; text: string }[]>('/api/events')
