import type { Account } from './account'
import type { Duration, Reserve } from './units'

/** 整个文件系统的设置：存储位置自己没设置时用的值。 */
export interface SettingsDefaults {
  /** null：整个文件系统没设置，用内置默认（一个小的固定值，不是零）。 */
  reserve: Reserve | null
  /** 核对有效期：删一份副本之前要确认别的副本完好，最近这么久之内核对过的不再重读；0 是每次都重读。 */
  checkValidFor: Duration
  /** 以后写入的数据先试着压缩，省得多才压着存。 */
  compression: boolean
  /** 连续失败几次、且持续几秒，两个都满足才判定离线。后端还没有时不给。 */
  offlineThreshold?: { failures: number | null; seconds: number | null }
  /** 离线时是否通知。后端还没有时不给。 */
  notifyOffline?: boolean
}

/** 一次元数据库快照的结果。 */
export interface SnapshotResult {
  /** 取快照的时间（毫秒）。 */
  at: number
  /** 快照的名字（存储位置的快照区里的文件名）；没取成时是空串。 */
  name: string
  size: number
  /** 放成了的存储位置。 */
  written: string[]
  /** 那里最新的一份之后元数据库没有变过、不用再放的，和经过网络、这一天里放过的存储位置。 */
  unchanged?: string[]
  recent?: string[]
  /** 按规则跳过的存储位置和原因（只读、排空中、下线、离线、放不下、驱动没有快照区）。 */
  skipped: { location: string; reason: string }[]
  /** 试了没放成的存储位置和原因。 */
  failed: { location: string; reason: string }[]
  /** 清理掉的更早的快照份数。 */
  pruned: number
  /** 有序号更大的快照（取自恢复元数据库之前，或者另一份拷贝）的存储位置和份数：不清理。 */
  newer: { location: string; count: number }[]
  cancelled: boolean
  /** 快照本身没取成的原因。 */
  error: string | null
}

/** 元数据库快照：设置、最近的结果、各存储位置上有几份。 */
export interface SnapshotInfo {
  /** 间隔（毫秒）；null 是不定期做。 */
  every: number | null
  everyBuiltin: boolean
  /** 每个存储位置留几份。 */
  keep: number
  keepBuiltin: boolean
  fsId: string
  /** 最近一次（可能没成）；从来没做过是 null。 */
  last: SnapshotResult | null
  /** 最近一次成功（至少放成一份）的时间；没有是 null。 */
  lastOk: number | null
  /** 下一次定期做的时间；不定期做时、还没有存储位置时是 null，已经到期时不晚于现在。 */
  next: number | null
  /** 正在做（或者排着）。 */
  running: boolean
  /** 各存储位置上这个文件系统的快照：份数和最新一份的时间；读不出时 error 是原因。 */
  locations: { location: string; count: number; newest: number | null; error: string | null }[]
}

/** 服务有没有登记给操作系统、由它自动启动。 */
export type ServiceInfo =
  | {
      state: 'registered'
      /** 开机就启动，不等登录。 */
      boot: boolean
      /** 登记在哪里；日志在哪里（文件，或者看日志的命令）。 */
      place: string
      log: string
      /** 自动启动时监听的地址，和正在运行的可能不一样。 */
      listen: string
      /** 改成开机就启动要运行的命令；不能改或已经是时为 null。 */
      bootCommand: string | null
      /** 登记的程序不在了时，它原来的路径。 */
      missingProgram: string | null
      /** 登记的是另一个文件系统时，它的元数据库。 */
      otherDb: string | null
    }
  | { state: 'not-registered' }
  /** 在这里登记不了 / 看不出来有没有登记：原因。 */
  | { state: 'unsupported'; reason: string }
  | { state: 'unknown'; reason: string }

/** 停止之后会不会自己再启动，照登记的情况说。 */
export function afterStop(s: ServiceInfo | undefined): string {
  if (s?.state === 'registered' && !s.otherDb) {
    if (s.missingProgram) return '登记了自动启动，但登记的程序不在了，不会自己再启动。'
    return `停止后不会马上再启动；${s.boot ? '下次开机时' : '下次登录后'}会自动启动。`
  }
  if (s?.state === 'registered' || s?.state === 'not-registered') return '没有给它登记自动启动：除非你另外设了别的办法，停止后不会自己再启动，重启电脑后也不会。'
  if (s?.state === 'unsupported') return '停止后会不会再启动，由运行它的办法决定，例如容器的重启策略。'
  return '看不出它有没有登记自动启动，停止后可能会在下次登录或开机时启动。'
}

/** 设置页的数据形状。写着“后端还没有时不给”的字段留空（undefined）时，视图在那里标“未实现”。 */
export interface SettingsData {
  fs: {
    /** 文件系统名称；没起过名字时是空串。 */
    name: string
    /** 根目录的 uid、gid；取不到时为 null。 */
    rootOwner: Account | null
    tileSize: string
    version: number
    /** 创建时间（毫秒）；较早创建的文件系统没有记，为 null。 */
    createdAt: number | null
  }
  /**
   * size：元数据库文件的大小，取不到时为 null。integrity：检查元数据库的结果，后端还没有时不给。
   * backup：上次备份的时间（null 是从未备份）和备份到哪里；后端还没有记录备份时整个不给。
   */
  metadata: { path: string; size: number | null; integrity?: string; backup?: { last: number | null; target: string | null } }
  /** 元数据库快照；后端还没有时不给。读的时候出错时是 { error }。 */
  snapshot?: SnapshotInfo | { error: string }
  access: { listen: string; auth: boolean; webdav: string | null }
  /** 自动启动的登记；还没有读到时不给。 */
  service?: ServiceInfo
  /** 整个文件系统的设置现在保存着的值；页面上正在改的在 SettingsDefaults 表单里。后端还没有时不给。 */
  defaults?: SettingsDefaults
  /** 读整个文件系统的设置失败时的原因；这时 defaults 不给，卡片上说明读不到，不当成没实现。 */
  defaultsError?: string
  /** 内置默认的保留空间；后端还没有时不给。 */
  builtinReserve?: Reserve
  /** 多机访问的节点；后端还没有时不给。 */
  nodes?: { name: string; role: string; subtree: string; status: string }[]
}

/** 元数据库快照的概况：间隔（null 是不定期做）和最近一次成功的时间。 */
export interface SnapshotBrief {
  every: number | null
  lastOk: number | null
}

/** 快照够不够新：没有是 bad；比间隔的两倍（至少一天，不定期做时三天）还久是 warn。 */
export function snapshotLevel(s: SnapshotBrief, now: number): 'ok' | 'warn' | 'bad' {
  if (s.lastOk == null) return 'bad'
  const day = 24 * 3600_000
  return now - s.lastOk > (s.every == null ? 3 * day : Math.max(2 * s.every, day)) ? 'warn' : 'ok'
}
