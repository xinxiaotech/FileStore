import { size } from '../format'
import type { Tag } from './tag'
import type { Duration, SizeValue } from './units'

/** 放置策略页的数据形状：绑定、副本要求、文件系统级设置、新文件规则。 */

/** 份数：一个数字，或“全部”（all）。“全部”在副本要求条目里是符合条件的每个存储位置各一份，在保底份数、同时写几份持久副本里是能达到的上限。 */
export type Count = number | 'all'

/** 选择器点名的一个存储位置。记的是 id，改名后仍然指向它；已经移除的没有名字。 */
export interface NamedLocation {
  id: string
  name: string | null
}

/** 副本要求条目：n of 选择器，可带分散条件。 */
export interface ReplicaRequirementClause {
  /** 份数，至少 1。 */
  n: Count
  /** 按标签的选择器：键=值，多个用逗号隔开；空表示任意存储位置。点名时不看它。 */
  selector: string
  /** 点名的存储位置；不给就是按标签。空的是还没有选，不能保存。 */
  named?: NamedLocation[]
  /** 分散键：存储位置标签的键，取值相同的存储位置至多选一个；没有就是空。 */
  spreadBy: string
  /** 选择器现在匹配到的存储位置的名字，给用户核对；一个都没有时为空。 */
  matched: string[]
  /**
   * 按现在的配置（存储位置都在线、有空间，排空中的不算）凑不凑得满要的份数。后端按规划算的，界面不自己数：
   * 排空中的、分散键取值相同的也匹配得到，却凑不了份数。正在改、还没算出来时不给。
   */
  canFill?: boolean
}

/** 条目本身：份数、选择器、分散键，不带“现在匹配到谁”。 */
export type Clause = Pick<ReplicaRequirementClause, 'n' | 'selector' | 'named' | 'spreadBy'>

/** 某个副本要求里的一个条目，用在别的页面提到它时（例如存储位置匹配到的条目）。 */
export interface ClauseRef {
  /** 副本要求的名字。 */
  requirement: string
  clause: Clause
}

/** 起了名字的一组条目，被预期位置、读缓存、写缓存引用。 */
export interface ReplicaRequirement {
  name: string
  clauses: ReplicaRequirementClause[]
  /** 被哪些地方引用，例如“第 2 条 · 预期位置”“文件系统级设置 · 读缓存”。 */
  usedBy: string[]
}

/**
 * 策略的五个部分，每部分是放在表格一格里的短摘要（十来个字，例如“只写写缓存 SSD 一份”），完整设置在编辑区里看。
 * 绑定里没有给出的部分是 undefined，由排在后面的绑定或文件系统级设置决定。
 */
export interface PolicyParts {
  /** 预期位置：副本要求的名字；副本要求还不能起名字时是它的短摘要，例如“2 份，按 disk 分散”。 */
  placement?: string
  /** 保底份数的短摘要，例如“2 份，按 disk 计”。 */
  minCopies?: string
  /** 读策略的短摘要。 */
  read?: string
  /** 写策略的短摘要。 */
  write?: string
  /** 存储形态的短摘要。 */
  form?: string
}

export interface BindingRow {
  id: string
  /** 文件标签条件，写成 键=值；多个用逗号隔开，全部符合才命中。 */
  condition: Tag[]
  parts: PolicyParts
  /** 带着符合条件的标签的文件数。 */
  fileCount: number
  /**
   * 预期位置是否达成；这条绑定没有设置预期位置时为 null。
   * 副本在离线或需要处理的存储位置上仍算达成，但单独标为“部分暂不可用”。后端还没有时不给。
   */
  placement?: null | { state: 'met' } | { state: 'met-unavailable'; files: number } | { state: 'unmet'; files: number }
}

/** 文件系统级设置的五部分：都有值，只有存储形态在后端还没有时不给。 */
export type FsLevelParts = Required<Omit<PolicyParts, 'form'>> & Pick<PolicyParts, 'form'>

/** 文件系统级设置。fromBuiltin 里列出的部分没有设置过，用的是内置默认。 */
export interface FsLevelSettings {
  parts: FsLevelParts
  fromBuiltin: (keyof PolicyParts)[]
  /** 内置默认的值：文件系统级设置不设置某一部分时用它。 */
  builtin: FsLevelParts
  /** 五部分都来自这里的文件数（没有任何绑定命中）；后端还没有时不给。 */
  fileCount?: number
  /** 备用存储位置：预期位置和写缓存凑不够保底份数时临时放副本的地方。selector 空、也没有 named 表示不用；named 是点名的；matched 是它现在匹配到的存储位置。后端还没有时不给。 */
  fallback?: { selector: string; named?: NamedLocation[]; matched: string[] }
  /** 现在放在备用存储位置上的副本：object 数和字节数；没有时为 null。 */
  onFallback: { objectCount: number; bytes: number } | null
}

