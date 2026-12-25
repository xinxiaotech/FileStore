import type { LocationInfo, MergeInfo } from '../model/location'
import type { PendingDelete } from '../model/pendingDelete'
import type { BenchmarkResult, BenchmarkInfo } from '../model/benchmark'
import { matchedRequirements } from './requirements'

const MiB = 1024 ** 2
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
  onlyCopyBytes: 0,
  onlyCopyFileCount: 0,
  reserveFrom: 'global',
  reserveSetting: null,
  // 定期检查和整个文件系统一样（每 30 天）。
  checkEvery: 30 * DAY,
  checkEveryFrom: 'global',
  checkEverySetting: null,
  autoOnline: true,
  checkDue: { count: 1_240, bytes: 18 * GiB },
  benchmark: { last: null, running: null, blocked: null, maxBytes: 387 * MiB, network: false },
} satisfies Partial<LocationInfo>

/** 一块机械硬盘测过之后的样子。 */
export const hddSpeed: BenchmarkResult = {
  at: ago(2 * DAY),
  roundCount: 3,
  write: { low: 82 * MiB, high: 118 * MiB },
  read: { low: 121 * MiB, high: 134 * MiB },
  smallWrite: { low: 21, high: 34 },
  smallReadMs: { low: 6.1, high: 9.4 },
  verdict: '适合存大文件；一次写很多小文件会比较慢',
  notes: [],
}

/** 换掉一个存储位置的测速状态。 */
export const withSpeed = (l: LocationInfo, s: Partial<BenchmarkInfo>): LocationInfo => ({ ...l, benchmark: { last: null, running: null, blocked: null, maxBytes: 387 * MiB, network: false, ...s } })

export const ssd: LocationInfo = {
  ...base,
  id: 'a1d0…53be',
  name: '内置 SSD',
  driver: '本地目录',
  encrypted: false,
  tags: { media: 'ssd', disk: 'nvme0' },
  desired: 'enabled',
  observed: 'online',
  total: 953 * GiB,
  free: 48 * GiB,
  reserve: 50 * GiB,
  reserveFrom: 'location',
  reserveSetting: { size: { value: 50, unit: 'GiB' }, percent: null },
  writeCacheOf: ['第 4 条绑定（用途=录制）'],
  objectCount: 18_286,
  bytes: 125 * GiB,
  contentBytes: 141 * GiB,
  // 写缓存里还没有持久副本的 1.8 GiB（受保护的缓存副本，算唯一副本）。
  onlyCopyBytes: 1.8 * GiB,
  onlyCopyFileCount: 4,
  matched: matchedRequirements('a1d0…53be', { media: 'ssd', disk: 'nvme0' }),
}

export const seagate: LocationInfo = {
  ...base,
  id: '21b7…0d44',
  name: '外置盘 Seagate-4T',
  driver: '本地目录',
  encrypted: false,
  tags: { media: 'hdd', disk: 'usb1' },
  desired: 'enabled',
  observed: 'online',
  total: 3.6 * TiB,
  free: 1.9 * TiB,
  reserve: 20 * GiB,
  objectCount: 239_614,
  bytes: 1.6 * TiB,
  // WD-8T 离线这 3 天里写入的：另一块可用的机械硬盘只有它（旧盘在排空），第二份要等。
  onlyCopyBytes: 6.4 * GiB,
  onlyCopyFileCount: 1_204,
  matched: matchedRequirements('21b7…0d44', { media: 'hdd', disk: 'usb1' }),
}

