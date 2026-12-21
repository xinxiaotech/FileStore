import { get, post } from '../api'
import type { QuarantinedCopy, QuarantineSummary } from '../model/tasks'

/** 能手动执行的维护任务。 */
export type MaintainTask = 'reconcile' | 'reclaim' | 'evict' | 'check' | 'repair'

export interface RunningTaskInfo {
  id: number
  task: MaintainTask
  startedAt: number
  /** 进度：已经处理的份数和总数；total 为 0 表示这种任务不报进度。 */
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

/** 要求一个进行中的任务停下；现在只有检查能取消。 */
export const cancelTask = (id: number) => post('/api/tasks/cancel', { id })

/** 常驻进程最近记下的后台事件（启动以来，最多留两百条），一条一句话，带着记下的时间（毫秒），旧的在前。 */
export const getEvents = () => get<{ at: number; text: string }[]>('/api/events')

/** `/api/quarantine` 的原样：全部的合计，各存储位置的份数，最晚隔离的若干份。 */
interface ApiQuarantine {
  count: number
  bytes: number
  missingCount: number
  blockedCount: number
  /** 最晚的一次隔离的时间；没有被隔离的副本时为 null。“全部删除”带上它，之后才隔离的不会被一起删掉。 */
  latestAt: number | null
  locations: { location: string; locationId: string; count: number; bytes: number }[]
  copies: { id: string; objectId: string; location: string; locationId: string; file: string | null; fileCount: number; reason: 'corrupt' | 'missing'; bytes: number | null; at: number; refill: 'done' | 'waiting' | 'blocked' }[]
}

export interface QuarantineList {
  /** 最晚隔离的若干份（接口最多给两百份）。 */
  copies: QuarantinedCopy[]
  total: QuarantineSummary
  latestAt: number | null
}

/** 现在被隔离的副本。 */
export async function getQuarantine(): Promise<QuarantineList> {
  const q = await get<ApiQuarantine>('/api/quarantine')
  return {
    copies: q.copies.map((c) => ({ id: c.id, location: c.location, file: c.file, fileCount: c.fileCount, objectId: c.objectId, reason: c.reason, bytes: c.bytes, at: c.at, refill: c.refill })),
    total: { count: q.count, bytes: q.bytes, missing: q.missingCount, blocked: q.blockedCount, byLocation: q.locations.map((l) => ({ location: l.location, count: l.count })) },
    latestAt: q.latestAt,
  }
}

/**
 * 删除被隔离的副本：列表里的几份（按 id），或者全部。全部时要给看到列表时最晚的隔离时间，
 * 之后才隔离的不会被一起删掉。返回删掉的份数、交给待删除的文件数和字节数。
 */
export function deleteQuarantined(which: { ids: string[] } | { until: number }) {
  const q = 'ids' in which ? { ids: which.ids.join(',') } : { all: true, until: which.until }
  return post<{ deleted: number; files: number; bytes: number }>('/api/quarantine/delete', q)
}
