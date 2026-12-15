/** 字节数 → 人读的字符串。 */
export function size(n: number | null | undefined): string {
  if (n == null) return '未知'
  const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB']
  let i = 0
  let v = n
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024
    i++
  }
  return (i ? v.toFixed(1).replace(/\.0$/, '') : String(v)) + ' ' + units[i]
}

/** 毫秒数 → “3 天”“5 小时”这样的粗略时长。 */
export function span(ms: number): string {
  const m = Math.floor(ms / 60000)
  if (m < 1) return '不到 1 分钟'
  if (m < 60) return `${m} 分钟`
  if (m < 60 * 24) return `${Math.floor(m / 60)} 小时`
  return `${Math.floor(m / 60 / 24)} 天`
}
