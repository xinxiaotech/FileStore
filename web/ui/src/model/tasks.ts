/** 任务与维护页的数据形状。写着“后端还没有时不给”的字段留空（undefined）时，视图在那里标“未实现”。 */

export interface RunningTask {
  id: string
  name: string
  desc: string
  /** 做了百分之几；这种任务不报进度时为 null，只显示状态的那句话。 */
  percent: number | null
  state: string
  paused: boolean
  /** 能中途取消：现在只有完整性检查能，它在两份副本之间停下。 */
  cancellable?: boolean
  /** 已经要求取消，等它停下。 */
  cancelling?: boolean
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
  /** 丢失的 object 涉及的文件路径；后端还没有时不给。 */
  lostFiles?: string[]
  /** 上次做完的检查是什么时候（毫秒时间戳）；没有做完过是 null，这时上面几个数不显示。中途取消的检查不算。 */
  at: number | null
  /** 这次检查新隔离的副本数：损坏或丢失、而 object 另有一份当下通过的副本，已自动修复。 */
  quarantinedNow: number
  /** 接入不上的副本所在的存储位置（离线或暂时读不出来）。 */
  unreachableLocations: string[]
  /** 自动修复后端还没有时为 false：检查只报告，不隔离也不补。后端补上后去掉。 */
  autoRepair?: false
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

/** 可以在页面上手动执行的维护操作。 */
export type MaintainAction = 'replan' | 'compact' | 'reclaim' | 'shorten-grace' | 'check' | 'orphans'

export interface TasksData {
  /** 进行中的后台任务；后端还没有时不给（排队数和空闲任务的状态也跟着不显示）。 */
  running?: RunningTask[]
  /** 只列得出在页面上手动开始的任务：常驻进程自己做的调和、排空、整理还看不到进度。后端补上后去掉。 */
  manualOnly?: true
  queued: number
  idle: string[]
  /** 常驻进程最近记下的后台事件，一条一句话，旧的在前；不显示这一块时不给。 */
  events?: { at: number; text: string }[]
  /** 回收的预览和两个时限；后端还没有时不给。 */
  reclaim?: ReclaimPreview
  /** 上次完整性检查的结果；后端还没有时不给。 */
  check?: CheckResult
  /** 现在被隔离、还没删除的副本（跨多次检查累积）；后端还没有时不给。 */
  quarantined?: QuarantinedCopy[]
  /** 暂停了自动修复的存储位置。 */
  repairPaused: RepairPause[]
  /** 加速模式；后端还没有时不给。 */
  boost?: BoostState
  /** 孤儿与一致性检查的各类结果；后端还没有时不给。 */
  orphans?: OrphanRow[]
}
