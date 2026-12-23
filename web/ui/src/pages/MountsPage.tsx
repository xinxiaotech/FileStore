import { useCallback, useEffect, useRef, useState } from 'react'
import { errorText, failText, NoAnswer } from '../api'
import { accessOf, switchWebdav } from '../api/access'
import { browse, forget, getMounts, makeServerDir, mount, remount, setAutoMount, unmount, type ServerDir } from '../api/mounts'
import { useApp } from '../app'
import { Overlay } from '../components/Overlay'
import { useSubmit } from '../components/useSubmit'
import { useLoad } from '../hooks'
import type { DirEntry, MountForm, MountsData } from '../model/mounts'
import { MountsView, NewMountDirDialog, UnmountDialog } from '../views/MountsView'
import { LoadFailed, Loading, PageHead } from '../views/parts'

/** 服务器上的路径：目录加一个名字。 */
const join = (dir: string, name: string) => (dir.endsWith('/') ? dir + name : `${dir}/${name}`)

/** 失败的提示。服务端给的原因里通常已经写了路径，有的还写了“挂载 … 失败”，不再重复。 */
function failed(what: string, e: unknown): string {
  if (e instanceof NoAnswer) return e.message
  const text = errorText(e)
  return text.includes('失败') ? text : `${what}失败：${text}`
}

/** df 的口径后端还没有，表单里不给这一项。 */
const EMPTY_FORM: MountForm = { mountpoint: '', subtree: '', readOnly: false, allowOther: false, freshContents: false, autoMount: false }

type DialogState = { kind: 'unmount'; mountpoint: string; autoMount: boolean } | { kind: 'mkdir' }

export function MountsPage() {
  const { status, notify, reload: reloadApp } = useApp()
  const info = useLoad(getMounts, [], 5000)
  const [form, setForm] = useState(EMPTY_FORM)
  const [busy, setBusy] = useState(false)
  /** 上次没有挂上的原因，留在表单里；改了表单就去掉。 */
  const [mountError, setMountError] = useState<string>()
  const [webdav, setWebdav] = useState<{ busy?: boolean; error?: string }>({})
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

  const sent = useSubmit(info.reload)
  const { reset } = sent
  const closeDialog = useCallback(() => {
    reset()
    setDialog(undefined)
  }, [reset])

  if (!d) {
    return (
      <div className="fs">
        <PageHead title="访问方式" lead="" />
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
    access: accessOf(status, location, d.allowed),
    mounts: d.mounts,
    configFile: d.configFile,
    configError: d.configError,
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
    setMountError(undefined)
    const autoMount = form.autoMount && !d.configError
    mount({ mountpoint, subtree, readOnly: form.readOnly, allowOther: form.allowOther && !windows, freshContents: form.freshContents && data.platform === 'linux', autoMount })
      .then(
        () => {
          notify('ok', `已把${subtree === '/' ? '整个文件系统' : ` ${subtree} `}挂载到 ${data.host} 的 ${mountpoint}${autoMount ? '，常驻进程以后每次启动时自动挂载' : ''}`)
          setForm((f) => ({ ...f, mountpoint: '' }))
          refresh()
        },
        (e: unknown) => setMountError(failed('挂载', e)),
      )
      .finally(() => setBusy(false))
  }

  const doWebdav = (on: boolean) => {
    setWebdav({ busy: true })
    switchWebdav(on).then(
      (r) => {
        // 等状态重读完再说做完了：在那之前按钮还是原来的字。
        reloadApp()
        setWebdav({ error: r.notRecorded ? `已经关闭，但没能记下来，重启服务后可能又会打开：${r.notRecorded}` : undefined })
        notify('ok', on ? `WebDAV 已打开：${location.origin}/dav/` : 'WebDAV 已关闭：新的请求不再接受，正在传的会传完。')
      },
      (e: unknown) => setWebdav({ error: failText(on ? '没有打开' : '没有关闭', e) }),
    )
  }

  const doUnmount = (mountpoint: string, autoMount: boolean) => {
    if (sent.sending.current) return
    sent.submit(unmount(mountpoint), '没有卸载', (_, shown) => {
      if (shown) closeDialog()
      notify('ok', `已卸载 ${mountpoint}${autoMount ? '，它的自动挂载记录一起去掉了' : ''}`)
      refresh()
    })
  }

  const doMkdir = (name: string) => {
    if (!dir || sent.sending.current) return
    const parent = dir.path
    sent.submit(makeServerDir(parent, name), '没有新建', (_, shown) => {
      if (shown) closeDialog()
      // 刚建的目录是空的，直接选中它。
      setEmptiness((m) => ({ ...m, [join(parent, name)]: true }))
      open(parent, name)
    })
  }

  /** 对列表里的一条做一件事（重新挂载、清除记录、勾选或取消自动挂载）；不论成败都重读列表，它的状态可能已经变了。 */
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
        error={mountError}
        webdavBusy={webdav.busy}
        webdavError={webdav.error}
        onWebdav={doWebdav}
        onForm={(f) => {
          setMountError(undefined)
          setForm(f)
        }}
        onMount={doMount}
        onUnmount={(mountpoint) => setDialog({ kind: 'unmount', mountpoint, autoMount: d.mounts.some((m) => m.mountpoint === mountpoint && m.autoMount)})}
        onRemount={(mountpoint) => act(mountpoint, '重新挂载', remount, `已重新挂载 ${mountpoint}`)}
        onForget={(mountpoint) => act(mountpoint, '清除记录', forget, `已清除 ${mountpoint} 的记录`)}
        onAutoMount={(mountpoint, on) =>
          on
            ? act(mountpoint, '勾选自动挂载', (m) => setAutoMount(m, true), `常驻进程以后每次启动时自动挂载 ${mountpoint}`)
            : act(mountpoint, '取消自动挂载', (m) => setAutoMount(m, false), d.mounts.some((m) => m.mountpoint === mountpoint && m.status === 'not-mounted') ? `${mountpoint} 不再自动挂载；它启动时没有挂上，也就从列表里去掉了` : `${mountpoint} 不再自动挂载（现在的状态不变）`)
        }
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
          <UnmountDialog mountpoint={dialog.mountpoint} host={data.host} autoMount={dialog.autoMount} busy={sent.busy} error={sent.error} onCancel={closeDialog} onConfirm={() => doUnmount(dialog.mountpoint, dialog.autoMount)} />
        </Overlay>
      )}
      {dialog?.kind === 'mkdir' && dir && (
        <Overlay onClose={closeDialog}>
          <NewMountDirDialog host={data.host} parent={dir.path} siblings={dir.dirs} busy={sent.busy} error={sent.error} onCancel={closeDialog} onCreate={doMkdir} />
        </Overlay>
      )}
    </>
  )
}
