import { createContext, useContext } from 'react'
import type { Status } from './api/status'
import type { LocationInfo } from './model/location'
import type { AttentionItem } from './model/overview'
import { size, span } from './format'

/** 各页面共用的东西：整体状态、存储位置（外框每隔几秒重读）、当前时间、报告操作结果。 */
export interface App {
  status: Status
  locations: LocationInfo[]
  /** 当前时间（毫秒）；视图不读时钟，由页面传进去。 */
  now: number
  /** 在页面顶部报告操作结果：成功的几秒后自己消失，失败的留着直到关掉。 */
  notify: (kind: 'ok' | 'bad', text: string) => void
  /** 做了会改变状态或存储位置的操作之后，立即重读它们。 */
  reload: () => void
}

export const AppContext = createContext<App | null>(null)

export function useApp(): App {
  const app = useContext(AppContext)
  if (!app) throw new Error('useApp 要在外框里面用')
  return app
}

/**
 * 换页时顺便交代的一件事（例如从概览点“上传文件”：到文件页并打开文件选择）。
 * 目标页面挂载时取走，只生效一次。
 */
export type Intent = 'upload' | 'add-location' | 'backup'
let pending: Intent | undefined
export const setIntent = (i: Intent) => {
  pending = i
}
export function takeIntent(i: Intent): boolean {
  if (pending !== i) return false
  pending = undefined
  return true
}

/** 上次完整性检查查出的、需要用户处理的事，概览页列出，导航上计数。重新检查通过后消失。 */
export function checkAttention(status: Status): AttentionItem[] {
  const c = status.lastCheck
  if (!c) return []
  const bad = c.corrupt + c.missing
  const action = { label: '查看', page: 'tasks' as const }
  if (c.lostObjectCount > 0) {
    return [{ level: 'bad', title: `上次检查发现 ${c.lostObjectCount.toLocaleString()} 个 object 没有好副本`, detail: '它们的副本都损坏或丢失，这部分数据读不出来，要从备份找回。', action }]
  }
  if (bad > 0) {
    return [{ level: 'warn', title: `上次检查发现 ${bad.toLocaleString()} 份副本损坏或丢失`, detail: '它们的 object 另有好副本，数据还读得出；有问题的副本还没有处理。', action }]
  }
  return []
}

/** 存储位置里需要用户处理的事，概览页列出，导航上计数。 */
export function locationAttention(locations: LocationInfo[], now: number): AttentionItem[] {
  const out: AttentionItem[] = []
  for (const l of locations) {
    if (l.desired === 'offline' || l.desired === 'pending') continue
    if (l.observed === 'offline') {
      const since = l.since ? ` ${span(now - l.since)}` : ''
      out.push({
        level: l.uniqueBytes > 0 ? 'bad' : 'warn',
        title: `${l.name} 离线${since}`,
        detail:
          (l.uniqueBytes > 0 ? `其上有 ${size(l.uniqueBytes)} 的数据没有别处的副本，相关的文件现在读不了，名字和属性仍可浏览。` : '它上面的数据别处都有副本，读取不受影响。') +
          (l.lastError ? `原因：${l.lastError}` : ''),
        action: { label: '查看', page: 'locations' },
      })
    } else if (l.lastError && !l.lastErrorResolved) {
      out.push({ level: 'warn', title: `${l.name} 最近出过错`, detail: l.lastError, action: { label: '查看', page: 'locations' } })
    }
  }
  return out
}
