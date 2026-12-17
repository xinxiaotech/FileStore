/** 文件页的数据形状。 */
import type { BlobStructure } from './structure'

/** 一个文件或目录的副本状况，用于列表里的标签。 */
export type Health =
  | { state: 'ok'; have: number; need: number }
  | { state: 'partial'; have: number; need: number; repairing: boolean }
  | { state: 'unreadable' }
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
}

export interface ReplicaRow {
  location: string
  /** persistent：满足某条要求的持久副本；cache：缓存副本。 */
  role: 'persistent' | 'cache'
  status: 'online' | 'offline' | 'needs-action'
  note: string
}

export interface FileDetail {
  name: string
  path: string
  size: number
  placement: PlacementRow[]
  replicas: ReplicaRow[]
  policySource: string
  manualOverride: string | null
  owner: string
  mode: string
  checksum: string
  /** 存储结构（高级）：tile、slice、object。目录没有。 */
  structure?: BlobStructure
}

/** 某个目录里有数据只在离线的存储位置上。 */
export interface OfflineNotice {
  dir: string
  files: number
  location: string
}
