/** 几轮里最低的和最高的。 */
export interface SpeedRange {
  low: number
  high: number
}

/** 一次存储位置测速的结果：大约的数字。 */
export interface BenchmarkResult {
  /** 测完的时间（毫秒）。 */
  at: number
  roundCount: number
  /** 大文件写入、读取，每秒字节数。 */
  write: SpeedRange
  read: SpeedRange
  /** 写小文件，每秒个数。 */
  smallWrite: SpeedRange
  /** 读小文件，每个多少毫秒。 */
  smallReadMs: SpeedRange
  /** 适合放什么，一句话。 */
  verdict: string
  /** 看数字时要知道的事：受别的读写影响、可能来自缓存、没有测完。 */
  notes: string[]
}

/** 正在测，或者排在别的测速后面。 */
export interface BenchmarkRunning {
  id: number
  queued: boolean
  done: number
  total: number
  paused: boolean
  cancelling: boolean
}

export interface BenchmarkInfo {
  /** 上次测速；没有测过时为 null。 */
  last: BenchmarkResult | null
  running: BenchmarkRunning | null
  /** 现在不能测的原因；能测时为 null。 */
  blocked: string | null
  /** 最多写入多少字节；读出的也这么多。 */
  maxBytes: number
  /** 在（或可能在）网络上：占用流量，开始之前先问。 */
  network: boolean
}

/** 一个范围写成“80–120”；两头写出来一样时是“约 100”。scale：除以它再写。 */
export function rangeText(r: SpeedRange, scale = 1): string {
  const show = (v: number) => (v >= 9.95 ? v.toFixed(0) : v >= 0.05 ? v.toFixed(1) : '不到 0.1')
  const [low, high] = [show(r.low / scale), show(r.high / scale)]
  if (low !== high) return `${low}–${high}`
  return low.startsWith('不到') ? low : `约 ${low}`
}
