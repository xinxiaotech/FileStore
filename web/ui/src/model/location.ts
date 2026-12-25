import { shortSpan, size } from '../format'
import type { Clause } from './policy'
import type { PendingDelete } from './pendingDelete'
import type { BenchmarkInfo } from './benchmark'
import type { Reserve } from './units'

/** 匹配到某个存储位置的副本要求：名字、全部条目，和其中匹配到它的条目（序号）。 */
export interface MatchedRequirement {
  name: string
  clauses: Clause[]
  hit: number[]
}

export type ReserveLayer = 'location' | 'global' | 'builtin' | 'merge'
export const RESERVE_LAYER_LABEL: Record<ReserveLayer, string> = { location: '这个存储位置自己的设置', global: '和整个文件系统一样', builtin: '内置默认', merge: '合并要用的，比设置的多' }

/** 定期检查的一层设置：周期（毫秒），或 'off'（不定期检查）。 */
export type CheckEvery = number | 'off'

const DAY_MS = 24 * 3600_000

/** 定期检查周期的说法：“每 30 天”“每 12 小时”“不定期检查”。 */
export function checkEveryText(c: CheckEvery): string {
  if (c === 'off') return '不定期检查'
  return c % DAY_MS === 0 ? `每 ${c / DAY_MS} 天` : `每 ${Math.ceil(c / 3600_000)} 小时`
}

/** 周期按天数编辑时的初值：不满一天的算一天。 */
export const checkEveryDays = (c: CheckEvery | null | undefined, fallback = 30) => (typeof c === 'number' ? Math.max(1, Math.round(c / DAY_MS)) : fallback)

/** 天数换成周期（毫秒）。 */
export const daysToCheckEvery = (days: number): CheckEvery => days * DAY_MS

/** 定期检查的开销，设置的地方都要说明。 */
export const CHECK_COST_NOTE = '定期检查把到期的副本整份读出来核对（校验和是对整份数据算的，只能整份读）：一轮读的数据量等于到期副本的总大小，在网盘上是流量和时间。新写下、还没核对过的副本也算到期，大约一天内会被读回核对一次。'

/** 不定期检查的后果。 */
export const CHECK_OFF_NOTE = '不定期检查：这里长期不读的数据坏了不会被发现，只有读到它、或者手动检查时才发现；那时如果别处的副本也坏了，就来不及修复了。'

/**
 * 存储位置在界面里的数据形状。视图只认这里的类型，不关心数据从哪来；
 * 示意数据（fixtures）和接口（api/locations.ts）都按它来。
 * 写着“后端还没有时不给”的字段留空（undefined）时，视图在那里标“未实现”。
 */

/** 用户想要的目标状态。 */
export type DesiredState = 'pending' | 'enabled' | 'read-only' | 'offline' | 'drained'

/** 系统观察到的实际状态。 */
export type ObservedState = 'online' | 'confirming' | 'offline' | 'needs-action' | 'read-only' | 'degraded'

/**
 * 删掉了、还占着的现在是哪种情形：没有还占着的、正在合并、做到一半先做插进来的、该合并了等别的存储位置、任务暂停着、没有常驻进程、
 * 正在排空或没有启用、后台很快会做、占到一半才做、太零散只在要求时做、先等旧的副本换完、取消了歇着、没有地方抄、
 * 上次没有做成。
 */
export type MergeCase =
  | 'nothing'
  | 'running'
  | 'gave_way'
  | 'waiting'
  | 'paused'
  | 'no_daemon'
  | 'not_in_use'
  | 'soon'
  | 'until_half'
  | 'scattered'
  | 'after_rewrite'
  | 'cancelled'
  | 'no_room'
  | 'failed'

export interface MergeInfo {
  case: MergeCase
  /** 给人看的一句：什么时候腾出来，现在为什么不腾。和命令行说的一样，由服务端给。 */
  text: string | null
  /** 过多久自己再试（毫秒）；不是在等时间的是 null。 */
  retryMs: number | null
  freed: number
  remaining: number
  problem: string | null
  /** 可能还有该去掉的旧内容（启用加密之前的，或者用可能泄露了的密钥加密的）：没有还占着的，也还要完整地合并一遍。 */
  oldContent: boolean
  /** 有几个段文件有读不出来、认不出来的地方。 */
  damaged: number
}

