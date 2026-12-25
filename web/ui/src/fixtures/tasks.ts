import type { PeriodicCheckInfo, QuarantinedCopy, TasksData } from '../model/tasks'
import { NOW } from './locations'

const GiB = 1024 ** 3
const MiB = 1024 ** 2
const DAY = 24 * 3600_000

/**
 * 两天前那次检查隔离的 3 份损坏的副本（好副本在别的在线存储位置上）。
 * 合同那份：它要放在一块外置盘上，WD-8T 离线，只剩 Seagate-4T，而 Seagate-4T 上就是被隔离的那份。
 */
const quarantinedBusy: QuarantinedCopy[] = [
  { id: 'q1', location: '网盘', file: '/照片/2024/IMG_3310.CR3', fileCount: 1, objectId: '7c41e09a2b', reason: 'corrupt', bytes: 7.6 * MiB, at: NOW - 2 * DAY, refill: 'done' },
  { id: 'q2', location: '外置盘 Seagate-4T', file: '/录播/2025/2025-06 直播 11.flv', fileCount: 1, objectId: 'e2093fd1c8', reason: 'corrupt', bytes: 8 * MiB, at: NOW - 2 * DAY, refill: 'waiting' },
  { id: 'q3', location: '外置盘 Seagate-4T', file: '/文档/合同/2025-租房合同.pdf', fileCount: 2, objectId: '19bd6a7730', reason: 'corrupt', bytes: 2.3 * MiB, at: NOW - 2 * DAY, refill: 'blocked' },
]

/** 一小时前那次检查隔离的 3 份：2 份损坏、1 份丢失。 */
const quarantinedLoss: QuarantinedCopy[] = [
  { id: 'q4', location: '外置盘 WD-8T', file: '/照片/2023/IMG_0902.CR3', fileCount: 1, objectId: 'a80c55e41f', reason: 'corrupt', bytes: 7.9 * MiB, at: NOW - 3600_000, refill: 'waiting' },
  { id: 'q5', location: '外置盘 WD-8T', file: '/照片/2023/IMG_0903.CR3', fileCount: 1, objectId: '3fd0b7192e', reason: 'corrupt', bytes: 7.7 * MiB, at: NOW - 3600_000, refill: 'waiting' },
  { id: 'q6', location: '网盘', file: '/录播/2024/2024-02 直播 07.flv', fileCount: 1, objectId: 'c6e1240a9d', reason: 'missing', bytes: null, at: NOW - 3600_000, refill: 'done' },
]

/**
 * 定期检查：整个文件系统用内置默认每 30 天；昨天那一轮核对了 18,240 份，全部无误。现在在线的存储位置上
 * 到期 2,310 份（新写的和 30 天前核对过的），离线的 WD-8T 上另有 9,800 份等它上线。
 */
export const periodicNormal: PeriodicCheckInfo = {
  setting: null,
  builtin: 30 * DAY,
  dueCount: 2_310,
  dueBytes: 14.2 * GiB,
  offlineDueCount: 9_800,
  nextAt: NOW + 7 * 3600_000,
  gap: DAY,
  last: { at: NOW - 17 * 3600_000, good: 18_240, corrupt: 0, missing: 0, unreachable: 0, lostObjects: 0, quarantined: 0 },
}

/** 定期检查在整个文件系统关掉了；上一轮（关掉之前）发现 2 份损坏，隔离了 1 份，另一份没有好副本、一个 object 丢了。 */
export const periodicOff: PeriodicCheckInfo = {
  setting: 'off',
  builtin: 30 * DAY,
  dueCount: 0,
  dueBytes: 0,
  offlineDueCount: 0,
  nextAt: NOW + 52 * DAY,
  gap: DAY,
  last: { at: NOW - 3 * DAY, good: 40_112, corrupt: 2, missing: 0, unreachable: 0, lostObjects: 1, quarantined: 1 },
}

/** 一轮定期检查正在进行。 */
export const periodicRunning: PeriodicCheckInfo = { ...periodicNormal, nextAt: NOW - 3600_000, running: { done: 840, total: 2_310 } }

