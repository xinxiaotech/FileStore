import { ApiError, get, post } from '../api'
import type { CheckEvery, DesiredState, LocationInfo, MergeInfo, ReserveLayer } from '../model/location'
import type { PendingDelete } from '../model/pendingDelete'
import type { SegmentInfo } from '../model/segments'
import type { BenchmarkInfo } from '../model/benchmark'
import type { Submitted } from './tasks'
import { tagsProblem as problemOf, type Tag } from '../model/tag'
import type { Reserve, SizeUnit } from '../model/units'

/** `/api/locations` 的一项。 */
export interface ApiLocation {
  id: string
  name: string
  /** 点名它的设置，例如“副本要求 异地（第 2 条 · 持久副本要求）”“备用存储位置”；设置读不出来时为 null。 */
  namedBy: string[] | null
  driver: string
  /** 之后写进去的加不加密。 */
  encrypted: boolean
  desired: DesiredState
  /** 下线或排空中：上线、取消排空之后回到的期望状态；不在下线或排空时为 null。 */
  resumeDesired: 'enabled' | 'read-only' | null
  /** 排空中：这次排空可不可以用备用存储位置；不在排空时为 null。 */
  drainFallback: boolean | null
  /** 排空中：这里受保护的缓存副本（保底份数还要它们）的份数和字节数，排空等着它们；不在排空时为 null。 */
  protectedCount: number | null
  protectedBytes: number | null
  /** 排空中：这里别处放不下的副本的份数和字节数，排空等着它们；不在排空时为 null。 */
  unplacedCount: number | null
  unplacedBytes: number | null
  /** 其中因为设置点名了它、又没有别的存储位置可选才放不下的份数，和是哪些设置；不在排空时为 null。 */
  unplacedNamedCount: number | null
  unplacedNamedBy: string[] | null
  /** 排空中：别处的份数够了、但有的在读不到的存储位置上，因此先留着的副本的份数和字节数，和等哪些存储位置上线；不在排空时为 null。 */
  unreachableCount: number | null
  unreachableBytes: number | null
  unreachableAt: string[] | null
  tags: Record<string, string>
  /** 在线，可以使用；正在确认时是假。 */
  online: boolean
  /** 接连访问不到，正在确认是不是离线了（几秒钟）：这期间不使用它。 */
  confirming: boolean
  /** 现在接入着没有（启动时或上线时接入成功，没有下线）；没有接入的当作离线，接不上的原因在 error 里。 */
  attached: boolean
  /** 判定离线、或者没有接入之后，又能访问了（读到了它自己的身份标记）。 */
  reachable: boolean
  /** 离线后自动上线的开关。 */
  autoOnline: boolean
  /** 现在离线、会自动上线：又能访问之后要连着多久都能访问（毫秒）；要用户上线的、在线的为 null。 */
  autoBackWait: number | null
  /** 会自动上线、又能访问了：大约还有多久恢复（毫秒）；别的为 null。 */
  autoBackIn: number | null
  /** 会自动上线、这次离线之后已经试过：上一次失败的原因；没有时为 null。 */
  autoBackFailed: string | null
  /** 正在自动上线，过了好一会儿还没有回应。 */
  autoBackStuck: boolean
  /** 下面这些份数和大小是什么时候数的（毫秒）：副本很多时不是每次都现数。 */
  countedAt: number
  replicaCount: number
  replicaBytes: number
  /** 这些副本压缩之前多大。 */
  contentBytes: number
  onlyCopyCount: number
  onlyCopyBytes: number
  pendingDeleteCount: number
  /** 这里等着删除的旧数据（不含进行中的写入的登记）；没有是 null。 */
  pendingDelete: PendingDelete | null
  /** 这里被隔离的副本数；它们不算在 replicaCount 里。 */
  quarantinedCount: number
  /** 这里的备用副本的份数和字节数；它们也算在 replicaCount、replicaBytes 里。 */
  fallbackReplicaCount: number
  fallbackReplicaBytes: number
  total: number | null
  free: number | null
  /** 删掉了、还占着的字节数，合并之后才腾出来；删掉就腾出空间的驱动、离线的是 null。 */
  reclaimable: number | null
  /** 合并得怎样；不用合并的驱动、离线的是 null。 */
  merge: MergeInfo | null
  /** 和它在同一块盘上的别的存储位置（名字）；离线的、驱动给不出的不在里面。 */
  sameDisk: string[]
  /** 生效的保留空间（字节），0 是不保留。 */
  reserve: number
  /** 生效值来自哪一层。 */
  reserveFrom: ReserveLayer
  /** 这个存储位置自己的设置；用整个文件系统的设置时为 null。 */
  reserveSetting: ApiReserve | null
  /** 可用空间已经不高于保留空间，不接收新数据。 */
  reserveHit: boolean
  /** 生效的设置里有比例，总空间却不知道：比例这部分暂按 0 算。 */
  reserveShareUnknown: boolean
  /** 定期检查生效的周期（毫秒），0 是不定期检查。 */
  checkEvery: number
  /** 生效的周期来自哪一层。 */
  checkEveryFrom: ReserveLayer
  /** 这个存储位置自己的周期（毫秒，0 是不定期检查）；用整个文件系统的设置时为 null。 */
  checkEverySetting: number | null
  /** 按生效的周期现在到期的副本份数和大小；不定期检查的、读不出来的为 null。 */
  checkDueCount: number | null
  checkDueBytes: number | null
  benchmark: BenchmarkInfo
  error: string | null
  /** 这个错误发生的时间（毫秒）；启动时没接入的原因没有时间，为 null。 */
  errorAt: number | null
  /** 出错之后的操作已经成功了，这个问题过去了。 */
  errorResolved: boolean
}

