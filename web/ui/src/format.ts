/** 字节数 → 人读的字符串。数和单位之间是不换行的空格，“1.8 GiB”不会被拆到两行。 */
export function size(n: number | null | undefined): string {
  if (n == null) return '未知'
  const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB']
  let i = 0
  let v = n
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024
    i++
  }
  return (i ? v.toFixed(1).replace(/\.0$/, '') : String(v)) + '\u00a0' + units[i]
}

/** “压缩省了 1.2 GiB”；没有省下时是 null。content、stored：压缩之前和之后的字节数。 */
export function savedText(content: number, stored: number): string | null {
  return content > stored ? `压缩省了 ${size(content - stored)}` : null
}

/** 毫秒数 → “3 天”“5 小时”这样的粗略时长。 */
export function span(ms: number): string {
  const m = Math.floor(ms / 60000)
  if (m < 1) return '不到 1 分钟'
  if (m < 60) return `${m} 分钟`
  if (m < 60 * 24) return `${Math.floor(m / 60)} 小时`
  return `${Math.floor(m / 60 / 24)} 天`
}

/** 还有多久 → “约 3 分钟后”“不到 1 分钟后”。 */
export function after(ms: number): string {
  const left = span(ms)
  return left.startsWith('不到') ? `${left}后` : `约 ${left}后`
}

/**
 * 副本很多时，后端不是每次都现数份数和大小，会说明是什么时候数的。旧得要说出来时（超过 1 分钟）给出“3 分钟前”，
 * 不用说或者不知道时是 null。
 */
export function countedAgo(at: number | null | undefined, now: number): string | null {
  return at != null && now - at > 60_000 ? `${span(now - at)}前` : null
}

/** 毫秒数 → “10 秒”“3 分钟”这样的一小段时间，不满的进一。 */
export function shortSpan(ms: number): string {
  const s = Math.max(1, Math.ceil(ms / 1000))
  return s < 60 ? `${s} 秒` : `${Math.ceil(s / 60)} 分钟`
}

const pad = (n: number) => String(n).padStart(2, '0')

/** 毫秒时间戳 → 本地时区的“2026-10-02”。 */
export function date(ms: number): string {
  const d = new Date(ms)
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}`
}

/** 毫秒时间戳 → 本地时区的“10-02 14:05”，用在同一年内的近期事件。 */
export function dateTime(ms: number): string {
  const d = new Date(ms)
  return `${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`
}
