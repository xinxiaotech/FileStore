import { useEffect, useState } from 'react'
import { PAGE_LABEL, type PageId } from './model/shell'

/**
 * 页面地址放在 # 后面，刷新和前进后退都留在原处：
 * `#/overview`、`#/files/照片/2024`（目录）、`#/file/照片/2024/a.jpg`（文件的完整详情）、`#/locations/<存储位置 ID>`、
 * `#/locations/<存储位置 ID>/segments`（它的段文件）、`#/policy/apply/录播`（对 /录播 已有的文件应用新文件规则）。
 */
export interface Route {
  page: PageId
  /** 页面名之后的各段（已解码）：文件页是路径各段，存储位置页是选中的存储位置 ID，放置策略页是 apply 和目录的各段。 */
  rest: string[]
  /** 文件的完整详情页。 */
  fileDetail: boolean
}

export function parseRoute(hash: string): Route {
  const parts = hash.replace(/^#\/?/, '').split('/').filter(Boolean).map(decodeURIComponent)
  const head = parts[0] ?? 'overview'
  if (head === 'file') return { page: 'files', rest: parts.slice(1), fileDetail: true }
  const page = head in PAGE_LABEL ? (head as PageId) : 'overview'
  return { page, rest: parts.slice(1), fileDetail: false }
}

export function routeHash(page: PageId | 'file', rest: string[] = []): string {
  return '#/' + [page, ...rest.map(encodeURIComponent)].join('/')
}

export function navigate(page: PageId | 'file', rest: string[] = []) {
  location.hash = routeHash(page, rest)
}

export function useRoute(): Route {
  const [route, setRoute] = useState(() => parseRoute(location.hash))
  useEffect(() => {
    const on = () => setRoute(parseRoute(location.hash))
    window.addEventListener('hashchange', on)
    return () => window.removeEventListener('hashchange', on)
  }, [])
  return route
}