/** 已经在做、排着或者暂停着：不用再要求合并。 */
export const mergeUnderWay = (m: MergeInfo): boolean => m.case === 'running' || m.case === 'gave_way' || m.case === 'waiting' || m.case === 'paused'

export interface LocationInfo {
  id: string
  name: string
  driver: string
  tags: Record<string, string>
  desired: DesiredState
  observed: ObservedState
  /** 排空、下线这类需要时间的期望状态的进度；percent 为 null 表示不知道总量。 */
  progress?: { label: string; percent: number | null }
  /** 下线或排空中：上线、取消排空之后回到的期望状态（下线或排空之前的启用或只读）。不在下线或排空时不给。 */
  resumeDesired?: 'enabled' | 'read-only'
  /** 排空中：这次排空可不可以把保底份数需要、别处放不下的副本放到备用存储位置。不在排空时不给。 */
  drainFallback?: boolean
  /** 排空中：保底份数还要靠它们、别处放不下而留在这里的副本（受保护的缓存副本），排空等着它们。不在排空时不给。 */
  drainProtected?: { count: number; bytes: number }
  /**
   * 排空中：别处放不下（符合条件的存储位置不够、离线、写满或触到保留空间）而留在这里的副本，排空等着它们。不在排空时不给。
   * namedCount 是其中因为设置点名了这里、又没有别的存储位置可选才放不下的份数，namedBy 是那些设置：不改它们就搬不走。
   */
  drainUnplaced?: { count: number; bytes: number; namedCount?: number; namedBy?: string[] }
  /** 排空中：别处的份数够了、但有的在读不到的存储位置（at，名字）上，因此先留在这里的副本，排空等它们上线。不在排空时不给。 */
  drainUnreachable?: { count: number; bytes: number; at: string[] }
  /** 意外离线（或者没有接入成功）之后又能访问了（系统读到了它自己的身份标记），等着自动上线或者用户上线。不给等于不知道。 */
  reachable?: boolean
  /** 离线后自动上线的开关；后端还没有时不给。 */
  autoOnline?: boolean
  /**
   * 现在离线、会自动上线：又能访问之后要连着多久都能访问（毫秒），和又能访问了的大约还有多久恢复（还访问不到时为 null）。
   * failed 是这次离线之后已经试过、上一次失败的原因；stuck 是正在自动上线、过了好一会儿还没有回应。
   * 要用户上线的（自己下线的、没有试过接入的、关了自动上线的）和在线的不给。
   */
  autoBack?: { waitMs: number; inMs: number | null; failed?: string; stuck?: boolean }
  /**
   * 离线、并且不是使用中丢失的，而是现在没有接入：failed 是启动时或上次上线时没有接入成功（原因在 lastError 里），
   * never-tried 是没有试过（例如下线之后只改了期望状态）。使用中意外离线的、在线的不给。
   */
  notAttached?: 'failed' | 'never-tried'
  /** 之后写进去的加不加密；后端还没有时不给。 */
  encrypted?: boolean
  /** 启用或停用加密之后，还没有换过来的副本数；没有或还没数出来时不给。 */
  encryptionLeft?: number
  /** 当前观察状态是从什么时候开始的（毫秒时间戳）。 */
  since?: number
  /** 所在的盘的总空间和剩余空间，别的程序也在用；不知道时为 null。 */
  total: number | null
  free: number | null
  /** 和它在同一块盘上、共用上面两个数的别的存储位置（名字）；没有或不知道时可以不给。 */
  sameDisk?: string[]
  /** 保留空间的生效值（字节）；剩余空间不高于它就不再放入新数据（触到保留空间）。生效值是 0（不保留，或只按比例而总空间不知道）时为 null。 */
  reserve: number | null
  /** 生效值来自哪一层：这个存储位置自己的设置、整个文件系统的设置，还是内置默认。保留空间后端还没有时不给。 */
  reserveFrom?: ReserveLayer
  /** 这个存储位置自己的设置；没有设置（和整个文件系统一样）时为 null。 */
  reserveSetting: Reserve | null
  /** 生效的设置里有比例，总空间却不知道（例如离线），比例这部分暂按 0 算；不给等于没有这种情况。 */
  reserveShareUnknown?: boolean
  /** 定期检查生效的周期，和来自哪一层（这个存储位置自己的设置、整个文件系统的设置、内置默认）；后端还没有时不给。 */
  checkEvery?: CheckEvery
  checkEveryFrom?: ReserveLayer
  /** 这个存储位置自己的定期检查周期；没有设置（和整个文件系统一样）时为 null。 */
  checkEverySetting?: CheckEvery | null
  /** 按生效的周期现在到期的副本：份数和大小（下一轮要读这么多，离线时等它上线）。不定期检查的、读不出来的为 null；后端还没有时不给。 */
  checkDue?: { count: number; bytes: number } | null
  /** 份数和大小（到期的、挡着排空的也一样）是什么时候数的（毫秒）：副本很多时不是每次都现数。现数的可以不给。 */
  countedAt?: number
  objectCount: number
  /** 这里的副本占的字节数（压缩之后的）。 */
  bytes: number
  /** 这些副本压缩之前一共多大。没有时可以不给。 */
  contentBytes?: number
  /** 只有这里有副本的数据：这个存储位置不可用时读不到。 */
  onlyCopyBytes: number
  /** 涉及的文件数；后端还没有时不给。 */
  onlyCopyFileCount?: number
  /** 这里被隔离的副本数（检查时发现损坏或丢失的，不算副本，不在 objectCount 里）；不挡移除，移除时记录一并丢掉。没有时可以不给。 */
  quarantinedCount?: number
  /** 这里等着删除的旧数据（删掉的文件、搬走的副本）：过了宽限期才删，删之前还占着空间，也还不能移除这个存储位置。没有时不给。 */
  pendingDelete?: PendingDelete
  /** 这里的备用副本（凑不够保底份数时临时放在这里的副本）的份数和字节数；它们也算在 objectCount 和 bytes 里。没有时可以不给。 */
  fallbackReplicaCount?: number
  fallbackReplicaBytes?: number
  /**
   * 删掉了、还占着的字节数：段文件驱动，删掉之后要合并才腾出空间。
   * 删掉就腾出空间的驱动、离线的，没有这一项（不给或为 null）。
   */
  reclaimable?: number | null
  /** 合并得怎样，和 reclaimable 一起给：现在是哪种情形；这一次已经腾出的、还要腾出的字节数；读不出来、合并不了的段文件。 */
  merge?: MergeInfo | null
  /** 点名它的设置（副本要求和被哪里引用、备用存储位置），移除之前要先改掉；没有就是空，后端读不出设置时不给。 */
  namedBy?: string[]
  /** 有条目匹配到这个存储位置的副本要求；后端还没有时不给。 */
  matched?: MatchedRequirement[]
  /** 状态历史；后端还没有时不给。 */
  history?: { at: number; text: string }[]
  lastError: string | null
  /** 这个错误发生的时间（毫秒）；不知道时不给或为 null。 */
  lastErrorAt?: number | null
  /** 出错之后的操作已经成功了：错误留着给人看，但不再算需要注意的事。 */
  lastErrorResolved?: boolean
  /** 进行中的任务和排队的待删除项，一句话一条；后端还没有时不给。 */
  tasks?: string[]
  /** 测速：上次的结果、正在测的、现在能不能测；后端还没有时不给。 */
  benchmark?: BenchmarkInfo
  /** 把它用作写缓存的绑定，例如“第 4 条绑定（用途=录制）”；它不接收新数据时，这些文件改为直接写持久副本。没有就不写。 */
  writeCacheOf?: string[]
}

