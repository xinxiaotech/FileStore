import { ApiError, get, post, query, reportConnection } from '../api'
import type { ApiNamed } from './policy'
import type { DownloadProblem } from '../model/fileOps'
import type { FileDetail, FileEntry, FileTag, Health } from '../model/files'
import { cleanTags, type Tag } from '../model/tag'
import type { BlobStructure, Readable, TileDetail, TileInfo } from '../model/structure'
import type { ReplicaCheck } from '../model/verify'
import { clauseText } from '../views/clause'
import { span } from '../format'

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
  uid: number
  gid: number
  /** 普通文件的副本状况；目录和别的东西是 null。 */
  health: ApiHealth | null
}

/** 文件的副本状况：各条目加起来需要几份、已有几份（按最差的 object 算），其中几份暂时读不到。 */
interface ApiHealth {
  state: 'ok' | 'partial' | 'unreadable' | 'partly-unreadable' | 'cache-only' | 'undecodable'
  need: number
  have: number
  unavailable: number
  /** 有条目点名的存储位置已经移除：和 state 分开说。 */
  namesRemoved: boolean
  /** 读不到的部分在哪些存储位置上。 */
  unreadableAt: string[]
}

/** 列表的一项，外加详情里要用的权限位。 */
export interface DirEntry extends FileEntry {
  /** 写成“0644”。 */
  mode: string
  /** 所有者，写成“UID:GID”。 */
  owner: string
  /** 读不到的部分在哪些存储位置上；都读得到时是空的。 */
  unreadableAt: string[]
}

/** 一次 `/api/ls`：路径本身，和它是目录时里面的各项（目录在前，再按名字排）。 */
export interface Listing {
  self: DirEntry
  entries: DirEntry[]
}

/** 路径各段 → “/照片/2024”；根目录是“/”。 */
export const pathOf = (segments: string[]) => '/' + segments.join('/')

/** 接口没有“正在补齐”这个信息（要等任务进度），份数不够时只报份数。 */
function toHealth(h: ApiHealth): Health {
  if (h.state === 'ok') return { state: 'ok', have: h.have, need: h.need, unavailable: h.unavailable || undefined, namesRemoved: h.namesRemoved || undefined }
  if (h.state === 'partial') return { state: 'partial', have: h.have, need: h.need, repairing: false, namesRemoved: h.namesRemoved || undefined }
  return { state: h.state }
}

/**
 * 接口的一项 → 界面的数据形状。目录的副本状况（里面有没有未达成、离线的）接口没有，不给。
 * 符号链接和特殊文件界面里没有单独的样子，当文件显示。
 */
