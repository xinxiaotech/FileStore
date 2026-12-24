import type { LocationPreview, Loss, PreviewState } from '../model/locationPreview'
import { seagate, ssd, wd8t, fresh, oldDisk } from './locations'

const GiB = 1024 ** 3
const TiB = 1024 ** 4

const zero = { count: 0, bytes: 0 }
const noLoss: Loss = { ...zero, fileCount: 0, orphanBlobCount: 0, paths: [], at: [] }

/** 不引起任何复制和移除。 */
export const previewNothing: LocationPreview = {
  copy: zero,
  routes: [],
  toFallback: zero,
  targets: [],
  reclaim: zero,
  reclaimFrom: [],
  stuck: [],
  fewer: null,
  later: null,
  belowPolicyFileCount: 0,
  belowMinFileCount: 0,
  lost: noLoss,
  unreadable: noLoss,
  quarantinedOnly: noLoss,
  confirm: '0',
  cannotWrite: null,
  settingsUnreadable: null,
}

export const ready = (preview: LocationPreview, stale = false): PreviewState => ({ at: 'ready', preview, stale })
export const computing: PreviewState = { at: 'computing', queued: false, done: 312_000, total: 502_000 }
export const queued: PreviewState = { at: 'computing', queued: true, done: 0, total: 0 }
export const failed: PreviewState = { at: 'failed', error: '元数据库正忙' }
export const stopped: PreviewState = { at: 'stopped' }

/** 排空旧盘：外置盘 WD-8T 离线，要放到 Seagate-4T 以外的那部分搬不走。 */
export const drainPartly: LocationPreview = {
  ...previewNothing,
  copy: { count: 10_440, bytes: 71 * GiB },
  routes: [{ from: oldDisk.name, to: seagate.name, count: 10_440, bytes: 71 * GiB }],
  targets: [{ location: seagate.name, count: 10_440, bytes: 71 * GiB, room: 1.88 * TiB }],
  reclaim: { count: 10_440, bytes: 71 * GiB },
  reclaimFrom: [{ location: oldDisk.name, count: 10_440, bytes: 71 * GiB }],
  stuck: [{ why: 'unwritable', text: `能放的存储位置 ${wd8t.name} 现在不能写（离线、下线或者只读）`, at: [wd8t.name], count: 2_140, bytes: 15 * GiB }],
  belowPolicyFileCount: 1_126,
}

/** 同样的排空，保底份数需要的那部分先放到备用存储位置（内置 SSD）。 */
export const drainWithFallback: LocationPreview = {
  ...drainPartly,
  copy: { count: 12_580, bytes: 86 * GiB },
  routes: [...drainPartly.routes, { from: oldDisk.name, to: ssd.name, count: 2_140, bytes: 15 * GiB }],
  toFallback: { count: 2_140, bytes: 15 * GiB },
  targets: [...drainPartly.targets, { location: ssd.name, count: 2_140, bytes: 15 * GiB, room: 46 * GiB }],
  reclaim: { count: 12_580, bytes: 86 * GiB },
  reclaimFrom: [{ location: oldDisk.name, count: 12_580, bytes: 86 * GiB }],
  stuck: [],
}

/** 同样的排空，用户没有勾“放到备用存储位置”。 */
export const drainNoFallback: LocationPreview = {
  ...drainPartly,
  stuck: [{ why: 'min_copies', text: '保底份数还要它们，别处放不下，也没有能放的备用存储位置', at: [], count: 2_140, bytes: 15 * GiB }],
}

/** 有设置点名旧盘：点名的里面没有别的可选。 */
export const drainNamed: LocationPreview = {
  ...drainPartly,
  stuck: [{ why: 'named', text: '点名它的设置（副本要求 归档（第 3 条 · 持久副本要求））没有别的存储位置可选，换成或加上别的存储位置之后才放得到别处', at: [], count: 2_140, bytes: 15 * GiB }],
}

/** 旧盘离线着：只有它有的搬不出来。 */
export const drainOffline: LocationPreview = {
  ...previewNothing,
  stuck: [
    { why: 'unreadable', text: `副本都在现在读不到的存储位置上（${oldDisk.name}），复制不了`, at: [oldDisk.name], count: 2_140, bytes: 15 * GiB },
    { why: 'no_room', text: `能放的存储位置放不下：${ssd.name} 扣掉保留空间现在还能放 0 B`, at: [ssd.name], count: 310, bytes: 2.1 * GiB },
  ],
  belowPolicyFileCount: 1_240,
}

/** 启用新买的盘：两个副本要求匹配到它。 */
export const enableCopies: LocationPreview = {
  ...previewNothing,
  copy: { count: 3_125, bytes: 21.4 * GiB },
  routes: [
    { from: seagate.name, to: fresh.name, count: 2_950, bytes: 20.2 * GiB },
    { from: oldDisk.name, to: fresh.name, count: 175, bytes: 1.2 * GiB },
  ],
  targets: [{ location: fresh.name, count: 3_125, bytes: 21.4 * GiB, room: 3.58 * TiB }],
}

