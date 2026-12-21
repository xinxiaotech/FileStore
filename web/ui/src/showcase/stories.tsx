import { useState, type ReactNode } from 'react'
import { NOW } from '../fixtures/locations'
import { detailFallback, detailOk, offlineNotice, photos2024 } from '../fixtures/files'
import { connectionLost, dirTree, notices } from '../fixtures/fileOps'
import { mixed } from '../fixtures/locations'
import type { UploadItem } from '../model/fileOps'
import { MoveDialog, UploadPanel } from '../views/FileDialogs'
import { Loading, LoadFailed, PageHead } from '../views/parts'
import { bindings, draftFs, draftRecording, fsLevel, fsLevelNow, matchingLocations, newFileRules, replicaRequirements } from '../fixtures/policy'
import { daemon, filesystem, nav } from '../fixtures/shell'
import { filterEntries, type FileEntry } from '../model/files'
import type { BlobFixture } from '../fixtures/structure'
import { firstWritten } from '../model/structure'
import type { VerifyFixture } from '../fixtures/verify'
import type { ColorBy } from '../views/BlobStructure'
import { FileDetailView } from '../views/FileDetailView'
import { ACTION_LABEL, type LocationInfo } from '../model/location'
import type { MountsData } from '../model/mounts'
import type { OverviewData } from '../model/overview'
import type { BindingDraft, DraftNote, NewFileRules, ReplicaRequirement } from '../model/policy'
import type { SettingsData } from '../model/settings'
import type { DaemonInfo, PageId } from '../model/shell'
import type { MaintainAction, TasksData } from '../model/tasks'
import { AppShell, type AppShellProps } from '../views/AppShell'
import { CreateView, type CreateForm, type CreateViewProps } from '../views/CreateView'
import { FilesView } from '../views/FilesView'
import { LocationsView } from '../views/LocationsView'
import { MountsView } from '../views/MountsView'
import { OverviewView } from '../views/OverviewView'
import { PolicyView, type RequirementPart } from '../views/PolicyView'
import { SettingsView } from '../views/SettingsView'
import { TasksView } from '../views/TasksView'
import type { PolicyPreview } from '../model/policy'
import { impactOf } from '../fixtures/applyRules'
import type { ApplyDir, ApplyGroupId, ApplyRulesData } from '../model/applyRules'
import { ApplyRulesView } from '../views/ApplyRulesView'

/** 把页面放进外框，并在底部记下“触发了什么”。视图本身不含逻辑，这里的状态只是让按钮有反应。 */
function Framed({ active, badges, daemon: dm = daemon, children, last, shell }: { active: PageId; badges?: Partial<Record<PageId, number>>; daemon?: DaemonInfo; children: ReactNode; last: string; shell?: Partial<AppShellProps> }) {
  return (
    <AppShell fs={filesystem} nav={nav(badges)} active={active} daemon={dm} onNavigate={() => {}} {...shell}>
      {children}
      <p className="muted" style={{ marginTop: 12 }}>触发：{last || '（点一个按钮试试）'}</p>
    </AppShell>
  )
}

export function OverviewStory({ data, badges, daemon: dm }: { data: OverviewData; badges?: Partial<Record<PageId, number>>; daemon?: DaemonInfo }) {
  const [last, setLast] = useState('')
  return (
    <Framed active="overview" badges={badges} daemon={dm} last={last}>
      <OverviewView
        data={data}
        now={NOW}
        onGo={(p) => setLast(`去 ${p}`)}
        onUpload={() => setLast('上传文件')}
        onAddLocation={() => setLast('添加存储位置')}
        onBackup={() => setLast('立即备份')}
      />
    </Framed>
  )
}

export function LocationsStory({ locations, first, badges = { locations: 3, tasks: 1 }, daemon: dm }: { locations: LocationInfo[]; first?: string; badges?: Partial<Record<PageId, number>>; daemon?: DaemonInfo }) {
  const [sel, setSel] = useState(first)
  const [last, setLast] = useState('')
  return (
    <Framed active="locations" badges={badges} daemon={dm} last={last}>
      <LocationsView
        locations={locations}
        selectedId={sel}
        now={NOW}
        onSelect={setSel}
        onAction={(a, l) => setLast(`${ACTION_LABEL[a]}：${l.name}`)}
        onAdd={() => setLast('添加存储位置')}
        onOpenRequirement={(name) => setLast(`到放置策略页，选中副本要求“${name}”`)}
      />
    </Framed>
  )
}

