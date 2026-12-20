/** 文件页的数据形状。 */
import type { BlobStructure } from './structure'

/** 一个文件或目录的副本状况，用于列表里的标签。 */
export type Health =
  /** 已达成。unavailable：其中有几份在离线或需要处理的存储位置上，暂时读不到（已达成但部分暂不可用）。 */
  | { state: 'ok'; have: number; need: number; unavailable?: number }
  | { state: 'partial'; have: number; need: number; repairing: boolean }
  | { state: 'unreadable' }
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
  health: Health
}

export interface PlacementRow {
  requirement: string
  need: number
  have: number
  online: number
  /** 在线数不足的原因，例如“暂不可用”。 */
  onlineNote?: string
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
}

export interface ReplicaRow {
  location: string
  /** persistent：满足某条要求的持久副本；cache：缓存副本。 */
  role: 'persistent' | 'cache'
  status: 'online' | 'offline' | 'needs-action'
  note: string
}

/** 一条文件标签和它的来源。 */
export interface FileLabel {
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
  placement: PlacementRow[]
  /** 没有就不显示。 */
  minCopies?: MinCopiesRow
  replicas: ReplicaRow[]
  /** 文件标签。 */
  labels: FileLabel[]
  /** 策略五部分各自的生效值和来源。 */
  policy: PolicySource[]
  owner: string
  mode: string
  /** 存储结构（高级）：tile、slice、object。目录没有。 */
  structure?: BlobStructure
}

/** 某个目录里有数据只在离线的存储位置上。 */
export interface OfflineNotice {
  dir: string
  fileCount: number
  location: string
}
