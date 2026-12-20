import type { LocationInfo } from './location'
import type { PageId } from './shell'

export interface AttentionItem {
  /** bad：数据有风险；warn：需要处理；info：提示。 */
  level: 'bad' | 'warn' | 'info'
  title: string
  detail: string
  action: { label: string; page: PageId }
}

export interface OverviewData {
  /** 快速开始清单；全部完成后为 null（清单收起）。 */
  /** 快速开始的几步；detail 是没做完时的说明，actions 是去哪个页面做。全部做完后为 null。 */
  quickStart: { text: string; done: boolean; detail?: string; actions?: { label: string; page: PageId }[] }[] | null
  onlineLocationCount: number
  locationCount: number
  /** 概览的副标题：几个离线、几个需要处理。 */
  locationsNote: string
  freeBytes: number
  totalBytes: number
  /** 只有缓存副本、还没有持久副本的数据。 */
  cacheOnlyBytes: number
  /** 这些数据现在在哪些存储位置上（写缓存、备用存储位置）。 */
  cacheOnlyAt: string[]
  /** 预期位置没有达成的 object 数。 */
  unmetObjectCount: number
  unmetNote: string
  attention: AttentionItem[]
  locations: LocationInfo[]
  tasks: { label: string; value: string }[]
  metadata: { path: string; size: number; lastBackup: number | null; integrity: string }
  access: { web: string; webdav: string | null; mountCount: number; mountHost: string; boost: boolean }
}
