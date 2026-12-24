/** 页面外框（侧栏）用的数据形状。 */

export type PageId = 'overview' | 'files' | 'locations' | 'policy' | 'tasks' | 'mounts' | 'drivers' | 'encryption' | 'settings'

export interface NavItem {
  id: PageId
  label: string
  /** 导航项右侧的数字：需要处理的事项数。没有就不显示。 */
  badge?: number
}

export interface FilesystemInfo {
  name: string
  /** 元数据库的位置。 */
  dbPath: string
}

/** 常驻进程的状态：界面连着的那个进程，以及它所在的机器。 */
export interface DaemonInfo {
  host: string
  web: string
  /** WebDAV 的路径；没开就是 null。 */
  webdav: string | null
  mountCount: number
}

export const PAGE_LABEL: Record<PageId, string> = {
  overview: '概览',
  files: '文件',
  locations: '存储位置',
  policy: '放置策略',
  tasks: '任务与维护',
  mounts: '访问方式',
  drivers: '驱动',
  encryption: '加密',
  settings: '设置',
}