function toEntry(e: ApiEntry): DirEntry {
  const dir = e.kind === 'dir'
  return {
    name: e.name,
    kind: dir ? 'dir' : 'file',
    size: dir ? null : e.length,
    mtime: e.mtime,
    mode: (e.mode & 0o7777).toString(8).padStart(4, '0'),
    owner: `${e.uid}:${e.gid}`,
    health: e.health ? toHealth(e.health) : undefined,
    unreadableAt: e.health?.unreadableAt ?? [],
  }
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

/** 列表里已有的信息拼成的详情：完整的（放置状态、副本、存储结构）读到之前先显示它。 */
export function toFileDetail(dir: string[], e: DirEntry): FileDetail {
  return { name: e.name, path: pathOf([...dir, e.name]), size: e.size ?? 0, mode: e.mode, owner: e.owner }
}

interface ApiClause {
  count: number | 'all'
  /** “键=值,键=值”，空串是任意存储位置；点名时是 null，看 named。 */
  selector: string | null
  named: ApiNamed[] | null
  spreadBy: string | null
  needed: number
  have: number
  available: number
  /** 没有符合选择器的存储位置。 */
  noMatch: boolean
  /** 点名的存储位置里已经移除的个数。 */
  removed: number
  /** 有符合条件的存储位置缺少分散用的标签键。 */
  spreadKeyMissing: boolean
}

interface ApiFile {
  entry: ApiEntry
  /** 不是普通文件时是 null。 */
  placement: {
    objectCount: number
    /** 保底份数：要求几份、按计数键算现在有几份（按最差的 object）、其中几份是缓存副本。 */
    minCopies: { required: number; countBy: string | null; have: number; cache: number }
    clauses: ApiClause[]
    /** fallback：这份是备用副本（也是缓存副本）。同一个存储位置上备用和非备用的副本分两行。 */
    /** placedAt：备用副本里最早放下的时间（毫秒），不是备用副本时为 null。 */
    replicas: { location: string; locationId: string; cache: boolean; fallback: boolean; placedAt: number | null; available: boolean; objectCount: number }[]
    /** 有几个 object 有备用副本，和为什么；没有时 reason 是 null。 */
    fallbackObjectCount: number
    fallbackReason: { kind: 'by_configuration' | 'unavailable' | 'settled'; locations: string[] } | null
  } | null
  /** 文件标签和来源：entry 是 mount、web、cli、api。 */
  fileTags: ApiFileTag[]
  /** 策略各部分的值和来源；不是普通文件时是 null。 */
  policy: { part: 'durable_requirement' | 'min_copies' | 'read' | 'write'; text: string; from: 'binding' | 'default_policy' | 'builtin'; bindingNumber: number | null; bindingCondition: string | null }[] | null
  structure: {
    blobId: string
    length: number
    objectBytes: number
    storedBytes: number
    tileSize: number
    maxObjectSize: number
    compactSliceThreshold: number
    tileCount: number
    /** 只有写过的 tile。 */
    tiles: { index: number; sliceCount: number; readable: Readable; needsCompaction: boolean }[]
  } | null
}

interface ApiFileTag {
  key: string
  value: string
  entry: 'mount' | 'web' | 'cli' | 'api' | 'rule'
  sourceName: string
  note: string
  at: number
  byRule: boolean
  /** 规则打的：规则还设在目录上、目录已删除（规则失效）、规则已删除。 */
  ruleState: 'live' | 'orphaned' | 'deleted' | null
}

const ENTRY_LABEL: Record<ApiFileTag['entry'], FileTag['entry']> = { mount: '挂载', web: '网页', cli: '命令行', api: '接口', rule: '' }
const PART_LABEL = { durable_requirement: '持久副本要求', min_copies: '保底份数', read: '读策略', write: '写策略' } as const

/** 接口的文件标签 → 界面的形状。规则打的：sourceName 是规则设在的目录（目录已删除、规则已删除时是原来的路径）。 */
const toFileTags = (tags: ApiFileTag[]): FileTag[] =>
  tags.map((t) => ({
    key: t.key,
    value: t.value,
    byRule: t.byRule,
    sourceName: t.sourceName,
    entry: t.byRule ? '' : ENTRY_LABEL[t.entry] ?? '接口',
    time: t.at,
    note: t.note,
    ruleDeleted: t.ruleState === 'deleted' || undefined,
    ruleOrphaned: t.ruleState === 'orphaned' || undefined,
  }))

/** 保底份数下面的一句：有副本临时放在备用存储位置上时，为什么、什么时候淘汰。 */
function fallbackNote(objects: number, count: number, reason: { kind: 'by_configuration' | 'unavailable' | 'settled'; locations: string[] } | null): string | undefined {
  if (count === 0 || !reason) return undefined
  const which = objects > 1 ? `${count} / ${objects} 个 object 有副本临时放在备用存储位置上` : '有副本临时放在备用存储位置上'
  switch (reason.kind) {
    case 'by_configuration':
      return `${which}：按配置，持久副本要求和写缓存就凑不够保底份数，这些副本会一直留在那里。`
    case 'unavailable':
      return `${which}：持久副本要求和写缓存要用的存储位置里，${reason.locations.join('、')}现在放不下新副本，补上之后备用副本会淘汰。`
    case 'settled':
      return `${which}：持久副本已经补齐，备用副本等下一次淘汰。`
  }
}

/**
 * 一个文件的完整详情：放置状态、副本所在的存储位置、存储结构、文件标签和策略各部分的来源。
 * 存储形态后端还没有，策略里不列这一部分。
 */
export async function getFileDetail(path: string[], now: number): Promise<FileDetail> {
  const r = await get<ApiFile>('/api/file', { path: pathOf(path) })
  const base = toFileDetail(path.slice(0, -1), { ...toEntry(r.entry), name: path[path.length - 1] })
  const p = r.placement
  const st = r.structure
  let structure: BlobStructure | undefined
  if (st) {
    // 接口只列写过的 tile；没写过的格子在这里补上。
    const tiles: TileInfo[] = Array.from({ length: st.tileCount }, (_, index) => ({ index, sliceCount: 0, readable: 'all', fragmented: false }))
    for (const t of st.tiles) if (t.index < tiles.length) tiles[t.index] = { index: t.index, sliceCount: t.sliceCount, readable: t.readable, fragmented: t.needsCompaction }
    structure = { blobId: st.blobId, tileSize: st.tileSize, maxObjectSize: st.maxObjectSize, objectBytes: st.objectBytes, storedBytes: st.storedBytes, compactAt: st.compactSliceThreshold, tiles }
  }
  return {
    ...base,
    placement: p?.clauses.map((c) => ({
      requirement: clauseText({ n: c.count, selector: c.selector ?? '', named: c.named ?? undefined, spreadBy: c.spreadBy ?? '' }),
      need: c.needed,
      have: c.have,
      online: c.available,
      removed: c.removed || undefined,
      onlineNote: c.noMatch ? '没有符合条件的存储位置' : c.available < c.have ? '其余暂不可用' : undefined,
      missingKey: c.spreadKeyMissing && c.spreadBy ? `有符合条件的存储位置没有 ${c.spreadBy} 标签，各算一份` : undefined,
    })),
    // 空文件没有 object，谈不上保底份数。
    minCopies: p && p.objectCount > 0 ? { text: `${p.minCopies.required} 份${p.minCopies.countBy ? `，按 ${p.minCopies.countBy} 计` : ''}`, need: p.minCopies.required, have: p.minCopies.have, cached: p.minCopies.cache, fallbackNote: fallbackNote(p.objectCount, p.fallbackObjectCount, p.fallbackReason) } : undefined,
    replicas: p?.replicas.map((x) => ({
      location: x.location,
      role: x.fallback ? 'fallback' : x.cache ? 'cache' : 'persistent',
      status: x.available ? 'online' : 'offline',
      note: [x.fallback ? '备用' : x.cache ? '缓存' : '持久', x.placedAt != null ? `放了 ${span(Math.max(0, now - x.placedAt))}` : null, x.available ? null : '暂时读不到', x.objectCount < p.objectCount ? `只有 ${x.objectCount} / ${p.objectCount} 个 object` : null].filter(Boolean).join(' · '),
    })),
    fileTags: toFileTags(r.fileTags),
    policy: r.policy?.map((x) => ({
      part: PART_LABEL[x.part],
      value: x.text,
      from: x.from === 'binding' ? `绑定 ${x.bindingNumber}：${x.bindingCondition}` : x.from === 'default_policy' ? '默认策略' : '内置默认',
    })),
    structure,
  }
}

/** 整组替换一个文件的标签，来源记成网页；note 是这次改动的说明。返回改完的标签。 */
export async function setFileTags(path: string[], fileTags: Tag[], note: string): Promise<FileTag[]> {
  const body = new URLSearchParams()
  const kept = cleanTags(fileTags)
  for (const t of kept) body.append('tag', `${t.key}=${t.value}`)
  // 一个标签也不留要明说，空的请求体不当成清空。
  if (kept.length === 0) body.append('clear', '1')
  body.append('note', note)
  const r = await post<{ changed: boolean; fileTags: ApiFileTag[] }>('/api/file/tags', { path: pathOf(path), entry: 'web' }, body)
  return toFileTags(r.fileTags)
}

interface ApiTile {
  index: number
  offset: number
  length: number
  slices: { seq: number; start: number; length: number; objectId: string; objectOffset: number }[]
  objects: { id: string; size: number; storedSize: number; codec: string; undecodable: string | null; liveBytes: number; checksumAlgo: string; replicas: { location: string; available: boolean; verifiedAt: number | null; check: ReplicaCheck | null }[]; quarantined: { location: string; reason: 'corrupt' | 'missing'; at: number }[] }[]
}

/** 一个 tile 的细节：slice 的叠层、它们指向的 object 和各份副本。 */
export async function getTile(path: string[], index: number): Promise<TileDetail> {
  const t = await get<ApiTile>('/api/file/tile', { path: pathOf(path), index })
  return {
    index: t.index,
    offset: t.offset,
    length: t.length,
    slices: t.slices,
    objects: t.objects.map((o) => ({
      id: o.id,
      size: o.size,
      storedSize: o.storedSize,
      codec: o.codec,
      undecodable: o.undecodable ?? undefined,
      checksumAlgo: o.checksumAlgo,
      liveBytes: o.liveBytes,
      replicas: o.replicas.map((x) => ({ location: x.location, status: x.available ? 'online' : 'offline', verifiedAt: x.verifiedAt, check: x.check ?? undefined })),
      quarantined: o.quarantined.map((q) => ({ location: q.location, reason: q.reason, at: q.at })),
    })),
  }
}

/** 一个路径下面（含各层）有多少文件、目录和字节；目录本身不算。 */
export const du = (path: string[]) => get<{ fileCount: number; dirCount: number; bytes: number }>('/api/du', { path: pathOf(path) })

/** 下载前问一下现在能不能完整读出来；不能时给出原因和要接回的存储位置。 */
export async function downloadProblem(path: string[]): Promise<DownloadProblem | null> {
  const r = await get<{ readable: boolean; reason?: string; locations?: string[] }>('/api/download/check', { path: pathOf(path) })
  return r.readable ? null : { name: path[path.length - 1], reason: r.reason ?? '现在读不出来。', locations: r.locations ?? [] }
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
      reject(new Error('上传途中连接断了，不知道传成了没有，先看看列表里的文件再重试。'))
    }
    xhr.onabort = () => reject(new UploadAborted('已取消'))
    xhr.send(file)
  })
  return { done, abort: () => xhr.abort() }
}

/** 下载用的隐藏框架留多久：大文件要传很久，中途出错时还要靠它发现。 */
const DOWNLOAD_FRAME_MS = 30 * 60_000

/**
 * 让浏览器下载一个文件（调用前先用 downloadProblem 确认读得到）。请求放在一个隐藏的框架里：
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
