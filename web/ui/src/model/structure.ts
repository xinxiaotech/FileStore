import type { ReplicaCheck } from './verify'

/** 文件的存储结构：blob 的 tile、tile 里的 slice、slice 指向的 object。只读。 */

/**
 * 一格 tile 有两个互相独立的维度：
 * - 能不能读：只看“读得到的那部分”（没被遮住的部分）的 object 有没有在线的副本。
 *   all 全部可读；partial 一部分可读、一部分的 object 副本全在离线的存储位置；none 全都读不了。
 *   被遮住的 object 即使不可读也不影响读，不算。
 * - 要不要整理：slice 多（达到整理阈值）或被遮住的垃圾多。
 * slices 为 0 表示这一格没写过，读出来是零，不占存储位置的空间。
 */
export type Readable = 'all' | 'partial' | 'none'

export interface TileInfo {
  index: number
  sliceCount: number
  readable: Readable
  fragmented: boolean
}

export interface BlobStructure {
  blobId: string
  /** 格式化时定死，之后不可改。 */
  tileSize: number
  maxObjectSize: number
  /** 用到的 object 压缩之前和存下的（一份副本）各多大。 */
  objectBytes: number
  storedBytes: number
  /** 达到这个数才可能触发整理。 */
  compactAt: number
  /** 按 tile 编号排列，包含没写过的格子。 */
  tiles: TileInfo[]
}

/** 一次写入产生的映射：blob 的一段 → 某个 object 的一段。位置都是相对 tile 起点的字节偏移。 */
export interface SliceInfo {
  seq: number
  start: number
  length: number
  objectId: string
  objectOffset: number
}

export interface ObjectReplica {
  location: string
  status: 'online' | 'offline'
  /** 这份副本最后一次通过校验的时间（毫秒时间戳）；null 表示没核对过。存在元数据库里，存储位置离线时也有。 */
  verifiedAt: number | null
  /** 正在或刚做过核对时的状态；没有核对任务、或这个 object 被完全遮住（不核对）时为空。 */
  check?: ReplicaCheck
}

export interface ObjectInfo {
  id: string
  /** 压缩之前的大小。 */
  size: number
  /** 存下的大小：一份副本占的空间。 */
  storedSize: number
  /** 存下的字节怎么编码：none 原样，zstd 压缩过；以后可能有别的。 */
  codec: string
  /** 副本完好、却解不开的原因；没有发现过不给。 */
  undecodable?: string
  /** 校验和算法，如 CRC32。每个 object 各记各的，以后换算法时旧 object 仍按旧的校验。 */
  checksumAlgo: string
  /** 仍被 slice 引用的字节数；小于 size 说明有一部分被遮住了。 */
  liveBytes: number
  replicas: ObjectReplica[]
  /** 这个 object 被隔离的副本：不算数、读取不用，等用户在任务页确认删除。没有时可以不给。 */
  quarantined?: QuarantinedReplica[]
}

/** 一份被隔离的副本（损坏：文件在，内容不对；丢失：没有文件，只有记录）。 */
export interface QuarantinedReplica {
  location: string
  reason: 'corrupt' | 'missing'
  /** 什么时候隔离的（毫秒时间戳）。 */
  at: number
}

/** 选中一格之后要的细节。 */
export interface TileDetail {
  index: number
  /** 这一格在 blob 里的起点和长度（最后一格可能不满）。 */
  offset: number
  length: number
  slices: SliceInfo[]
  objects: ObjectInfo[]
}

/** 一段 slice 里没被更大序号的 slice 遮住的部分，按位置排。 */
export function visibleSegments(slices: SliceInfo[]): Map<number, [number, number][]> {
  const out = new Map<number, [number, number][]>()
  const sorted = [...slices].sort((a, b) => b.seq - a.seq)
  let covered: [number, number][] = []
  for (const s of sorted) {
    let parts: [number, number][] = [[s.start, s.start + s.length]]
    for (const [cs, ce] of covered) {
      parts = parts.flatMap(([ps, pe]) => (ce <= ps || cs >= pe ? [[ps, pe] as [number, number]] : [[ps, Math.min(pe, cs)], [Math.max(ps, ce), pe]].filter(([x, y]) => y > x) as [number, number][]))
    }
    out.set(s.seq, parts)
    covered = mergeRanges([...covered, [s.start, s.start + s.length]])
  }
  return out
}

function mergeRanges(r: [number, number][]): [number, number][] {
  const s = [...r].sort((a, b) => a[0] - b[0])
  const out: [number, number][] = []
  for (const x of s) {
    const last = out[out.length - 1]
    if (last && x[0] <= last[1]) last[1] = Math.max(last[1], x[1])
    else out.push([x[0], x[1]])
  }
  return out
}

/** 默认选中的 tile：第一个写过的。 */
export function firstWritten(s: BlobStructure): number | undefined {
  return s.tiles.find((t) => t.sliceCount > 0)?.index
}
