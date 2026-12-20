import { ApiError, get, post, query, reportConnection } from '../api'
import type { FileDetail, FileEntry } from '../model/files'

/** `/api/ls` 的一项。 */
interface ApiEntry {
  name: string
  kind: 'file' | 'dir' | 'symlink' | 'special'
  length: number
  /** 权限位（数）。 */
  mode: number
  /** 毫秒时间戳。 */
  mtime: number
  nlink: number
}

/** 列表的一项，外加详情里要用的权限位。 */
export interface DirEntry extends FileEntry {
  /** 写成“0644”。 */
  mode: string
}

/** 一次 `/api/ls`：路径本身，和它是目录时里面的各项（目录在前，再按名字排）。 */
export interface Listing {
  self: DirEntry
  entries: DirEntry[]
}

/** 路径各段 → “/照片/2024”；根目录是“/”。 */
export const pathOf = (segments: string[]) => '/' + segments.join('/')

/**
 * 接口的一项 → 界面的数据形状。副本状况接口还没有，不给，视图在那里标“未实现”。
 * 符号链接和特殊文件界面里没有单独的样子，当文件显示。
 */
function toEntry(e: ApiEntry): DirEntry {
  const dir = e.kind === 'dir'
  return { name: e.name, kind: dir ? 'dir' : 'file', size: dir ? null : e.length, mtime: e.mtime, mode: (e.mode & 0o7777).toString(8).padStart(4, '0') }
}

const collator = new Intl.Collator('zh-CN', { numeric: true })

export async function listDir(dir: string[]): Promise<Listing> {
  const r = await get<{ entry: ApiEntry; entries: ApiEntry[] }>('/api/ls', { path: pathOf(dir) })
  const entries = r.entries.map(toEntry).sort((a, b) => (a.kind === b.kind ? collator.compare(a.name, b.name) : a.kind === 'dir' ? -1 : 1))
  return { self: { ...toEntry(r.entry), name: dir[dir.length - 1] ?? '/' }, entries }
}

/** 路径上现在有什么；不存在时是 null。 */
export async function stat(path: string[]): Promise<DirEntry | null> {
  try {
    return (await listDir(path)).self
  } catch (e) {
    if (e instanceof ApiError && e.status === 404) return null
    throw e
  }
}

/**
 * 文件详情：接口现在只有名字、大小和权限位。放置状态、副本所在的存储位置、文件标签、策略来源、所有者的名字、
 * 存储结构都还没有，不给，视图在那里标“未实现”。
 */
export function toFileDetail(dir: string[], e: DirEntry): FileDetail {
  return { name: e.name, path: pathOf([...dir, e.name]), size: e.size ?? 0, mode: e.mode }
}

export const mkdir = (path: string[]) => post('/api/mkdir', { path: pathOf(path) })

/** 删除文件或目录。recursive：连同目录里的一切；不给时目录非空会被拒绝。 */
export const remove = (path: string[], recursive: boolean) => post('/api/delete', { path: pathOf(path), recursive })

/** 改名或移动。不覆盖：目标已存在时服务端回 409。 */
export const rename = (from: string[], to: string[]) => post('/api/rename', { from: pathOf(from), to: pathOf(to) })

/** 上传被用户取消。 */
export class UploadAborted extends Error {}

/**
 * 上传一个文件（内容放在请求体里）。要报进度，所以不用 fetch。
 * 同名文件已存在而没给 overwrite 时服务端回 409，不改动它。
 */
export function upload(path: string[], file: File, o: { overwrite: boolean; onProgress: (sent: number) => void }): { done: Promise<void>; abort: () => void } {
  const xhr = new XMLHttpRequest()
  const done = new Promise<void>((resolve, reject) => {
    xhr.open('POST', '/api/upload' + query({ path: pathOf(path), overwrite: o.overwrite }))
    xhr.setRequestHeader('X-Requested-With', 'filestore')
    xhr.upload.onprogress = (e) => o.onProgress(e.loaded)
    xhr.onload = () => {
      reportConnection(true)
      if (xhr.status >= 200 && xhr.status < 300) return resolve()
      let message = xhr.statusText
      try {
        message = (JSON.parse(xhr.responseText) as { error?: string }).error ?? message
      } catch {
        // 不是 JSON（例如中间的代理给的错误页），用状态行。
      }
      reject(new ApiError(xhr.status, message))
    }
    xhr.onerror = () => {
      reportConnection(false)
      reject(new Error('上传途中连接断了。'))
    }
    xhr.onabort = () => reject(new UploadAborted('已取消'))
    xhr.send(file)
  })
  return { done, abort: () => xhr.abort() }
}

/** 下载用的隐藏框架留多久：服务端读完文件才开始回应，大文件要等。 */
const DOWNLOAD_FRAME_MS = 30 * 60_000

/**
 * 让浏览器下载一个文件。接口还没有“下载前先确认读得到”的检查，所以直接请求下载地址，放在一个隐藏的框架里：
 * 成功时回应是附件，浏览器存成文件，框架里不会载入页面；读不了时服务端回的是错误说明，框架会载入它，
 * 这时把原因交给 onFailed，而不是让浏览器存下或显示一个错误页。
 */
export function download(path: string[], onFailed: (reason: string) => void) {
  const frame = document.createElement('iframe')
  frame.hidden = true
  const drop = () => frame.remove()
  const timer = setTimeout(drop, DOWNLOAD_FRAME_MS)
  frame.addEventListener('load', () => {
    let text: string | undefined
    try {
      text = frame.contentDocument?.body?.innerText
    } catch {
      // 浏览器自己的出错页（连不上），读不到内容。
    }
    // 有的浏览器给附件也发 load，这时框架里是空白页，不算失败。
    if (text === '') return
    let reason = '没有收到常驻进程的回应。'
    if (text != null) {
      try {
        reason = (JSON.parse(text) as { error?: string }).error ?? text
      } catch {
        reason = text.trim().slice(0, 300)
      }
    }
    clearTimeout(timer)
    drop()
    onFailed(reason)
  })
  frame.src = '/api/download' + query({ path: pathOf(path) })
  document.body.appendChild(frame)
}
