import type { FileDetail, FileEntry, Health, OfflineNotice } from '../model/files'

/** 示意数据里各部分都有；真实界面里后端还没有的部分会缺（那里标“未实现”）。 */
export type FullEntry = FileEntry & { health: Health }
export type FullDetail = FileDetail & Required<Pick<FileDetail, 'placement' | 'replicas' | 'fileTags' | 'policy' | 'owner'>>

const MiB = 1024 ** 2
const t = Date.UTC(2024, 9, 3)
const dir = (name: string, health: Health, mtime = t): FullEntry => ({ name, kind: 'dir', size: null, mtime, health })
const file = (name: string, size: number, health: Health): FullEntry => ({ name, kind: 'file', size, mtime: t, health })

export const photos2024: FullEntry[] = [
  dir('春节', { state: 'ok', have: 2, need: 2 }),
  dir('旅行', { state: 'partial', have: 1, need: 2, repairing: true }),
  dir('原片', { state: 'offline-dir' }),
  file('IMG_2041.CR3', 31.4 * MiB, { state: 'ok', have: 3, need: 3, unavailable: 2 }),
  file('IMG_2042.CR3', 29.8 * MiB, { state: 'partial', have: 1, need: 2, repairing: true }),
  file('IMG_2043.CR3', 30.2 * MiB, { state: 'unreadable' }),
  file('旧笔记.txt', 30 * 1024, { state: 'undecodable' }),
  file('IMG_2044.CR3', 28.1 * MiB, { state: 'ok', have: 2, need: 2, unavailable: 1 }),
  // WD-8T 离线时写入的：第二份放在备用存储位置上。
  file('IMG_2045.CR3', 30.6 * MiB, { state: 'partial', have: 1, need: 2, repairing: false }),
  // 手动加了“用途=录制”，按第 4 条绑定只写写缓存，持久副本还在复制。
  file('vlog 12-14.mp4', 1.2 * 1024 * MiB, { state: 'cache-only' }),
  file('全景.jpg', 86.7 * MiB, { state: 'partly-unreadable' }),
]

export const offlineNotice: OfflineNotice = { dir: '原片', fileCount: 611, location: '外置盘 WD-8T' }

export const detailOk: FullDetail = {
  name: 'IMG_2041.CR3',
  path: '/照片/2024/IMG_2041.CR3',
  size: 31.4 * MiB,
  placement: [
    { requirement: '2 份，放在 media=hdd，disk 相同的至多一份', need: 2, have: 2, online: 1, onlineNote: '1 份暂不可用' },
    { requirement: '1 份，放在 media=cloud', need: 1, have: 1, online: 0, onlineNote: '网盘需要处理' },
  ],
  minCopies: { text: '2 份，按 disk 计', need: 2, have: 4, cached: 1, missingKey: '网盘没有 disk 标签，单独算一份。' },
  replicas: [
    { location: '外置盘 Seagate-4T', role: 'persistent', status: 'online', note: '持久' },
    { location: '外置盘 WD-8T', role: 'persistent', status: 'offline', note: '持久 · 离线 3 天' },
    { location: '网盘', role: 'persistent', status: 'needs-action', note: '持久 · 网盘需要处理 2 小时，暂时读不到' },
    { location: '内置 SSD', role: 'cache', status: 'online', note: '读缓存 · 5 天后到期' },
  ],
  fileTags: [
    { key: '重要度', value: '高', byRule: true, sourceName: '/照片', entry: '', time: Date.UTC(2026, 9, 5), note: '' },
    { key: '相册', value: '2024 旅行', byRule: false, sourceName: '', entry: '网页', time: Date.UTC(2026, 9, 12), note: '' },
    { key: '已备份到光盘', value: '', byRule: false, sourceName: '刻录脚本', entry: '挂载', time: Date.UTC(2026, 10, 2), note: '第 14 张盘' },
    { key: '来源', value: '扫描仪', byRule: true, ruleDeleted: true, sourceName: '/扫描', entry: '', time: Date.UTC(2026, 9, 4), note: '' },
  ],
  policy: [
    { part: '持久副本要求', value: '异地', from: '绑定 2：重要度=高' },
    { part: '保底份数', value: '2 份，按 disk 计', from: '绑定 2：重要度=高' },
    { part: '读策略', value: '读缓存 SSD 一份 · 7 天', from: '默认策略' },
    { part: '写策略', value: '同时写全部', from: '内置默认' },
    { part: '存储形态', value: 'object 最大 8 MiB', from: '内置默认' },
  ],
  owner: 'user',
  mode: '0644',
}

/**
 * 设置了备用存储位置（media=ssd）时，外置盘 WD-8T 离线期间写入的文件：第二份持久副本放不下，
 * 保底份数缺的那份临时放在内置 SSD 上，WD-8T 回来、补上第二份之后淘汰。
 */
export const detailFallback: FullDetail = {
  name: 'IMG_2045.CR3',
  path: '/照片/2024/IMG_2045.CR3',
  size: 30.6 * MiB,
  placement: [
    { requirement: '2 份，放在 media=hdd，disk 相同的至多一份', need: 2, have: 1, online: 1, onlineNote: '外置盘 WD-8T 离线，第二份等它回来' },
  ],
  minCopies: {
    text: '2 份，按 disk 计',
    need: 2,
    have: 2,
    cached: 1,
    fallbackNote: '有副本临时放在备用存储位置上：持久副本要求和写缓存要用的存储位置里，外置盘 WD-8T 现在放不下新副本，补上之后备用副本会淘汰。',
  },
  replicas: [
    { location: '外置盘 Seagate-4T', role: 'persistent', status: 'online', note: '持久' },
    { location: '内置 SSD', role: 'fallback', status: 'online', note: '备用 · 放了 3 天' },
  ],
  fileTags: [{ key: '重要度', value: '高', byRule: true, sourceName: '/照片', entry: '', time: Date.UTC(2026, 11, 12), note: '' }],
  policy: [
    { part: '持久副本要求', value: '保留', from: '默认策略' },
    { part: '保底份数', value: '2 份，按 disk 计', from: '绑定 2：重要度=高' },
    { part: '读策略', value: '读缓存 SSD 一份 · 7 天', from: '默认策略' },
    { part: '写策略', value: '同时写全部', from: '内置默认' },
    { part: '存储形态', value: 'object 最大 8 MiB', from: '内置默认' },
  ],
  owner: 'user',
  mode: '0644',
}

/** 持久副本要求点名了两个存储位置、只要一份，其中一个后来被强制移除：剩下的那个上有，已达成，另外提示去掉或换掉它。 */
export const detailNamesRemoved: FullDetail = {
  ...detailFallback,
  name: '扫描件.pdf',
  path: '/照片/2024/扫描件.pdf',
  size: 6.2 * MiB,
  placement: [{ requirement: '1 份，放在 外置盘 Seagate-4T、已移除的存储位置 3d5a90c1', need: 1, have: 1, online: 1, removed: 1 }],
  minCopies: { text: '1 份', need: 1, have: 1, cached: 0 },
  replicas: [{ location: '外置盘 Seagate-4T', role: 'persistent', status: 'online', note: '持久' }],
  fileTags: [],
  policy: detailFallback.policy?.map((r) => (r.part === '持久副本要求' ? { ...r, value: '归档一份' } : r)),
}

/** 只有上面那个文件的列表。 */
export const namesRemovedEntries: FullEntry[] = [file('扫描件.pdf', 6.2 * MiB, { state: 'ok', have: 1, need: 1, namesRemoved: true })]
