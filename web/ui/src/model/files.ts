/** 文件页的数据形状。 */
import type { BlobStructure } from './structure'

/** 一个文件或目录的副本状况，用于列表里的标签。 */
export type Health =
  /** 已达成。unavailable：其中有几份在离线或需要处理的存储位置上，暂时读不到（已达成但部分暂不可用）。namesRemoved：有条目点名的存储位置已经移除，另外提示去改掉（未达成的也一样）。 */
  | { state: 'ok'; have: number; need: number; unavailable?: number; namesRemoved?: boolean }
  /** 未达成。 */
  | { state: 'partial'; have: number; need: number; repairing: boolean; namesRemoved?: boolean }
  | { state: 'unreadable' }
  /** 有内容的副本完好、却解不开：读不出来，等存储位置上线也没有用。 */
  | { state: 'undecodable' }
  /** 一部分 object 的副本都在离线或需要处理的存储位置上：文件的状态按最差的 object 算。 */
  | { state: 'partly-unreadable' }
  | { state: 'cache-only' }
  | { state: 'unmet-dir' }
  | { state: 'offline-dir' }

export interface FileEntry {
  name: string
  kind: 'dir' | 'file'
  size: number | null
  mtime: number
  /** 副本状况；后端还没有时不给。 */
  health?: Health
}

/** 列表的筛选：按名字搜索、只看有问题的。 */
export interface FileFilter {
  query: string
  problemsOnly: boolean
}

/** 副本状况算不算有问题：没达成、读不到、还没有持久副本，或者已达成但有几份暂不可用。 */
export const isProblem = (h: Health) => h.state !== 'ok' || !!h.unavailable

/** 按筛选留下列表项：名字里含搜索词（不分大小写）；只看有问题的时，还不知道副本状况的不算。 */
export function filterEntries<T extends FileEntry>(entries: T[], f: FileFilter): T[] {
  const q = f.query.trim().toLowerCase()
  return entries.filter((e) => (!q || e.name.toLowerCase().includes(q)) && (!f.problemsOnly || (e.health != null && isProblem(e.health))))
}

export interface PlacementRow {
  requirement: string
  need: number
  have: number
  online: number
  /** 在线数不足的原因，例如“暂不可用”。 */
  onlineNote?: string
  /** 条目点名的存储位置里有几个已经移除：和达没达成分开说，提示改掉副本要求。没有时不给。 */
  removed?: number
  /** 有符合条件的存储位置缺少分散用的标签键时的提示，例如“网盘 没有 disk 标签，各算一份”。 */
  missingKey?: string
}

/** 保底份数的状况：按计数键去重后现有几份，持久副本和缓存副本都算。 */
export interface MinCopiesRow {
  /** 例如“2 份，按 disk 计”。 */
  text: string
  need: number
  have: number
  /** have 里有几份是缓存副本。 */
  cached: number
  /** 有存储位置缺少计数键时的提示，例如“网盘 没有 disk 标签，各算一份”。 */
  missingKey?: string
  /** 有副本临时放在备用存储位置上时：为什么，什么时候淘汰。没有就不给。 */
  fallbackNote?: string
}

export interface ReplicaRow {
  location: string
  /** persistent：满足某条要求的持久副本；cache：缓存副本；fallback：备用副本（凑不够保底份数时临时放在备用存储位置上的缓存副本）。 */
  role: 'persistent' | 'cache' | 'fallback'
  status: 'online' | 'offline' | 'needs-action'
  note: string
}

/** 一条文件标签和它的来源。 */
export interface FileTag {
  key: string
  /** 可以为空：只做标记。 */
  value: string
  /** 是新文件规则打的，还是别的途径（界面、命令行、挂载、用户的程序）。 */
  byRule: boolean
  /** 规则打的：规则设在哪个目录；否则是写入的一方自报的名字，可以为空。 */
  sourceName: string
  /** 从哪里写入的；规则打的为空。 */
  entry: '挂载' | '网页' | '命令行' | '接口' | ''
  time: number
  /** 写入的一方留的说明，可以为空。 */
  note: string
  /** 打这个标签的规则已被删除；标签保留，sourceName 仍是规则原来设在的目录。 */
  ruleDeleted?: boolean
  /** 打这个标签的规则还在，但它设在的目录已被删除（规则已失效）；sourceName 是那个目录最后的路径。 */
  ruleOrphaned?: boolean
}

/** 策略的一个部分现在用的值，以及它来自哪里。 */
export interface PolicySource {
  part: '预期位置' | '保底份数' | '读策略' | '写策略' | '存储形态'
  value: string
  /** 例如“绑定 2：重要度=高”“文件系统级设置”“内置默认”。 */
  from: string
}

export interface FileDetail {
  name: string
  path: string
  size: number
  /** 放置状态；后端还没有时不给。 */
  placement?: PlacementRow[]
  /** 没有就不显示。 */
  minCopies?: MinCopiesRow
  /** 副本所在的存储位置；后端还没有时不给。 */
  replicas?: ReplicaRow[]
  /** 文件标签；后端还没有时不给。 */
  fileTags?: FileTag[]
  /** 策略五部分各自的生效值和来源；后端还没有时不给。 */
  policy?: PolicySource[]
  /** 所有者的名字；后端还没有时不给。 */
  owner?: string
  /** 权限位，写成“0644”。 */
  mode: string
  /** 存储结构（高级）：tile、slice、object；后端还没有时不给。 */
  structure?: BlobStructure
}

/** 某个目录里有数据只在离线的存储位置上。 */
export interface OfflineNotice {
  dir: string
  fileCount: number
  location: string
}