/** 接口里的一层保留空间：字节数和占总空间的百分比，都可以没有；都没有或都是 0 是不保留。 */
export interface ApiReserve {
  bytes: number | null
  percent: number | null
}

const UNIT_BYTES: Record<SizeUnit, number> = { MiB: 1024 ** 2, GiB: 1024 ** 3, TiB: 1024 ** 4 }

/** 接口的字节数 → 表单里的“数 + 单位”：取能整除的最大单位，都不能整除时用 MiB 写成小数。 */
export function toReserve(r: ApiReserve): Reserve {
  const b = r.bytes
  if (b == null) return { size: { value: null, unit: 'GiB' }, percent: r.percent }
  const unit = (['TiB', 'GiB', 'MiB'] as SizeUnit[]).find((u) => b > 0 && b % UNIT_BYTES[u] === 0)
  return {
    size: unit ? { value: b / UNIT_BYTES[unit], unit } : { value: b === 0 ? 0 : Math.round((b / UNIT_BYTES.MiB) * 1000) / 1000, unit: b === 0 ? 'GiB' : 'MiB' },
    percent: r.percent,
  }
}

/** 表单里的保留空间 → 接口的参数（没填的不带；两个都没填是不保留，明说 bytes=0，接口不收两个都不带的）。 */
export function reserveQuery(r: Reserve): { bytes?: number; percent?: number } {
  const bytes = r.size.value == null ? undefined : Math.round(r.size.value * UNIT_BYTES[r.size.unit])
  const percent = r.percent ?? undefined
  return bytes == null && percent == null ? { bytes: 0 } : { bytes, percent }
}

/**
 * 接口的存储位置 → 界面的数据形状。后端还没有的（匹配的副本要求、状态历史、任务、唯一副本涉及的文件数）不给，
 * 视图在那里标“未实现”；观察状态现在只分得出在线、正在确认和离线。
 */
