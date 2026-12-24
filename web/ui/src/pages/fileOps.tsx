import { useCallback, useRef, useState, type ReactNode } from 'react'
import { ApiError, errorText } from '../api'
import { download, downloadProblem, du, getFileDetail, listDir, mkdir, pathOf, remove, rename, setFileTags, type DirEntry } from '../api/files'
import { useApp } from '../app'
import { Overlay } from '../components/Overlay'
import { useSubmit } from '../components/useSubmit'
import { rulesOfDir } from '../api/rules'
import type { DeleteTarget, DownloadProblem, MovePicker } from '../model/fileOps'
import type { FileTag } from '../model/files'
import { shortSpan } from '../format'
import { navigate } from '../route'
import { DeleteDialog, DownloadFailedDialog, MkdirDialog, MoveDialog, RenameDialog } from '../views/FileDialogs'
import { EditFileTagsDialog } from '../views/FileTagDialogs'
import { useRuleEditor } from './rulesOps'

/** 对一个文件或目录能做的事，和视图的 onAction 一致（上传由文件页自己管）。 */
export type FileAction = 'download' | 'rename' | 'move' | 'tags' | 'rules' | 'delete' | 'mkdir'

/** 做成了的改动，交给页面：列表页重读并调整选中，详情页换到新的地址。 */
export type FileChange =
  | { kind: 'mkdir'; name: string }
  | { kind: 'rename'; name: string; to: string }
  | { kind: 'move'; name: string; to: string[] }
  | { kind: 'delete'; name: string }
  | { kind: 'tags'; name: string }

type Op =
  | { kind: 'mkdir'; rulesFrom?: string }
  | { kind: 'rename'; entry: DirEntry }
  | { kind: 'move'; entry: DirEntry; picker: MovePicker; conflict: boolean }
  | { kind: 'delete'; entry: DirEntry; target: DeleteTarget }
  | { kind: 'download-failed'; problem: DownloadProblem }
  | { kind: 'tags'; entry: DirEntry; fileTags: FileTag[] }

/**
 * 文件页和文件详情页共用的操作：新建目录、改名、移动、删除、下载，以及它们的对话框。
 * dir 是这些文件所在的目录，entries 是它里面的各项（查重名、作移动的起点用）；onUnknown：不知道做成了没有，重读。
 */
