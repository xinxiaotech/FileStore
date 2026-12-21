import { get } from '../api'
import { dbCheckText, lastCheckText } from '../api/status'
import { checkAttention, locationAttention, setIntent, useApp } from '../app'
import { useLoad } from '../hooks'
import type { AttentionItem, OverviewData } from '../model/overview'
import { navigate } from '../route'
import { OverviewView } from '../views/OverviewView'

/** 快速开始要另外读的两件事：根目录里有没有东西、每个 object 存几份。读不到就当还没做。 */
async function loadProgress(): Promise<{ hasFiles: boolean; copies: number }> {
  const [ls, policy] = await Promise.all([
    get<{ entries: unknown[] }>('/api/ls', { path: '/' }),
    get<{ copies: number }>('/api/policy'),
  ])
  return { hasFiles: ls.entries.length > 0, copies: Number(policy.copies) }
}

export function OverviewPage() {
  const { status, locations, now } = useApp()
  const progress = useLoad(loadProgress, [], 10_000).data

  const offline = locations.filter((l) => l.observed === 'offline' && l.desired !== 'offline').length
  const attention: AttentionItem[] = [...checkAttention(status), ...locationAttention(locations, now)]
  if (locations.length === 0) {
    attention.push({ level: 'info', title: '还没有存储位置', detail: '添加一块盘或一个目录后，文件才有地方存放。', action: { label: '添加', page: 'locations' } })
  } else if (locations.length === 1) {
    attention.push({ level: 'info', title: '只有一个存储位置', detail: '现在每个文件只有一份副本，这块盘坏了数据就没了。再添加一块盘，并把每个 object 存的份数设成两份，文件才会有两份副本。', action: { label: '添加', page: 'locations' } })
  }

  const steps: NonNullable<OverviewData['quickStart']> = [
    { text: '创建文件系统', done: true },
    { text: '添加存储位置', done: locations.length > 0, detail: '一块盘、一个分区或一个目录；文件内容存在那里。', actions: [{ label: '添加存储位置', page: 'locations' }] },
    { text: '上传第一个文件', done: progress?.hasFiles ?? false, detail: '用右上角的“上传文件”，或者挂载之后直接往里拷。', actions: [{ label: '挂载', page: 'mounts' }] },
    {
      text: '每个文件存两份',
      done: locations.length >= 2 && (progress?.copies ?? 1) >= 2,
      detail: '再加一块盘，然后把每个 object 存的份数改成 2 份：两块盘各存一份，坏一块不丢数据。现在份数要用命令行 fs policy 改。',
      actions: [{ label: '添加存储位置', page: 'locations' }, { label: '去放置策略', page: 'policy' }],
    },
  ]

  const data: OverviewData = {
    // 还没读到进度时先不显示清单，免得已经做完的人看到它闪一下。
    quickStart: progress && steps.some((s) => !s.done) ? steps : null,
    onlineLocationCount: status.onlineLocationCount,
    locationCount: status.locationCount,
    locationsNote: status.locationCount === 0 ? '还没有' : offline ? `${offline} 离线` : '全部在线',
    freeBytes: status.capacityFree,
    totalBytes: status.capacityTotal,
    freeMinusReserve: false,
    cacheOnlyBytes: status.cacheOnlyBytes,
    attention,
    locations,
    // 调和、整理、回收的状态后端还没有，不给值，视图标“未实现”。
    tasks: [{ label: '调和' }, { label: '整理' }, { label: '回收' }, { label: '上次检查', value: lastCheckText(status.lastCheck, now) }],
    metadata: {
      path: status.dbPath,
      size: status.dbBytes,
      backup: { last: status.backup.last },
      integrity: dbCheckText(status.dbCheck, now),
    },
    access: {
      web: `${status.listen}${status.auth ? '，已设置登录' : '，无登录'}`,
      webdav: status.webdav ? '/dav/' : null,
      mountCount: status.mountCount,
      mountHost: status.host,
    },
  }

  return (
    <OverviewView
      data={data}
      now={now}
      onGo={(page) => navigate(page)}
      onUpload={() => {
        setIntent('upload')
        navigate('files')
      }}
      onAddLocation={() => {
        setIntent('add-location')
        navigate('locations')
      }}
      // 备份的对话框在设置页：带着意图过去，到了直接打开。
      onBackup={() => {
        setIntent('backup')
        navigate('settings')
      }}
    />
  )
}