export const wd8t: LocationInfo = {
  ...base,
  id: '8f3c…a91e',
  name: '外置盘 WD-8T',
  driver: '本地目录',
  encrypted: false,
  tags: { media: 'hdd', disk: 'usb2' },
  desired: 'enabled',
  observed: 'offline',
  since: ago(3 * DAY),
  autoBack: { waitMs: 10_000, inMs: null },
  total: 8 * TiB,
  free: null,
  reserve: 20 * GiB,
  objectCount: 232_158,
  bytes: 1.55 * TiB,
  // 4 天前导入的原片：第二份还没复制完，它就离线了。
  onlyCopyBytes: 4.2 * GiB,
  onlyCopyFileCount: 612,
  matched: matchedRequirements('8f3c…a91e', { media: 'hdd', disk: 'usb2' }),
  history: [
    { at: ago(3 * DAY), text: '在线 → 离线（连续访问失败）' },
    { at: ago(6 * DAY), text: '离线 → 在线（用户上线）' },
    { at: ago(15 * DAY), text: '启用 → 只读 → 启用' },
  ],
  lastError: '读取超时：/mnt/wd8t：没有那个设备',
  lastErrorAt: ago(3 * DAY),
  tasks: ['后台任务跳过这个离线的存储位置；待删除队列 12 项，等上线后处理。'],
}

export const cloud: LocationInfo = {
  ...base,
  id: 'c04e…77f2',
  name: '网盘',
  driver: '网盘',
  encrypted: true,
  tags: { media: 'cloud' },
  desired: 'enabled',
  observed: 'needs-action',
  since: ago(2 * HOUR),
  total: 1 * TiB,
  free: null,
  reserve: null,
  reserveFrom: 'location',
  reserveSetting: { size: { value: null, unit: 'GiB' }, percent: null },
  // 网盘上读要花流量：自己设成 90 天一次。
  checkEvery: 90 * DAY,
  checkEveryFrom: 'location',
  checkEverySetting: 90 * DAY,
  checkDue: { count: 310, bytes: 6 * GiB },
  objectCount: 32_183,
  bytes: 220 * GiB,
  matched: matchedRequirements('c04e…77f2', { media: 'cloud' }),
  lastError: '登录已过期',
  history: [{ at: ago(2 * HOUR), text: '在线 → 需要处理（登录已过期）' }],
}

export const oldDisk: LocationInfo = {
  ...base,
  id: '5be9…1c30',
  name: '旧盘 sdb1',
  driver: '本地目录',
  encrypted: false,
  tags: { media: 'hdd', disk: 'sdb' },
  desired: 'drained',
  observed: 'online',
  progress: { label: '已搬走 53 / 86 GiB', percent: 62 },
  drainFallback: true,
  drainProtected: { count: 0, bytes: 0 },
  drainUnplaced: { count: 0, bytes: 0 },
  drainUnreachable: { count: 0, bytes: 0, at: [] },
  // 搬不了的 15 GiB 另一份在 Seagate 上，新的一份要放到别的盘，只剩离线的 WD-8T。
  tasks: ['排空：40 MiB/s，能搬的还剩 18 GiB，约 8 分', '另有 15 GiB 搬不了：要放到 Seagate 以外的机械硬盘，现在只有离线的外置盘 WD-8T。让它上线，或启用新的机械硬盘。'],
  total: 500 * GiB,
  free: 120 * GiB,
  reserve: 20 * GiB,
  objectCount: 12_580,
  bytes: 86 * GiB,
  matched: matchedRequirements('5be9…1c30', { media: 'hdd', disk: 'sdb' }),
}

/** 排空时没有允许用备用存储位置的旧盘：别的都搬走了，保底份数需要、别处放不下的那些留着，排空停在这里。 */
export const oldDiskHeld: LocationInfo = {
  ...oldDisk,
  progress: { label: '还有 2,140 份副本没搬走（其中 2,140 份为保底份数留着）', percent: 83 },
  drainFallback: false,
  drainProtected: { count: 2_140, bytes: 15 * GiB },
  tasks: [],
  objectCount: 2_140,
  bytes: 15 * GiB,
  free: 465 * GiB,
}

/** 别处放不下的旧盘：要放到 Seagate 以外的机械硬盘，现在只有离线的 WD-8T，能搬的都搬走了，剩下的留着。 */
export const oldDiskUnplaced: LocationInfo = {
  ...oldDisk,
  progress: { label: '还有 1,870 份副本没搬走（其中 1,870 份别处放不下）', percent: 85 },
  drainUnplaced: { count: 1_870, bytes: 15 * GiB },
  tasks: [],
  objectCount: 1_870,
  bytes: 15 * GiB,
  free: 465 * GiB,
}