export function FilesStory({ entries, selected, offline = true, path, uploads, failed }: { entries: FileEntry[]; selected?: string; offline?: boolean; path: string[]; uploads?: UploadItem[]; failed?: string }) {
  const [sel, setSel] = useState(selected)
  const [last, setLast] = useState('')
  const [filter, setFilter] = useState({ query: '', problemsOnly: false })
  return (
    <Framed active="files" last={last}>
      <FilesView
        path={path}
        filter={filter}
        onFilter={setFilter}
        entries={filterEntries(entries, filter)}
        placeholder={failed && <LoadFailed what={`目录 /${path.join('/')} `} error={failed} onRetry={() => setLast('重试')} />}
        selected={sel}
        detail={[detailOk, detailFallback].find((d) => d.name === sel)}
        offline={offline ? offlineNotice : undefined}
        onEnter={(n) => setLast(`进入目录：${n}`)}
        onOpenDir={(i) => setLast(`打开第 ${i} 层目录`)}
        onSelect={setSel}
        onAction={(a, n) => setLast(`${a}${n ? `：${n}` : ''}`)}
        uploads={uploads && (
          <UploadPanel
            items={uploads}
            onCancel={(id) => setLast(id === 'all' ? '取消全部上传' : `取消上传：${id}`)}
            onRetry={(id) => setLast(`重试：${id}`)}
            onResolve={() => setLast('打开同名文件的确认')}
            onClear={() => setLast('清除上传列表')}
          />
        )}
      />
    </Framed>
  )
}

/** 移动对话框：在示意的目录树里逐层选。 */
export function MoveStory({ from, kind, start, conflict }: { from: string; kind: 'file' | 'dir'; start: string[]; conflict?: boolean }) {
  const [path, setPath] = useState(start)
  const [last, setLast] = useState('')
  return (
    <div>
      <MoveDialog
        from={from}
        kind={kind}
        picker={{ path, dirs: dirTree[path.join('/')] ?? [] }}
        conflict={conflict}
        onOpen={(d) => setPath([...path, d])}
        onUp={() => setPath(path.slice(0, -1))}
        onCancel={() => setLast('取消')}
        onMove={() => setLast(`移到 /${path.join('/')}`)}
      />
      <p className="muted">触发：{last || '（点一个按钮试试）'}</p>
    </div>
  )
}

/** 页面外框的状态：连不上常驻进程、操作结果、读取中、读取失败。 */
export function ShellStory({ state }: { state: 'lost' | 'notices' | 'loading' | 'failed' }) {
  const [last, setLast] = useState('')
  const [shown, setShown] = useState(notices)
  const shell: Partial<AppShellProps> =
    state === 'lost' ? { connection: connectionLost, onReconnect: () => setLast('重新连接') }
      : state === 'notices' ? { notices: shown, onDismiss: (id) => setShown(shown.filter((n) => n.id !== id)) }
      : {}
  return (
    <Framed active={state === 'notices' ? 'files' : 'locations'} last={last} shell={shell}>
      {state === 'lost' && <LocationsView locations={mixed} now={NOW} onSelect={() => {}} onAction={(a) => setLast(a)} onAdd={() => setLast('添加存储位置')} onOpenRequirement={() => {}} />}
      {state === 'notices' && <FilesView path={['照片', '2024']} filter={{ query: '', problemsOnly: false }} onFilter={() => {}} entries={photos2024} offline={offlineNotice} onOpenDir={() => {}} onSelect={() => {}} onAction={(a) => setLast(a)} />}
      {state === 'loading' && <div className="fs"><PageHead title="存储位置" lead="" /><Loading what="存储位置列表" /></div>}
      {state === 'failed' && <div className="fs"><PageHead title="存储位置" lead="" /><LoadFailed what="存储位置列表" error="常驻进程返回 500：元数据库被另一个进程锁着（database is locked）。" onRetry={() => setLast('重试')} /></div>}
    </Framed>
  )
}

/** 单独的文件详情页：选中的 tile 由这里记着，数据来自示意数据。 */
export function FileDetailStory({ blob, firstTile }: { blob: BlobFixture; firstTile?: number }) {
  const [tile, setTile] = useState<number | undefined>(firstTile ?? firstWritten(blob.detail.structure!))
  const [last, setLast] = useState('')
  return (
    <Framed active="files" last={last}>
      <FileDetailView
        detail={blob.detail}
        tile={tile == null ? undefined : blob.tile(tile)}
        onSelectTile={setTile}
        now={NOW}
        onBack={() => setLast('返回文件列表')}
        onAction={(a) => setLast(a)}
      />
    </Framed>
  )
}

