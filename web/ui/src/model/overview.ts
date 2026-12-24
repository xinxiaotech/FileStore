import type { LocationInfo } from './location'
import type { SnapshotBrief } from './settings'
import type { PageId } from './shell'

export interface AttentionItem {
  /** bad：数据有风险；warn：需要处理；info：提示。 */
  level: 'bad' | 'warn' | 'info'
  title: string
  detail: string
  /** 去哪个页面处理；说的是某个存储位置时带上它的 ID，到了直接选中它。 */
  action: { label: string; page: PageId; locationId?: string }
}

/** 写着“后端还没有时不给”的字段留空（undefined）时，视图在那里标“未实现”。 */
export interface OverviewData {
  /** 快速开始的几步；detail 是没做完时的说明，actions 是去哪个页面做。全部做完后为 null。 */
  quickStart: { text: string; done: boolean; detail?: string; actions?: { label: string; page: PageId }[] }[] | null
  onlineLocationCount: number
  locationCount: number
  /** 概览的副标题：几个离线、几个需要处理。 */
  locationsNote: string
  freeBytes: number
  totalBytes: number
  /** 可用空间是否已经扣掉各存储位置的保留空间。 */
  freeMinusReserve: boolean
  /** 只有缓存副本、还没有持久副本的数据；没数出来时为 null。 */
  cacheOnlyBytes: number | null
  /** 它和副本不足的 object 数是多久以前数的，例如“3 分钟前”；现数的不给。 */
  cacheOnlyAgo?: string | null
  /** 这些数据现在在哪些存储位置上（写缓存、备用存储位置）；后端还没有时不给。 */
  cacheOnlyAt?: string[]
  /** 副本不足的 object 有几个：按各文件自己的持久副本要求算，持久副本没有放够；没数出来时为 null。 */
  shortObjectCount: number | null
  /** 它们一共多大；没数出来时为 null。 */
  shortBytes: number | null
  /** 其中按现在的存储位置（都在线、可写）也补不齐的；没数出来时为 null。 */
  unfillableObjectCount: number | null
  attention: AttentionItem[]
  locations: LocationInfo[]
  /** 各后台任务一句话的状态；后端还没有时不给。其中某一项的状态还没有时，那一项不给 value。 */
  tasks?: { label: string; value?: string }[]
  /** size：元数据库文件的大小，取不到时为 null。lastBackup：上次备份的时间，null 是从未备份；backup 整个不给表示后端还没有记录备份时间。snapshot：放到存储位置里的元数据库快照，读不到时不给。integrity：检查元数据库的结果，后端还没有时不给。 */
  metadata: { path: string; size: number | null; backup?: { last: number | null }; snapshot?: SnapshotBrief; integrity?: string }
  /** boost：加速模式是否开启；后端还没有时不给。 */
  access: { web: string; webdav: string | null; mountCount: number; mountHost: string; boost?: boolean }
}
