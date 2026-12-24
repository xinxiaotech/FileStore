import type { OverviewData } from '../model/overview'
import type { LocationInfo } from '../model/location'
import { NOW, fresh, healthy, mixed, wd8t } from './locations'

const GiB = 1024 ** 3

/** 可用空间和总量按示意的存储位置算，免得和列出的存储位置对不上。可用空间扣掉各自的保留空间；拿不到剩余空间的（离线、需要处理）不算。 */
const space = (ls: LocationInfo[]) => ({
  freeBytes: ls.reduce((a, l) => a + (l.free == null ? 0 : Math.max(0, l.free - (l.reserve ?? 0))), 0),
  totalBytes: ls.reduce((a, l) => a + (l.total ?? 0), 0),
  freeMinusReserve: true,
})

/** 刚创建的文件系统里唯一的存储位置：新盘，已启用，还没有数据。 */
const firstDisk: LocationInfo = { ...fresh, desired: 'enabled' }

export const overviewBusy: OverviewData = {
  quickStart: null,
  onlineLocationCount: 3,
  locationCount: 5,
  // 待启用的新买的盘还没投入使用，不算在内。
  locationsNote: '1 离线 · 1 需要处理',
  ...space(mixed.slice(0, 5)),
  cacheOnlyBytes: 1.8 * GiB,
  cacheOnlyAt: ['内置 SSD'],
  // 写缓存里正在复制的 263 个，加上只有一份、要等 WD-8T 上线才能补第二份的（Seagate 上 936 个、WD-8T 上 615 个）。
  shortObjectCount: 1814,
  shortBytes: 11.6 * GiB,
  unfillableObjectCount: 0,
  attention: [
    {
      level: 'bad',
      title: '外置盘 WD-8T 离线 3 天',
      detail: '接回来之后，连着约 10 秒都能访问就自动上线。原因：读取超时：/mnt/wd8t：没有那个设备。其上有 4.2 GiB 的数据没有别处的副本，相关的 612 个文件现在读不了，名字和属性仍可浏览。',
      action: { label: '去上线', page: 'locations', locationId: wd8t.id },
    },
    { level: 'warn', title: '网盘登录已过期', detail: '需要重新授权后才能继续同步；已有副本记为暂不可用。', action: { label: '重新登录', page: 'locations' } },
    {
      level: 'warn',
      title: '内置 SSD 触到保留空间',
      detail: '剩余 48 GiB，低于保留的 50 GiB，暂时不再放入新数据；读和删除不受影响。它是第 4 条绑定（用途=录制）的写缓存，这期间录制的文件直接写持久副本，会慢一些。这里有可淘汰的缓存副本时会淘汰它们，文件过了宽限期删掉、空间回升之后自动恢复；没有的话，要腾出空间，或者调低这个存储位置的保留空间（存储位置详情里“保留空间”旁的“设置”）。',
      action: { label: '调整', page: 'locations' },
    },
    { level: 'warn', title: '“内置 SSD”快满了，有 9.2 GiB 腾不出来', detail: '那里有 1,240 份副本可以删，但要先等 外置盘 WD-8T 上线，确认别的副本完好。接上它就会自动腾出来；也可以选不等。在那之前新文件写到别的存储位置，都放不下时写不进去。', action: { label: '查看', page: 'tasks' } },
    { level: 'warn', title: 'Seagate 一次丢失了大量副本，已暂停对它的自动修复', detail: '它上面 1,204 份有问题的副本没有隔离，也不会从别处补。多半是路径、挂载或账号出了问题：修好后重新检查；确认真的丢了，在任务页继续修复。', action: { label: '查看', page: 'tasks' } },
    { level: 'warn', title: '有设置点名了已经移除的存储位置', detail: '副本要求 归档（第 3 条 · 持久副本要求） 点名的已移除的存储位置 3d5a90c1：持久副本要求里点名它的条目，剩下的凑得满份数的照常算达成，凑不满的、要求每个各一份的算未达成；缓存和备用存储位置少了它。在放置策略页去掉或换掉它。', action: { label: '去修改', page: 'policy' } },
    { level: 'warn', title: '完整性检查发现 3 份副本损坏，已自动隔离', detail: '它们的 object 另有好副本，调和正在补齐。其中 1 份要先删除被隔离的副本，才能在原来的存储位置补一份，在那之前这个文件副本不足。', action: { label: '去处理', page: 'tasks' } },
  ],
  locations: mixed.slice(0, 5),
  tasks: [
    { label: '调和', value: '复制中 · 剩 263 个 object 1.8 GiB' },
    { label: '整理', value: '刷出之后顺带做' },
    { label: '回收', value: '空闲 · 下次约 1 分钟后，2,938 份旧数据等待删除' },
    { label: '上次检查', value: '2 天前 · 3 份副本损坏（已隔离）· 232,158 份读不到' },
  ],
  metadata: { path: '~/.local/share/filestore/fs.db', size: 38 * 1024 ** 2, backup: { last: NOW - 6 * 24 * 3600_000 }, snapshot: { every: 6 * 3600_000, lastOk: NOW - 2 * 24 * 3600_000 }, integrity: '通过' },
  access: { web: '127.0.0.1:8080，本机，无登录', webdav: '/dav/', mountCount: 2, mountHost: 'nas-home', boost: false },
}