export function useFileOps(o: { dir: string[]; entries: DirEntry[]; onChanged: (c: FileChange) => void; onUnknown: () => void }): { act: (action: FileAction, name?: string) => void; dialogs: ReactNode } {
  const { notify, status } = useApp()
  const [op, setOp] = useState<Op>()
  const sent = useSubmit(o.onUnknown)
  const { reset } = sent
  /** 目录选择器读到第几次了：晚到的旧结果不要盖掉新的。 */
  const pickerTurn = useRef(0)
  const close = useCallback(() => {
    reset()
    setOp(undefined)
  }, [reset])
  const names = o.entries.map((e) => e.name)
  const rules = useRuleEditor(() => {})

  /** 发一个写请求：成了就关对话框、报告、通知页面；不成时对话框留着，写明原因。onError 返回 true 表示它自己说明了。 */
  const submit = (request: () => Promise<unknown>, done: string, failed: string, change: FileChange, onError?: (e: unknown) => boolean) => {
    // 一个请求还没回来时，不再发第二个（连点两下“删除”）。
    if (sent.sending.current) return
    sent.submit(
      request(),
      failed,
      (_, shown) => {
        if (shown) close()
        notify('ok', done)
        o.onChanged(change)
      },
      onError,
    )
  }

  const openPicker = (path: string[]) => {
    // 换了目录，上次没有移成的原因就不对了。
    reset()
    const turn = ++pickerTurn.current
    listDir(path).then(
      (l) => {
        if (turn !== pickerTurn.current) return
        const picker = { path, dirs: l.entries.filter((e) => e.kind === 'dir').map((e) => e.name) }
        setOp((cur) => (cur?.kind === 'move' ? { ...cur, picker, conflict: false } : cur))
      },
      (e: unknown) => notify('bad', `读取 ${pathOf(path)} 失败：${errorText(e)}`),
    )
  }

  const act = (action: FileAction, name?: string) => {
    if (action === 'mkdir') {
      setOp({ kind: 'mkdir' })
      // 这里（或上级）设了新文件规则时，在对话框里说明新目录里也按它打标签；读不到就不说。
      const here = pathOf(o.dir)
      rulesOfDir(here).then(
        (r) => {
          const rulesFrom = r.own ? here : r.inheritedFrom
          setOp((cur) => (cur?.kind === 'mkdir' ? { ...cur, rulesFrom } : cur))
        },
        () => {},
      )
      return
    }
    const entry = o.entries.find((e) => e.name === name)
    if (!entry) return
    const path = [...o.dir, entry.name]
    if (action === 'rules') return rules.edit(pathOf(path))
    if (action === 'rename') return setOp({ kind: 'rename', entry })
    if (action === 'tags') {
      // 先读出现在的标签：编辑的是整组，保存时整组替换。
      getFileDetail(path, Date.now()).then(
        (d) => setOp({ kind: 'tags', entry, fileTags: d.fileTags ?? [] }),
        (e: unknown) => notify('bad', `读取 ${pathOf(path)} 的标签失败：${errorText(e)}`),
      )
      return
    }
    if (action === 'move') {
      pickerTurn.current++
      return setOp({ kind: 'move', entry, conflict: false, picker: { path: o.dir, dirs: o.entries.filter((e) => e.kind === 'dir').map((e) => e.name) } })
    }
    if (action === 'download') {
      // 先问能不能完整读出来：读不了时说明原因和要接回哪些存储位置，不让浏览器存下半个文件。
      const failed = (reason: string) => setOp({ kind: 'download-failed', problem: { name: entry.name, reason, locations: [] } })
      downloadProblem(path).then(
        (problem) => (problem ? setOp({ kind: 'download-failed', problem }) : download(path, failed)),
        (e: unknown) => failed(errorText(e)),
      )
      return
    }
    if (entry.kind === 'file') {
      return setOp({ kind: 'delete', entry, target: { path: pathOf(path), kind: 'file', bytes: entry.size ?? 0, fileCount: 0, dirCount: 0 } })
    }
    // 目录：先数一下里面（含各层）有多少东西，给用户看清楚要删掉什么。
    du(path).then(
      (n) => setOp({ kind: 'delete', entry, target: { path: pathOf(path), kind: 'dir', empty: n.fileCount + n.dirCount === 0, bytes: n.bytes, fileCount: n.fileCount, dirCount: n.dirCount } }),
      (e: unknown) => notify('bad', `读取 ${pathOf(path)} 失败：${errorText(e)}`),
    )
  }

  // 占着空间的才说：空目录、空文件没有要腾的。有别的硬链接、还开着、在离线的盘上的，这时还不删，所以只说“不再用的”。
  const freed = (bytes?: number) =>
    bytes === 0 ? '' : `不再用的数据${status.recoveryHold ? '等恢复后保护解除之后' : `约 ${shortSpan(status.reclaimGrace)}后`}开始删，还有多少在任务页看得到。`

  let dialog: ReactNode = null
  if (op?.kind === 'mkdir') {
    dialog = (
      <MkdirDialog
        busy={sent.busy}
        error={sent.error}
        parent={pathOf(o.dir)}
        siblings={names}
        rulesFrom={op.rulesFrom}
        onCancel={close}
        onCreate={(name) => submit(() => mkdir([...o.dir, name]), `已新建目录“${name}”。`, '没有新建', { kind: 'mkdir', name })}
      />
    )
  } else if (op?.kind === 'rename') {
    const from = op.entry.name
    dialog = (
      <RenameDialog
        busy={sent.busy}
        error={sent.error}
        name={from}
        kind={op.entry.kind}
        siblings={names}
        onCancel={close}
        onSave={(to) => submit(() => rename([...o.dir, from], [...o.dir, to]), `已把“${from}”改名为“${to}”。`, '没有改名', { kind: 'rename', name: from, to })}
      />
    )
  } else if (op?.kind === 'move') {
    const name = op.entry.name
    const to = op.picker.path
    dialog = (
      <MoveDialog
        busy={sent.busy}
        error={sent.error}
        from={pathOf([...o.dir, name])}
        kind={op.entry.kind}
        picker={op.picker}
        conflict={op.conflict}
        onOpen={(d) => openPicker([...to, d])}
        onUp={() => openPicker(to.slice(0, -1))}
        onCancel={close}
        onMove={() => {
          // 正在读的目录不要了：移动期间显示的就是要移去的那个。
          pickerTurn.current++
          submit(() => rename([...o.dir, name], [...to, name]), `已把“${name}”移到 ${pathOf(to)}。`, '没有移动', { kind: 'move', name, to }, (e) => {
            // 目标目录里有同名的：留在对话框里说明，让用户换一个目录或先去改名。
            if (!(e instanceof ApiError && e.status === 409)) return false
            setOp((cur) => (cur?.kind === 'move' ? { ...cur, conflict: true } : cur))
            return true
          })
        }}
      />
    )
  } else if (op?.kind === 'delete') {
    const name = op.entry.name
    const recursive = op.target.kind === 'dir' && !op.target.empty
    dialog = <DeleteDialog t={op.target} busy={sent.busy} error={sent.error} onCancel={close} onConfirm={() => submit(() => remove([...o.dir, name], recursive), `已删除“${name}”。${freed(op.target.bytes)}`, '没有删除', { kind: 'delete', name })} />
  } else if (op?.kind === 'tags') {
    const name = op.entry.name
    dialog = (
      <EditFileTagsDialog
        busy={sent.busy}
        error={sent.error}
        name={name}
        fileTags={op.fileTags}
        onCancel={close}
        onSave={(fileTags, note) => submit(() => setFileTags([...o.dir, name], fileTags, note), `已保存“${name}”的标签。`, '没有保存', { kind: 'tags', name })}
      />
    )
  } else if (op?.kind === 'download-failed') {
    dialog = (
      <DownloadFailedDialog
        x={op.problem}
        onClose={close}
        onGoLocations={() => {
          close()
          navigate('locations')
        }}
      />
    )
  }

  return {
    act,
    dialogs: (
      <>
        {dialog && <Overlay onClose={close}>{dialog}</Overlay>}
        {rules.dialogs}
      </>
    ),
  }
}