/** 对存储位置能做的操作。 */
export type LocationAction =
  | 'enable'
  /** 需要处理时，打开驱动给出的处理办法（例如重新登录）。 */
  | 'resolve'
  | 'online'
  | 'read-only'
  | 'read-write'
  | 'take-offline'
  | 'drain'
  | 'cancel-drain'
  | 'remove'
  | 'force-remove'
  | 'rename'
  | 'edit-tags'
  | 'set-reserve'
  | 'set-check-every'
  /** 打开或关掉离线后自动上线（现在是开就关，是关就开）。 */
  | 'toggle-auto-online'
  /** 启用或停用加密（现在加密就停用）。 */
  | 'toggle-encryption'
  /** 合并段文件，把删掉了、还占着的腾出来。 */
  | 'merge'
  | 'benchmark'
  | 'cancel-benchmark'

export const DESIRED_LABEL: Record<DesiredState, string> = {
  pending: '待启用',
  enabled: '启用',
  'read-only': '只读',
  offline: '下线',
  drained: '排空',
}

export const OBSERVED_LABEL: Record<ObservedState, string> = {
  online: '在线',
  confirming: '正在确认',
  offline: '离线',
  'needs-action': '需要处理',
  'read-only': '设备只读',
  degraded: '降级',
}

export const ACTION_LABEL: Record<LocationAction, string> = {
  enable: '启用',
  resolve: '处理…',
  online: '上线',
  'read-only': '设为只读',
  'read-write': '恢复读写',
  'take-offline': '下线',
  drain: '排空',
  'cancel-drain': '取消排空',
  remove: '移除',
  'force-remove': '强制移除…',
  rename: '改名',
  'edit-tags': '编辑标签',
  'set-reserve': '设置保留空间',
  'set-check-every': '设置定期检查',
  'toggle-auto-online': '打开或关掉自动上线',
  'toggle-encryption': '启用或停用加密',
  merge: '现在就合并',
  'benchmark': '测速',
  'cancel-benchmark': '取消测速',
}

