import { get, post } from '../api'
import type { CheckEvery } from '../model/location'
import { checkEveryQuery, toCheckEvery } from './locations'
import { after } from '../format'
import type { PeriodicCheckInfo, QuarantinedCopy, QuarantineSummary } from '../model/tasks'

/**
 * 后台任务的种类。recheck（读到损坏之后的核对）和 periodic-check（一轮定期检查）只由常驻进程发起；resume-repair 用 resumeRepair 开始；
 * apply-rules（对已有文件应用新文件规则）在它的确认页里开始；benchmark（测速）在存储位置的详情里开始。
 */
export type MaintainTask = 'reconcile' | 'reclaim' | 'evict' | 'check' | 'resume-repair' | 'recheck' | 'periodic-check' | 'compact' | 'apply-rules' | 'snapshot' | 'delete-waiting' | 'benchmark' | 'rewrite' | 'merge'

/**
 * 这个网页开始的任务的编号：它们结束时在任务页顶部报告结果。记在页面之外，
 * 这样切到别的页面再回来仍然会报告；别处（另一个网页、脚本）开始的任务只在列表和事件里看得到。
 */
export const startedHere = new Set<number>()

/** 谁发起的：manual 手动开始（网页、接口），auto 常驻进程自己发起（定期，或存储位置状态变化时）。 */
export type TaskOrigin = 'manual' | 'auto'

export interface RunningTaskInfo {
  id: number
  task: MaintainTask
  origin: TaskOrigin
  /** 同种任务里它针对什么（继续修复、不等了直接删的存储位置名）；没有是 null。 */
  target: string | null
  startedAt: number
  /** 进度：已经处理的份数和总数（检查按副本、调和按 object、回收按待删除记录、淘汰按缓存副本、合并按腾出的 KiB）；total 为 0 表示还没有算出总数。 */
  done: number
  total: number
  cancellable: boolean
  cancelling: boolean
  /** 暂停着：在两份之间等着，继续之后接着做。 */
  paused: boolean
  /** 暂停已经生效（停在了两份之间）；要求暂停之后、手上那一份做完之前是 false。 */
  pauseReached: boolean
  /** 限速（每秒字节数），null 是不限。 */
  limit: number | null
  /** 已经读写的字节数。 */
  moved: number
}

/** 手动开始、排在同组的任务后面的任务。 */
export interface QueuedTaskInfo {
  id: number
  task: MaintainTask
  origin: TaskOrigin
  target: string | null
  queuedAt: number
}

export interface FinishedTaskInfo {
  id: number
  task: MaintainTask
  origin: TaskOrigin
  target: string | null
  startedAt: number
  finishedAt: number
  ok: boolean
  cancelled: boolean
  /** 常驻进程停止或意外退出时被中断（进行中的停下，排着的没有开始），不自动重做。 */
  interrupted: boolean
  /** 结果的一句话；失败时是原因。 */
  message: string
}

/** 上次做完的整体检查：前四个数按副本计，lostObjectCount 按 object 计。 */
export interface LastCheckInfo {
  at: number
  good: number
  corrupt: number
  missing: number
  unreachable: number
  lostObjectCount: number
  /** 这次检查做完修复时隔离的份数。 */
  quarantinedCount: number
  /** 读不到的副本所在的存储位置的名字。 */
  unreachableAt: string[]
}

/** 暂停了自动修复的一个存储位置：暂缓修复的副本里丢失和损坏的份数，最近一次发现其中的副本有问题的时间（毫秒）。 */
export interface RepairPauseInfo {
  location: string
  locationId: string
  missing: number
  corrupt: number
  foundAt: number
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
  /** 排着的任务，先交来的在前。 */
  queued: QueuedTaskInfo[]
  /** 最近结束的任务（记在元数据库里，重启后还在，最多留五百条），旧的在前。 */
  finished: FinishedTaskInfo[]
  scheduled: ScheduledTaskInfo[]
  /** 待删除表里的记录数，到期和没到期的都算。 */
  pendingDeleteCount: number
  lastCheck: LastCheckInfo | null
  /** 暂停了自动修复的存储位置。 */
  repairPaused: RepairPauseInfo[]
  /** 设了限速的任务种类：每秒最多读写的字节数。 */
  limits: { task: MaintainTask; bytesPerSec: number }[]
  /** 调和被暂停时副本不足的 object 数；没有暂停的调和时是 null。 */
  reconcilePausedShort: number | null
}

export const getTasks = () => get<TaskList>('/api/tasks')

/** 定期检查已经到期、还没开始时的说法。 */
export const PERIODIC_DUE = '已经到期：服务每分钟看一次，看到就开始（同组的检查类任务在进行时等它结束）'

/** 常驻进程定期做、现在没在做的任务：下次大约什么时候做。 */
export function nextRun(s: ScheduledTaskInfo, now: number): string {
  // 定期检查到期之后要等常驻进程下一次查看（每分钟一次），同组的检查类任务在进行时等它结束。
  if (s.nextAt <= now) return s.task === 'periodic-check' ? PERIODIC_DUE : '等同种任务结束后就做'
  return `下次${after(s.nextAt - now)}`
}

