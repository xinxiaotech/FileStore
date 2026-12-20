import { get } from '../api'
import type { DesiredState, LocationInfo } from '../model/location'

/** `/api/locations` 的一项。 */
export interface ApiLocation {
  id: string
  name: string
  driver: string
  desired: Exclude<DesiredState, 'pending'>
  tags: Record<string, string>
  online: boolean
  /** 启动时接入成功了没有；没有接入的当作离线，原因在 error 里。 */
  attached: boolean
  replicaCount: number
  replicaBytes: number
  onlyCopyCount: number
  onlyCopyBytes: number
  pendingDeleteCount: number
  total: number | null
  free: number | null
  error: string | null
}

/**
 * 接口的存储位置 → 界面的数据形状。后端还没有的（保留空间、匹配的副本要求、状态历史、任务、唯一副本涉及的文件数）不给，
 * 视图在那里标“未实现”；观察状态现在只分得出在线和离线。
 */
export function toLocationInfo(l: ApiLocation): LocationInfo {
  const draining = l.desired === 'drained' && l.replicaCount > 0
  return {
    id: l.id,
    name: l.name,
    driver: l.driver,
    tags: l.tags,
    desired: l.desired,
    observed: l.attached && l.online ? 'online' : 'offline',
    progress: draining ? { label: `还有 ${l.replicaCount.toLocaleString()} 份副本没搬走`, percent: null } : undefined,
    total: l.total,
    free: l.free,
    reserve: null,
    reserveSetting: null,
    objectCount: l.replicaCount,
    bytes: l.replicaBytes,
    uniqueBytes: l.onlyCopyBytes,
    lastError: l.error,
  }
}

export const getLocations = async () => (await get<ApiLocation[]>('/api/locations')).map(toLocationInfo)