/** 离线后自动上线：打开和关掉各是什么意思，设置的地方要说明。 */
export const autoOnlineText = (on: boolean): string =>
  on
    ? '不是你下线的，离线之后又能访问、确认还是原来那块盘，过一会儿就自动上线；时好时坏的会多等一会儿。你自己下线的总是等你上线。'
    : '离线之后即使又能访问了，也等你点“上线”。'

/** 又能访问了、会自动上线时，大约还有多久：“约 8 秒后”“马上”；别的情况返回 null。 */
export function autoBackSoon(l: LocationInfo): string | null {
  const ms = l.autoBack?.inMs
  return ms == null ? null : ms <= 0 ? '马上' : `约 ${shortSpan(ms)}后`
}

/** 自动上线卡住了时的说明。 */
export const AUTO_BACK_STUCK_TEXT = '系统正在自动接入它，还没有回应：可能是盘或网络卡住了，检查一下它的连接。这次接入有结果之前不能上线。'

/** 触到保留空间：可用空间已经不高于保留空间（和后端放数据时的判断一样）。 */
export function reserveHit(l: LocationInfo): boolean {
  return l.reserve != null && l.free != null && l.free <= l.reserve
}

/**
 * 一块盘的空间分成几段：这里存了多少（FileStore 的副本，压缩之后的）、删掉了还占着（deleted，要合并才腾出来的，
 * 别的驱动没有这一段，是 0）、其他占用、还剩（free）。
 * 等着删除的旧数据已经不算这里存的，删掉之前算在其他占用里。不知道剩余空间时（离线、驱动给不出）other 是 null；
 * 离线的即使给了 free，也是离线之前的，不用。
 */
export function spaceUse(l: LocationInfo): { here: number; deleted: number; other: number | null; total: number | null } {
  const deleted = l.observed === 'offline' ? 0 : (l.reclaimable ?? 0)
  return { here: l.bytes, deleted, other: l.total != null && l.free != null && l.observed !== 'offline' ? Math.max(0, l.total - l.free - l.bytes - deleted) : null, total: l.total }
}

/** 超过这么多个 object 时，说明段文件驱动记着它们各在哪里要多少内存。 */
const INDEX_WORTH_SAYING = 5_000_000
/** 每个 object 大约要的内存（量出来的是 60 到 75 字节）。 */
const INDEX_BYTES = 70

