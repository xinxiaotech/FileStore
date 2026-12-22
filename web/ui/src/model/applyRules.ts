/** “对已有文件应用”的确认页：按规则重算一个目录下已有的文件，先列出改动，用户挑选后再执行。 */

/**
 * 改动的几组。add：补上没有的键（包括用户删掉过的规则标签）；rewrite：改写值不同的规则标签；
 * remove：去掉规则已不再给出的规则标签；overwrite：用规则给的值覆盖非规则的标签；
 * links：有几个硬链接、按各条路径算出的标签不一致的文件，只在有这样的文件时列出。
 */
export type ApplyGroupId = 'add' | 'rewrite' | 'remove' | 'overwrite' | 'links'

export const APPLY_GROUPS: { id: ApplyGroupId; title: string; desc: string; defaultOn: boolean }[] = [
  { id: 'add', title: '补上没有的标签', desc: '文件还没有这个键。包括以前被删掉的规则标签。', defaultOn: true },
  { id: 'rewrite', title: '改写规则打的标签', desc: '规则以前打的，值和现在的规则给的不同。', defaultOn: true },
  { id: 'remove', title: '去掉规则不再给出的标签', desc: '规则以前打的，现在的规则不再给出这个键。打它的规则已被删除的不在此列。', defaultOn: true },
  { id: 'overwrite', title: '覆盖非规则的标签', desc: '键已经有，是在网页、挂载、命令行或别的程序里打的（包括改过的规则标签），值和规则给的不同。勾上后改成规则的值，并算作规则打的。', defaultOn: false },
  { id: 'links', title: '硬链接的各条路径算出的不同', desc: '文件有几个硬链接，分在规则不同的目录里，按各条路径算出的标签不一致。列出的改动按这个目录下路径最小的那条算，只含补上、改写和去掉。', defaultOn: false },
]

/** 只在有文件时才列出的组。 */
export const shownWhenEmpty = (id: ApplyGroupId) => id !== 'links'

/** 一个键的改动。from 为 null：原来没有；to 为 null：去掉。 */
export interface FileTagChange {
  key: string
  from: string | null
  to: string | null
}

export interface ApplyFile {
  name: string
  changes: FileTagChange[]
  on: boolean
}

export interface ApplyDir {
  /** 相对于应用的目录；空串是这个目录本身。 */
  path: string
  fileCount: number
  /** 其中选中的文件数。 */
  onCount: number
  /** 这些文件的改动，多数文件相同；例如“类型：无 → 原始录像”。 */
  changes: FileTagChange[]
  /** 展开后才有；文件多时只给前面一部分。 */
  files?: ApplyFile[]
}

export interface ApplyGroup {
  id: ApplyGroupId
  dirs: ApplyDir[]
}

/** 按当前选中的改动算出的放置影响。 */
export interface ApplyImpact {
  /** 换策略的文件数。 */
  files: number
  copyBytes: number
  /** 例如“外置盘 WD-8T → 网盘”。 */
  moves: string[]
  /** 要知道的后果，例如持久副本变少、存储位置放不下、和保底份数的矛盾。 */
  notes?: string[]
}

export interface ApplyRulesData {
  dir: string
  /** 这个目录下的普通文件总数（正在上传的不算）。 */
  fileTotal: number
  /**
   * 正在上传（网页上传、WebDAV 写入还没写完）、没有算的文件：相对于这个目录的路径，用上传完的名字。
   * 它们建的时候已经按上传完的名字打了规则标签。
   */
  uploading: string[]
  /** 列出的改动是什么时刻算的。 */
  computedAt: number
  groups: ApplyGroup[]
  /** null：选择变了，正在重新计算。 */
  impact: ApplyImpact | null
}

export function changeText(c: FileTagChange): string {
  if (c.to === null) return `${c.key}：${c.from || '（空）'} → 无`
  return `${c.key}：${c.from === null ? '无' : c.from || '（空）'} → ${c.to || '（空）'}`
}