/** 示意数据里各块都有；真实页面上后端还没有的块不给，见 TasksData。 */
type FullTasks = Required<Omit<TasksData, 'quarantineTotal' | 'recoveryHold' | 'checking' | 'waiting' | 'unread'>> & Pick<TasksData, 'recoveryHold' | 'checking' | 'waiting' | 'unread'>

export const tasksBusy: FullTasks = {
  running: [
    { id: 'reconcile', name: '调和 · 复制副本', desc: '把内置 SSD 写缓存里的 424 个 object 复制到外置盘 Seagate-4T', percent: 38, state: '1.1 / 2.9 GiB · 12 MiB/s · 剩约 2 分', paused: false },
    { id: 'drain', name: '排空 旧盘 sdb1', desc: '搬到别处的数据 62%', percent: 62, state: '53 / 86 GiB · 40 MiB/s · 能搬的约 8 分搬完；另有 15 GiB 要等外置盘 WD-8T 上线', paused: false },
  ],
  queued: [{ id: 'q1', name: '调和', desc: '让每个 object 的副本符合放置策略：补缺的，够了之后移除多余的', state: '排队：等调和结束后开始（3 分钟前交来）' }],
  idle: ['整理：空闲', '回收：下次约 1 分钟后'],
  events: [
    { at: NOW - 26 * 3600_000, text: '存储位置状态有变化，开始调和' },
    { at: NOW - 25 * 3600_000, text: '调和：复制 212，移除 0，未达成 0，出错 0' },
    { at: NOW - 5 * 3600_000, text: '回收了 96 个 object' },
    { at: NOW - 12 * 60_000, text: '淘汰了 14 份过期的缓存副本' },
  ],
  pendingDeletes: [
    { locationId: 'a1d0…53be', location: '内置 SSD', offline: false, count: 2_114, bytes: 18.2 * GiB, unsizedCount: 0, firstDueAt: NOW - 20_000, lastDueAt: NOW + 4 * 60_000 },
    { locationId: '5be9…1c30', location: '旧盘 sdb1', offline: false, count: 812, bytes: 6.4 * GiB, unsizedCount: 120, firstDueAt: NOW + 2 * 60_000, lastDueAt: NOW + 5 * 60_000 },
    { locationId: '8f3c…a91e', location: '外置盘 WD-8T', offline: true, count: 12, bytes: 0, unsizedCount: 12, firstDueAt: NOW - 2 * DAY, lastDueAt: NOW - 2 * DAY },
  ],
  graceMs: 5 * 60_000,
  // 两天前检查时 WD-8T 已经离线：它上面的副本都读不到；其余存储位置的副本数加起来是 302,663。
  check: { good: 302_660, corrupt: 3, missing: 0, lostObjects: 0, unreachable: 232_158, at: NOW - 2 * DAY, quarantinedNow: 3, unreachableLocations: ['外置盘 WD-8T'], lostFiles: [] },
  periodic: periodicNormal,
  quarantined: quarantinedBusy,
  repairPaused: [],
  boost: { level: 'none', scope: null, timeLimit: '开启后 1 小时自动关闭', cap: '512 MiB，超过后退回同步写', dirtyBytes: 0, window: '—' },
  orphans: [
    { kind: '存储位置里有、元数据没有', found: null, handling: '待设计' },
    { kind: '记录指向不存在的 blob', found: null, handling: '待设计' },
    { kind: '命令行创建的 blob 无所有者', found: null, handling: '待设计（现在会被当作孤儿）' },
  ],
}

/** 空闲：没有任务在跑，上次检查全部无误。 */
export const tasksIdle: FullTasks = {
  ...tasksBusy,
  running: [],
  queued: [],
  pendingDeletes: [],
  check: { ...tasksBusy.check, good: 534_821, corrupt: 0, missing: 0, quarantinedNow: 0, unreachable: 0, unreachableLocations: [], lostObjects: 0 },
  quarantined: [],
}