/** 离线的盘接回来了，过一会儿自动上线。 */
export const overviewReachable: OverviewData = {
  ...overviewBusy,
  attention: overviewBusy.attention.map((a) =>
    a.action.locationId === wd8t.id
      ? { ...a, title: '外置盘 WD-8T 又能访问了，约 8 秒后自动上线', detail: '不用做什么；不想等就点“上线”。其上有 4.2 GiB 的数据没有别处的副本，相关的 612 个文件现在读不了，名字和属性仍可浏览。' }
      : a,
  ),
  locations: overviewBusy.locations.map((l) => (l.id === wd8t.id ? { ...l, reachable: true, autoBack: { waitMs: 10_000, inMs: 8000 } } : l)),
}

/** 又能访问了，但自动上线失败：说原因和什么时候再试。 */
export const overviewBackFailed: OverviewData = {
  ...overviewBusy,
  attention: overviewBusy.attention.map((a) =>
    a.action.locationId === wd8t.id
      ? { ...a, title: '外置盘 WD-8T 又能访问了，但自动上线失败', detail: '原因：存储位置是只读的。约 35 秒后再试；修好之后不想等就点“上线”。其上有 4.2 GiB 的数据没有别处的副本，相关的 612 个文件现在读不了，名字和属性仍可浏览。' }
      : a,
  ),
  locations: overviewBusy.locations.map((l) => (l.id === wd8t.id ? { ...l, reachable: true, notAttached: 'failed', autoBack: { waitMs: 40_000, inMs: 35_000, failed: '存储位置是只读的' }, lastError: '存储位置是只读的' } : l)),
}

/** 一切正常。 */
export const overviewCalm: OverviewData = {
  ...overviewBusy,
  onlineLocationCount: 3,
  locationCount: 3,
  locationsNote: '全部在线',
  cacheOnlyBytes: 0,
  cacheOnlyAt: [],
  shortObjectCount: 0,
  shortBytes: 0,
  unfillableObjectCount: 0,
  attention: [],
  locations: healthy,
  ...space(healthy),
  tasks: [
    { label: '调和', value: '空闲 · 下次约 4 分钟后' },
    { label: '整理', value: '刷出之后顺带做' },
    { label: '回收', value: '空闲 · 下次约 1 分钟后，2,938 份旧数据等待删除' },
    { label: '上次检查', value: '2 天前 · 全部通过' },
  ],
  metadata: { ...overviewBusy.metadata, backup: { last: null }, snapshot: { every: 6 * 3600_000, lastOk: NOW - 2 * 3600_000 } },
}

/** 刚创建：只有一个存储位置，提示只有一份副本。 */
export const overviewFresh: OverviewData = {
  ...overviewBusy,
  quickStart: [
    { text: '创建文件系统', done: true },
    { text: '添加存储位置', done: true },
    { text: '上传第一个文件', done: false, detail: '用右上角的“上传文件”，或者挂载之后直接往里拷。', actions: [{ label: '挂载', page: 'mounts' }] },
    {
      text: '每个文件存两份',
      done: false,
      detail: '再加一块盘，然后在“放置策略 → 默认策略”里设置持久副本要求，给它新建一个要 2 份的副本要求：两块盘各存一份，坏一块不丢数据。',
      actions: [{ label: '添加存储位置', page: 'locations' }, { label: '去放置策略', page: 'policy' }],
    },
  ],
  onlineLocationCount: 1,
  locationCount: 1,
  locationsNote: '全部在线',
  attention: [{ level: 'info', title: '只有一个存储位置', detail: '现在每个文件只有一份副本，这块盘坏了数据就没了。再添加一块盘，并在放置策略里把持久副本要求设成两份，文件才会有两份副本。', action: { label: '添加', page: 'locations' } }],
  locations: [firstDisk],
  ...space([firstDisk]),
  cacheOnlyBytes: 0,
  cacheOnlyAt: [],
  shortObjectCount: 0,
  shortBytes: 0,
  unfillableObjectCount: 0,
  tasks: [],
  metadata: { ...overviewBusy.metadata, backup: { last: null }, snapshot: { every: 6 * 3600_000, lastOk: null } },
  access: { ...overviewBusy.access, webdav: null, mountCount: 0 },
}
