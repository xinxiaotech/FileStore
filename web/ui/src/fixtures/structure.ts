import type { FileEntry, Health } from '../model/files'
import { visibleSegments, type BlobStructure, type ObjectInfo, type SliceInfo, type TileDetail, type TileInfo } from '../model/structure'
import { detailOk, type FullDetail } from './files'
import { NOW } from './locations'

const KiB = 1024
const MiB = 1024 ** 2
const GiB = 1024 ** 3
const TILE = 64 * MiB
const MAX_OBJECT = 8 * MiB
const COMPACT_AT = 16

/** 固定种子的随机数，让示意数据每次一样。 */
function rng(seed: number) {
  let a = seed >>> 0
  return () => {
    a = (a + 0x6d2b79f5) >>> 0
    let t = a
    t = Math.imul(t ^ (t >>> 15), t | 1)
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61)
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296
  }
}
const hexId = (r: () => number) => Array.from({ length: 12 }, () => Math.floor(r() * 16).toString(16)).join('')

const SEAGATE = '外置盘 Seagate-4T'
const WD = '外置盘 WD-8T'

/** 由 id 定下的核对时间：约一成没核对过，其余是 1 到 40 天前；每份副本各自一个值。 */
function verifiedAt(id: string, salt: number): number | null {
  const h = [...id].reduce((a, ch) => (Math.imul(a, 31) + ch.charCodeAt(0) + salt) >>> 0, 7)
  return h % 10 === 0 ? null : NOW - (1 + (h >>> 4) % 40) * 24 * 3600_000
}

/**
 * 一格的情形：没写过；被改得很碎（待整理）；有 object 的副本只在离线的盘上（全部或一部分）；
 * 第一个 object 在网盘上有一份被隔离的副本（检查时发现损坏，已在别处补齐）。
 */
interface Cond { sparse?: boolean; frag?: boolean; lost?: 'some' | 'all'; quarantined?: boolean }
/** ratio：压缩之后是原来的几分之几；不给是压不动。 */
interface Spec { id: string; size: number; ratio?: number; cond: (index: number) => Cond }

/** 一格的 slice 和 object：先是按 object 上限切开、互不重叠的一排，再叠上若干次小改动。 */
function buildTile(spec: Spec, index: number): TileDetail {
  const offset = index * TILE
  const length = Math.min(TILE, spec.size - offset)
  const c = spec.cond(index)
  if (c.sparse) return { index, offset, length, slices: [], objects: [] }
  const r = rng(index * 7919 + (spec.size % 100003))
  const slices: SliceInfo[] = []
  const objects: ObjectInfo[] = []
  const add = (start: number, len: number) => {
    const id = hexId(r)
    const n = slices.length
    const down = c.lost === 'all' || (c.lost === 'some' && n % 3 === 1)
    slices.push({ seq: n + 1, start, length: len, objectId: id, objectOffset: 0 })
    objects.push({
      id,
      size: len,
      storedSize: spec.ratio ? Math.round(len * spec.ratio) : len,
      codec: spec.ratio ? 'zstd' : 'none',
      checksumAlgo: 'BLAKE3',
      liveBytes: len,
      replicas: down
        ? [{ location: WD, status: 'offline', verifiedAt: verifiedAt(id, 2) }]
        : [{ location: SEAGATE, status: 'online', verifiedAt: verifiedAt(id, 1) }, { location: WD, status: 'offline', verifiedAt: verifiedAt(id, 2) }],
      ...(c.quarantined && n === 0 ? { quarantined: [{ location: '网盘', reason: 'corrupt' as const, at: NOW - 2 * 24 * 3600_000 }] } : {}),
    })
  }
  for (let p = 0; p < length; p += MAX_OBJECT) add(p, Math.min(MAX_OBJECT, length - p))
  const edits = c.frag ? 17 + Math.floor(r() * 8) : r() < 0.35 ? 1 + Math.floor(r() * 3) : 0
  for (let i = 0; i < edits; i++) {
    const len = Math.min(length, Math.round((4 * KiB + r() * 1.5 * MiB) / KiB) * KiB)
    add(Math.floor((r() * (length - len)) / KiB) * KiB, len)
  }
  const vis = visibleSegments(slices)
  for (const sl of slices) {
    const live = (vis.get(sl.seq) ?? []).reduce((n, [x, y]) => n + y - x, 0)
    const o = objects.find((x) => x.id === sl.objectId)
    if (o) o.liveBytes = live
  }
  return { index, offset, length, slices, objects }
}