/** 被点名的旧盘：持久副本要求只点名了它，没有别的存储位置可选，不改设置就搬不走。 */
export const oldDiskNamed: LocationInfo = {
  ...oldDiskUnplaced,
  drainUnplaced: { count: 1_870, bytes: 15 * GiB, namedCount: 1_870, namedBy: ['副本要求 归档（第 3 条 · 持久副本要求）'] },
  namedBy: ['副本要求 归档（第 3 条 · 持久副本要求）', '备用存储位置'],
}

/** 等别的存储位置上线的旧盘：别处的份数够了，但其中一份在离线的 WD-8T 上，它上线之前这里的先留着。 */
export const oldDiskWaiting: LocationInfo = {
  ...oldDisk,
  progress: { label: '还有 1,870 份副本没搬走（其中 1,870 份等 外置盘 WD-8T 上线）', percent: 85 },
  drainUnreachable: { count: 1_870, bytes: 15 * GiB, at: ['外置盘 WD-8T'] },
  tasks: [],
  objectCount: 1_870,
  bytes: 15 * GiB,
  free: 465 * GiB,
}

const DELETE_WHY = '临时错误：没有找到这个 object，可能在读不出来的地方：段文件 00000012-5b1f0c7e9a3d2468.seg 打不开：Input/output error (os error 5)'

/** 排空完成的旧盘：没有副本了，可以移除。 */
const draining: PendingDelete = { count: 7_420, bytes: 53 * GiB, unsizedCount: 0, firstDueAt: NOW + 3 * 60_000, lastDueAt: NOW + 5 * 60_000 }

/** 刚排空完的旧盘：搬走的副本还没有真正删除。 */
export const oldDiskDeleting: LocationInfo = { ...oldDisk, progress: undefined, tasks: [], objectCount: 0, bytes: 0, free: 427 * GiB, pendingDelete: draining }

/** 删不掉的：驱动说有一个文件读不出来。文字和后端给的一样。 */
export const undeletable: PendingDelete = {
  count: 36, bytes: 212 * MiB, unsizedCount: 0, firstDueAt: NOW - 3 * 3600_000, lastDueAt: NOW - 3 * 3600_000,
  problem: {
    since: NOW - 3 * 3600_000,
    why: DELETE_WHY,
    text: `有的删不掉，已经 3 小时：${DELETE_WHY}。把它说的文件或者盘弄好，之后自己会删掉；弄不好就先排空这个存储位置，再强制移除`,
  },
}

/** 排空完了，有的旧数据删不掉：不强制的移除会一直等。 */
export const oldDiskStuck: LocationInfo = { ...oldDiskDeleting, driver: 'local-segments', pendingDelete: undeletable }

/** 删完了，可以移除。 */
export const oldDiskDrained: LocationInfo = { ...oldDisk, progress: undefined, tasks: [], objectCount: 0, bytes: 0, onlyCopyBytes: 0, onlyCopyFileCount: 0, free: 480 * GiB }

export const fresh: LocationInfo = {
  ...base,
  id: 'f7a2…09d1',
  name: '新买的盘',
  driver: '本地目录',
  encrypted: false,
  tags: { media: 'hdd', disk: 'usb3' },
  desired: 'pending',
  observed: 'online',
  total: 3.6 * TiB,
  free: 3.6 * TiB,
  reserve: 20 * GiB,
  objectCount: 0,
  bytes: 0,
  matched: matchedRequirements('f7a2…09d1', { media: 'hdd', disk: 'usb3' }),
}

/** 几块盘都正常，也没有触到保留空间。 */
export const healthy: LocationInfo[] = [
  { ...ssd, free: 120 * GiB, onlyCopyBytes: 0, onlyCopyFileCount: 0 },
  { ...seagate, onlyCopyBytes: 0, onlyCopyFileCount: 0 },
  {
    ...wd8t,
    observed: 'online',
    since: undefined,
    free: 6.4 * TiB,
    onlyCopyBytes: 0,
    onlyCopyFileCount: 0,
    history: [],
    lastError: null,
    tasks: [],
  },
]

