import { useEffect, useRef, useState } from 'react'
import { listDir, pathOf, toFileDetail } from '../api/files'
import { takeIntent, useApp } from '../app'
import { Overlay } from '../components/Overlay'
import { notImplemented } from '../components/notImplemented'
import { useLoad } from '../hooks'
import { filterEntries, type FileFilter } from '../model/files'
import { navigate, routeHash } from '../route'
import { UploadConflictDialog, UploadPanel } from '../views/FileDialogs'
import { FileDetailView } from '../views/FileDetailView'
import { FilesView } from '../views/FilesView'
import { LoadFailed, Loading, Note, PageHead } from '../views/parts'
import { useFileOps, type FileChange } from './fileOps'
import { cancel, clear, conflicts, enqueue, resolve, retry, useUploads } from './uploads'

/** 文件页：`#/files/<目录各段>` 是目录的列表，`#/file/<各段>` 是一个文件的完整详情。 */
export function FilesPage({ path, detail }: { path: string[]; detail: boolean }) {
  // 换了目录或文件就重新开始：选中、筛选、打开的对话框都不带过去。
  const key = path.join('/')
  return detail && path.length > 0 ? <FileDetailPage key={key} path={path} /> : <DirPage key={key} path={path} />
}

/** 换地址但不留历史记录（从一个已经不对的地址换走时用，免得“后退”又回到它）。 */
const replaceRoute = (page: 'files' | 'file', rest: string[]) => location.replace(routeHash(page, rest))

/** 拖进来的东西里的文件；目录的名字另外给出（网页上传不了整个目录）。 */
function droppedFiles(data: DataTransfer): { files: File[]; dirs: string[] } {
  const files: File[] = []
  const dirs: string[] = []
  for (const item of data.items) {
    if (item.kind !== 'file') continue
    const file = item.getAsFile()
    if (!file) continue
    if (item.webkitGetAsEntry?.()?.isDirectory) dirs.push(file.name)
    else files.push(file)
  }
  return { files, dirs }
}

