/** 段文件页用的数据形状。 */

/**
 * writing 正往里写；done 不再往里写，也还不用合并；due 用不着的够多了，等着合并；merging 正在合并；deleting 里面的都不用了，等着删掉；
 * held_back 有写过两次的 object，分不清哪一份算数，暂不合并；damaged 有读不出来、认不出来的地方；unreadable 整个读不懂。
 */
export type SegmentState = 'writing' | 'done' | 'due' | 'merging' | 'deleting' | 'held_back' | 'damaged' | 'unreadable'

export interface SegmentInfo {
  /** `segment/` 目录里的文件名。 */
  name: string
  /** 多大；整个读不懂的是 null。 */
  bytes: number | null
  /** 在用的 object 几个，连同各自的记录开头一共多少字节。 */
  objects: number
  liveBytes: number
  /** 用不着的：删掉了的 object、没写完的尾巴、以前的目录。 */
  unusedBytes: number
  state: SegmentState
  /** damaged、unreadable：坏在哪里。 */
  why: string | null
}

export const SEGMENT_STATE: Record<SegmentState, { label: string; kind: 'ok' | 'warn' | 'bad' | 'info' | 'mute' }> = {
  writing: { label: '正在写', kind: 'info' },
  done: { label: '写完了', kind: 'ok' },
  due: { label: '等待合并', kind: 'mute' },
  merging: { label: '正在合并', kind: 'info' },
  deleting: { label: '等着删掉', kind: 'mute' },
  held_back: { label: '暂不合并', kind: 'warn' },
  damaged: { label: '有坏的地方', kind: 'bad' },
  unreadable: { label: '整个读不懂', kind: 'bad' },
}

export const isDamaged = (s: SegmentInfo): boolean => s.state === 'damaged' || s.state === 'unreadable'

export interface SegmentsTotal {
  count: number
  bytes: number
  objects: number
  live: number
  unused: number
  /** 有坏的地方的，包括整个读不懂的。 */
  damaged: number
  /** 整个读不懂的：多大、里面有什么都不知道，不在上面几个数里。 */
  unreadable: number
}

export function segmentsTotal(all: SegmentInfo[]): SegmentsTotal {
  const out: SegmentsTotal = { count: all.length, bytes: 0, objects: 0, live: 0, unused: 0, damaged: 0, unreadable: 0 }
  for (const s of all) {
    out.bytes += s.bytes ?? 0
    out.objects += s.objects
    out.live += s.liveBytes
    out.unused += s.unusedBytes
    if (isDamaged(s)) out.damaged++
    if (s.state === 'unreadable') out.unreadable++
  }
  return out
}

export type SegmentOrder = 'attention' | 'newest' | 'unused'

export const SEGMENT_ORDERS: { value: SegmentOrder; label: string }[] = [
  { value: 'attention', label: '坏的、正在动的在前' },
  { value: 'newest', label: '新的在前' },
  { value: 'unused', label: '用不着的多的在前' },
]

const RANK: Record<SegmentState, number> = { unreadable: 0, damaged: 1, held_back: 2, merging: 3, writing: 4, deleting: 5, due: 6, done: 7 }

/** 排好的一份新的；all 是照写下的先后的（整个读不懂的在最后）。 */
export function sortSegments(all: SegmentInfo[], order: SegmentOrder): SegmentInfo[] {
  const newest = [...all].reverse()
  if (order === 'newest') return newest
  if (order === 'unused') return newest.sort((a, b) => b.unusedBytes - a.unusedBytes)
  return newest.sort((a, b) => RANK[a.state] - RANK[b.state])
}
