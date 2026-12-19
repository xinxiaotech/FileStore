/** 放置策略页的数据形状：绑定、命名的预期位置、文件系统级设置、新文件规则。 */

export interface Requirement {
  /** 份数：数字，或 all。 */
  n: string
  /** 选择器：键=值（多个用逗号隔开），或点名的存储位置。 */
  selector: string
  /** 分散条件：存储位置标签的键；没有就是空。 */
  spread: string
  /** 选择器现在匹配到的存储位置的名字，给用户核对；一个都没有时为空。 */
  matched: string[]
}

/** 起了名字、可以被多条绑定引用的一组副本要求。 */
export interface NamedPlacement {
  name: string
  requirements: Requirement[]
  /** 被几条绑定引用（文件系统级设置也算一处）。 */
  usedBy: number
}

/** 策略的四个部分。绑定里没有给出的部分是 undefined，由排在后面的绑定或文件系统级设置决定。 */
export interface PolicyParts {
  /** 预期位置：命名的预期位置的名字。 */
  placement?: string
  /** 读策略的一句话说明。 */
  read?: string
  /** 写策略的一句话说明。 */
  write?: string
  /** 存储形态的一句话说明。 */
  form?: string
}

export interface BindingRow {
  id: string
  /** 文件标签条件，写成 键=值；多个用逗号隔开，全部符合才命中。 */
  condition: string
  parts: PolicyParts
  /** 带着符合条件的标签的文件数。 */
  files: number
  status: { kind: 'ok' | 'warn'; text: string }
}

/** 文件系统级设置：四部分都有值。fromBuiltin 里列出的部分没有设置过，用的是内置默认。 */
export interface FsLevel {
  parts: Required<PolicyParts>
  fromBuiltin: (keyof PolicyParts)[]
  /** 四部分都来自这里的文件数（没有任何绑定命中）。 */
  files: number
}

/** 目录上的新文件规则：在这个目录及子目录里新建的普通文件自动得到哪些标签。 */
export interface NewFileRules {
  /** 规则设在哪个目录；目录已删除时是它最后的路径。 */
  dir: string
  /** 目录已被删除：规则失效，不再对新文件起作用，等用户删除或重新设到别的目录。值是删除的时间。 */
  orphanedAt?: number
  rules: {
    /** 扩展名条件，多个用逗号隔开，例如“.ts, .flv”；空表示任何普通文件。 */
    extensions: string
    labels: string[]
    /** 带着这条规则打的标签的文件数。 */
    files: number
  }[]
}

/** 正在编辑的绑定。四个部分各有一个开关：关着表示这条绑定不管这一部分。 */
export interface BindingDraft {
  condition: string
  setPlacement: boolean
  placement: string
  setRead: boolean
  readCache: boolean
  readCacheText: string
  setWrite: boolean
  /** 写入时先同步写几份持久副本：数字，或“全部”。 */
  writeFirst: string
  /** 同步写成的少于几份时写入失败：数字，或“全部”；不大于 writeFirst。 */
  writeAtLeast: string
  /** 先写到写缓存，写缓存写完即回报；这时上面两个数不起作用。 */
  writeCache: boolean
  setForm: boolean
  objectMax: string
  compress: boolean
  encrypt: boolean
}

export interface PolicyPreview {
  /** 受影响的文件数。 */
  files: number
  bytes: number
  from: string
  to: string
  space: { ok: boolean; text: string }
  /** 保存时能看出的矛盾，例如写策略要的份数多于预期位置的份数；没有就是空。 */
  conflict?: string
}