/** 自己开始的合并：一块用段文件的盘上删掉的太多了。 */
export const tasksMerging: FullTasks = {
  ...tasksIdle,
  running: [{ id: '31', name: '合并', desc: '把段文件里还在用的 object 抄进新的、删掉旧的，腾出删掉了、还占着的空间；抄完一个旧的才腾出它的空间', percent: 37, state: '已腾出 78 GiB，一共 212 GiB · 已读写 41 GiB', paused: false, cancellable: true, limitable: true }],
}

/** 手动开始的检查做到一半：有进度，可以取消。 */
export const tasksChecking: FullTasks = {
  ...tasksIdle,
  running: [{ id: '7', name: '完整性检查', desc: '逐个副本读出并核对大小和校验和', percent: 41, state: '已核对 219,276 / 534,821 份副本', paused: false, cancellable: true }],
}

/** 调和暂停着，检查限速 20 MiB/s：都在两份之间等或放慢；回收刚点了暂停，手上这一份还没做完；回收只删东西，没有“限速”。 */
export const tasksPausedLimited: FullTasks = {
  ...tasksIdle,
  running: [
    { id: '21', name: '调和', desc: '服务自己开始（存储位置状态有变化时，另外每 5 分钟一次）：补缺的副本，够了之后移除多余的', percent: 35, state: '已调和 14,810 / 42,316 个 object · 已读写 3.1 GiB', paused: true, cancellable: true, limitable: true },
    { id: '22', name: '完整性检查', desc: '逐个副本读出并核对大小和校验和', percent: 12, state: '已核对 64,180 / 534,821 份副本 · 已读写 9.6 GiB · 限速 20 MiB/s', paused: false, cancellable: true, limitable: true },
    { id: '23', name: '回收', desc: '服务每 1 分钟一次：删掉已过宽限期的旧数据，腾出空间', percent: 60, state: '已处理 96 / 160 项到期的待删除', paused: true, pausing: true, cancellable: true, limitable: false },
  ],
}

/** 检查在跑时又点了“检查”、又继续修复网盘：两个都排在它后面，“检查”按钮显示已排队。 */
export const tasksQueued: FullTasks = {
  ...tasksChecking,
  queued: [
    { id: '11', name: '完整性检查', desc: '逐个副本读出并核对大小和校验和', state: '排队：等完整性检查结束后开始（不到 1 分钟前交来）' },
    { id: '12', name: '继续修复 网盘', desc: '重新读一遍暂停了自动修复的存储位置上没有隔离的副本，仍有问题、别处有好副本的隔离', state: '排队：等完整性检查结束后开始（不到 1 分钟前交来）' },
  ],
}

/**
 * 现在的后端给得出的：手动开始的和常驻进程自己发起的任务，按 object、副本或记录报进度，都能取消；检查做完自动修复，
 * 但给不出受影响的文件；回收预览、加速模式、孤儿检查没有。上次检查发现 3 份副本有问题：2 份已隔离，
 * 另一个 object 两份都坏了（没有好副本）；被隔离的副本已经删掉了。
 */
export const tasksBackend: TasksData = {
  running: [
    { id: '8', name: '调和', desc: '让每个 object 的副本符合放置策略：补缺的，够了之后移除多余的', percent: 27, state: '已调和 11,480 / 42,316 个 object', paused: false, cancellable: true },
    { id: '9', name: '回收', desc: '服务每 1 分钟一次：删掉已过宽限期的旧数据，腾出空间', percent: 60, state: '已处理 96 / 160 项到期的待删除', paused: false, cancellable: true },
  ],
  queued: [],
  idle: ['淘汰缓存：下次不到 1 分钟后'],
  events: tasksBusy.events,
  pendingDeletes: tasksBusy.pendingDeletes,
  graceMs: 5 * 60_000,
  check: { good: 534_817, corrupt: 3, missing: 1, lostObjects: 1, unreachable: 0, at: NOW - 3600_000, quarantinedNow: 2, unreachableLocations: [] },
  periodic: { ...periodicNormal, nextAt: NOW - 60_000, offlineDueCount: 0, last: null },
  quarantined: [],
  repairPaused: [],
}