/** 有离线、需要处理、排空、待启用：各种状态都出现。 */
export const mixed: LocationInfo[] = [ssd, seagate, wd8t, cloud, oldDisk, fresh]

/**
 * 同样的存储位置，但设置了备用存储位置 media=ssd：WD-8T 离线这 3 天里写入的第二份临时放在内置 SSD 上，
 * Seagate-4T 上就没有唯一副本了。WD-8T 回来、补上第二份之后，这些备用副本由淘汰去掉。
 */
export const ssdFallback: LocationInfo = {
  ...ssd,
  objectCount: ssd.objectCount + 1_204,
  bytes: ssd.bytes + 6.4 * GiB,
  // 这个场景里 SSD 没有触到保留空间，备用副本才放得下。
  free: 96 * GiB,
  fallbackReplicaCount: 1_204,
  fallbackReplicaBytes: 6.4 * GiB,
}
export const withFallback: LocationInfo[] = mixed.map((l) => (l.id === ssd.id ? ssdFallback : l.id === seagate.id ? { ...seagate, onlyCopyBytes: 0, onlyCopyFileCount: 0 } : l))

/** 一块盘上放了两个存储位置，另有一个驱动给不出剩余空间的。 */
export const sameDisk: LocationInfo[] = [
  { ...healthy[1], free: 1.5 * TiB, sameDisk: ['下载盘分区'] },
  { ...healthy[1], free: 1.5 * TiB, id: '77c1…e0a2', name: '下载盘分区', bytes: 210 * GiB, contentBytes: undefined, objectCount: 31_022, sameDisk: ['外置盘 Seagate-4T'] },
  { ...cloud, observed: 'online', since: undefined, total: null, lastError: null, history: [] },
]

/** 只读的和设备本身只读的。 */
export const readOnly: LocationInfo[] = [
  { ...seagate, desired: 'read-only' },
  { ...ssd, observed: 'read-only', free: 400 * GiB, reserve: 50 * GiB },
  {
    ...wd8t,
    observed: 'degraded',
    since: ago(25 * 60_000),
    free: 6.4 * TiB,
    lastError: '读速度明显变慢（平均 2 MiB/s）',
    history: [{ at: ago(25 * 60_000), text: '在线 → 降级（读得明显变慢）' }, ...(wd8t.history ?? []).slice(1)],
    tasks: [],
  },
]

/** 用段文件的盘：删掉了 212 GiB，还没有合并。 */
export const segments: LocationInfo = {
  ...seagate,
  id: 'd93b…7a10',
  name: '照片盘',
  driver: 'local-segments',
  tags: { media: 'hdd', disk: 'usb4' },
  objectCount: 1_204_330,
  bytes: 0.9 * TiB,
  free: 2.2 * TiB,
  onlyCopyBytes: 0,
  onlyCopyFileCount: 0,
  reclaimable: 212 * GiB,
  merge: { case: 'until_half', text: '段文件里用不着的占到一半、或者快没有空间时才自己合并；想早点腾出来可以要求现在就合并', retryMs: null, freed: 0, remaining: 0, problem: null, oldContent: false, damaged: 0 },
}
/** 正在合并。 */
export const segmentsMerging: LocationInfo = { ...segments, reclaimable: 134 * GiB, free: 2.28 * TiB, merge: { case: 'running', text: '正在合并，已腾出 78.0 GiB', retryMs: null, freed: 78 * GiB, remaining: 134 * GiB, problem: null, oldContent: false, damaged: 0 } }
/** 有两个段文件坏了。 */
export const segmentsDamaged: LocationInfo = { ...segments, merge: { ...segments.merge!, damaged: 2 } }
/** 盘太满，抄都没地方抄。 */
export const segmentsNoSpace: LocationInfo = {
  ...segments,
  bytes: 3.38 * TiB,
  free: 0.4 * GiB,
  reserve: 1.1 * GiB,
  reserveFrom: 'merge',
  merge: { case: 'no_room', text: '合并要先有地方抄，还要先腾出 640.0 MiB，腾出来了自己接着做', retryMs: null, freed: 0, remaining: 212 * GiB, problem: null, oldContent: false, damaged: 0 },
}
/** 小文件很多：记着它们各在哪里要不少内存。 */
export const segmentsMany: LocationInfo = { ...segments, objectCount: 9_640_000, bytes: 1.1 * TiB, reclaimable: 0, merge: { case: 'nothing', text: null, retryMs: null, freed: 0, remaining: 0, problem: null, oldContent: false, damaged: 0 } }

