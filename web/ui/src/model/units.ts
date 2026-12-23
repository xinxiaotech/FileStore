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

/** 保留空间的一层设置：绝对值和比例可以只写一个，都写时取较大者。写 0（或两个都不填）表示不保留。 */
export interface Reserve {
  size: SizeValue
  percent: number | null
}

const DURATION_MS: Record<DurationUnit, number> = { minute: 60_000, hour: 3600_000, day: 24 * 3600_000 }

/** 毫秒数；没填是 null。 */
export const durationMs = (d: Duration) => (d.value == null ? null : Math.round(d.value * DURATION_MS[d.unit]))

/** 毫秒数写成能写成整数的最大的单位；0 写成 0 天。 */
export function toDuration(ms: number): Duration {
  const unit = (['day', 'hour', 'minute'] as const).find((u) => ms % DURATION_MS[u] === 0) ?? 'minute'
  return { value: Math.ceil(ms / DURATION_MS[unit]), unit }
}

export const durationText = (d: Duration) => (d.value == null ? '—' : `${d.value} ${DURATION_UNIT_LABEL[d.unit]}`)
export const sizeText = (s: SizeValue) => (s.value == null ? '—' : `${s.value} ${s.unit}`)

/** “20 GiB 或总空间的 5%，取较大者”这样的一句话；都是 0 或都没填时是“不保留”。 */
export function reserveText(r: Reserve): string {
  const a = r.size.value ? sizeText(r.size) : null
  const b = r.percent ? `总空间的 ${r.percent}%` : null
  if (a && b) return `${a} 或${b}，取较大者`
  return a ?? b ?? '不保留'
}