/** 文件详情页加核对：格子可以按“能不能读”或“核对状态”着色，左边是核对的控制和结果。 */
export function FileVerifyStory({ blob, v, firstTile }: { blob: BlobFixture; v: VerifyFixture; firstTile?: number }) {
  const [tile, setTile] = useState<number | undefined>(firstTile ?? v.run.problems[0]?.tile ?? firstWritten(blob.detail.structure!))
  const [by, setBy] = useState<ColorBy>(v.run.phase === 'idle' ? 'read' : 'verify')
  const [last, setLast] = useState('')
  return (
    <Framed active="files" last={last}>
      <FileDetailView
        detail={v.detail}
        tile={tile == null ? undefined : v.tile(tile)}
        onSelectTile={setTile}
        now={NOW}
        verify={v.run}
        colorBy={by}
        onColorBy={setBy}
        onVerify={(a) => setLast(a === 'start' ? '开始核对' : a === 'cancel' ? '取消核对' : '关闭结果')}
        onBack={() => setLast('返回文件列表')}
        onAction={(a) => setLast(a)}
      />
    </Framed>
  )
}

/** 文件页：边栏里是摘要，下面有“查看完整详情”入口。 */
export function FilesSummaryStory({ entries, blob }: { entries: FileEntry[]; blob: BlobFixture }) {
  const [last, setLast] = useState('')
  return (
    <Framed active="files" last={last}>
      <FilesView
        path={['视频']}
        entries={entries}
        selected={blob.detail.name}
        detail={blob.detail}
        filter={{ query: '', problemsOnly: false }}
        onFilter={() => {}}
        onOpenDetail={() => setLast('打开完整详情页')}
        onOpenDir={() => {}}
        onSelect={() => {}}
        onAction={(a) => setLast(a)}
      />
    </Framed>
  )
}

export function PolicyStory({ draft: first, target: firstTarget = 'binding', label, notes, preview: pv, requirement, rules, focus }: { draft?: BindingDraft; target?: 'binding' | 'fs'; label?: string; notes?: DraftNote[]; preview?: PolicyPreview; requirement?: ReplicaRequirement; rules?: NewFileRules[]; focus?: string }) {
  const [draft, setDraft] = useState<BindingDraft | undefined>(first)
  const [target, setTarget] = useState(firstTarget)
  const [rows, setRows] = useState(bindings)
  const [editing, setEditing] = useState<ReplicaRequirement | undefined>(requirement)
  const [fillsIn, setFillsIn] = useState<RequirementPart | undefined>()
  const [reqs, setReqs] = useState(replicaRequirements)
  const [last, setLast] = useState('')
  const blank = (): ReplicaRequirement => ({ name: '', clauses: [{ n: 1, selector: '', spreadBy: '', matched: matchingLocations('') }], usedBy: [] })
  const move = (id: string, by: -1 | 1) => {
    const i = rows.findIndex((r) => r.id === id)
    const next = [...rows]
    ;[next[i], next[i + by]] = [next[i + by], next[i]]
    setRows(next)
    setLast(`第 ${i + 1} 条${by < 0 ? '上移' : '下移'}`)
  }
  return (
    <Framed active="policy" last={last}>
      <PolicyView
        bindings={rows}
        fsLevel={fsLevel}
        replicaRequirements={reqs}
        focusRequirement={focus}
        newFileRules={rules ?? newFileRules}
        draft={draft}
        draftTarget={target}
        draftLabel={draft ? label : undefined}
        draftId={target === 'fs' ? 'fs' : label?.match(/\d+/)?.[0]}
        draftNotes={draft ? notes : undefined}
        preview={draft ? pv : undefined}
        onDraft={setDraft}
        onNewBinding={() => { setDraft({ ...draftRecording, condition: [] }); setTarget('binding'); setLast('新建绑定') }}
        onEdit={(id) => { setDraft(id === 'fs' ? draftFs : draftRecording); setTarget(id === 'fs' ? 'fs' : 'binding'); setLast(id === 'fs' ? '编辑文件系统级设置' : `编辑绑定 ${id}`) }}
        onMove={move}
        onSave={() => setLast('保存绑定')}
        onCancel={() => { setDraft(undefined); setLast('取消') }}
        onDelete={draft && target === 'binding' && label ? () => { setDraft(undefined); setLast('删除绑定') } : undefined}
        onNewReplicaRequirement={() => { setEditing(blank()); setFillsIn(undefined); setLast('新建副本要求') }}
        onNewReplicaRequirementFor={(part) => { setEditing(blank()); setFillsIn(part); setLast(`新建副本要求，保存后填回${{ placement: '预期位置', readCache: '读缓存', writeCache: '写缓存' }[part]}`) }}
        replicaRequirementFor={editing ? fillsIn : undefined}
        fallbackMatched={draft ? matchingLocations(draft.fallback) : undefined}
        onEditReplicaRequirement={(name) => { setEditing(reqs.find((x) => x.name === name)); setLast(`编辑副本要求 ${name}`) }}
        replicaRequirementDraft={editing}
        onReplicaRequirementDraft={setEditing}
        onSaveReplicaRequirement={() => {
          if (editing && editing.name && !reqs.some((x) => x.name === editing.name)) setReqs([...reqs, editing])
          if (fillsIn && draft && editing) setDraft({ ...draft, [fillsIn]: editing.name })
          setEditing(undefined)
          setFillsIn(undefined)
          setLast('保存副本要求')
        }}
        onCancelReplicaRequirement={() => { setEditing(undefined); setFillsIn(undefined); setLast('取消') }}
        onDeleteReplicaRequirement={editing && reqs.some((x) => x.name === editing.name) ? () => { setEditing(undefined); setLast(`删除副本要求 ${editing.name}`) } : undefined}
        onEditRules={(dir) => setLast(`编辑 ${dir} 的新文件规则`)}
        onApplyRules={(dir) => setLast(`对 ${dir} 里已有的文件应用`)}
        onDeleteRules={(dir) => setLast(`删除失效的规则 ${dir}`)}
        onReattachRules={(dir) => setLast(`把 ${dir} 的规则重新设到别的目录`)}
      />
    </Framed>
  )
}