/** 概览里一种任务的一句话：在做的给进度（手动开始的注明），没在做的说下次什么时候做。 */
export function taskStateText(list: TaskList, task: MaintainTask, now: number): string {
  const r = list.running.find((t) => t.task === task)
  if (r) return `进行中${r.total > 0 ? ` ${Math.floor((r.done / r.total) * 100)}%` : ''}${r.origin === 'manual' ? '（手动开始）' : ''}`
  const s = list.scheduled.find((t) => t.task === task)
  return s ? `空闲 · ${nextRun(s, now)}` : '空闲'
}

/** 交来的任务：编号，是不是排在同组的任务后面，是不是并进了原来排着的那一次（这时编号是那一次的）。 */
export interface Submitted {
  id: number
  queued: boolean
  merged: boolean
}

/** 在后台开始一个任务，立刻返回；同组的任务在进行时排在它后面。 */
export const startTask = (task: MaintainTask) => post<Submitted>('/api/tasks/start', { task })

/** 不等宽限期，现在就删等着删除的旧数据（until：只删到期不晚于这个时间的，也就是列给用户看过的；name：只删这个存储位置上的），在后台进行，立刻返回。恢复后保护期间、它离线时失败。 */
export const deleteNow = (until: number, name?: string) => post<Submitted>('/api/reclaim/now', { until, name })

/** 继续修复一个暂停了自动修复的存储位置（按名字），在后台进行，立刻返回；它没有暂停时失败，检查之类同组的任务在进行时排在后面。 */
export const resumeRepair = (location: string) => post<Submitted>('/api/repair/resume', { location })

/** 同组：检查、定期检查、继续修复和读到损坏之后的核对同时只跑一个；别的每种自成一组。 */
export const taskGroup = (task: MaintainTask) => (['check', 'resume-repair', 'recheck', 'periodic-check'].includes(task) ? 'check' : task)

/** 要求一个进行中的任务停下，或者取消一个排着的任务；各种任务都能取消，在两份之间停下。 */
export const cancelTask = (id: number) => post('/api/tasks/cancel', { id })

/** 暂停或继续一个进行中的任务。 */
export const pauseTask = (id: number, paused: boolean) => post('/api/tasks/pause', paused ? { id, paused: 1 } : { id })

/** 暂停或继续所有进行中的任务。 */
export const pauseAllTasks = (paused: boolean) => post('/api/tasks/pause-all', paused ? { paused: 1 } : {})

/** 设置一种任务的限速（每秒字节数，null 是不限），记在文件系统的设置里。回收和对已有文件应用新文件规则不能限速。 */
export const setTaskLimit = (task: MaintainTask, bytesPerSec: number | null) => post('/api/tasks/limit', { task, bytes: bytesPerSec ?? 0 })

/** 能限速的任务：读写数据的（淘汰缓存在删之前要读出别的副本核对）。回收只删东西，对已有文件应用新文件规则只改标签，测速限了就测不出来。 */
export const limitable = (task: MaintainTask) => task !== 'reclaim' && task !== 'apply-rules' && task !== 'benchmark'

/** 常驻进程最近记下的后台事件（记在元数据库里，重启后还在，最多留五百条），一条一句话，带着记下的时间（毫秒），旧的在前。 */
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
  return post<{ deleted: number; files: number; bytes: number; kept: number }>('/api/quarantine/delete', q)
}

/** `/api/periodic-check` 的原样。周期都是毫秒，0 是不定期检查。 */
interface ApiPeriodic {
  setting: number | null
  builtin: number
  dueCount: number
  dueBytes: number
  offlineDueCount: number
  nextAt: number | null
  gap: number
  last: LastCheckInfo | null
}

function toPeriodic(p: ApiPeriodic): PeriodicCheckInfo {
  const l = p.last
  return {
    setting: p.setting == null ? null : toCheckEvery(p.setting),
    builtin: toCheckEvery(p.builtin),
    dueCount: p.dueCount,
    dueBytes: p.dueBytes,
    offlineDueCount: p.offlineDueCount,
    nextAt: p.nextAt,
    gap: p.gap,
    last: l && { at: l.at, good: l.good, corrupt: l.corrupt, missing: l.missing, unreachable: l.unreachable, lostObjects: l.lostObjectCount, quarantined: l.quarantinedCount },
  }
}

/** 定期检查：整个文件系统的周期、现在到期的副本、下一轮、上一轮的结果。 */
export const getPeriodic = async () => toPeriodic(await get<ApiPeriodic>('/api/periodic-check'))

/** 设置整个文件系统的定期检查周期；null 是去掉设置，用内置默认。 */
export const setPeriodic = async (setting: CheckEvery | null) =>
  toPeriodic(await post<ApiPeriodic>('/api/periodic-check', setting == null ? { builtin: true } : { every: checkEveryQuery(setting) }))

/** 解除恢复后保护，不等没查全的存储位置。恢复之后还没有做完过检查时服务端拒绝。 */
export const releaseRecoveryHold = () => post('/api/recovery-hold/release')
