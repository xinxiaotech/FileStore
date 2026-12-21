import { useCallback, useEffect, useRef, useState } from 'react'
import { errorText } from '../api'
import { browse, forget, getMounts, makeServerDir, mount, remount, unmount, type ServerDir } from '../api/mounts'
import { useApp } from '../app'
import { Overlay } from '../components/Overlay'
import { useLoad } from '../hooks'
import type { DirEntry, MountForm, MountsData } from '../model/mounts'
import { MountsView, NewMountDirDialog, UnmountDialog } from '../views/MountsView'
import { LoadFailed, Loading, PageHead } from '../views/parts'

/** 服务器上的路径：目录加一个名字。 */
const join = (dir: string, name: string) => (dir.endsWith('/') ? dir + name : `${dir}/${name}`)

/** 失败的提示。服务端给的原因里通常已经写了路径，有的还写了“挂载 … 失败”，不再重复。 */
function failed(what: string, e: unknown): string {
  const text = errorText(e)
  return text.includes('失败') ? text : `${what}失败：${text}`
}

/** 开机自动挂载和 df 的口径后端还没有，表单里不给这两项。 */
const EMPTY_FORM: MountForm = { mountpoint: '', subtree: '', readOnly: false, allowOther: false }

type DialogState = { kind: 'unmount'; mountpoint: string; busy: boolean } | { kind: 'mkdir' }