/** 段文件驱动把每个 object 在哪里都记在内存里：多到值得说时的一句话，别的返回 null。 */
export function indexMemoryText(l: LocationInfo): string | null {
  if (l.reclaimable == null || l.objectCount <= INDEX_WORTH_SAYING) return null
  return `每个 object 在段文件里的什么地方都记在内存里：${l.objectCount.toLocaleString()} 个大约占 ${size(l.objectCount * INDEX_BYTES)} 内存（按每个约 ${INDEX_BYTES} 字节算）。`
}

/** 不知道还剩多少时的说明。 */
export function spaceUnknownText(l: LocationInfo): string {
  const of = l.total != null ? `，总共 ${size(l.total)}` : ''
  if (l.observed === 'offline') return `离线，不知道还剩多少${of}`
  return l.observed === 'online' ? `驱动给不出还剩多少${of}` : `现在不知道还剩多少${of}`
}

/** 能否往这里写：期望状态是启用且观察状态为在线；用一句话说明现在为什么不能写，它是写缓存时再说明写入会怎样。能写时返回 null。 */
export function writeBlock(l: LocationInfo): string | null {
  const why = writeBlockReason(l)
  if (why == null || !l.writeCacheOf?.length || drainDone(l)) return why
  return `${why}它是${l.writeCacheOf.join('、')}的写缓存：这期间这些文件的写入不经过写缓存，直接写持久副本，会慢一些。`
}

/** 观察状态是“正在确认”时的说明。 */
const CONFIRMING_TEXT = '刚才接连访问不到它，正在确认是不是离线了，要几秒钟：这期间先不读写它，能访问就接着用，还访问不到就算离线。'

function writeBlockReason(l: LocationInfo): string | null {
  // 用户自己让它停用的，先说这个；排空完成的已经没有数据，在不在线都一样。
  switch (l.desired) {
    case 'pending':
      return '还没有启用，不接收数据。'
    case 'offline':
      return `已下线，系统暂停访问它。接回后点“上线”；上线时会确认接上的是原来那块盘${l.resumeDesired === 'read-only' ? '，之后回到下线之前的只读' : ''}。`
    default:
      if (drainDone(l)) {
        return l.namedBy?.length
          ? `已经排空，这里没有副本了。还有设置点名它（${l.namedBy.join('、')}），到放置策略页改掉它们之后可以移除。`
          : l.pendingDelete
            ? `已经排空，这里没有副本了。还有 ${l.pendingDelete.count.toLocaleString()} 份旧数据等着删除，${l.pendingDelete.problem ? '有的删不掉，原因见“等待删除的旧数据”' : '删完之后可以移除'}。`
            : '已经排空，这里没有副本了，可以移除。'
      }
  }
  // 现在访问不到的，读和写都不行：先说为什么、怎样恢复，再说恢复之后仍然是只读或排空。
  const unreachable = unreachableReason(l)
  if (unreachable != null) {
    // 排空为什么停着在进度那里说（drainOfflineText），不重复。
    const drainNote = `它在排空${l.resumeDesired === 'read-only' ? '；取消排空后回到排空之前的只读' : ''}。`
    return unreachable + (l.desired === 'read-only' ? '它设为了只读：恢复之后仍然不放入新数据。' : l.desired === 'drained' ? drainNote : '')
  }
  if (l.desired === 'read-only') return '已设为只读，不再放入新数据；已有数据照常可读。'
  if (l.desired === 'drained') return `正在排空，不再放入新数据${l.resumeDesired === 'read-only' ? '；取消排空后回到排空之前的只读' : ''}。`
  if (l.observed === 'read-only') return '设备本身是只读的。'
  return reserveHit(l) ? `剩余空间到了保留空间，暂时不接收新数据。${l.reclaimable ? `这里有 ${size(l.reclaimable)} 删掉了、还占着，合并之后腾出来。` : ''}这里有可淘汰的缓存副本时会淘汰它们，文件过了宽限期删掉、空间回升之后自动恢复；没有的话，要腾出空间，或者调低这个存储位置的保留空间（存储位置详情里“保留空间”旁的“设置”）。` : null
}

