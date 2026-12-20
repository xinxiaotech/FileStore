import type { LocationInfo } from '../model/location'
import { matchedClauses } from './requirements'

const GiB = 1024 ** 3
const TiB = 1024 ** 4

/** 示意数据里的“现在”：固定下来，页面每次看起来都一样。 */
export const NOW = Date.UTC(2026, 11, 15, 10, 0, 0)

const ago = (ms: number) => NOW - ms
const HOUR = 3600_000
const DAY = 24 * HOUR

const base = {
  progress: undefined,
  since: undefined,
  history: [],
  matched: [],
  lastError: null,
  tasks: [],
  uniqueBytes: 0,
  uniqueFileCount: 0,
  reserveFrom: 'global',
  reserveSetting: null,
} satisfies Partial<LocationInfo>

export const ssd: LocationInfo = {
  ...base,
  id: 'a1d0…53be',
  name: '内置 SSD',
  driver: '本地目录',
  tags: { media: 'ssd', disk: 'nvme0' },
  desired: 'enabled',
  observed: 'online',
  total: 953 * GiB,
  free: 48 * GiB,
  reserve: 50 * GiB,
  reserveFrom: 'location',
  reserveSetting: { size: { value: 50, unit: 'GiB' }, percent: null },
  objectCount: 41_220,
  bytes: 541 * GiB,
  matched: matchedClauses({ media: 'ssd', disk: 'nvme0' }),
}

export const seagate: LocationInfo = {
  ...base,
  id: '21b7…0d44',
  name: '外置盘 Seagate-4T',
  driver: '本地目录',
  tags: { media: 'hdd', disk: 'usb1' },
  desired: 'enabled',
  observed: 'online',
  total: 3.6 * TiB,
  free: 1.9 * TiB,
  reserve: 20 * GiB,
  objectCount: 128_904,
  bytes: 1.7 * TiB,
  uniqueBytes: 310 * GiB,
  uniqueFileCount: 9_204,
  matched: matchedClauses({ media: 'hdd', disk: 'usb1' }),
}

export const wd8t: LocationInfo = {
  ...base,
  id: '8f3c…a91e',
  name: '外置盘 WD-8T',
  driver: '本地目录',
  tags: { media: 'hdd', disk: 'usb2' },
  desired: 'enabled',
  observed: 'offline',
  since: ago(3 * DAY),
  total: 8 * TiB,
  free: null,
  reserve: 20 * GiB,
  objectCount: 214_903,
  bytes: 5.7 * TiB,
  uniqueBytes: 4.2 * GiB,
  uniqueFileCount: 612,
  matched: matchedClauses({ media: 'hdd', disk: 'usb2' }),
  history: [
    { at: ago(3 * DAY), text: '在线 → 离线（连续访问失败）' },
    { at: ago(6 * DAY), text: '离线 → 在线（用户上线）' },
    { at: ago(15 * DAY), text: '启用 → 只读 → 启用' },
  ],
  lastError: '读取超时：/mnt/wd8t：没有那个设备',
  tasks: ['后台任务跳过这个离线的存储位置；待删除队列 12 项，等上线后处理。'],
}

export const cloud: LocationInfo = {
  ...base,
  id: 'c04e…77f2',
  name: '网盘',
  driver: '网盘',
  tags: { media: 'cloud' },
  desired: 'enabled',
  observed: 'needs-action',
  since: ago(2 * HOUR),
  total: 1 * TiB,
  free: null,
  reserve: null,
  reserveFrom: 'location',
  reserveSetting: { size: { value: null, unit: 'GiB' }, percent: null },
  objectCount: 18_330,
  bytes: 220 * GiB,
  matched: matchedClauses({ media: 'cloud' }),
  lastError: '登录已过期',
}

export const oldDisk: LocationInfo = {
  ...base,
  id: '5be9…1c30',
  history: [{ at: ago(2 * HOUR), text: '在线 → 需要处理（登录已过期）' }],
  name: '旧盘 sdb1',
  driver: '本地目录',
  tags: { media: 'hdd', disk: 'sdb' },
  desired: 'drained',
  observed: 'online',
  progress: { label: '已搬走 53 / 86 GiB', percent: 62 },
  tasks: ['排空：40 MiB/s，剩约 14 分'],
  total: 500 * GiB,
  free: 120 * GiB,
  reserve: 20 * GiB,
  objectCount: 9_340,
  bytes: 86 * GiB,
  uniqueBytes: 15 * GiB,
  uniqueFileCount: 2_011,
  matched: matchedClauses({ media: 'hdd', disk: 'sdb' }),
}

/** 排空完成的旧盘：没有副本了，可以移除。 */
export const oldDiskDrained: LocationInfo = { ...oldDisk, progress: undefined, tasks: [], objectCount: 0, bytes: 0, uniqueBytes: 0, uniqueFileCount: 0, free: 480 * GiB }

export const fresh: LocationInfo = {
  ...base,
  id: 'f7a2…09d1',
  name: '新买的盘',
  driver: '本地目录',
  tags: { media: 'hdd', disk: 'usb3' },
  desired: 'pending',
  observed: 'online',
  total: 3.6 * TiB,
  free: 3.6 * TiB,
  reserve: 20 * GiB,
  objectCount: 0,
  bytes: 0,
  matched: matchedClauses({ media: 'hdd', disk: 'usb3' }),
}

/** 几块盘都正常，也没有触到保留空间。 */
export const healthy: LocationInfo[] = [
  { ...ssd, free: 120 * GiB },
  { ...seagate, uniqueBytes: 0, uniqueFileCount: 0 },
  {
    ...wd8t,
    observed: 'online',
    since: undefined,
    free: 2.3 * TiB,
    uniqueBytes: 0,
    uniqueFileCount: 0,
    history: [],
    lastError: null,
  },
]

/** 有离线、需要处理、排空、待启用：各种状态都出现。 */
export const mixed: LocationInfo[] = [ssd, seagate, wd8t, cloud, oldDisk, fresh]

/** 只读的和设备本身只读的。 */
export const readOnly: LocationInfo[] = [
  { ...seagate, desired: 'read-only' },
  { ...ssd, observed: 'read-only', free: 400 * GiB, reserve: 50 * GiB },
  {
    ...wd8t,
    observed: 'degraded',
    since: ago(25 * 60_000),
    free: 2.3 * TiB,
    lastError: '读速度明显变慢（平均 2 MiB/s）',
    history: [{ at: ago(25 * 60_000), text: '在线 → 降级（读得明显变慢）' }, ...wd8t.history.slice(1)],
    tasks: [],
  },
]

/** 刚创建文件系统：一个存储位置都没有。 */
export const none: LocationInfo[] = []