export function toLocationInfo(l: ApiLocation): LocationInfo {
  const draining = l.desired === 'drained' && l.replicaCount > 0
  const protectedCount = l.protectedCount ?? 0
  const unplacedCount = l.unplacedCount ?? 0
  const unreachableCount = l.unreachableCount ?? 0
  const waiting = [
    unplacedCount > 0 ? `${unplacedCount.toLocaleString()} 份别处放不下` : '',
    unreachableCount > 0 ? `${unreachableCount.toLocaleString()} 份等 ${l.unreachableAt?.join('、')} 上线` : '',
    protectedCount > 0 ? `${protectedCount.toLocaleString()} 份为保底份数留着` : '',
  ].filter(Boolean).join('，')
  return {
    id: l.id,
    name: l.name,
    namedBy: l.namedBy ?? undefined,
    driver: l.driver,
    encrypted: l.encrypted,
    tags: l.tags,
    desired: l.desired,
    observed: l.confirming ? 'confirming' : l.attached && l.online ? 'online' : 'offline',
    reachable: l.reachable,
    autoOnline: l.autoOnline,
    autoBack: l.autoBackWait == null ? undefined : { waitMs: l.autoBackWait, inMs: l.autoBackIn, failed: l.autoBackFailed ?? undefined, stuck: l.autoBackStuck || undefined },
    notAttached: l.attached ? undefined : l.error ? 'failed' : 'never-tried',
    progress: draining ? { label: `还有 ${l.replicaCount.toLocaleString()} 份副本没搬走${waiting ? `（其中 ${waiting}）` : ''}`, percent: null } : undefined,
    resumeDesired: l.resumeDesired ?? undefined,
    drainFallback: l.drainFallback ?? undefined,
    drainProtected: l.protectedCount == null ? undefined : { count: l.protectedCount, bytes: l.protectedBytes ?? 0 },
    drainUnplaced: l.unplacedCount == null ? undefined : { count: l.unplacedCount, bytes: l.unplacedBytes ?? 0, namedCount: l.unplacedNamedCount ?? 0, namedBy: l.unplacedNamedBy ?? [] },
    drainUnreachable: l.unreachableCount == null ? undefined : { count: l.unreachableCount, bytes: l.unreachableBytes ?? 0, at: l.unreachableAt ?? [] },
    total: l.total,
    free: l.free,
    reclaimable: l.reclaimable,
    merge: l.merge,
    sameDisk: l.sameDisk,
    reserve: l.reserve > 0 ? l.reserve : null,
    reserveFrom: l.reserveFrom,
    reserveSetting: l.reserveSetting && toReserve(l.reserveSetting),
    reserveShareUnknown: l.reserveShareUnknown,
    checkEvery: toCheckEvery(l.checkEvery),
    checkEveryFrom: l.checkEveryFrom,
    checkEverySetting: l.checkEverySetting == null ? null : toCheckEvery(l.checkEverySetting),
    checkDue: l.checkDueCount == null || l.checkDueBytes == null ? null : { count: l.checkDueCount, bytes: l.checkDueBytes },
    countedAt: l.countedAt,
    objectCount: l.replicaCount,
    bytes: l.replicaBytes,
    contentBytes: l.contentBytes,
    onlyCopyBytes: l.onlyCopyBytes,
    pendingDelete: l.pendingDelete ?? undefined,
    quarantinedCount: l.quarantinedCount,
    fallbackReplicaCount: l.fallbackReplicaCount,
    fallbackReplicaBytes: l.fallbackReplicaBytes,
    benchmark: l.benchmark,
    lastError: l.error,
    lastErrorAt: l.errorAt,
    lastErrorResolved: l.errorResolved,
  }
}

/** 接口里的周期（毫秒，0 是不定期检查）→ 界面的写法。 */
export const toCheckEvery = (ms: number): CheckEvery => (ms === 0 ? 'off' : ms)

/** 界面的周期 → 接口的参数 every（毫秒，0 是不定期检查）。 */
export const checkEveryQuery = (c: CheckEvery) => (c === 'off' ? 0 : c)