/** 现在访问不到（正在确认、离线、需要处理）时，说明为什么、怎样恢复；访问得到时返回 null。 */
function unreachableReason(l: LocationInfo): string | null {
  const check = '上线时会确认接上的是原来那块盘。'
  switch (l.observed) {
    case 'confirming':
      return CONFIRMING_TEXT
    case 'offline':
      if (l.autoBack?.stuck) return AUTO_BACK_STUCK_TEXT
      if (l.reachable) {
        const back = `${l.notAttached ? '' : '意外离线过，'}现在又能访问了（读到了它自己的身份标记），`
        const soon = autoBackSoon(l)
        if (soon && l.autoBack?.failed) return `${back}但上次自动上线失败：${l.autoBack.failed}。${soon}再试；修好之后不想等就点“上线”，${check}`
        return soon ? `${back}${soon}自动上线。不想等就点“上线”；${check}` : `${back}但系统不会自动上线。点“上线”恢复使用；上线时会再确认接上的是原来那块盘。`
      }
      if (l.notAttached === 'never-tried') return `现在没有接入它，也没有出错：改期望状态不会接入它。点“上线”开始使用；${check}`
      if (l.autoBack?.failed) {
        return `${l.notAttached ? '没有接入' : '意外离线了'}，上次自动上线失败：${l.autoBack.failed}。能访问之后，连着约 ${shortSpan(l.autoBack.waitMs)}都能访问就再试；修好之后不想等就点“上线”。盘坏了、接不回来时，用“强制移除…”。`
      }
      if (l.autoBack) {
        const how = `接回原来那块盘之后，连着约 ${shortSpan(l.autoBack.waitMs)}都能访问就自动上线；不想等就点“上线”。盘坏了、接不回来时，用“强制移除…”。`
        return l.notAttached ? `没有接入成功（原因见“最近错误”）。${how}` : `意外离线了（例如被拔出、断电或网络断开）。${how}`
      }
      if (l.notAttached === 'failed') return `没有接入成功（原因见“最近错误”），系统不会自动再试。接回或修好之后点“上线”；${check}盘坏了、接不回来时，用“强制移除…”。`
      return `意外离线了（例如被拔出、断电或网络断开），系统不会自动上线。接回后点“上线”；${check}盘坏了、接不回来时，用“强制移除…”。`
    case 'needs-action':
      return `${l.lastError ?? '需要你处理'}，处理后才能访问。`
    default:
      return null
  }
}

/** 离线的存储位置排空做不完的说明：排空的对话框和进度里都要说；它不离线、或者排空完了时返回 null。 */
export function drainOfflineText(l: LocationInfo): string | null {
  if (l.observed !== 'offline' || l.objectCount === 0) return null
  const how = l.autoBack ? '要等它恢复使用（接回后会自动上线，也可以点“上线”），排空才能完成。恢复之后' : '要先点“上线”，排空才能完成。上线之后'
  return `它现在离线，只有这里有的数据读不出来，搬不走：${how}仍是排空，接着搬。`
}

/** namedBy 里备用存储位置的写法；别的都是副本要求。 */
const FALLBACK_SETTING = '备用存储位置'

/** 有没有副本要求点名它（只有备用存储位置点名它的不算）。 */
export const namedByRequirement = (l: LocationInfo): boolean => l.namedBy?.some((n) => n !== FALLBACK_SETTING) ?? false

/** 这里的副本搬不走、是因为设置点名了它。 */
export const drainStuckByNaming = (l: LocationInfo): boolean => l.desired === 'drained' && (l.drainUnplaced?.namedCount ?? 0) > 0

