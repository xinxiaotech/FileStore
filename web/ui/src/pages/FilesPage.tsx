import { useCallback, useEffect, useRef, useState } from 'react'
import { failText } from '../api'
import { getFileDetail, getTile, listDir, pathOf, toFileDetail } from '../api/files'
import { getVerify, verifyControl } from '../api/verify'
import { takeIntent, useApp } from '../app'
import { Overlay } from '../components/Overlay'
import { useLoad } from '../hooks'
import { filterEntries, type FileFilter, type OfflineNotice } from '../model/files'
import { firstWritten } from '../model/structure'
import type { VerifyRun } from '../model/verify'
import { navigate, routeHash } from '../route'
import { UploadConflictDialog, UploadPanel } from '../views/FileDialogs'
import type { ColorBy } from '../views/BlobStructure'
import { FileDetailView } from '../views/FileDetailView'
import type { VerifyAction } from '../views/VerifyPanel'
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
  const { now, notify } = useApp()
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
  const selectedFile = selectedEntry?.kind === 'file' ? selectedEntry.name : undefined
  // 选中文件的放置状态和副本：读到之前边栏先显示列表里已有的（名字、大小、权限）。
  const full = useLoad(() => (selectedFile ? getFileDetail([...path, selectedFile], now) : Promise.resolve(undefined)), [path, selectedFile])
  const detail = selectedEntry?.kind === 'file' ? (full.data?.name === selectedFile ? full.data : toFileDetail(path, selectedEntry)) : undefined

  // 这个目录里有文件的数据在不可用的存储位置上：在列表上面提示。
  const unreadable = all.filter((e) => e.unreadableAt.length > 0)
  const offline: OfflineNotice | undefined =
    unreadable.length > 0 ? { dir: pathOf(path), fileCount: unreadable.length, location: [...new Set(unreadable.flatMap((e) => e.unreadableAt))].join('、') } : undefined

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
      if (c.kind === 'tags') full.reload()
      else if (c.name === selected) setSelected(c.kind === 'rename' ? c.to : undefined)
    },
    onUnknown: reload,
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
        detail={detail}
        offline={offline}
        onOpenDetail={() => selectedEntry && navigate('file', [...path, selectedEntry.name])}
        onEnter={(name) => navigate('files', [...path, name])}
        onOpenDir={(i) => navigate('files', path.slice(0, i))}
        onSelect={setSelected}
        filter={filter}
        onFilter={setFilter}
        placeholder={
          listing.data && self?.kind !== 'file' ? undefined : listing.error ? <LoadFailed what={`目录 ${pathOf(path)} `} error={listing.error} onRetry={reload} /> : <Loading what="目录" />
        }
        uploads={
          uploads.items.length > 0 && <UploadPanel items={uploads.items} onCancel={cancel} onRetry={retry} onResolve={() => setResolving(true)} onClear={clear} />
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

/**
 * 一个文件的核对状态：进行中每秒读一次进度，否则 5 秒一次（核对在常驻进程里跑，可能是别的窗口开始的）。
 * tileCount 还不知道时不读。
 */
function useVerify(path: string[], tileCount: number | undefined): { data?: VerifyRun; reload: () => void } {
  const key = JSON.stringify([path, tileCount ?? null])
  const [state, setState] = useState<{ key: string; data: VerifyRun }>()
  const [turn, setTurn] = useState(0)
  useEffect(() => {
    const [p, n] = JSON.parse(key) as [string[], number | null]
    if (n === null) return
    let stopped = false
    let timer: ReturnType<typeof setTimeout> | undefined
    const tick = () => {
      getVerify(p, n).then(
        (data) => {
          if (stopped) return
          setState({ key, data })
          timer = setTimeout(tick, data.phase === 'running' ? 1000 : 5000)
        },
        () => {
          if (!stopped) timer = setTimeout(tick, 5000)
        },
      )
    }
    tick()
    return () => {
      stopped = true
      clearTimeout(timer)
    }
  }, [key, turn])
  const reload = useCallback(() => setTurn((t) => t + 1), [])
  return { data: state?.key === key ? state.data : undefined, reload }
}

function FileDetailPage({ path }: { path: string[] }) {
  const { now, notify } = useApp()
  const dir = path.slice(0, -1)
  const name = path[path.length - 1]
  // 读它所在的目录：改名要查重名，移动从这个目录开始选。
  const listing = useLoad(() => listDir(dir), [dir])
  const entry = listing.data?.entries.find((e) => e.name === name)
  const isFile = entry?.kind === 'file'
  // 放置状态、副本和存储结构：存储位置上下线、后台补齐都会改变它们，隔一会儿重读。
  const full = useLoad(() => (isFile ? getFileDetail(path, now) : Promise.resolve(undefined)), [path, isFile], 5000)
  const structure = full.data?.structure
  // 选中的 tile：没选过时是第一个写过的；选的那格后来没了（文件被截短）就不选。
  const [picked, setPicked] = useState<number | null>()
  const tileIndex = picked === null ? undefined : picked !== undefined && structure && picked < structure.tiles.length ? picked : structure ? firstWritten(structure) : undefined
  const tile = useLoad(() => (tileIndex === undefined ? Promise.resolve(undefined) : getTile(path, tileIndex)), [path, tileIndex], 5000)
  const back = () => navigate('files', dir)

  // 核对：进行中每秒读一次进度，否则跟着别的数据一起重读。核对在常驻进程里跑，离开这一页再回来还在。
  const tileCount = structure?.tiles.length
  const verify = useVerify(path, tileCount)
  // 格子按什么着色：没选过时，有核对结果就按核对状态，否则按能不能读。
  const [colorPicked, setColorPicked] = useState<ColorBy>()
  const colorBy = colorPicked ?? (verify.data && verify.data.phase !== 'idle' ? 'verify' : 'read')
  const reloadVerify = verify.reload
  const reloadTile = tile.reload
  const onVerify = (a: VerifyAction) => {
    if (tileCount === undefined) return
    verifyControl(path, a, tileCount).then(
      () => {
        setColorPicked(undefined)
        reloadVerify()
        reloadTile()
      },
      (e: unknown) => notify('bad', failText(`${a === 'start' ? '开始核对' : a === 'cancel' ? '取消核对' : '关闭核对结果'}失败`, e)),
    )
  }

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
      else if (c.kind === 'tags') full.reload()
    },
    onUnknown: () => {
      listing.reload()
      full.reload()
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
        {/* 不知道做成了没有的操作，重读之后文件不在了：说明还在对话框里。 */}
        {ops.dialogs}
      </div>
    )
  }

  if (!full.data) {
    return (
      <div className="fs">
        <p style={{ margin: '0 0 8px' }}><a href={routeHash('files', dir)}>← 返回 {pathOf(dir)}</a></p>
        <PageHead title={name} lead={<span className="mono">{pathOf(path)}</span>} />
        {full.error ? <LoadFailed what="文件的详情" error={full.error} onRetry={full.reload} /> : <Loading what="文件的详情" />}
      </div>
    )
  }

  return (
    <>
      <FileDetailView
        detail={full.data}
        tile={tile.data?.index === tileIndex ? tile.data : undefined}
        onSelectTile={(i) => setPicked(i ?? null)}
        now={now}
        verify={verify.data}
        colorBy={colorBy}
        onColorBy={setColorPicked}
        onVerify={onVerify}
        onBack={back}
        onAction={ops.act}
      />
      {ops.dialogs}
    </>
  )
}
