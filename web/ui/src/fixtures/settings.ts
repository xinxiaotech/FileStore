import type { SettingsData } from '../model/settings'
import { NOW } from './locations'

export const settingsData: SettingsData = {
  fs: { name: '家庭库', owner: 'user', uid: 1000, tileSize: '64 MiB', version: 5, createdAt: Date.UTC(2026, 9, 2) },
  metadata: { path: '~/.local/share/filestore/fs.db', size: 38 * 1024 ** 2, integrity: '通过', backup: { last: NOW - 6 * 24 * 3600_000, target: '/mnt/backup/fs.db.bak' } },
  access: { listen: '127.0.0.1:8080', auth: false, webdav: 'http://127.0.0.1:8080/dav/' },
  defaults: { reserve: { size: { value: 20, unit: 'GiB' }, percent: null }, offlineThreshold: { failures: 5, seconds: 30 }, notifyOffline: true },
  builtinReserve: { size: { value: 1, unit: 'GiB' }, percent: null },
  nodes: [
    { name: 'nas-home（本机）', role: '常驻进程', subtree: '全部', status: '在线' },
    { name: 'node-2', role: '薄客户端', subtree: '/卷/ci', status: '—' },
    { name: 'node-3', role: '薄客户端', subtree: '/卷/db', status: '—' },
  ],
}

/** 设置了登录，监听在非本机地址。 */
export const settingsRemote: SettingsData = { ...settingsData, access: { listen: '0.0.0.0:8080', auth: true, webdav: 'https://nas.example/dav/' }, metadata: { ...settingsData.metadata, backup: { last: NOW - 3600_000, target: '/mnt/backup/fs.db.bak' } } }

/** 刚创建、没有起名字、从未备份。 */
export const settingsUnnamed: SettingsData = { ...settingsData, fs: { ...settingsData.fs, name: '', owner: '1000:1000', uid: null }, metadata: { ...settingsData.metadata, backup: { last: null, target: null } }, access: { ...settingsData.access, webdav: null } }