/** 接口原样的存储位置列表：要看界面的数据形状里没有的字段（例如启动时接入了没有）时用。 */
export const getApiLocations = () => get<ApiLocation[]>('/api/locations')

export const getLocations = async () => (await getApiLocations()).map(toLocationInfo)

/** 现在就合并，把删掉了、还占着的全部腾出来；在后台进行，立刻返回。 */
export const mergeLocation = (name: string) => post<Submitted>('/api/location/merge', { name })

/** 用段文件的存储位置的全部段文件，照写下的先后。离线时、不用段文件的报错。 */
export const getSegments = (name: string) => get<SegmentInfo[]>('/api/location/segments', { name })

/** 开始测一个存储位置的速度，在后台做，立刻返回。acceptTraffic：在网络上的，用户已经知道会占用多少流量。 */
export const startBenchmark = (name: string, acceptTraffic: boolean) => post<Submitted>('/api/location/benchmark', { name, accept_traffic: acceptTraffic || undefined })

/** 内置的本地目录驱动：目录要已经在，下一步之前就能先看一眼。 */
export const DIR_DRIVER = 'local-dir'

/** 添加存储位置。config 是驱动的配置项。添加之后立即接入，但是待启用：用 setDesired 启用之后才往那里放数据。 */
export const addLocation = (name: string, driver: string, config: Record<string, string>, encrypt: boolean) =>
  // 配置里可能有密钥，放在请求体里，不进地址。
  post('/api/location/add', { name, driver, encrypt: encrypt ? '1' : '0' }, new URLSearchParams({
    config: Object.entries(config)
      .filter(([, v]) => v.trim())
      .map(([k, v]) => `${k}=${v.trim()}`)
      .join('\n'),
  }))

/** 设置期望状态。接口按名称找存储位置。 */
export const setDesired = (name: string, desired: Exclude<DesiredState, 'pending'>) => post('/api/location/desired', { name, desired })

/** 排空。allowFallback 为假时这次排空不用备用存储位置：保底份数需要、别处放不下的副本留在这里，排空不会完成。 */
export const drainLocation = (name: string, allowFallback: boolean) => post('/api/location/desired', { name, desired: 'drained', no_fallback: !allowFallback })

/** 存储位置标签第一处写不进去的原因；都能写时返回 null。 */
export const tagsProblem = (tags: Tag[]) => problemOf(tags, 'location')

/** 接口里一组标签的写法。先用 tagsProblem 检查过。 */
export const tagsQuery = (tags: Tag[]) =>
  tags
    .filter((t) => t.key.trim())
    .map((t) => `${t.key.trim()}=${t.value.trim()}`)
    .join(',')

/** 整体替换一个存储位置的标签。先用 tagsProblem 检查过再调。 */
export const setLocationTags = (name: string, tags: Tag[]) => post('/api/location/tags', { name, tags: tagsQuery(tags) })

export const renameLocation = (name: string, newName: string) => post('/api/location/rename', { name, new_name: newName })

/** 一个存储位置上还有多少东西（`/api/location/usage`）：排空的进度，也是下线和移除前要看的。 */
export interface LocationUsage {
  /** 这些数是什么时候数的（毫秒）。 */
  countedAt: number
  /** 这里的副本数。 */
  replicaCount: number
  /** 其中 object 在别处没有副本的数目和字节数。 */
  onlyCopyCount: number
  onlyCopyBytes: number
  /** 这里等待回收的文件数；还有的时候不能移除。 */
  pendingDeleteCount: number
  /** 这里被隔离的副本数和它们所属 object 的字节数；不挡移除，移除时记录一并丢掉。 */
  quarantinedCount: number
  quarantinedBytes: number
}

export const getUsage = (name: string) => get<LocationUsage>('/api/location/usage', { name })

/** 同上，但是等到现在才开始数的数完：做决定前用。副本很多时要等一会儿，不限时间，由 signal 中断。 */
export const getFreshUsage = (name: string, signal: AbortSignal) => get<LocationUsage>('/api/location/usage', { name, fresh: true }, signal)

