import type { FileDetail, FileEntry, OfflineNotice } from '../model/files'

const MiB = 1024 ** 2
const t = Date.UTC(2024, 9, 3)
const dir = (name: string, health: FileEntry['health'], mtime = t): FileEntry => ({ name, kind: 'dir', size: null, mtime, health })
const file = (name: string, size: number, health: FileEntry['health']): FileEntry => ({ name, kind: 'file', size, mtime: t, health })

export const photos2024: FileEntry[] = [
  dir('2023', { state: 'ok', have: 2, need: 2 }),
  dir('2024', { state: 'partial', have: 1, need: 2, repairing: true }),
  dir('原片', { state: 'offline-dir' }),
  file('IMG_2041.CR3', 31.4 * MiB, { state: 'ok', have: 2, need: 2 }),
  file('IMG_2042.CR3', 29.8 * MiB, { state: 'partial', have: 1, need: 2, repairing: true }),
  file('IMG_2043.CR3', 30.2 * MiB, { state: 'unreadable' }),
  file('IMG_2044.CR3', 28.1 * MiB, { state: 'ok', have: 2, need: 2 }),
  file('旅行日志.md', 12 * 1024, { state: 'cache-only' }),
  file('全景.jpg', 86.7 * MiB, { state: 'ok', have: 2, need: 2 }),
]

export const offlineNotice: OfflineNotice = { dir: '原片', files: 612, location: '外置盘 WD-8T' }

export const detailOk: FileDetail = {
  name: 'IMG_2041.CR3',
  path: '/照片/2024/IMG_2041.CR3',
  size: 31.4 * MiB,
  placement: [
    { requirement: '2 of media=hdd，分散于 disk', need: 2, have: 2, online: 2 },
    { requirement: '1 of media=cloud', need: 1, have: 1, online: 0, onlineNote: '暂不可用' },
  ],
  replicas: [
    { location: '外置盘 Seagate-4T', role: 'persistent', status: 'online', note: '持久 · 校验 3 天前' },
    { location: '外置盘 WD-8T', role: 'persistent', status: 'offline', note: '持久 · 离线' },
    { location: '内置 SSD', role: 'cache', status: 'online', note: '读缓存 · 12 天后到期' },
    { location: '网盘', role: 'persistent', status: 'needs-action', note: '持久 · 需要登录' },
  ],
  policySource: '规则“照片”（#1）',
  manualOverride: null,
  owner: 'user',
  mode: '0644',
  checksum: 'CRC32 通过',
}