/**
 * 现在的后端，上次检查隔离了 2 份有问题的副本。被隔离的副本累积了 245 份，接口只给最晚隔离的一部分，合计是全部的。
 */
export const tasksBackendQuarantined: TasksData = {
  ...tasksBackend,
  running: [],
  check: { ...tasksBackend.check!, corrupt: 1, lostObjects: 0, quarantinedNow: 2 },
  quarantined: [
    { id: 'q7', location: '外置盘 Seagate-4T', file: '/文档/合同/2025-购房合同.pdf', fileCount: 1, objectId: '8e5f02b4a6', reason: 'corrupt', bytes: 3.1 * MiB, at: NOW - 3600_000, refill: 'waiting' },
    { id: 'q8', location: '网盘', file: null, fileCount: 0, objectId: '5a0e77c3d1', reason: 'missing', bytes: null, at: NOW - 3600_000, refill: 'waiting' },
    ...quarantinedBusy,
  ],
  quarantineTotal: {
    count: 245,
    bytes: 1.7 * GiB,
    missing: 31,
    blocked: 1,
    byLocation: [
      { location: '外置盘 Seagate-4T', count: 212 },
      { location: '网盘', count: 33 },
    ],
  },
}

/** 现在的后端、还没有做完过一次检查：没有任务在跑。 */
export const tasksNeverChecked: TasksData = {
  ...tasksBackend,
  running: [],
  check: { good: 0, corrupt: 0, missing: 0, lostObjects: 0, unreachable: 0, at: null, quarantinedNow: 0, unreachableLocations: [] },
}

/** 检查发现 5 份副本有问题：3 份已自动修复（隔离）；另外 2 份所在的 object 没有好副本，已丢失，记录不动。 */
export const tasksLoss: FullTasks = {
  ...tasksIdle,
  check: { good: 534_816, corrupt: 4, missing: 1, lostObjects: 2, unreachable: 0, at: NOW - 3600_000, quarantinedNow: 3, unreachableLocations: [], lostFiles: ['/照片/2023/IMG_0815.CR3', '/录播/2023/2023-11 直播 03.flv'] },
  quarantined: quarantinedLoss,
}

/** 网盘一次丢了 12,480 份副本：自动修复暂停，这些副本没有隔离。 */
export const tasksPaused: FullTasks = {
  ...tasksIdle,
  check: { ...tasksIdle.check, good: 522_341, missing: 12_480, at: NOW - 3600_000 },
  repairPaused: [{ location: '网盘', missing: 12_480, corrupt: 0 }],
}

/** 元数据库刚从快照恢复，自己开始的检查还没做完。 */
export const tasksRecovered: FullTasks = {
  ...tasksIdle,
  recoveryHold: { since: NOW - 4 * 60_000, origin: 'snapshot', dataAt: NOW - 5 * 3600_000, checkedAt: null, missing: [] },
}

/** 恢复之后的检查做完了，但有一块盘没接上。 */
export const tasksRecoveredWaiting: FullTasks = {
  ...tasksIdle,
  recoveryHold: { since: NOW - 26 * 3600_000, origin: 'backup', dataAt: null, checkedAt: NOW - 20 * 3600_000, missing: ['usb-a', 'archive'] },
}

/** 网盘暂停时丢失的副本都已经没有记录了（文件被删除），只剩 3 份暂缓修复的损坏副本。 */
export const tasksPausedCorruptOnly: FullTasks = {
  ...tasksPaused,
  repairPaused: [{ location: '网盘', missing: 0, corrupt: 3 }],
}

/** 加速模式已开：延迟落盘。 */
export const tasksBoosted: FullTasks = {
  ...tasksIdle,
  boost: { level: 'delay', scope: null, timeLimit: '还剩 42 分钟', cap: '512 MiB，超过后退回同步写', dirtyBytes: 214 * 1024 ** 2, window: '38 秒' },
}