export function MountsPage() {
  const { status, notify, reload: reloadApp } = useApp()
  const info = useLoad(getMounts, [], 5000)
  const [form, setForm] = useState(EMPTY_FORM)
  const [busy, setBusy] = useState(false)
  const [dialog, setDialog] = useState<DialogState>()

  // 选挂载点：服务端列出目录。dir 是读到的最近一个目录；读不了别的目录时它不变，另给出原因。
  const [dir, setDir] = useState<ServerDir>()
  const [dirError, setDirError] = useState<string>()
  // 进页面就要读一次，所以一开始就是“正在读”。
  const [dirLoading, setDirLoading] = useState(true)
  const [selected, setSelected] = useState<string | null>(null)
  // 查过的目录空不空（完整路径 → 是否为空）。接口只说当前目录空不空，所以选中一项时再查它。
  const [emptiness, setEmptiness] = useState<Record<string, boolean>>({})
  const turn = useRef(0)
  // 正在重新挂载或清除记录的挂载点：请求回来、重读的列表也到了之前，同一行再点不重复发。
  // 只等请求回来不够：那时列表里它还是旧的状态，再点一次会发出注定失败的第二个请求。
  const acting = useRef(new Set<string>())

  /** 读服务器上的一个目录（不给路径时从家目录开始），读到后选中 select。晚到的旧结果不要。 */
  const load = useCallback((path?: string, select: string | null = null) => {
    const mine = ++turn.current
    browse(path).then(
      (d) => {
        if (mine !== turn.current) return
        setDir(d)
        setSelected(select)
        setDirError(undefined)
        setDirLoading(false)
      },
      (e: unknown) => {
        if (mine !== turn.current) return
        setDirError(errorText(e))
        setDirLoading(false)
      },
    )
  }, [])
  const open = (path?: string, select: string | null = null) => {
    setDirLoading(true)
    load(path, select)
  }

  const d = info.data
  const windows = d?.platform === 'windows'
  const usable = !!d && d.supported && d.allowed
  const canBrowse = usable && !windows
  useEffect(() => {
    if (canBrowse) load()
  }, [canBrowse, load])

  const closeDialog = useCallback(() => setDialog(undefined), [])

  if (!d) {
    return (
      <div className="fs">
        <PageHead title="挂载" lead="" />
        {info.error ? <LoadFailed what="挂载列表" error={info.error} onRetry={info.reload} /> : <Loading what="挂载列表" />}
      </div>
    )
  }

  /** 重读列表和其他数据；返回的 Promise 在挂载列表重读完之后完成。 */
  const refresh = () => {
    const listed = info.reload()
    reloadApp()
    setEmptiness({})
    if (canBrowse) open(dir?.path, selected)
    return listed
  }

  // 被外部卸载的挂载留在列表里，但它的目录现在没有被占用。
  const mounted = new Set(d.mounts.filter((m) => m.status === 'mounted').map((m) => m.mountpoint))
  const entries: DirEntry[] = windows
    ? d.freeDrives.map((name) => ({ name, state: 'free' }))
    : (dir?.dirs ?? []).map((name) => {
        const full = join(dir!.path, name)
        const empty = emptiness[full]
        return { name, state: mounted.has(full) ? 'busy' : empty == null ? 'plain' : empty ? 'free' : 'notEmpty' }
      })

  const data: MountsData = {
    host: d.host || status.host || '运行服务的机器',
    platform: d.platform,
    unavailable: !d.supported ? 'unsupported' : !d.allowed ? 'forbidden' : undefined,
    webdav: status.webdav ? `${location.origin}/dav/` : null,
    mounts: d.mounts,
    form,
    picker: {
      path: windows ? '可用盘符' : (dir?.path ?? ''),
      entries,
      selected: entries.some((e) => e.name === selected) ? selected : null,
      loading: !windows && dirLoading,
      error: dirError,
    },
  }

  const pick = (name: string) => {
    setSelected(name)
    if (windows || !dir) return
    const full = join(dir.path, name)
    if (emptiness[full] != null) return
    // 读不了的目录不下结论，留给挂载时报错。
    browse(full).then((x) => setEmptiness((m) => ({ ...m, [full]: x.empty })), () => {})
  }

  const doMount = () => {
    const mountpoint = form.mountpoint.trim()
    const sub = form.subtree.trim()
    const subtree = !sub ? '/' : sub.startsWith('/') ? sub : `/${sub}`
    setBusy(true)
    mount({ mountpoint, subtree, readOnly: form.readOnly, allowOther: form.allowOther && !windows })
      .then(
        () => {
          notify('ok', `已把${subtree === '/' ? '整个文件系统' : ` ${subtree} `}挂载到 ${data.host} 的 ${mountpoint}`)
          setForm((f) => ({ ...f, mountpoint: '' }))
          refresh()
        },
        (e: unknown) => notify('bad', failed('挂载', e)),
      )
      .finally(() => setBusy(false))
  }

  const doUnmount = (mountpoint: string) => {
    setDialog({ kind: 'unmount', mountpoint, busy: true })
    unmount(mountpoint)
      .then(
        () => {
          notify('ok', `已卸载 ${mountpoint}`)
          refresh()
        },
        (e: unknown) => notify('bad', failed('卸载', e)),
      )
      .finally(closeDialog)
  }

  const doMkdir = (name: string) => {
    if (!dir) return
    const parent = dir.path
    closeDialog()
    makeServerDir(parent, name).then(
      () => {
        // 刚建的目录是空的，直接选中它。
        setEmptiness((m) => ({ ...m, [join(parent, name)]: true }))
        open(parent, name)
      },
      (e: unknown) => notify('bad', `在 ${parent} 里新建目录“${name}”失败：${errorText(e)}`),
    )
  }

  /** 对一条被外部卸载的记录做一件事（重新挂载、清除记录）；不论成败都重读列表，它的状态可能已经变了。 */
  const act = (mountpoint: string, what: string, call: (mountpoint: string) => Promise<unknown>, done: string) => {
    if (acting.current.has(mountpoint)) return
    acting.current.add(mountpoint)
    call(mountpoint)
      .then(
        () => notify('ok', done),
        (e: unknown) => notify('bad', failed(what, e)),
      )
      .finally(() => refresh())
      .finally(() => acting.current.delete(mountpoint))
  }

  return (
    <>
      <MountsView
        data={data}
        busy={busy}
        onForm={setForm}
        onMount={doMount}
        onUnmount={(mountpoint) => setDialog({ kind: 'unmount', mountpoint, busy: false })}
        onRemount={(mountpoint) => act(mountpoint, '重新挂载', remount, `已重新挂载 ${mountpoint}`)}
        onForget={(mountpoint) => act(mountpoint, '清除记录', forget, `已清除 ${mountpoint} 的记录`)}
        onRefresh={refresh}
        onPick={pick}
        onOpen={(name) => dir && open(join(dir.path, name))}
        onUp={() => dir?.parent != null && open(dir.parent)}
        onMkdir={() => dir && setDialog({ kind: 'mkdir' })}
        onChoose={() => {
          if (data.picker.selected == null) return
          setForm({ ...form, mountpoint: windows || !dir ? data.picker.selected : join(dir.path, data.picker.selected) })
        }}
      />
      {dialog?.kind === 'unmount' && (
        <Overlay onClose={closeDialog}>
          <UnmountDialog mountpoint={dialog.mountpoint} host={data.host} busy={dialog.busy} onCancel={closeDialog} onConfirm={() => doUnmount(dialog.mountpoint)} />
        </Overlay>
      )}
      {dialog?.kind === 'mkdir' && dir && (
        <Overlay onClose={closeDialog}>
          <NewMountDirDialog host={data.host} parent={dir.path} siblings={dir.dirs} onCancel={closeDialog} onCreate={doMkdir} />
        </Overlay>
      )}
    </>
  )
}
