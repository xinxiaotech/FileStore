import { useEffect, useState, type ReactNode } from 'react'
import { dateTime } from '../format'
import type { Connection, Notice } from '../model/fileOps'
import type { DaemonInfo, FilesystemInfo, NavItem, PageId } from '../model/shell'

const ICON: Record<PageId, string> = {
  overview: 'M3 11l9-8 9 8M5 10v10h14V10',
  files: 'M3 6a2 2 0 012-2h4l2 2h8a2 2 0 012 2v9a2 2 0 01-2 2H5a2 2 0 01-2-2z',
  locations: 'M4 7h16v4H4zM4 13h16v4H4zM7 9h.01M7 15h.01',
  policy: 'M6 3v12M18 9v12M6 15a3 3 0 100 .01M18 9a3 3 0 100 .01M6 8c0 4 12 0 12 4',
  tasks: 'M4 12h4l2-6 4 12 2-6h4',
  mounts: 'M12 3v12M7 10l5 5 5-5M4 20h16',
  drivers: 'M9 3v6M15 3v6M6 9h12v3a6 6 0 01-12 0zM12 18v3',
  encryption: 'M6 11h12v9H6zM8.5 11V8a3.5 3.5 0 017 0v3M12 14.5v2',
  settings:
    'M12 15a3 3 0 100-6 3 3 0 000 6zM19 12a7 7 0 00-.1-1.2l2-1.5-2-3.4-2.3 1a7 7 0 00-2-1.2L14 3h-4l-.6 2.7a7 7 0 00-2 1.2l-2.3-1-2 3.4 2 1.5A7 7 0 005 12c0 .4 0 .8.1 1.2l-2 1.5 2 3.4 2.3-1a7 7 0 002 1.2L10 21h4l.6-2.7a7 7 0 002-1.2l2.3 1 2-3.4-2-1.5c.1-.4.1-.8.1-1.2z',
}

export interface AppShellProps {
  fs: FilesystemInfo
  nav: NavItem[]
  active: PageId
  daemon: DaemonInfo
  onNavigate: (id: PageId) => void
  /** 和常驻进程的连接；没给就当连着。 */
  connection?: Connection
  onReconnect?: () => void
  /** 操作结果（成功的几秒后由调用方移走，失败的等用户关掉）。 */
  notices?: Notice[]
  onDismiss?: (id: string) => void
  /** 窄屏上一开始就展开菜单（展示页用）。 */
  defaultMenuOpen?: boolean
  children: ReactNode
}

/**
 * 页面外框：左侧导航加文件系统信息和常驻进程状态，右侧是页面内容。左侧固定在窗口里，不跟着内容滚走。
 * 窄屏上左侧收成顶上的一条，点“菜单”展开。
 */
export function AppShell(p: AppShellProps) {
  const lost = p.connection?.state === 'lost' ? p.connection : null
  const [menu, setMenu] = useState(p.defaultMenuOpen ?? false)
  useEffect(() => {
    if (!menu) return
    const onKey = (e: KeyboardEvent) => e.key === 'Escape' && setMenu(false)
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [menu])
  const waiting = p.nav.reduce((n, i) => n + (i.badge ?? 0), 0)
  return (
    <div className="fs shell">
      <aside className={menu ? 'side open' : 'side'}>
        <div className="side-bar">
          <span className="brand">FileStore</span>
          <span className="here">{p.nav.find((n) => n.id === p.active)?.label}</span>
          <button type="button" className="menu-btn" aria-expanded={menu} onClick={() => setMenu(!menu)}>
            {menu ? '收起' : '菜单'}
            {!menu && waiting > 0 && <span className="badge" aria-label={`${waiting} 件事要处理`}>{waiting}</span>}
          </button>
        </div>
        <div className="side-top">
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
                setMenu(false)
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
          <div className={'daemon-title' + (lost ? ' lost' : '')}><i aria-hidden="true" />{lost ? '连不上常驻进程' : '常驻进程运行中'}</div>
          <div>主机 {p.daemon.host}</div>
          <div>网页 {p.daemon.web}</div>
          <div>{p.daemon.webdav ? `WebDAV 已开启 ${p.daemon.webdav}` : 'WebDAV 未开启'}</div>
          <div>挂载 {p.daemon.mountCount} 个</div>
        </div>
      </aside>
      <main className="content">
        {(lost || (p.notices && p.notices.length > 0)) && (
          <div className="shell-notices" role="status">
            {lost && (
              <div className="note bad">
                <i aria-hidden="true" />
                <div>
                  <b>{`连不上 ${p.daemon.host} 上的常驻进程。`}</b>
                  {`它可能已经停止，或者网络断了。页面上显示的是 ${dateTime(lost.lastOk)} 的数据，现在做的操作会失败。`}
                  <div className="row" style={{ marginTop: 8 }}>
                    {lost.retrying ? <span className="muted">正在重新连接…</span> : <button type="button" className="btn small" onClick={p.onReconnect}>重新连接</button>}
                  </div>
                </div>
              </div>
            )}
            {p.notices?.map((n) => (
              <div className={`note ${n.kind === 'ok' ? 'info' : 'bad'}`} key={n.id}>
                <i aria-hidden="true" />
                <div className="row" style={{ justifyContent: 'space-between', flexWrap: 'nowrap', width: '100%' }}>
                  <span>{n.text}</span>
                  <button type="button" className="btn small" aria-label={`关闭：${n.text}`} onClick={() => p.onDismiss?.(n.id)}>关闭</button>
                </div>
              </div>
            ))}
          </div>
        )}
        {p.children}
      </main>
    </div>
  )
}
