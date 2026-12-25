/** 驱动页和添加存储位置的表单用的数据形状。 */

import type { LocationInfo } from './location'

/** 本机的目录有两种存法，添加之后不能换：各种情况用哪一种。 */
export const LOCAL_CHOICES: { when: string; use: string; why: string }[] = [
  { when: '机械硬盘，小文件很多', use: '段文件', why: '读一个小文件磁头只移动一次' },
  { when: 'exFAT 的外置盘', use: '段文件', why: '一个小文件常占 128 KiB，合起来不浪费' },
  { when: '常要整个拷走、扫描', use: '段文件', why: '1 TiB 约一千个文件，不是几百万个' },
  { when: '固态盘，主要是大文件', use: '每个 object 一个文件', why: '快慢差不多，删了马上有空间' },
  { when: '盘经常快满，又不断删改', use: '每个 object 一个文件', why: '合并要先有空间才能腾出空间' },
  { when: '另外用同步、备份软件拷走', use: '每个 object 一个文件', why: '段文件改一点就要重传很大一块' },
  { when: '经挂载访问的网盘', use: '都不合适', why: '用外部驱动；段文件每次写都可能整个重传' },
]

/** text 文字；number 非负整数；choice 从 choices 里选；secret 密钥；path 运行服务的那台机器上的路径。 */
export type SettingKind = 'text' | 'number' | 'choice' | 'secret' | 'path'

/** 驱动声明的一个配置项。 */
export interface DriverSetting {
  key: string
  label: string
  kind: SettingKind
  choices: string[]
  required: boolean
  default: string | null
  help: string
}

/**
 * enabled 可以用；disabled 没有启用过或者停用了；changed 启用之后程序变了，要重新启用；
 * broken 装着但用不了；missing 有存储位置在用，这台机器上却没有装。
 */
export type DriverState = 'enabled' | 'disabled' | 'changed' | 'broken' | 'missing'

export interface DriverInfo {
  /** 驱动的 id，添加存储位置时用的名字。 */
  name: string
  builtin: boolean
  title: string
  version: string | null
  description: string
  state: DriverState
  /** changed：变了哪些文件；broken：为什么用不了。 */
  problem: string | null
  /** 启用之后要运行的命令，和程序所在的目录。 */
  command: string | null
  dir: string | null
  /** 驱动目录全部文件的指纹；启用时交回看过的那一份。 */
  fingerprint: string | null
  settings: DriverSetting[]
  /** 存储位置在网络上：占流量，可能按次计费。 */
  network: boolean
  /** 给不出总空间和可用空间。 */
  unknownSpace: boolean
  /** 这次运行里最近一次出错。 */
  lastError: { message: string; at: number } | null
  /** 用它的存储位置的名字。 */
  usedBy: string[]
}

export interface DriversData {
  /** 运行服务的那台机器。 */
  host: string
  /** 放外部驱动的目录；找不到时是 null。 */
  dir: string | null
  /** 驱动目录读不了的原因。 */
  problem: string | null
  /** 已经看得出从这个浏览器不能启用驱动的原因；null 只是看不出，点了启用还可能被拒绝。 */
  cannotEnable: string | null
  drivers: DriverInfo[]
}

/** 装着的驱动能不能启用（重新启用）。 */
export const canEnable = (d: DriverInfo) => !d.builtin && (d.state === 'disabled' || d.state === 'changed')

/** 看得出一个存储位置现在怎样用着驱动的那几项。 */
export type DriverUse = Pick<LocationInfo, 'name' | 'desired' | 'observed' | 'autoBack'>

/** 用一个驱动的存储位置，按现在怎样分开（名字）。 */
export interface DriverUses {
  /** 在线（或者正在确认）：开着的进程还是启动时的那个程序。 */
  running: string[]
  /** 离线，驱动能用之后自动上线。 */
  back: string[]
  /** 离线，要用户上线：自己下线的、还没有启用的、关了自动上线的。 */
  manual: string[]
}

/** 名单里现在读不到的（刚移除的）不列。 */
export function driverUses(d: DriverInfo, locations: DriverUse[]): DriverUses {
  const out: DriverUses = { running: [], back: [], manual: [] }
  for (const l of locations) {
    if (!d.usedBy.includes(l.name)) continue
    const kind = l.desired === 'offline' ? 'manual' : l.observed !== 'offline' ? 'running' : l.autoBack ? 'back' : 'manual'
    out[kind].push(l.name)
  }
  return out
}

/** 驱动现在不能启动时，用它的存储位置各会怎样，一种一句；能启动时是空的。 */
export function stoppedNotes(d: DriverInfo, locations: DriverUse[]): string[] {
  if (d.state === 'enabled') return []
  const fix = { disabled: '启用', changed: '重新启用', broken: '修好', missing: '装上并启用' }[d.state]
  const { running, back, manual } = driverUses(d, locations)
  return [
    running.length > 0 && `${running.join('、')} 还在用启用时的程序，下次启动时要先${fix}。`,
    back.length > 0 && `${back.join('、')} 现在接入不了，${fix}之后自动上线。`,
    manual.length > 0 && `${manual.join('、')} 不会自动上线，${fix}之后再到存储位置页上线。`,
  ].filter((x) => x !== false)
}

/** 启用之后用它的存储位置各会怎样，接在“已启用”后面。 */
export function enabledNote(d: DriverInfo, locations: DriverUse[]): string {
  const { running, back, manual } = driverUses(d, locations)
  const notes = [
    running.length > 0 && `${running.join('、')} 还在用原来的程序，下线再上线才换成新的。`,
    back.length > 0 && `${back.join('、')} 过一会儿自动上线。`,
    manual.length > 0 && `${manual.join('、')} 要到存储位置页上线。`,
  ].filter((x) => x !== false)
  return notes.join('') || '添加存储位置时可以选它。'
}

/** 表单一开始填的：各配置项的默认值。 */
export const defaultConfig = (settings: DriverSetting[]): Record<string, string> =>
  Object.fromEntries(settings.map((s) => [s.key, s.default ?? (s.kind === 'choice' && s.required ? s.choices[0] : '')]))

/** 填的配置哪里不对；都对时是 null。服务端还会再检查一次。错误里不带密钥的值。 */
export function configProblem(settings: DriverSetting[], config: Record<string, string>): string | null {
  for (const s of settings) {
    const v = (config[s.key] ?? '').trim()
    if (!v && s.required) return s.kind === 'path' ? `先填${s.label}，或者点“浏览…”选一个。` : `先填${s.label}。`
    if (v && s.kind === 'number' && !/^\d+$/.test(v)) return `${s.label}要填非负整数。`
  }
  return null
}

/** 给新存储位置起名用的：配置里的路径，没有就用第一个必填的文字项。 */
export function nameSource(settings: DriverSetting[], config: Record<string, string>): string {
  const s = settings.find((x) => x.kind === 'path') ?? settings.find((x) => x.kind === 'text' && x.required)
  return s ? (config[s.key] ?? '').trim() : ''
}
