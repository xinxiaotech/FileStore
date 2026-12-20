/** 任务与维护页的数据形状。 */

export interface RunningTask {
  id: string
  name: string
  desc: string
  percent: number
  state: string
  paused: boolean
}

export interface ReclaimPreview {
  /** 宽限期：保护还持有旧元数据的读者。 */
  graceMinutes: number
  /** 租约：保护进行中的写入和复制，由操作自己续期。 */
  leaseMinutes: number
  /** itemCount、bytes 是已到期的；notDue 是还没到期、这次会排除的记录数。 */
  rows: { what: string; itemCount: number; bytes: number; notDue: number }[]
  /** 因为存储位置离线而暂时无法处理的待删除项。 */
  blocked: { location: string; itemCount: number } | null
}

/** 上次完整性检查：前四项按副本计（好、损坏、丢失、接入不上），lostObjects 按 object 计。 */
export interface CheckResult {
  good: number
  corrupt: number
  missing: number
  unreachable: number
  /** 没有任何好副本、也没有接入不上的副本的 object：数据已无法找回。 */
  lostObjects: number
  /** 丢失的 object 涉及的文件路径。 */
  lostFiles: string[]
  /** 上次检查是什么时候（毫秒时间戳）。 */
  at: number | null
  /** 损坏或丢失的副本里，这个 object 另有一份好副本、因而可以修复的。 */
  repairable: number
  /** 接入不上的副本所在的存储位置（离线或暂时读不出来）。 */
  unreachableLocations: string[]
}

export type BoostLevel = 'none' | 'delay' | 'memory'

export interface BoostState {
  level: BoostLevel
  /** 加速的范围。按挂载、按进程还是按目录还没有定，暂为 null。 */
  scope: string | null
  timeLimit: string
  cap: string
  dirtyBytes: number
  window: string
}

export interface OrphanRow {
  kind: string
  found: number | null
  handling: string
}

export interface TasksData {
  running: RunningTask[]
  queued: number
  idle: string[]
  reclaim: ReclaimPreview
  check: CheckResult
  boost: BoostState
  orphans: OrphanRow[]
}
