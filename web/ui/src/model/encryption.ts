/** 加密用的数据形状。用户只需要知道主密钥一个词。 */

import { size } from '../format'

/** 一把主密钥，不含它的内容。 */
export interface MasterKeyInfo {
  /** 完整的编号，调接口用。 */
  id: string
  /** 给人看的编号，备份上写着同样的。 */
  shortId: string
  createdAt: number
  /** 用户确认过备份存好了。 */
  confirmed: boolean
  /** 这台机器上有它。 */
  present: boolean
}

/** 要用旧主密钥打开的：打开数据用的密钥、元数据库快照；unchecked 是还没有查过，不知道。 */
export type StillOld = 'keys' | 'snapshot' | 'unchecked'

export const STILL_OLD_LABEL: Record<StillOld, string> = {
  keys: '上面的密钥是旧主密钥锁着的',
  snapshot: '上面的元数据库快照是旧主密钥锁着的',
  unchecked: '还没有整个查过它，不知道',
}

/** 换主密钥之前做的加密的手动备份，要用旧主密钥打开；lastAt、lastName 是最近的一份。 */
export interface OldBackups {
  count: number
  lastAt: number
  lastName: string
}

export const oldBackupsText = (b: OldBackups) => `之前做的加密备份 ${b.count} 份（最近的是 ${b.lastName}）`

/** 换了主密钥之后，旧的还有什么用得上；都没有了，它的备份才可以不要。 */
export interface OldMasterUse {
  behind: { name: string; what: StillOld[] }[]
  oldBackups: OldBackups | null
}

/** 这台机器上没有的主密钥（编号），和用它们加密、现在读不出来的；都没有动，导入之后就能读。 */
export interface LostKeys {
  masters: string[]
  locations: { name: string; count: number; bytes: number }[]
  /** 其中别处也没有打得开的副本的 object。 */
  onlyCount: number
  onlyBytes: number
  backups: OldBackups | null
}

/** 一个存储位置的加密现在怎样。 */
export interface LocationEncryption {
  id: string
  name: string
  encrypted: boolean
  /** 还没有换成现在的方式的副本：启用之后是还没有加密的，停用之后是还加密着的。 */
  leftCount: number
  leftBytes: number
  /** 上面还有什么要用旧主密钥打开：旧主密钥的备份因此别扔。 */
  behind: StillOld[]
  /** 上面可能还有没有加密的旧元数据库快照。 */
  plainSnapshots: boolean
  /** 元数据库和它可能不是同一个时候的，还没有整个检查过它：检查之前不删、不重写上面的副本。 */
  unchecked: boolean
  /** 上面打不开、没有动的密钥文件：每个是名字和原因。 */
  unopened: string[]
  /** 启用加密之前就被隔离的、没有加密的副本数：不会换过来。 */
  plainQuarantined: number
  /** 怀疑主密钥泄露之后，还有数据没有重写。 */
  leaked: boolean
  /** 其中被隔离的副本数：不会重写，删掉它们才换得完。 */
  leakedQuarantined: number
  /** 删掉了、可能还留在大文件里的旧内容（启用加密之前的，或者用可能泄露了的密钥加密的），合并掉才没有；没有是 null。 */
  oldContent: OldContent | null
}

/**
 * bytes 是最多多少，里面可能也有删掉了的新内容；还不知道时是 null。problem 是去不掉的原因。
 * merge 是那里的合并现在怎样（和存储位置页面、命令行说的是同一句），离线时是 null；canMerge 是现在能要求合并。
 */
export interface OldContent {
  bytes: number | null
  problem: string | null
  merge: string | null
  canMerge: boolean
}

/** 旧内容最多还有多少：“最多 1.2 GiB”；有去不掉的时，那个文件里的不算在里面。 */
export const oldContentSize = (o: OldContent): string => (o.bytes == null ? '多少还不知道' : o.bytes === 0 ? (o.problem ? '在去不掉的那个文件里，多少不知道' : '算出来是 0 B，完整合并一遍之后才确定没有') : `最多 ${size(o.bytes)}${o.problem ? '，加上去不掉的那个文件里的' : ''}`)