export const enableCannotWrite: LocationPreview = { ...previewNothing, cannotWrite: '触到保留空间' }

/** 改了 WD-8T 的标签：它不再匹配，数据搬到 Seagate-4T，多出的等旧盘上线再移除。 */
export const tagsMove: LocationPreview = {
  ...previewNothing,
  copy: { count: 3_102, bytes: 94 * GiB },
  routes: [{ from: wd8t.name, to: seagate.name, count: 3_102, bytes: 94 * GiB }],
  targets: [{ location: seagate.name, count: 3_102, bytes: 94 * GiB, room: 1.88 * TiB }],
  reclaim: { count: 2_880, bytes: 88 * GiB },
  reclaimFrom: [{ location: wd8t.name, count: 2_880, bytes: 88 * GiB }],
  later: { bytes: 6 * GiB, waiting: [oldDisk.name], onHold: false },
}

/** 改标签后副本不够：符合条件的只剩一个，份数减少。 */
export const tagsShort: LocationPreview = {
  ...previewNothing,
  stuck: [{ why: 'no_match', text: '按策略，符合条件的存储位置不够（或者分散不开）', at: [], count: 3_102, bytes: 94 * GiB }],
  fewer: { files: 1_890, from: 2, to: 1 },
  belowPolicyFileCount: 1_890,
  belowMinFileCount: 212,
}

const lostPaths = Array.from({ length: 20 }, (_, i) => `/照片/2024/原片/IMG_${2043 + i}.CR3`)

/** 强制移除 WD-8T：4 天前导入的原片第二份还没复制完，只有它上面有。 */
export const removeLosing: LocationPreview = {
  ...previewNothing,
  copy: { count: 231_546, bytes: 1.54 * TiB },
  routes: [{ from: seagate.name, to: fresh.name, count: 231_546, bytes: 1.54 * TiB }],
  targets: [{ location: fresh.name, count: 231_546, bytes: 1.54 * TiB, room: 3.58 * TiB }],
  lost: { count: 1_224, bytes: 4.2 * GiB, fileCount: 612, orphanBlobCount: 0, paths: lostPaths, at: [] },
}

/** 确认之后又写了数据，丢失的比刚才多。 */
export const removeWorse: LocationPreview = {
  ...removeLosing,
  lost: { ...removeLosing.lost, count: 1_310, bytes: 4.9 * GiB, fileCount: 655 },
}

/** 确认之后换了一些数据：个数一样，不是同一些。 */
export const removeOthers: LocationPreview = {
  ...removeLosing,
  lost: { ...removeLosing.lost, paths: lostPaths.map((p) => p.replace('2024', '2025')) },
}

/** 强制移除 Seagate-4T：没有丢失的，但有的只剩离线的 WD-8T 上有，还有的只剩被隔离的副本。 */
export const removeUnreadable: LocationPreview = {
  ...previewNothing,
  stuck: [{ why: 'no_match', text: '按策略，符合条件的存储位置不够（或者分散不开）', at: [], count: 239_614, bytes: 1.6 * TiB }],
  belowPolicyFileCount: 118_402,
  unreadable: { count: 232_158, bytes: 1.55 * TiB, fileCount: 116_300, orphanBlobCount: 0, paths: lostPaths.slice(0, 3), at: [wd8t.name] },
  quarantinedOnly: { count: 2, bytes: 61 * 1024 ** 2, fileCount: 1, orphanBlobCount: 1, paths: ['/视频/婚礼-4K.mov'], at: [] },
}

/** 强制移除 Seagate-4T：别处都有副本，在 WD-8T 之外再补一份。 */
export const removeSafe: LocationPreview = {
  ...previewNothing,
  copy: { count: 239_614, bytes: 1.6 * TiB },
  routes: [{ from: wd8t.name, to: fresh.name, count: 239_614, bytes: 1.6 * TiB }],
  targets: [{ location: fresh.name, count: 239_614, bytes: 1.6 * TiB, room: 3.58 * TiB }],
}

export const removeSettingsUnreadable: LocationPreview = { ...removeLosing, copy: zero, routes: [], targets: [], settingsUnreadable: '绑定 2 的条件写法不对' }

/** 路线很多：只列最大的几条。 */
export const enableManyRoutes: LocationPreview = {
  ...enableCopies,
  copy: { count: 36_000, bytes: 360 * GiB },
  routes: Array.from({ length: 9 }, (_, i) => ({ from: `机柜 ${i + 1} 号盘（长一点的名字也要放得下）`, to: fresh.name, count: 4_000, bytes: (44 - i) * GiB })),
}