function DirPage({ path }: { path: string[] }) {
  const { notify } = useApp()
  const listing = useLoad(() => listDir(path), [path])
  const [selected, setSelected] = useState<string>()
  const [filter, setFilter] = useState<FileFilter>({ query: '', problemsOnly: false })
  const [resolving, setResolving] = useState(false)
  const picker = useRef<HTMLInputElement>(null)
  const uploads = useUploads()
  const reload = listing.reload

  const self = listing.data?.self
  const all = listing.data?.entries ?? []
  const entries = filterEntries(all, filter)
  const selectedEntry = entries.find((e) => e.name === selected)

  // 地址指的是一个文件：换到它的详情页。
  useEffect(() => {
    if (self?.kind === 'file') replaceRoute('file', path)
  }, [self, path])

  // 从别的页面点“上传文件”过来的：直接打开文件选择。
  useEffect(() => {
    if (takeIntent('upload')) picker.current?.click()
  }, [])

  // 有文件传完（或中途断了）：重读列表。
  const seen = useRef(uploads.changes)
  useEffect(() => {
    if (seen.current === uploads.changes) return
    seen.current = uploads.changes
    reload()
  }, [uploads.changes, reload])

  const ops = useFileOps({
    dir: path,
    entries: all,
    onChanged: (c: FileChange) => {
      reload()
      if (c.name === selected) setSelected(c.kind === 'rename' ? c.to : undefined)
    },
  })

  // 把文件拖到窗口里的任何地方都算传到当前目录。不拦的话浏览器会直接打开拖进来的文件，离开这个页面。
  useEffect(() => {
    const hasFiles = (e: DragEvent) => e.dataTransfer?.types.includes('Files')
    const over = (e: DragEvent) => {
      if (hasFiles(e)) e.preventDefault()
    }
    const drop = (e: DragEvent) => {
      if (!e.dataTransfer || !hasFiles(e)) return
      e.preventDefault()
      const { files, dirs } = droppedFiles(e.dataTransfer)
      if (dirs.length > 0) notify('bad', `没有上传目录 ${dirs.map((d) => `“${d}”`).join('、')}：网页上只能上传文件。要整个目录地放进来，请挂载后直接拷贝。`)
      if (files.length > 0) enqueue(path, files)
    }
    window.addEventListener('dragover', over)
    window.addEventListener('drop', drop)
    return () => {
      window.removeEventListener('dragover', over)
      window.removeEventListener('drop', drop)
    }
  }, [path, notify])

  const pending = conflicts()
  const showConflicts = resolving && pending

  return (
    <>
      <input
        ref={picker}
        type="file"
        multiple
        hidden
        aria-label="选择要上传的文件"
        onChange={(e) => {
          enqueue(path, [...(e.target.files ?? [])])
          // 清空，之后再选同一个文件也会触发。
          e.target.value = ''
        }}
      />
      <FilesView
        path={path}
        entries={entries}
        selected={selectedEntry?.name}
        detail={selectedEntry?.kind === 'file' ? toFileDetail(path, selectedEntry) : undefined}
        onOpenDetail={() => selectedEntry && navigate('file', [...path, selectedEntry.name])}
        onEnter={(name) => navigate('files', [...path, name])}
        onOpenDir={(i) => navigate('files', path.slice(0, i))}
        onSelect={setSelected}
        filter={filter}
        onFilter={(f) => {
          // 接口还没有每个文件的副本状况，筛不出“有问题的”。
          if (f.problemsOnly && all.every((e) => !e.health)) return notImplemented('只看有问题的', { reason: '接口还没有给出每个文件和目录的副本状态，分不出哪些有问题。' })
          setFilter(f)
        }}
        placeholder={
          listing.data && self?.kind !== 'file' ? undefined : listing.error ? <LoadFailed what={`目录 ${pathOf(path)} `} error={listing.error} onRetry={reload} /> : <Loading what="目录" />
        }
        uploads={
          uploads.items.length > 0 && <UploadPanel items={uploads.items} onCancel={cancel} onRetry={retry} onResolve={() => setResolving(true)} onClear={clear} notAtomic />
        }
        onAction={(action, name) => (action === 'upload' ? picker.current?.click() : ops.act(action, name))}
      />
      {ops.dialogs}
      {showConflicts && (
        <Overlay onClose={() => setResolving(false)}>
          <UploadConflictDialog
            // 换了一批（另一个目录的）就重新勾选。
            key={pending.conflicts.map((c) => c.id).join(' ')}
            dir={pending.dir}
            conflicts={pending.conflicts}
            notAtomic
            onSkipAll={() => {
              resolve(pending.conflicts.map((c) => c.id), [])
              setResolving(false)
            }}
            onOverwrite={(ids) => {
              resolve(pending.conflicts.map((c) => c.id), ids)
              setResolving(false)
            }}
          />
        </Overlay>
      )}
    </>
  )
}

function FileDetailPage({ path }: { path: string[] }) {
  const { now } = useApp()
  const dir = path.slice(0, -1)
  const name = path[path.length - 1]
  // 读它所在的目录：改名要查重名，移动从这个目录开始选。
  const listing = useLoad(() => listDir(dir), [dir])
  const entry = listing.data?.entries.find((e) => e.name === name)
  const back = () => navigate('files', dir)

  // 地址指的是一个目录：换到它的列表。
  useEffect(() => {
    if (entry?.kind === 'dir') replaceRoute('files', path)
  }, [entry, path])

  const ops = useFileOps({
    dir,
    entries: listing.data?.entries ?? [],
    onChanged: (c: FileChange) => {
      if (c.kind === 'rename') replaceRoute('file', [...dir, c.to])
      else if (c.kind === 'move') replaceRoute('file', [...c.to, c.name])
      else if (c.kind === 'delete') replaceRoute('files', dir)
    },
  })

  if (!entry || entry.kind === 'dir') {
    return (
      <div className="fs">
        <p style={{ margin: '0 0 8px' }}><a href={routeHash('files', dir)}>← 返回 {pathOf(dir)}</a></p>
        <PageHead title={name} lead={<span className="mono">{pathOf(path)}</span>} />
        {listing.error ? (
          <LoadFailed what={`目录 ${pathOf(dir)} `} error={listing.error} onRetry={listing.reload} />
        ) : !listing.data || entry ? (
          <Loading what="文件的详情" />
        ) : (
          <Note kind="warn">{`${pathOf(dir)} 里没有叫“${name}”的文件：可能已经被删除、改名或移走。`}</Note>
        )}
      </div>
    )
  }

  return (
    <>
      <FileDetailView detail={toFileDetail(dir, entry)} onSelectTile={() => {}} now={now} verifyPending onBack={back} onAction={ops.act} />
      {ops.dialogs}
    </>
  )
}