/** 从一格的细节算出它在格子图里的状态：能不能读只看没被遮住的部分。 */
function infoOf(t: TileDetail): TileInfo {
  const vis = visibleSegments(t.slices)
  let up = 0
  let down = 0
  let hidden = 0
  let total = 0
  for (const sl of t.slices) {
    const v = (vis.get(sl.seq) ?? []).reduce((n, [a, b]) => n + b - a, 0)
    const o = t.objects.find((x) => x.id === sl.objectId)
    const ok = o?.replicas.some((r) => r.status === 'online')
    if (v > 0) {
      if (ok) up += v
      else down += v
    }
    hidden += sl.length - v
    total += sl.length
  }
  const readable = down === 0 ? 'all' : up === 0 ? 'none' : 'partial'
  return { index: t.index, sliceCount: t.slices.length, readable, fragmented: t.slices.length >= COMPACT_AT || (total > 0 && hidden / total >= 0.25) }
}

/** 按 object 统计：最少的那个有几份、其中几份在线，以及有多少 object 现在读不到。 */
interface ObjectStats { minHave: number; minOnline: number; downCount: number }

function structureOf(spec: Spec): { structure: BlobStructure; tile: (i: number) => TileDetail; stats: ObjectStats } {
  const n = Math.ceil(spec.size / TILE)
  const stats: ObjectStats = { minHave: Infinity, minOnline: Infinity, downCount: 0 }
  let [objectBytes, storedBytes] = [0, 0]
  const tiles: TileInfo[] = Array.from({ length: n }, (_, i) => {
    if (spec.cond(i).sparse) return { index: i, sliceCount: 0, readable: 'all', fragmented: false }
    const d = buildTile(spec, i)
    for (const o of d.objects) {
      objectBytes += o.size
      storedBytes += o.storedSize
      if (o.liveBytes === 0) continue
      const online = o.replicas.filter((x) => x.status === 'online').length
      stats.minHave = Math.min(stats.minHave, o.replicas.length)
      stats.minOnline = Math.min(stats.minOnline, online)
      if (online === 0) stats.downCount++
    }
    return infoOf(d)
  })
  return { structure: { blobId: spec.id, tileSize: TILE, maxObjectSize: MAX_OBJECT, objectBytes, storedBytes, compactAt: COMPACT_AT, tiles }, tile: (i) => buildTile(spec, i), stats }
}

const file = (b: BlobFixture, mtime: number): FileEntry => ({ name: b.detail.name, kind: 'file', size: b.detail.size, mtime, health: b.health })
const T = Date.UTC(2024, 9, 3)

/**
 * 有存储结构的示意文件：没有文件标签，策略全部来自文件系统级设置（预期位置“保留”：两块机械硬盘各一份）。
 * /照片 下的两个是从别的目录移进来的：新文件规则只在创建时生效，所以没有 /照片 给的“重要度=高”。
 * 副本只在外置盘 Seagate-4T 和外置盘 WD-8T（离线）上。放置状态和文件的状态按最差的 object 算。
 */