/** 现在的后端给得出的放置策略页：只有文件系统级设置，其余各块标“未实现”。 */
export function PolicyNowStory({ draft: first, notes, saved }: { draft?: BindingDraft; notes?: DraftNote[]; saved?: DraftNote[] }) {
  const [draft, setDraft] = useState<BindingDraft | undefined>(first)
  const [last, setLast] = useState('')
  const no = (what: string) => () => setLast(`${what}（没有实现，弹出说明）`)
  return (
    <Framed active="policy" last={last}>
      <PolicyView
        fsLevel={fsLevelNow}
        notes={draft ? undefined : saved}
        draft={draft}
        draftTarget="fs"
        draftId="fs"
        draftNotes={draft ? notes : undefined}
        fallbackMatched={draft ? matchingLocations(draft.fallback) : undefined}
        onDraft={setDraft}
        onEdit={() => { setDraft(first); setLast('编辑文件系统级设置') }}
        onSave={() => setLast('保存文件系统级设置')}
        onCancel={() => { setDraft(undefined); setLast('取消') }}
        onNewBinding={no('新建绑定')}
        onMove={no('调整顺序')}
        onNewReplicaRequirement={no('新建副本要求')}
        onNewReplicaRequirementFor={no('新建副本要求')}
        onEditReplicaRequirement={no('编辑副本要求')}
        onReplicaRequirementDraft={no('编辑副本要求')}
        onSaveReplicaRequirement={no('保存副本要求')}
        onCancelReplicaRequirement={no('取消')}
        onEditRules={no('编辑新文件规则')}
        onApplyRules={no('对已有文件应用')}
        onDeleteRules={no('删除规则')}
        onReattachRules={no('重新设到别的目录')}
      />
    </Framed>
  )
}

export function TasksStory({ data, busy, queuedActions }: { data: TasksData; busy?: MaintainAction[]; queuedActions?: MaintainAction[] }) {
  const [last, setLast] = useState('')
  return (
    <Framed active="tasks" badges={(data.check?.lostObjects ?? 0) > 0 || data.repairPaused.length > 0 || (data.quarantined?.length ?? 0) > 0 ? { tasks: 1 } : {}} last={last}>
      <TasksView data={data} now={NOW} busy={busy} queuedActions={queuedActions} onTask={(id, a) => setLast(`${a}：${id}`)} onPauseAll={() => setLast('全部暂停')} onMaintain={(w) => setLast(w)} onDeleteQuarantined={(w) => setLast(w === 'all' ? '删除全部被隔离的副本（先弹出确认）' : `删除被隔离的副本 ${w.length} 份（先弹出确认）：${w.join('、')}`)} onResumeRepair={(l) => setLast(`照常修复 ${l}`)} onBoost={(l) => setLast(`加速模式：${l}`)} onOpenFile={(f) => setLast(`打开文件：${f}`)} onSetPeriodic={() => setLast('设置定期检查')} />
    </Framed>
  )
}

