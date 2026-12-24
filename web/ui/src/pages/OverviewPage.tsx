import { fileTotal, defaultPolicyCopies, getPolicy } from '../api/policy'
import { dbCheckText, lastCheckText } from '../api/status'
import { getTasks, taskStateText } from '../api/tasks'
import { getWaiting } from '../api/waiting'
import { checkAttention, encryptionAttention, locationAttention, policyAttention, setIntent, useApp } from '../app'
import { countedAgo, size } from '../format'
import { useLoad } from '../hooks'
import type { AttentionItem, OverviewData } from '../model/overview'
import { navigate } from '../route'
import { OverviewView } from '../views/OverviewView'

/** 快速开始要另外读的两件事：有没有文件、文件要存几份。读到之前不显示清单。 */
async function loadProgress(): Promise<{ hasFiles: boolean; copies: number }> {
  const policy = await getPolicy()
  return { hasFiles: fileTotal(policy) > 0, copies: defaultPolicyCopies(policy) }
}

export function OverviewPage() {
  const { status, locations, now } = useApp()
  const progress = useLoad(loadProgress, [], 10_000).data
  const tasks = useLoad(getTasks, [], 5000).data
  const short = useLoad(getWaiting, [], 10_000).data?.short ?? []

  const pendingCount = locations.reduce((n, l) => n + (l.pendingDelete?.count ?? 0), 0)
  const offline = locations.filter((l) => l.observed === 'offline' && l.desired !== 'offline').length
  const confirming = locations.filter((l) => l.observed === 'confirming').length
  const attention: AttentionItem[] = [...encryptionAttention(status), ...checkAttention(status), ...locationAttention(locations, now), ...policyAttention(status)]
  // 调和被暂停，又有副本不足的数据：它们要等调和继续才补。
  if (tasks?.reconcilePausedShort) {
    attention.push({ level: 'warn', title: '调和已暂停', detail: `${tasks.reconcilePausedShort.toLocaleString()} 个 object 的副本不足，要等调和继续才会补齐。`, action: { label: '去继续', page: 'tasks' } })
  }
  // 快没空间了，而能腾出来的在等别的存储位置上线：没有快满时不提醒，在任务页和存储位置详情里看。
  for (const s of short) {
    attention.push({ level: 'warn', title: `“${s.location}”快满了，有 ${size(s.bytes)} 腾不出来`, detail: `那里有 ${s.count.toLocaleString()} 份副本可以删，但要先等 ${s.waitingFor.join('、')} 上线，确认别的副本完好。接上它就会自动腾出来；也可以选不等。在那之前新文件写到别的存储位置，都放不下时写不进去。`, action: { label: '查看', page: 'tasks' } })
  }
  if (locations.length === 0) {
    attention.push({ level: 'info', title: '还没有存储位置', detail: '添加一块盘或一个目录后，文件才有地方存放。', action: { label: '添加', page: 'locations' } })
  } else if (locations.length === 1) {
    attention.push({ level: 'info', title: '只有一个存储位置', detail: '现在每个文件只有一份副本，这块盘坏了数据就没了。再添加一块盘，并在放置策略里把持久副本要求设成两份，文件才会有两份副本。', action: { label: '添加', page: 'locations' } })
  }

  const steps: NonNullable<OverviewData['quickStart']> = [
    { text: '创建文件系统', done: true },
    // 待启用的还不能存东西，不算做完。
    { text: '添加存储位置', done: locations.some((l) => l.desired !== 'pending'), detail: locations.length > 0 ? '已经添加，还没有启用：到存储位置页启用它，文件才能存进去。' : '一块盘、一个分区或一个目录；文件内容存在那里。', actions: [{ label: locations.length > 0 ? '去启用' : '添加存储位置', page: 'locations' }] },
    { text: '上传第一个文件', done: progress?.hasFiles ?? false, detail: '用右上角的“上传文件”，或者挂载之后直接往里拷。', actions: [{ label: '访问方式', page: 'mounts' }] },
    {
      text: '每个文件存两份',
      done: locations.length >= 2 && (progress?.copies ?? 1) >= 2,
      detail: '再加一块盘，然后在“放置策略 → 默认策略”里设置持久副本要求，给它新建一个要 2 份的副本要求：两块盘各存一份，坏一块不丢数据。',
      actions: [{ label: '添加存储位置', page: 'locations' }, { label: '去放置策略', page: 'policy' }],
    },
  ]

  const data: OverviewData = {
    // 还没读到进度时先不显示清单，免得已经做完的人看到它闪一下。
    quickStart: progress && steps.some((s) => !s.done) ? steps : null,
    onlineLocationCount: status.onlineLocationCount,
    locationCount: status.locationCount,
    locationsNote: status.locationCount === 0 ? '还没有' : offline ? `${offline} 离线` : confirming ? `${confirming} 正在确认` : '全部在线',
    freeBytes: status.capacityFree,
    totalBytes: status.capacityTotal,
    // 后端报告的可用空间只算能接收新数据的存储位置，已经扣掉保留空间。
    freeMinusReserve: true,
    cacheOnlyBytes: status.cacheOnlyBytes,
    cacheOnlyAgo: countedAgo(status.countedAt, now),
    shortObjectCount: status.shortObjectCount,
    shortBytes: status.shortBytes,
    unfillableObjectCount: status.unfillableObjectCount,
    attention,
    locations,
    // 整理在刷出之后顺带做，另外可以在任务页手动整理（后台任务）。各项的状态读到之前先空着。
    tasks: [
      { label: '调和', value: tasks ? taskStateText(tasks, 'reconcile', now) : '' },
      { label: '整理', value: tasks ? (tasks.running.some((t) => t.task === 'compact') ? taskStateText(tasks, 'compact', now) : '刷出之后顺带做') : '' },
      { label: '回收', value: tasks ? taskStateText(tasks, 'reclaim', now) + (pendingCount > 0 ? `，${pendingCount.toLocaleString()} 份旧数据等待删除` : '') : '' },
      { label: '上次检查', value: lastCheckText(status.lastCheck, now) },
    ],
    metadata: {
      path: status.dbPath,
      size: status.dbBytes,
      backup: { last: status.backup.last },
      snapshot: status.snapshot ? { every: status.snapshot.every || null, lastOk: status.snapshot.lastOk } : undefined,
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
      onGo={(page, locationId) => navigate(page, locationId ? [locationId] : [])}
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