const mergeCase = (id: string, name: string, merge: Partial<MergeInfo> & Pick<MergeInfo, 'case' | 'text'>): LocationInfo => ({
  ...segments,
  id,
  name,
  merge: { retryMs: null, freed: 0, remaining: 0, problem: null, oldContent: false, damaged: 0, ...merge },
})
/** 删掉了、还占着的其余各种情形：故事的 id，和一个存储位置。 */
export const segmentsCases: [string, LocationInfo][] = [
  ['scattered', mergeCase('a001…0001', '零散地删的', { case: 'scattered', text: '零散地分在各个段文件里，每个都占不到一成，不会自己合并；要求现在就合并才腾得出来' })],
  ['soon', mergeCase('a001…0002', '该合并的', { case: 'soon', text: '该合并了，后台很快会做' })],
  ['gave-way', mergeCase('a001…0003', '让别处先做的', { case: 'gave_way', text: '合并到一半停着，先合并存储位置 外置盘 WD-8T（它快没有空间时插了队），之后接着做', freed: 31 * GiB, remaining: 181 * GiB })],
  ['turns', mergeCase('a001…000b', '轮流的', { case: 'gave_way', text: '合并到一半停着：这里和存储位置 外置盘 WD-8T 都快没有空间，轮流合并，它有空间了就接着做这里', freed: 6 * GiB, remaining: 206 * GiB })],
  ['waiting', mergeCase('a001…000c', '等着轮到的', { case: 'waiting', text: '该合并了，正在合并存储位置 外置盘 WD-8T，它有空间了就轮到这里' })],
  ['old-cancelled', { ...mergeCase('a001…000d', '旧内容没有去完的', { case: 'cancelled', text: '合并取消了，约 42 分钟后自己再做；也可以要求现在就合并', retryMs: 42 * 60_000, oldContent: true }), reclaimable: 0 }],
  ['paused', mergeCase('a001…0004', '暂停着的', { case: 'paused', text: '合并的任务暂停着，继续之后才腾出来', freed: 12 * GiB, remaining: 200 * GiB })],
  ['cancelled', mergeCase('a001…0005', '取消了的', { case: 'cancelled', text: '合并取消了，约 42 分钟后自己再做；也可以要求现在就合并', retryMs: 42 * 60_000 })],
  ['failed', mergeCase('a001…0006', '出错的', { case: 'failed', text: '上次合并没有做成（写入出错：输入/输出错误），约 5 分钟后再试', retryMs: 5 * 60_000 })],
  ['fruitless', mergeCase('a001…0007', '白抄了的', { case: 'failed', text: '上次合并没有做成（写入出错：输入/输出错误），抄了也没有腾出来，有变化或者重新接入之后再试；也可以要求现在就合并' })],
  ['kept', mergeCase('a001…0008', '有坏文件的', { case: 'until_half', text: '段文件里用不着的占到一半、或者快没有空间时才自己合并；想早点腾出来可以要求现在就合并', problem: '段文件 0000002a-91c0d7e35b6f2a18.seg 第 73400320 字节处读不出来：输入/输出错误，留着没有动' })],
  ['after-rewrite', mergeCase('a001…0009', '等着换加密的', { case: 'after_rewrite', text: '里面可能有旧内容，等旧的副本都换完、删掉之后完整地合并一遍', oldContent: true })],
  ['drained', { ...mergeCase('a001…000a', '排空着的', { case: 'not_in_use', text: '正在排空或者没有启用，不自己合并；想腾出来可以要求现在就合并' }), desired: 'drained', progress: { label: '排空中', percent: 40 }, resumeDesired: 'enabled', drainFallback: true }],
]


/** 刚创建文件系统：一个存储位置都没有。 */
export const none: LocationInfo[] = []
