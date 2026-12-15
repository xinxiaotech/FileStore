/** 设置页的数据形状。 */
export interface SettingsData {
  fs: { name: string; owner: string; uid: number | null; tileSize: string; version: number; createdAt: number }
  metadata: { path: string; size: number; integrity: string; lastBackup: number | null; backupTarget: string | null }
  access: { listen: string; auth: boolean; webdav: string | null }
  defaults: { reserve: string; offlineThreshold: string; notifyOffline: boolean }
  nodes: { name: string; role: string; subtree: string; status: string }[]
}