/** 移除的结果：quarantined 是一并丢掉的被隔离的副本的记录份数，它们的文件留在原处。 */
export interface Removed {
  /** 从此读不到的 object 数。 */
  lost: number
  /** 要等别的存储位置上线才读得到的 object 数。 */
  unreadable: number
  quarantined: number
  /** 还点名它的设置（强制移除时可能有），从此显示“已移除的存储位置”。 */
  namedBy: string[]
}

/** 移除一个空的存储位置的记录（不动里面的文件）。还有副本、等待回收的文件，或者还有设置点名它时拒绝。 */
export const removeLocation = (name: string) => post<Removed>('/api/location/remove', { name })

/** 强制移除：连同这里的副本记录。confirm 是用户看过的预览给的，会读不到的数据和那时不一样就拒绝（409）。 */
export const forceRemoveLocation = (name: string, confirm: string) => post<Removed>('/api/location/remove', { name, force: true, confirm })

/** 设置一个存储位置自己的保留空间；null 是去掉它自己的设置，用整个文件系统的。 */
export const setLocationReserve = (name: string, setting: Reserve | null) =>
  post('/api/location/reserve', setting == null ? { name, inherit: true } : { name, ...reserveQuery(setting) })

/** 整个文件系统的保留空间（null 是没有设置）和内置默认值。 */
export interface FsReserve {
  setting: ApiReserve | null
  builtin: ApiReserve
}

export const getFsReserve = () => get<FsReserve>('/api/fs/reserve')

/** 设置整个文件系统的保留空间；null 是去掉设置，用内置默认。 */
export const setFsReserve = (setting: Reserve | null) => post<FsReserve>('/api/fs/reserve', setting == null ? { builtin: true } : reserveQuery(setting))

/** 设置一个存储位置自己的定期检查周期；null 是去掉它自己的设置，用整个文件系统的。 */
export const setLocationCheckEvery = (name: string, setting: CheckEvery | null) =>
  post('/api/location/check-every', setting == null ? { name, inherit: true } : { name, every: checkEveryQuery(setting) })

/** 打开或关掉离线后自动上线。 */
export const setAutoOnline = (name: string, on: boolean) => post('/api/location/auto-online', { name, state: on ? 'on' : 'off' })

/** 上线被拒绝：读到的身份标记不是这个存储位置的。 */
export interface OnlineRejected {
  expectedId: string
  foundId: string
  /** 读到的标记属于这个文件系统里的哪个存储位置；不认识时为 null。 */
  foundName: string | null
  /** 配置里的目录；驱动没有这一项时为 null。 */
  path: string | null
}

/**
 * 上线：后端重新接入并核对身份标记，一致才恢复使用；下线的回到下线之前的期望状态（启用或只读）。
 * already 为真表示本来就在线，这时 desired 为 null；否则 desired 是上线之后的期望状态。
 * 身份标记不符时抛出的 ApiError 的 detail 是 OnlineRejected。
 */
export const bringOnline = (name: string) => post<{ already: boolean; desired: Exclude<DesiredState, 'pending'> | null }>('/api/location/online', { name })

/** 从上线失败的错误里取出身份标记不符的细节；别的错误返回 null。 */
export function onlineRejected(e: unknown): OnlineRejected | null {
  const d = e instanceof ApiError ? (e.detail as Partial<OnlineRejected> | null) : null
  return d?.foundId && d.expectedId ? { expectedId: d.expectedId, foundId: d.foundId, foundName: d.foundName ?? null, path: d.path ?? null } : null
}

/** 取消排空：回到排空之前的期望状态（启用或只读），返回它。已经搬走的数据不再搬回。 */
export const cancelDrain = (name: string) => post<{ desired: 'enabled' | 'read-only' }>('/api/location/cancel-drain', { name })