export function MountsStory({ data, busy }: { data: MountsData; busy?: boolean }) {
  const [form, setForm] = useState(data.form)
  const [last, setLast] = useState('')
  return (
    <Framed active="mounts" daemon={{ ...daemon, mountCount: data.mounts.filter((m) => m.status === 'mounted').length }} last={last}>
      <MountsView data={{ ...data, form }} busy={busy} onForm={setForm} onMount={() => setLast('挂载')} onUnmount={(m) => setLast(`卸载：${m}`)} onRemount={(m) => setLast(`重新挂载：${m}`)} onForget={(m) => setLast(`清除记录：${m}`)} onAutoMount={(m, on) => setLast(`${on ? '勾上' : '取消'}自动挂载：${m}`)} onRefresh={() => setLast('刷新')} onPick={(n) => setLast(`选中：${n}`)} onOpen={(n) => setLast(`打开：${n}`)} onUp={() => setLast('上一级')} onMkdir={() => setLast('新建目录')} onChoose={() => setLast('用选中的作挂载点')} />
    </Framed>
  )
}

export function SettingsStory({ data }: { data: SettingsData }) {
  const [last, setLast] = useState('')
  const [defaults, setDefaults] = useState(data.defaults)
  const l = (s: string) => () => setLast(s)
  return (
    <Framed active="settings" daemon={{ ...daemon, web: data.access.listen }} last={last}>
      <SettingsView data={data} now={NOW} onRename={l('改名')} onBackup={l('立即备份')} onVerify={l('检查元数据库')} onRestore={l('从备份恢复')} onSetAuth={l('设置登录')} onStop={l('停止常驻进程')} onWebdavHelp={l('WebDAV 使用说明')} defaults={defaults} onDefaults={setDefaults} onSave={l('保存')} />
    </Framed>
  )
}

export function CreateStory({ busy, error, pathEditable, owner = '' }: Pick<CreateViewProps, 'busy' | 'error' | 'pathEditable'> & { owner?: string }) {
  const [form, setForm] = useState<CreateForm>({ name: '家庭库', dbPath: '/home/user/.local/share/filestore/fs.db', owner, tileSize: '64 MiB' })
  return <CreateView form={form} onForm={setForm} onCreate={() => {}} busy={busy} error={error} pathEditable={pathEditable} />
}

/** 对已有文件应用的确认页：勾选在这里记着，改了选择后放置影响稍后重算。 */
export function ApplyRulesStory({ data: first, open = [] }: { data: ApplyRulesData; open?: string[] }) {
  const [data, setData] = useState(first)
  const [expanded, setExpanded] = useState(open)
  const [last, setLast] = useState('')
  const update = (id: ApplyGroupId, fn: (d: ApplyDir) => ApplyDir) => {
    const groups = data.groups.map((g) => (g.id === id ? { ...g, dirs: g.dirs.map(fn) } : g))
    setData({ ...data, groups, impact: null })
    setTimeout(() => setData((d) => ({ ...d, impact: impactOf(d.groups) })), 600)
  }
  const all = (d: ApplyDir, on: boolean): ApplyDir => ({ ...d, onCount: on ? d.fileCount : 0, files: d.files?.map((f) => ({ ...f, on })) })
  return (
    <Framed active="policy" last={last}>
      <ApplyRulesView
        data={data}
        expanded={expanded}
        onGroup={(id, on) => update(id, (d) => all(d, on))}
        onDir={(id, path, on) => update(id, (d) => (d.path === path ? all(d, on) : d))}
        onFile={(id, path, name, on) =>
          update(id, (d) => (d.path === path ? { ...d, onCount: d.onCount + (on ? 1 : -1), files: d.files?.map((f) => (f.name === name ? { ...f, on } : f)) } : d))
        }
        onExpand={(id, path) => { const k = `${id}:${path}`; setExpanded(expanded.includes(k) ? expanded.filter((x) => x !== k) : [...expanded, k]) }}
        onBack={() => setLast('返回放置策略')}
        onStart={() => setLast('开始应用（后台任务）')}
      />
    </Framed>
  )
}
