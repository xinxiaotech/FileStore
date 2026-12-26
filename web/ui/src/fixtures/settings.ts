import type { ServiceInfo, SettingsData, SnapshotInfo } from '../model/settings'
import { NOW } from './locations'

const H = 3600_000
const FS_ID = '3f9c2a1b7d4e5f60718293a4b5c6d7e8'
const snapName = (at: number) => `fs-${FS_ID}-00000212-${new Date(at).toISOString().replace(/[-:.]/g, '')}-39845888-1a2b3c4d.db`

/** 元数据库快照：每 6 小时，三个存储位置里一个只读、一个放成了、一个这次写不进去。 */
export const snapshotInfo: SnapshotInfo = {
  every: 6 * H,
  everyBuiltin: true,
  keep: 8,
  keepBuiltin: true,
  fsId: FS_ID,
  last: {
    at: NOW - 2 * H,
    name: snapName(NOW - 2 * H),
    size: 38 * 1024 ** 2,
    written: ['ssd-1', 'nas-share'],
    skipped: [{ location: 'archive', reason: '只读' }],
    failed: [{ location: 'usb-a', reason: '空间不足' }],
    pruned: 2,
    newer: [],
    cancelled: false,
    error: null,
  },
  lastOk: NOW - 2 * H,
  next: NOW + 4 * H,
  running: false,
  locations: [
    { location: 'archive', count: 8, newest: NOW - 9 * 24 * H, error: null },
    { location: 'nas-share', count: 8, newest: NOW - 2 * H, error: null },
    { location: 'ssd-1', count: 8, newest: NOW - 2 * H, error: null },
    { location: 'usb-a', count: 3, newest: NOW - 26 * H, error: null },
  ],
}

/** 上一次一份也没放成（存储位置都离线），之前成功过一次。 */
export const snapshotFailed: SnapshotInfo = {
  ...snapshotInfo,
  last: { ...snapshotInfo.last!, at: NOW - 20 * 60_000, written: [], skipped: [{ location: 'ssd-1', reason: '离线' }, { location: 'nas-share', reason: '离线' }], failed: [{ location: 'usb-a', reason: '存储位置不可用' }], pruned: 0 },
  lastOk: NOW - 3 * 24 * H,
  next: NOW + 40 * 60_000,
  locations: snapshotInfo.locations.map((l) => (l.location === 'archive' ? l : { ...l, count: 0, newest: null, error: '存储位置不可用' })),
}

/** 关掉了定期做，上一次手动做的又没放成：不会自己再试。 */
export const snapshotOffFailed: SnapshotInfo = { ...snapshotFailed, every: null, everyBuiltin: false, next: null }

/** 放到第一个存储位置之前就取消了。 */
export const snapshotCancelled: SnapshotInfo = {
  ...snapshotInfo,
  last: { ...snapshotInfo.last!, at: NOW - 5 * 60_000, name: '', written: [], skipped: [], failed: [], pruned: 0, cancelled: true },
  lastOk: NOW - 8 * H,
  next: NOW + 55 * 60_000,
}

/** 间隔是默认的，但还没有存储位置：没有地方放。 */
export const snapshotNoLocation: SnapshotInfo = { ...snapshotInfo, last: null, lastOk: null, next: null, locations: [] }

/** 从快照恢复之后：存储位置上还有恢复之前取的、序号更大的快照。 */
export const snapshotNewerThere: SnapshotInfo = { ...snapshotInfo, last: { ...snapshotInfo.last!, newer: [{ location: 'archive', count: 3 }] } }

/** 刚创建，还没做过快照；间隔改成了不定期做、保留 3 份。 */
export const snapshotNever: SnapshotInfo = { ...snapshotInfo, every: null, everyBuiltin: false, keep: 3, keepBuiltin: false, last: null, lastOk: null, next: null, locations: [] }

/** 登录后自动启动。 */
export const serviceAtLogin: ServiceInfo & { state: 'registered' } = {
  state: 'registered',
  boot: false,
  place: '/home/user/.config/systemd/user/filestore.service',
  log: 'journalctl --user -u filestore',
  listen: '127.0.0.1:8080',
  bootCommand: 'filestore --db /home/user/.local/share/filestore/fs.db service install --boot --listen 127.0.0.1:8080',
  missingProgram: null,
  otherDb: null,
}

/** 开机就启动。 */
export const serviceAtBoot: ServiceInfo = { ...serviceAtLogin, boot: true, bootCommand: null }

export const serviceUnsupported: ServiceInfo = {
  state: 'unsupported',
  reason: '这里连不上 systemd（容器里通常没有它，由别的系统服务运行的也连不上用户的）。要自动启动，用运行 FileStore 的那个办法来设，例如容器的重启策略',
}

export const settingsData: SettingsData = {
  fs: { name: '家庭库', rootOwner: { uid: 1000, gid: 1000, user: 'user', group: 'user' }, tileSize: '64 MiB', version: 5, createdAt: Date.UTC(2026, 9, 2) },
  metadata: { path: '~/.local/share/filestore/fs.db', size: 38 * 1024 ** 2, integrity: '通过', backup: { last: NOW - 6 * 24 * 3600_000, target: '/mnt/backup/fs.db.bak' } },
  snapshot: snapshotInfo,
  access: { listen: '127.0.0.1:8080', auth: false, webdav: 'http://127.0.0.1:8080/dav/' },
  service: { state: 'not-registered' },
  defaults: { checkValidFor: { value: 1, unit: 'day' }, compression: true, reserve: { size: { value: 20, unit: 'GiB' }, percent: null }, offlineThreshold: { failures: 5, seconds: 30 }, notifyOffline: true },
  builtinReserve: { size: { value: 1, unit: 'GiB' }, percent: null },
  nodes: [
    { name: 'nas-home（本机）', role: '服务', subtree: '全部', status: '在线' },
    { name: 'node-2', role: '薄客户端', subtree: '/卷/ci', status: '—' },
    { name: 'node-3', role: '薄客户端', subtree: '/卷/db', status: '—' },
  ],
}

/** 设置了登录，监听在非本机地址。 */
export const settingsRemote: SettingsData = { ...settingsData, access: { listen: '0.0.0.0:8080', auth: true, webdav: 'https://nas.example/dav/' }, service: serviceAtBoot, metadata: { ...settingsData.metadata, backup: { last: NOW - 3600_000, target: '/mnt/backup/fs.db.bak' } }, snapshot: snapshotFailed }

/** 刚创建、没有起名字、从未备份。 */
export const settingsUnnamed: SettingsData = { ...settingsData, fs: { ...settingsData.fs, name: '', rootOwner: { uid: 1000, gid: 1000, user: null, group: null } }, metadata: { ...settingsData.metadata, backup: { last: null, target: null } }, snapshot: snapshotNever, access: { ...settingsData.access, webdav: null } }
