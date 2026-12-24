import type { DaemonInfo, FilesystemInfo, NavItem } from '../model/shell'
import { PAGE_LABEL, type PageId } from '../model/shell'

const ids: PageId[] = ['overview', 'files', 'locations', 'policy', 'tasks', 'mounts', 'drivers', 'encryption', 'settings']

/** 导航项；badges 里写哪页有几件事要处理。 */
export const nav = (badges: Partial<Record<PageId, number>> = {}): NavItem[] =>
  ids.map((id) => ({ id, label: PAGE_LABEL[id], badge: badges[id] }))

export const filesystem: FilesystemInfo = { name: '家庭库', dbPath: '~/.local/share/filestore/fs.db' }

export const daemon: DaemonInfo = { host: 'nas-home', web: '127.0.0.1:8080', webdav: '/dav/', mountCount: 2 }

export const daemonNoWebdav: DaemonInfo = { ...daemon, webdav: null, mountCount: 0 }