/** 目录上的新文件规则：在这个目录及子目录里新建的普通文件自动得到哪些标签。 */
export interface NewFileRules {
  /** 规则的编号：同一个路径上可以先后有几条失效的规则，靠它区分。 */
  id: string
  /** 规则设在哪个目录；目录已删除时是它最后的路径。 */
  dir: string
  /** 目录已被删除：规则失效，不再对新文件起作用，等用户删除或重新设到别的目录。值是删除的时间。 */
  orphanedAt?: number
  rules: {
    /** 扩展名条件，多个用逗号隔开，例如“.ts, .flv”；空表示任何普通文件。 */
    extensions: string
    fileTags: Tag[]
    /** 带着这条规则打的标签的文件数。 */
    fileCount: number
  }[]
}

/** 正在编辑的绑定。五个部分各有一个开关：关着表示这条绑定不管这一部分。 */
export interface BindingDraft {
  condition: Tag[]
  setPlacement: boolean
  /** 预期位置用的副本要求的名字。 */
  placement: string
  setMinCopies: boolean
  /** 保底份数，至少 1，没有“全部”。持久副本和缓存副本都算。 */
  minCopies: number
  /** 计数键：这个存储位置标签相同的存储位置只算一份；空表示按存储位置计。 */
  countBy: string
  setRead: boolean
  /** 读缓存用的副本要求的名字；空表示不建缓存。 */
  readCache: string
  /** 读缓存的有效期，从最后一次读取起算。 */
  readTtl: Duration
  setWrite: boolean
  /** 写入时同时写几份持久副本；配了写缓存时可以是 0，写入时只写写缓存。写缓存另外总是全部写，不算在内。 */
  concurrentCopies: Count
  /** 写缓存用的副本要求的名字；空表示不用写缓存。 */
  writeCache: string
  /** 写缓存的有效期，从写入时起算，不续期。 */
  writeTtl: Duration
  setForm: boolean
  objectMax: SizeValue
  compress: boolean
  encrypt: boolean
  /** 备用存储位置的选择器，只在编辑文件系统级设置时用；空、也没有点名表示不用。 */
  fallback: string
  /** 备用存储位置点名的存储位置；不给就是按标签。空的是还没有选，不能保存。 */
  fallbackNamed?: NamedLocation[]
}

/** 按当前存储位置对正在编辑的绑定算出的提示。bad 的不能保存。 */
export interface DraftNote {
  kind: 'warn' | 'bad'
  text: string
}

export interface PolicyPreview {
  /** 受影响的文件数。 */
  fileCount: number
  /** 要复制的数据和去向（例如“外置盘 Seagate-4T → 网盘”）；不用复制时 0 和空。 */
  copyBytes: number
  moves: string[]
  /** 多出、要回收的副本和它们所在的存储位置；没有时 0 和空。 */
  reclaimBytes: number
  reclaimFrom: string[]
  /** 持久副本会变少时的提醒，例如“这 912 个文件的持久副本会从 2 份减到 1 份”；不会变少时没有。 */
  fewerCopies?: string
  /** 现在先留着、以后才会回收的多余副本（见 laterText），不算在 reclaimBytes 和 fewerCopies 里；没有就不给。 */
  later?: string
  /** 复制的目标空间够不够；不用复制时为 null。 */
  space: { ok: boolean; text: string } | null
  /** 保存时能看出的矛盾，例如保底份数多于预期位置能凑出的份数；没有就是空。 */
  conflict?: string
}

/**
 * 不经编辑区、点了就要做的改动（调整绑定的顺序、删除绑定）：先给出预览，确认后才保存。删除副本要求不经过这里，
 * 直接删（只能删没被引用的，不影响任何文件）。
 * preview 还在算时不给；算不出时 error 是原因，不能确认。
 */
export interface PendingChange {
  /** 要做什么，例如“第 3 条上移”“删除第 2 条绑定”。 */
  title: string
  preview?: PolicyPreview
  error?: string
}

/** 现在先留着、以后才会回收的多余副本：在等哪些存储位置上线，是不是在等恢复保护结束。 */
export function laterText(l: { bytes: number; waiting: string[]; onHold: boolean }): string {
  const until = [...(l.waiting.length > 0 ? [`${l.waiting.join('、')} 上线、每份副本都读得到`] : []), ...(l.onHold ? ['恢复保护结束'] : [])]
  return `多余的副本里有 ${size(l.bytes)} 现在先留着，等${until.join('、')}之后才会回收。`
}
