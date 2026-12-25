import type { SegmentInfo } from '../model/segments'

const MiB = 1024 ** 2
const GiB = 1024 ** 3

const hex = (n: number) => (n % 2 ** 32).toString(16).padStart(8, '0')

/** 第 n 个段文件：id 的后半是随机的，这里用算出来的代替。 */
const segment = (n: number, s: Partial<SegmentInfo>): SegmentInfo => ({
  name: `${String(n).padStart(8, '0')}-${hex((n + 1) * 2654435761)}${hex((n + 7) * 1597334677)}.seg`,
  bytes: 1023.6 * MiB,
  objects: 1180 + ((n * 37) % 400),
  liveBytes: 1021 * MiB,
  unusedBytes: 0,
  state: 'done',
  why: null,
  ...s,
})

const full = (from: number, count: number) => Array.from({ length: count }, (_, i) => {
  const unusedBytes = ((i * 53) % 40) * 10 * MiB
  return segment(from + i, { unusedBytes, liveBytes: 1021 * MiB - unusedBytes })
})

const moving: SegmentInfo[] = [
  segment(240, { state: 'due', liveBytes: 0.38 * GiB, unusedBytes: 0.61 * GiB, objects: 402 }),
  segment(241, { state: 'merging', liveBytes: 0.2 * GiB, unusedBytes: 0.79 * GiB, objects: 233 }),
  segment(242, { state: 'deleting', liveBytes: 0, unusedBytes: 1023.6 * MiB, objects: 0 }),
  segment(243, { state: 'writing', bytes: 312 * MiB, liveBytes: 309 * MiB, unusedBytes: 1.5 * MiB, objects: 377 }),
]

export const segmentsHealthy: SegmentInfo[] = [...full(1, 239), ...moving]

export const segmentsWithDamage: SegmentInfo[] = [
  ...full(1, 8),
  segment(9, { state: 'damaged', why: '有 4.0 MiB 读不出来', liveBytes: 0.7 * GiB, unusedBytes: 0.25 * GiB, objects: 811 }),
  segment(10, { state: 'held_back', liveBytes: 0.9 * GiB, unusedBytes: 0.05 * GiB }),
  ...moving,
  segment(11, { state: 'unreadable', bytes: null, objects: 0, liveBytes: 0, unusedBytes: 0, why: '读不出来：Input/output error (os error 5)' }),
]
