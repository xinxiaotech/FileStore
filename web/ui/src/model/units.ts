/** 带单位的数，用在表单里：数和单位分开存，单位由用户选；数为 null 表示没填。 */

export type DurationUnit = 'minute' | 'hour' | 'day'
export const DURATION_UNIT_LABEL: Record<DurationUnit, string> = { minute: '分钟', hour: '小时', day: '天' }
export interface Duration {
  value: number | null
  unit: DurationUnit
}

export type SizeUnit = 'MiB' | 'GiB' | 'TiB'
export const SIZE_UNITS: SizeUnit[] = ['MiB', 'GiB', 'TiB']
export interface SizeValue {
  value: number | null
  unit: SizeUnit
}

/** 保留空间的一层设置：绝对值和比例可以只写一个，都写时取较大者。两个都没填就是“不保留”。 */
export interface Reserve {
  size: SizeValue
  percent: number | null
}

export const durationText = (d: Duration) => (d.value == null ? '—' : `${d.value} ${DURATION_UNIT_LABEL[d.unit]}`)
export const sizeText = (s: SizeValue) => (s.value == null ? '—' : `${s.value} ${s.unit}`)

/** “20 GiB 或总空间的 5%，取较大者”这样的一句话。 */
export function reserveText(r: Reserve): string {
  const a = r.size.value != null ? sizeText(r.size) : null
  const b = r.percent != null ? `总空间的 ${r.percent}%` : null
  if (a && b) return `${a} 或${b}，取较大者`
  return a ?? b ?? '不保留'
}
