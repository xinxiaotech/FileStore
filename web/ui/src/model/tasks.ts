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
  /** 这次检查新隔离的副本数：损坏或丢失、而 object 另有一份当下通过的副本，已自动修复。 */
  quarantinedNow: number
  /** 接入不上的副本所在的存储位置（离线或暂时读不出来）。 */
  unreachableLocations: string[]
}

/**
 * 一份被隔离的副本：修复时标为隔离，不再算数、读取不用，记录和文件留着，等用户确认后删除。
 * 丢失的副本没有文件，只有记录。
 */
export interface QuarantinedCopy {
  id: string
  location: string
  /** 所属 object 涉及的文件，取第一个；fileCount 是涉及的文件数。 */
  file: string
  fileCount: number
  objectId: string
  reason: 'corrupt' | 'missing'
  /** 占用的空间；丢失的副本没有文件，为 null。 */
  bytes: number | null
  /** 什么时候隔离的（毫秒时间戳）。 */
  at: number
  /**
   * 这个 object 补齐了没有：done 已在别处补了一份；waiting 等调和器补；
   * blocked 只有这个存储位置能放，要等删除被隔离的副本才能在这里补一份。
   */
  refill: 'done' | 'waiting' | 'blocked'
}

/** 一个存储位置一次出现大量丢失，自动修复暂停：多半是挂载或路径出了问题。 */
export interface RepairPause {
  location: string
  missing: number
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
  /** 现在被隔离、还没删除的副本（跨多次检查累积）。 */
  quarantined: QuarantinedCopy[]
  /** 暂停了自动修复的存储位置。 */
  repairPaused: RepairPause[]
  boost: BoostState
  orphans: OrphanRow[]
}
