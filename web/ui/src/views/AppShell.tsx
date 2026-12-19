import type { ReactNode } from 'react'
import type { DaemonInfo, FilesystemInfo, NavItem, PageId } from '../model/shell'

const ICON: Record<PageId, string> = {
  overview: 'M3 11l9-8 9 8M5 10v10h14V10',
  files: 'M3 6a2 2 0 012-2h4l2 2h8a2 2 0 012 2v9a2 2 0 01-2 2H5a2 2 0 01-2-2z',
  locations: 'M4 7h16v4H4zM4 13h16v4H4zM7 9h.01M7 15h.01',
  policy: 'M6 3v12M18 9v12M6 15a3 3 0 100 .01M18 9a3 3 0 100 .01M6 8c0 4 12 0 12 4',
  tasks: 'M4 12h4l2-6 4 12 2-6h4',
  mounts: 'M12 3v12M7 10l5 5 5-5M4 20h16',
  settings:
    'M12 15a3 3 0 100-6 3 3 0 000 6zM19 12a7 7 0 00-.1-1.2l2-1.5-2-3.4-2.3 1a7 7 0 00-2-1.2L14 3h-4l-.6 2.7a7 7 0 00-2 1.2l-2.3-1-2 3.4 2 1.5A7 7 0 005 12c0 .4 0 .8.1 1.2l-2 1.5 2 3.4 2.3-1a7 7 0 002 1.2L10 21h4l.6-2.7a7 7 0 002-1.2l2.3 1 2-3.4-2-1.5c.1-.4.1-.8.1-1.2z',
}

export interface AppShellProps {
  fs: FilesystemInfo
  nav: NavItem[]
  active: PageId
  daemon: DaemonInfo
  onNavigate: (id: PageId) => void
  children: ReactNode
}

/** 页面外框：左侧导航加文件系统信息和常驻进程状态，右侧是页面内容。 */
export function AppShell(p: AppShellProps) {
  return (
    <div className="fs shell">
      <aside className="side">
        <div className="side-top">
          <div className="brand">FileStore</div>
          <div className="fsbox">
            <div className="small">文件系统</div>
            <div className="fsname">{p.fs.name}</div>
            <div className="small mono">{p.fs.dbPath}</div>
          </div>
        </div>
        <nav aria-label="主导航" className="navlist">
          {p.nav.map((n) => (
            <a
              key={n.id}
              href={`#${n.id}`}
              className={n.id === p.active ? 'on' : ''}
              aria-current={n.id === p.active ? 'page' : undefined}
              onClick={(e) => {
                e.preventDefault()
                p.onNavigate(n.id)
              }}
            >
              <svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
                <path d={ICON[n.id]} />
              </svg>
              <span className="grow">{n.label}</span>
              {n.badge ? <span className="badge">{n.badge}</span> : null}
            </a>
          ))}
        </nav>
        <div className="daemon">
          <div className="daemon-title"><i aria-hidden="true" />常驻进程运行中</div>
          <div>主机 {p.daemon.host}</div>
          <div>网页 {p.daemon.web}</div>
          <div>{p.daemon.webdav ? `WebDAV 已开启 ${p.daemon.webdav}` : 'WebDAV 未开启'}</div>
          <div>挂载 {p.daemon.mountCount} 个</div>
        </div>
      </aside>
      <main className="content">{p.children}</main>
    </div>
  )
}
