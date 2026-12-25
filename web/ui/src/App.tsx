import { useCallback, useEffect, useMemo, useState } from 'react'
import { onConnection } from './api'
import { getLocations } from './api/locations'
import { getSetup, getStatus } from './api/status'
import { AppContext, checkAttention, encryptionAttention, locationAttention, policyAttention, type App as AppState } from './app'
import { NotImplementedHost } from './components/notImplemented'
import { useLoad, useNow } from './hooks'
import type { Connection, Notice } from './model/fileOps'
import { PAGE_LABEL, type NavItem, type PageId } from './model/shell'
import { DriversPage } from './pages/DriversPage'
import { EncryptionPage } from './pages/EncryptionPage'
import { FilesPage } from './pages/FilesPage'
import { LocationsPage } from './pages/LocationsPage'
import { MountsPage } from './pages/MountsPage'
import { OverviewPage } from './pages/OverviewPage'
import { ApplyRulesPage } from './pages/ApplyRulesPage'
import { PolicyPage } from './pages/PolicyPage'
import { SegmentsPage } from './pages/SegmentsPage'
import { SettingsPage } from './pages/SettingsPage'
import { SetupPage } from './pages/SetupPage'
import { TasksPage } from './pages/TasksPage'
import { navigate, useRoute } from './route'
import { AppShell } from './views/AppShell'
import { LoadFailed, Loading } from './views/parts'

const PAGES = Object.keys(PAGE_LABEL) as PageId[]
/** 连续这么多次请求发不出去，才算连不上常驻进程。 */
const LOST_AFTER = 2
/** 成功的提示留多久。 */
const NOTICE_MS = 5000
let noticeSeq = 0

/** 和常驻进程的连接：由每个接口请求的成败得出。 */
function useConnection(): { connection: Connection; lastOk: number } {
  const [failures, setFailures] = useState(0)
  const [lastOk, setLastOk] = useState(() => Date.now())
  useEffect(
    () =>
      onConnection((ok) => {
        if (ok) setLastOk(Date.now())
        setFailures((n) => (ok ? 0 : n + 1))
      }),
    [],
  )
  return { connection: failures >= LOST_AFTER ? { state: 'lost', lastOk, retrying: false } : { state: 'ok' }, lastOk }
}

function Main() {
  const route = useRoute()
  const now = useNow()
  const status = useLoad(getStatus, [], 5000)
  const locations = useLoad(getLocations, [], 5000)
  const { connection } = useConnection()
  const [retrying, setRetrying] = useState(false)
  const [notices, setNotices] = useState<Notice[]>([])

  const dismiss = useCallback((id: string) => setNotices((ns) => ns.filter((n) => n.id !== id)), [])
  const notify = useCallback<AppState['notify']>(
    (kind, text) => {
      const id = String(++noticeSeq)
      setNotices((ns) => [...ns, { id, kind, text }])
      if (kind === 'ok') setTimeout(() => dismiss(id), NOTICE_MS)
    },
    [dismiss],
  )
  const reloadStatus = status.reload
  const reloadLocations = locations.reload
  const reload = useCallback(() => {
    reloadStatus()
    reloadLocations()
  }, [reloadStatus, reloadLocations])

  const app = useMemo<AppState | null>(
    () => (status.data && locations.data ? { status: status.data, locations: locations.data, now, notify, reload } : null),
    [status.data, locations.data, now, notify, reload],
  )

  if (!app) {
    const error = status.error ?? locations.error
    return <div className="fs" style={{ padding: 28 }}>{error ? <LoadFailed what="文件系统的状态" error={error} onRetry={reload} /> : <Loading what="文件系统的状态" />}</div>
  }

  const badge = locationAttention(app.locations, now).length
  const taskBadge = checkAttention(app.status).length
  const keyBadge = encryptionAttention(app.status).length
  const policyBadge = policyAttention(app.status).length
  const nav: NavItem[] = PAGES.map((id) => ({ id, label: PAGE_LABEL[id], badge: (id === 'locations' ? badge : id === 'tasks' ? taskBadge : id === 'policy' ? policyBadge : id === 'encryption' ? keyBadge : 0) || undefined }))
  const s = app.status
  return (
    <AppContext.Provider value={app}>
      <AppShell
        fs={{ name: s.name || '（没有起名字）', dbPath: s.dbPath }}
        nav={nav}
        active={route.page}
        daemon={{ host: s.host, web: s.listen, webdav: s.webdav ? '/dav/' : null, mountCount: s.mountCount }}
        onNavigate={(id) => {
          navigate(id)
          // 左侧不跟着滚：在长页面下面点别的页面，从头看起。
          window.scrollTo(0, 0)
        }}
        connection={connection.state === 'lost' ? { ...connection, retrying } : connection}
        onReconnect={() => {
          setRetrying(true)
          getStatus().then(reload, () => {}).finally(() => setRetrying(false))
        }}
        notices={notices}
        onDismiss={dismiss}
      >
        {route.page === 'overview' && <OverviewPage />}
        {route.page === 'files' && <FilesPage path={route.rest} detail={route.fileDetail} />}
        {route.page === 'locations' && (route.rest[1] === 'segments' ? <SegmentsPage key={route.rest[0]} id={route.rest[0]} /> : <LocationsPage selectedId={route.rest[0]} />)}
        {route.page === 'policy' && (route.rest[0] === 'apply' ? <ApplyRulesPage key={route.rest.join('/')} dir={'/' + route.rest.slice(1).join('/')} /> : <PolicyPage />)}
        {route.page === 'tasks' && <TasksPage />}
        {route.page === 'mounts' && <MountsPage />}
        {route.page === 'drivers' && <DriversPage />}
        {route.page === 'encryption' && <EncryptionPage />}
        {route.page === 'settings' && <SettingsPage />}
      </AppShell>
      <NotImplementedHost />
    </AppContext.Provider>
  )
}

export default function App() {
  const setup = useLoad(getSetup)
  if (!setup.data) {
    return <div className="fs" style={{ padding: 28 }}>{setup.error ? <LoadFailed what="服务的状态" error={setup.error} onRetry={setup.reload} /> : <Loading what="服务的状态" />}</div>
  }
  return setup.data.needed ? <SetupPage info={setup.data} /> : <Main />
}
