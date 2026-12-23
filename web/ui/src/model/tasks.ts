import type { CheckEvery } from './location'
import type { Unread, WaitingAt } from './waiting'

/** 任务与维护页的数据形状。写着“后端还没有时不给”的字段留空（undefined）时，视图在那里标“未实现”。 */

export interface RunningTask {
  id: string
  name: string
  desc: string
  /** 做了百分之几；还不知道总数时为 null，只显示状态的那句话。 */
  percent: number | null
  state: string
  paused: boolean
  /** 要求了暂停，手上这一份还没做完、还没停住；后端还没有时不给（按已经停住说）。 */
  pausing?: boolean
  /** 能中途取消：在两份之间停下，停下时没有做了一半的事。 */
  cancellable?: boolean
  /** 已经要求取消，等它停下。 */
  cancelling?: boolean
  /** 能限速（读写数据的任务；回收只删东西）；不给时不显示“限速”。 */
  limitable?: boolean
}

/** 手动开始、排在同组的任务后面的任务：等它结束再开始，可以取消。 */
export interface QueuedTask {
  id: string
  name: string
  desc: string
  /** 等谁、什么时候交来的。 */
  state: string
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
}

/**
 * 一份被隔离的副本：修复时标为隔离，不再算数、读取不用，记录和文件留着，等用户确认后删除。
 * 丢失的副本没有文件，只有记录。
 */
export interface QuarantinedCopy {
  id: string
  location: string
  /** 所属 object 涉及的文件，取第一个；fileCount 是涉及的文件数。没有文件指向它时（例如用 blob 命令直接建的数据）为 null。 */
  file: string | null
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

/**
 * 被隔离的副本的合计。列表只给出一部分（最晚隔离的若干份）时，这里仍然是全部的；
 * 删除对话框也用它说明要删的那一批。
 */
export interface QuarantineSummary {
  count: number
  /** 文件占的空间；丢失的副本没有文件，不算。 */
  bytes: number
  /** 其中丢失的副本（只有记录）的份数。 */
  missing: number
  /** 其中要删除后才能在原处补一份的份数。 */
  blocked: number
  /** 各存储位置上的份数。 */
  byLocation: { location: string; count: number }[]
}

/** 按列出的副本算合计：全部都列出了时用。 */
export function summarize(copies: QuarantinedCopy[]): QuarantineSummary {
  const byLocation = new Map<string, number>()
  for (const q of copies) byLocation.set(q.location, (byLocation.get(q.location) ?? 0) + 1)
  return {
    count: copies.length,
    bytes: copies.reduce((n, q) => n + (q.bytes ?? 0), 0),
    missing: copies.filter((q) => q.reason === 'missing').length,
    blocked: copies.filter((q) => q.refill === 'blocked').length,
    byLocation: [...byLocation].map(([location, count]) => ({ location, count })),
  }
}

/**
 * 定期检查：常驻进程按轮核对最后核对时间早于周期的副本（从来没核对过的也算），做完自动修复。
 * 周期按存储位置自己的设置、文件系统级设置、内置默认逐层取；这里是文件系统级的。
 */
export interface PeriodicCheckInfo {
  /** 文件系统级设置；没有设置（用内置默认）时为 null。 */
  setting: CheckEvery | null
  builtin: CheckEvery
  /** 在线的存储位置上已经到期的副本：份数和大小，下一轮要读这么多。 */
  dueCount: number
  dueBytes: number
  /** 离线的存储位置上到期的份数：这一轮跳过，上线之后再查。 */
  offlineDueCount: number
  /** 下一轮大约什么时候（毫秒时间戳；已经过了表示到期了，等同组的任务结束或常驻进程下一次看）；没有要定期检查的副本时为 null。 */
  nextAt: number | null
  /** 两轮之间至少隔多久（毫秒）。 */
  gap: number
  /** 正在进行的一轮：已核对的份数和总数（总数还不知道时为 0）；没有在进行的一轮时不给。 */
  running?: { done: number; total: number }
  /** 上一轮做完的结果（按副本计；lostObjects 按 object 计，quarantined 是隔离的份数）；没有做完过是 null。 */
  last: { at: number; good: number; corrupt: number; missing: number; unreachable: number; lostObjects: number; quarantined: number } | null
}

/** 一个存储位置一次出现大量丢失，自动修复暂停：多半是挂载或路径出了问题。 */
export interface RepairPause {
  location: string
  /** 没有隔离的（暂缓修复的）副本里丢失和损坏的份数。 */
  missing: number
  corrupt: number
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
  /** 进行中的后台任务，包括常驻进程自己发起的；后端还没有时不给（排队数和空闲任务的状态也跟着不显示）。 */
  running?: RunningTask[]
  /** 排着的任务，先交来的在前。 */
  queued: QueuedTask[]
  /** 现在没在做的后台任务，各一句话（例如下次什么时候做）。 */
  idle: string[]
  /** 常驻进程最近记下的后台事件，一条一句话，旧的在前；不显示这一块时不给。 */
  events?: { at: number; text: string }[]
  /** 回收的预览和两个时限；后端还没有时不给。 */
  reclaim?: ReclaimPreview
  /** 上次完整性检查的结果；后端还没有时不给。 */
  check?: CheckResult
  /** 定期检查；后端还没有时不给。 */
  periodic?: PeriodicCheckInfo
  /** 现在被隔离、还没删除的副本（跨多次检查累积），晚隔离的在前；后端还没有时不给。可以只是其中一部分，这时要给 quarantineTotal。 */
  quarantined?: QuarantinedCopy[]
  /** 全部被隔离的副本的合计；不给时按 quarantined 算（它就是全部）。 */
  quarantineTotal?: QuarantineSummary
  /** 等存储位置上线才能删的副本；没有时是空的或者不给。 */
  waiting?: WaitingAt[]
  /** 其他副本读不出来，因而先留着的。 */
  unread?: Unread
  /** 暂停了自动修复的存储位置。 */
  repairPaused: RepairPause[]
  /** 恢复保护：元数据库恢复之后还没有查完全部存储位置；没有时不给。 */
  recoveryHold?: RecoveryHold
  /** 整体检查正在进行或排着。 */
  checking?: boolean
  /** 加速模式；后端还没有时不给。 */
  boost?: BoostState
  /** 孤儿与一致性检查的各类结果；后端还没有时不给。 */
  orphans?: OrphanRow[]
}

/** 恢复保护：元数据库从快照或备份恢复之后，整体检查查过全部存储位置之前，不删除任何 object 文件、不移除任何副本。 */
export interface RecoveryHold {
  /** 恢复的时间（毫秒）。 */
  since: number
  origin: 'snapshot' | 'backup'
  /** 快照取于什么时候（毫秒）；从备份恢复的不知道，是 null。 */
  dataAt: number | null
  /** 恢复之后做完过的整体检查的时间；还没有做完过是 null。 */
  checkedAt: number | null
  /** 那次检查没查全的存储位置（没有接入、离线，或者有副本读不出来）。 */
  missing: string[]
}
