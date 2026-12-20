import { useSyncExternalStore } from 'react'
import { ApiError, errorText } from '../api'
import { pathOf, stat, upload, UploadAborted } from '../api/files'
import { size } from '../format'
import type { UploadConflict, UploadItem } from '../model/fileOps'

/**
 * 上传队列。放在页面组件之外：切到别的页面照常上传，回到文件页时队列还在；关掉或刷新网页才中断。
 * 一次传一个。传之前先看目标名字上有没有东西：有就停下（exists），等用户选覆盖还是跳过。
 */

/** 服务端一次请求能收的最大内容（1 GiB）；超过的不发，直接说明。 */
const MAX_UPLOAD = 1024 ** 3

interface Job extends UploadItem {
  file: File
  /** 目标路径各段。 */
  path: string[]
  /** 用户已确认覆盖同名文件。 */
  overwrite: boolean
  /** 同名的已有文件，state 为 exists 时有。 */
  existing?: { size: number; mtime: number }
  /** 正在传时，中断它。 */
  abort?: () => void
}

interface State {
  items: Job[]
  /** 每当目录里的东西可能变了（传完、中途断了或被取消）加一；文件页据此重读列表。 */
  changes: number
}

let state: State = { items: [], changes: 0 }
const subscribers = new Set<() => void>()
let seq = 0
let pumping = false

function set(next: Partial<State>) {
  state = { ...state, ...next }
  subscribers.forEach((f) => f())
}
const patch = (id: string, p: Partial<Job>) => set({ items: state.items.map((i) => (i.id === id ? { ...i, ...p } : i)) })
const find = (id: string) => state.items.find((i) => i.id === id)
const changed = () => set({ changes: state.changes + 1 })
const active = (i: Job) => i.state === 'queued' || i.state === 'uploading'

/** 目标名字上已经有东西：是文件就等用户决定，是目录就没法传。 */
function blocked(id: string, existing: { kind: 'file' | 'dir'; size: number | null; mtime: number }) {
  if (existing.kind === 'dir') patch(id, { state: 'failed', abort: undefined, error: '已经有一个同名的目录。' })
  else patch(id, { state: 'exists', abort: undefined, sent: 0, existing: { size: existing.size ?? 0, mtime: existing.mtime } })
}

async function run(job: Job) {
  const id = job.id
  /** 等待期间被取消（从队列里拿掉了）。 */
  const gone = () => find(id)?.state !== 'uploading'
  patch(id, { state: 'uploading', sent: 0, error: undefined })
  try {
    if (!job.overwrite) {
      const existing = await stat(job.path)
      if (gone()) return
      if (existing) return blocked(id, existing)
    }
    const up = upload(job.path, job.file, { overwrite: job.overwrite, onProgress: (sent) => !gone() && patch(id, { sent }) })
    patch(id, { abort: up.abort })
    await up.done
    patch(id, { state: 'done', sent: job.size, abort: undefined })
    changed()
  } catch (e) {
    if (e instanceof UploadAborted) return changed()
    if (gone()) return
    if (e instanceof ApiError && e.status === 409) {
      // 检查之后、上传之前，别处建出了同名的。
      const existing = await stat(job.path).catch(() => null)
      if (existing) return blocked(id, existing)
    }
    patch(id, { state: 'failed', abort: undefined, error: errorText(e) })
    changed()
  }
}

async function pump() {
  if (pumping) return
  pumping = true
  try {
    for (;;) {
      const next = state.items.find((i) => i.state === 'queued')
      if (!next) break
      await run(next)
    }
  } finally {
    pumping = false
  }
}

/** 把文件排进队列，传到 dir 里。 */
export function enqueue(dir: string[], files: File[]) {
  const added = files.map((file): Job => {
    const tooBig = file.size > MAX_UPLOAD
    return {
      id: `u${++seq}`,
      name: file.name,
      dir: pathOf(dir),
      size: file.size,
      sent: 0,
      state: tooBig ? 'failed' : 'queued',
      error: tooBig ? `超过了网页一次能上传的大小（${size(MAX_UPLOAD)}）。更大的文件请挂载后直接拷贝，或用 WebDAV。` : undefined,
      file,
      path: [...dir, file.name],
      overwrite: false,
    }
  })
  set({ items: [...state.items, ...added] })
  void pump()
}

/** 取消还没传完的：从队列里拿掉，正在传的中断。 */
export function cancel(id: string | 'all') {
  const hit = (i: Job) => active(i) && (id === 'all' || i.id === id)
  const aborts = state.items.filter(hit).map((i) => i.abort)
  set({ items: state.items.filter((i) => !hit(i)) })
  aborts.forEach((abort) => abort?.())
}

/** 失败的重新排队。 */
export function retry(id: string) {
  if (find(id)?.state !== 'failed') return
  patch(id, { state: 'queued', sent: 0, error: undefined })
  void pump()
}

/** 清掉已经结束的（传完、跳过、失败、停在同名上的）。 */
export const clear = () => set({ items: state.items.filter(active) })

/** 等用户决定的同名文件：一次处理一个目录里的。没有时是 undefined。 */
export function conflicts(): { dir: string; conflicts: UploadConflict[] } | undefined {
  const waiting = state.items.filter((i) => i.state === 'exists')
  if (waiting.length === 0) return undefined
  const dir = waiting[0].dir
  return {
    dir,
    conflicts: waiting.filter((i) => i.dir === dir).map((i) => ({ id: i.id, name: i.name, existing: i.existing ?? { size: 0, mtime: 0 }, incoming: { size: i.size, mtime: i.file.lastModified } })),
  }
}

/** 用户对一批同名文件的决定：overwrite 里的覆盖（重新排队），其余的跳过。 */
export function resolve(ids: string[], overwrite: string[]) {
  set({
    items: state.items.map((i) => {
      if (i.state !== 'exists' || !ids.includes(i.id)) return i
      return overwrite.includes(i.id) ? { ...i, state: 'queued', overwrite: true } : { ...i, state: 'skipped' }
    }),
  })
  void pump()
}

const subscribe = (f: () => void) => {
  subscribers.add(f)
  return () => {
    subscribers.delete(f)
  }
}

/** 队列的当前内容；有变化时重新渲染。 */
export function useUploads(): { items: UploadItem[]; changes: number } {
  return useSyncExternalStore(subscribe, () => state)
}
