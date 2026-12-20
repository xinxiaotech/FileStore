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
  graceHours: number
  rows: { what: string; itemCount: number; bytes: number }[]
  /** 因为位置离线而暂时无法处理的待删除项。 */
  blocked: { location: string; itemCount: number } | null
}

export interface CheckResult {
  good: number
  corrupt: number
  lost: number
  unreachable: number
  /** 上次检查是什么时候（毫秒时间戳）。 */
  at: number | null
  repairable: number
  unreachableLocation: string | null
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