export interface EncryptionInfo {
  /** 在用的主密钥；还没有用过加密时是 null。 */
  current: MasterKeyInfo | null
  /** 准备好、还没有用上的。 */
  pending: MasterKeyInfo | null
  /** 要用、这台机器上没有的主密钥（编号）。 */
  wanted: string[]
  /** 本机存主密钥的文件读不出来的原因。 */
  problem: string | null
  locations: LocationEncryption[]
  snapshotsEncrypted: boolean
  /**
   * 怀疑主密钥泄露之后还没有换完；snapshotsLeft 是旧快照还没有换掉的存储位置，snapshotsNewer 是其中上面有
   * 恢复元数据库之前留下的、序号更大的快照的：不自动删，要用户删；waitingDeletion 是等着删除的旧文件数。
   */
  leak: { at: number; snapshotsLeft: string[]; snapshotsNewer: string[]; waitingDeletion: number } | null
  oldBackups: OldBackups | null
  /** 有主密钥不在、因此读不出来的；没有时是 null。 */
  lost: LostKeys | null
  rewrite: {
    running: { id: number; done: number; total: number; paused: boolean } | null
    queued: boolean
    /** 这次启动以来最近一次的结果。 */
    last: { at: number; ok: boolean; message: string } | null
    /** 元数据库刚从快照恢复，检查完之前不重写。 */
    held: boolean
  }
  /** 确认备份时可以问第 1 到第几组。 */
  keyGroups: number
}

/** 导出的主密钥：只在用户要备份时取，用完就丢。 */
export interface ExportedKey {
  id: string
  shortId: string
  groups: string[]
  fileName: string
  fileText: string
}

/** 用户照着备份输回来的一组。 */
export interface TypedGroup {
  group: number
  text: string
}

/** 主密钥备份好、确认过了，可以启用加密。 */
export const canEncrypt = (e: EncryptionInfo): boolean => (e.current ? e.current.present : (e.pending?.confirmed ?? false))

/** 停用它的加密之后就没有加密的存储位置了：元数据库快照也不再加密。 */
export const isLastEncrypted = (e: EncryptionInfo, name: string): boolean => {
  const on = e.locations.filter((l) => l.encrypted)
  return on.length === 1 && on[0].name === name
}

/** 随机挑两组让用户输回来：每次不同，免得只看了一眼就过去。 */
export function groupsToAsk(count: number): [number, number] {
  const r = crypto.getRandomValues(new Uint32Array(2))
  const a = r[0] % count
  const b = (a + 1 + (r[1] % (count - 1))) % count
  return a < b ? [a + 1, b + 1] : [b + 1, a + 1]
}

/** 一个存储位置还没有换完时的一句话；换完了是 null。 */
export function leftText(l: Pick<LocationEncryption, 'encrypted' | 'leftCount'>): string | null {
  if (l.leftCount === 0) return null
  const n = l.leftCount.toLocaleString()
  return l.encrypted ? `还有 ${n} 份以前写的没有换过来` : `还有 ${n} 份以前加密的没有换过来`
}

/** 主密钥不在、因此读不出来的有哪些，一两句话。 */
export function lostText(l: LostKeys): string {
  const at = l.locations.map((x) => `${x.name} 上 ${x.count.toLocaleString()} 份（${size(x.bytes)}）`).join('、')
  const only = l.onlyCount > 0 ? `其中 ${l.onlyCount.toLocaleString()} 个 object（${size(l.onlyBytes)}）别处没有打得开的副本，用到它们的文件读不全。` : '它们在别处都有打得开的副本，会照着重写。'
  return (
    (at ? `用这台机器上没有的主密钥（编号 ${l.masters.join('、')}）加密的副本读不出来：${at}。${only}` : '') +
    (l.backups ? `手动做的加密备份有 ${l.backups.count} 份也打不开（最近的是 ${l.backups.lastName}）。` : '') +
    '都没有删，找到那把主密钥的备份，导入就能读。'
  )
}
