import type { TasksData } from '../model/tasks'
import { NOW } from './locations'

const GiB = 1024 ** 3

export const tasksBusy: TasksData = {
  running: [
    { id: 'reconcile', name: '调和 · 复制副本', desc: '把内置 SSD 写缓存里的 424 个 object 复制到外置盘 Seagate-4T', percent: 38, state: '1.1 / 2.9 GiB · 12 MiB/s · 剩约 2 分', paused: false },
    { id: 'drain', name: '排空 旧盘 sdb1', desc: '搬到别处的数据 62%', percent: 62, state: '53 / 86 GiB · 40 MiB/s · 能搬的约 8 分搬完；另有 15 GiB 要等外置盘 WD-8T 上线', paused: false },
  ],
  queued: 3,
  idle: ['整理：空闲', '回收：下次 02:00'],
  reclaim: {
    // 和代码里的初值一致（未实测）。
    graceMinutes: 5,
    leaseMinutes: 10,
    rows: [
      { what: '文件改写、截断后不再用的旧数据', itemCount: 2114, bytes: 18.2 * GiB, notDue: 340 },
      { what: '搬走后多出的副本、过期的缓存副本', itemCount: 812, bytes: 6.4 * GiB, notDue: 96 },
      { what: '中断的写入和复制留下的', itemCount: 155, bytes: 2.1 * GiB, notDue: 4 },
    ],
    blocked: { location: '外置盘 WD-8T', itemCount: 12 },
  },
  // 两天前检查时 WD-8T 已经离线：它上面的副本都接入不上；其余存储位置的副本数加起来是 302,663。
  check: { good: 302_660, corrupt: 3, missing: 0, lostObjects: 0, unreachable: 232_158, at: NOW - 2 * 24 * 3600_000, repairable: 3, unreachableLocations: ['外置盘 WD-8T'], lostFiles: [] },
  boost: { level: 'none', scope: null, timeLimit: '开启后 1 小时自动关闭', cap: '512 MiB，超过后退回同步写', dirtyBytes: 0, window: '—' },
  orphans: [
    { kind: '存储位置里有、元数据没有', found: null, handling: '待设计' },
    { kind: '记录指向不存在的 blob', found: null, handling: '待设计' },
    { kind: '命令行创建的 blob 无所有者', found: null, handling: '待设计（现在会被当作孤儿）' },
  ],
}

/** 空闲：没有任务在跑，上次检查全部无误。 */
export const tasksIdle: TasksData = {
  ...tasksBusy,
  running: [],
  queued: 0,
  reclaim: { ...tasksBusy.reclaim, blocked: null },
  check: { ...tasksBusy.check, good: 534_821, corrupt: 0, missing: 0, repairable: 0, unreachable: 0, unreachableLocations: [], lostObjects: 0 },
}

/** 检查发现 5 份副本有问题：3 份可修复；另外 2 份所在的 object 没有好副本，已丢失。 */
export const tasksLoss: TasksData = {
  ...tasksIdle,
  check: { good: 534_816, corrupt: 4, missing: 1, lostObjects: 2, unreachable: 0, at: NOW - 3600_000, repairable: 3, unreachableLocations: [], lostFiles: ['/照片/2023/IMG_0815.CR3', '/录播/2023/2023-11 直播 03.flv'] },
}

/** 加速模式已开：延迟落盘。 */
export const tasksBoosted: TasksData = {
  ...tasksIdle,
  boost: { level: 'delay', scope: null, timeLimit: '还剩 42 分钟', cap: '512 MiB，超过后退回同步写', dirtyBytes: 214 * 1024 ** 2, window: '38 秒' },
}