/** 排空中有副本因为别处放不下留在这里时，说明为什么、怎样让排空接着进行；没有时返回 null。 */
export function drainUnplacedText(l: LocationInfo): string | null {
  if (l.desired !== 'drained' || !l.drainUnplaced?.count) return null
  const n = `${l.drainUnplaced.count.toLocaleString()} 份副本（${size(l.drainUnplaced.bytes)}）`
  const fallback = l.drainFallback === false
    ? '这次排空没有允许放到备用存储位置；其中保底份数需要的，取消排空后再排空一次并勾上“保底份数需要、别处放不下的副本放到备用存储位置”，会放到那里。'
    : '备用存储位置只接下保底份数需要的副本，这些副本保底份数不缺，或者没有能放的备用存储位置。'
  const { namedCount = 0, namedBy = [] } = l.drainUnplaced
  const naming = `点名它的设置（${namedBy.join('、')}）没有别的存储位置可选。到放置策略页换成或加上别的存储位置，排空才能完成。`
  if (namedCount === l.drainUnplaced.count) return `${n}搬不走：${naming}${fallback}`
  const some = namedCount > 0 ? `其中 ${namedCount.toLocaleString()} 份是因为${naming}` : ''
  return `${n}按策略在别处放不下（符合条件的存储位置不够、离线、写满或触到保留空间，或者条目点名的存储位置已移除），留在这里，排空不会完成；能放下之后（例如启用或添加符合条件的存储位置、腾出空间）排空接着进行。${some}${fallback}`
}

/** 排空中有副本在等别的存储位置上线时，说明等哪些、为什么；没有时返回 null。 */
export function drainUnreachableText(l: LocationInfo): string | null {
  if (l.desired !== 'drained' || !l.drainUnreachable?.count) return null
  const { count, bytes, at } = l.drainUnreachable
  return `${count.toLocaleString()} 份副本（${size(bytes)}）等存储位置 ${at.join('、')} 上线：策略要的副本里有的在那里，现在读不到。读得到之前这里的先留着，上线之后排空接着进行。`
}

/** 排空中有副本因为保底份数留在这里时，说明为什么、怎样让排空完成；没有时返回 null。 */
export function drainProtectedText(l: LocationInfo): string | null {
  if (l.desired !== 'drained' || !l.drainProtected?.count) return null
  const n = `${l.drainProtected.count.toLocaleString()} 份副本（${size(l.drainProtected.bytes)}）`
  return l.drainFallback === false
    ? `${n}保底份数还要靠它们、别处放不下。这次排空没有允许放到备用存储位置，它们留在这里，排空不会完成；要让排空完成，取消排空后再排空一次，勾上“保底份数需要、别处放不下的副本放到备用存储位置”。`
    : `${n}保底份数还要靠它们、别处放不下，也没有能放的备用存储位置（没有设置、没有符合的、离线、写满或触到保留空间）。它们留在这里，排空不会完成。`
}

/** 排空已经完成：这里没有副本了。 */
export function drainDone(l: LocationInfo): boolean {
  return l.desired === 'drained' && l.objectCount === 0
}

/**
 * 当前状态下可以做的操作，按界面上出现的顺序。
 * 移除要求已排空或下线、并且这里没有副本；不满足时只能强制移除。被隔离的副本不挡移除（对话框里说明有几份）。
 */
export function actionsOf(l: LocationInfo): LocationAction[] {
  const out: LocationAction[] = []
  if (l.desired === 'pending') return ['enable', 'remove']
  // 有的一直删不掉：普通的移除会一直等，强制移除也要点得到。
  const stuck = l.pendingDelete?.problem != null
  if (drainDone(l)) return stuck ? ['remove', 'force-remove', 'cancel-drain'] : ['remove', 'cancel-drain']
  if (l.observed === 'needs-action') out.push('resolve')
  // 下线的，或者意外离线的（期望状态不变，排空中的也一样）：都可以上线，会自动上线的也不必等。
  if (l.desired === 'offline' || l.observed === 'offline') out.push('online')
  if (l.desired === 'enabled') out.push('read-only')
  if (l.desired === 'read-only') out.push('read-write')
  if (l.desired === 'drained') out.push('cancel-drain')
  else out.push('drain')
  if (l.desired !== 'offline') out.push('take-offline')
  if ((l.desired === 'drained' || l.desired === 'offline') && l.objectCount === 0) out.push('remove', ...(stuck ? (['force-remove'] as const) : []))
  else out.push('force-remove')
  return out
}

/** 下线、移除前要现数的份数和大小，现在还没有：正在统计，或者没有数出来。 */
export type Uncounted = { at: 'counting' } | { at: 'failed'; error: string }
