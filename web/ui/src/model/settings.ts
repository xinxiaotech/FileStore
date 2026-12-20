import type { Reserve } from './units'

/** 全局默认：存储位置自己没设置时用的值。 */
export interface SettingsDefaults {
  /** null：全局没设置，用内置默认（一个小的固定值，不是零）。 */
  reserve: Reserve | null
  /** 连续失败几次、且持续几秒，两个都满足才判定离线。 */
  offlineThreshold: { failures: number | null; seconds: number | null }
  notifyOffline: boolean
}

/** 设置页的数据形状。 */
export interface SettingsData {
  fs: { name: string; owner: string; uid: number | null; tileSize: string; version: number; createdAt: number }
  metadata: { path: string; size: number; integrity: string; lastBackup: number | null; backupTarget: string | null }
  access: { listen: string; auth: boolean; webdav: string | null }
  /** 全局默认现在保存着的值；页面上正在改的在 SettingsDefaults 表单里。 */
  defaults: SettingsDefaults
  nodes: { name: string; role: string; subtree: string; status: string }[]
}
