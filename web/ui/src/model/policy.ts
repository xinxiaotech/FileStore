/** 放置策略页的数据形状。规则的语法还没有定，这里只描述界面要显示和编辑的内容。 */

export interface Requirement {
  /** 份数：数字，或 all。 */
  n: string
  /** 选择器，写成 键=值，多个用空格隔开。 */
  selector: string
  /** 分散条件：标签的键；没有就是空。 */
  spread: string
}


export interface RuleDraft {
  condition: string
  requirements: Requirement[]
  readCache: boolean
  readCacheText: string
  /** 先写到写缓存，写缓存写完即回报；这时下面两个数不起作用。 */
  writeCache: boolean
  /** 写入时先同步写几份持久副本：数字，或“全部”。 */
  writeFirst: string
  /** 同步写成的少于几份时写入失败：数字，或“全部”；不大于 writeFirst。 */
  writeAtLeast: string
  objectMax: string
  compress: boolean
  encrypt: boolean
}

export interface RuleRow {
  id: string
  /** 显示用：#1、默认。 */
  label: string
  condition: string
  requirements: string[]
  cacheText: string
  status: { kind: 'ok' | 'warn'; text: string }
}

export interface PolicyPreview {
  objects: number
  bytes: number
  from: string
  to: string
  space: { ok: boolean; text: string }
}
