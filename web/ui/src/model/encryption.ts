/** 加密用的数据形状。用户只需要知道主密钥一个词。 */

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

/** 一个存储位置的加密现在怎样。 */
export interface LocationEncryption {
  id: string
  name: string
  encrypted: boolean
  /** 还没有换成现在的方式的副本：启用之后是还没有加密的，停用之后是还加密着的。 */
  leftCount: number
  leftBytes: number
  /** 换了主密钥之后还没有更新（上线之后自动更新）：之前旧主密钥的备份别扔。 */
  behind: boolean
  /** 怀疑主密钥泄露之后，还有数据没有重写。 */
  leaked: boolean
}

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
  /** 怀疑主密钥泄露之后还没有换完；snapshotsLeft 是旧快照还没有换掉的存储位置。 */
  leak: { at: number; snapshotsLeft: string[] } | null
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