function make(name: string, path: string, size: number, cond: Spec['cond'], ratio?: number): BlobFixture {
  const b = structureOf({ id: `blob-${name}`, size, ratio, cond })
  const { minHave, minOnline, downCount } = b.stats
  const detail: FullDetail = {
    ...detailOk,
    name,
    path,
    size,
    structure: b.structure,
    fileTags: [],
    policy: [
      { part: '预期位置', value: '保留', from: '文件系统级设置' },
      { part: '保底份数', value: '1 份', from: '内置默认' },
      { part: '读策略', value: '读缓存 SSD 一份 · 7 天', from: '文件系统级设置' },
      { part: '写策略', value: '同时写全部', from: '内置默认' },
      { part: '存储形态', value: 'object 最大 8 MiB', from: '内置默认' },
    ],
    placement: [
      {
        requirement: '2 份，放在 media=hdd，disk 相同的至多一份',
        need: 2,
        have: minHave,
        online: minOnline,
        onlineNote: downCount ? `${downCount.toLocaleString()} 个 object 的副本都在离线的存储位置上` : '1 份暂不可用',
      },
    ],
    minCopies: { text: '1 份', need: 1, have: minHave, cached: 0 },
    replicas: [
      { location: SEAGATE, role: 'persistent', status: 'online', note: '持久' },
      { location: WD, role: 'persistent', status: 'offline', note: '持久 · 离线 3 天' },
    ],
  }
  const health: Health = downCount ? { state: 'partly-unreadable' } : { state: 'ok', have: minHave, need: 2, unavailable: minHave - minOnline }
  return { detail, tile: b.tile, health }
}

export interface BlobFixture { detail: FullDetail; tile: (i: number) => TileDetail; health: Health }

/** 28 MiB：一个 tile，slice 是按 object 上限切开的几段。 */
const small = make('IMG_2044.CR3', '/照片/2024/IMG_2044.CR3', 28.1 * MiB, () => ({}))
/** 86 MiB：两个 tile，第二个被反复小改过，而且其中一部分 object 只在离线的盘上（又待整理、又部分可读）。 */
const pano = make('全景.jpg', '/照片/2024/全景.jpg', 86.7 * MiB, (i) => (i === 1 ? { frag: true, lost: 'some' } : {}))
/** 40 GiB：640 个 tile。第 96–110 格被改得很碎；第 300–329 格在离线的盘上；第 480–481 格两样都有；第 560–579 格部分可读；末尾一段没写过。 */
const video = make('婚礼-4K.mov', '/视频/婚礼-4K.mov', 40 * GiB, (i) =>
  i >= 612 ? { sparse: true }
    : i >= 300 && i < 330 ? { lost: 'all' }
    : i === 480 || i === 481 ? { frag: true, lost: 'all' }
    : i >= 560 && i < 580 ? { lost: 'some' }
    : i >= 96 && i < 111 ? { frag: true }
    : {})
/** 24 GiB 的虚拟机磁盘：大半没写过，写过的地方零散。 */
const vm = make('win10.qcow2', '/视频/win10.qcow2', 24 * GiB, (i) =>
  i < 40 ? {}
    : i % 29 === 3 || (i > 200 && i < 214) ? (i % 2 ? { frag: true } : {})
    : i % 7 === 0 ? {}
    : { sparse: true }, 0.6)
/** 1 TiB：16384 个 tile，超过一屏能一格一个铺开的上限，改按组缩小。 */
const huge = make('备份-2023.img', '/视频/备份-2023.img', 1024 * GiB, (i) =>
  i > 15000 ? { sparse: true }
    : i % 2500 < 40 ? { frag: true }
    : i >= 8000 && i < 8060 ? { lost: 'all' }
    : i >= 8040 && i < 8048 ? { frag: true, lost: 'all' }
    : i >= 12000 && i < 12010 ? { lost: 'some' }
    : {})

/** 7.6 MiB：一个 tile、一个 object，它在网盘上的那份两天前检查时被隔离（损坏）。 */
export const quarantinedBlob = make('IMG_3310.CR3', '/照片/2024/IMG_3310.CR3', 7.6 * MiB, () => ({ quarantined: true }))

export const photoBlobs: Record<string, BlobFixture> = { [small.detail.name]: small, [pano.detail.name]: pano }
export const videoBlobs: Record<string, BlobFixture> = { [video.detail.name]: video, [vm.detail.name]: vm, [huge.detail.name]: huge }

export const photoEntries: FileEntry[] = [file(small, T), file(pano, T)]
export const videoEntries: FileEntry[] = [file(video, T), file(vm, T), file(huge, T)]
