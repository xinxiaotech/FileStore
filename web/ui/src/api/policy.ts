import { get, post } from '../api'

/**
 * 文件系统级的放置策略（`/api/policy`）：整个文件系统一个，所有文件都用它。
 * 按文件标签的绑定、起了名字的副本要求后端还没有。备用存储位置也在这里读写。
 */
export interface FsPolicy {
  /** 预期位置：每个 object 在任意存储位置上存几份持久副本。 */
  copies: number
  /** 分散键：这个标签取值相同的存储位置至多放一份；没有就是 null。 */
  spread: string | null
  /** 保底份数。 */
  minCopies: number
  /** 保底份数的计数键：这个标签相同的存储位置只算一份；null 是按存储位置计。 */
  countBy: string | null
  /** 写入时同时写几份持久副本：数字，或 all（预期位置的全部）。 */
  concurrentCopies: number | 'all'
  /** 读缓存、写缓存放在哪些存储位置，写成“键=值”；不用就是 null。 */
  readCache: string | null
  writeCache: string | null
  /** 缓存副本的有效期（秒），读缓存和写缓存共用。 */
  cacheTtl: number
  /** 备用存储位置，写成“键=值,键=值”；不用就是 null。它是文件系统级的设置，不属于策略。 */
  fallback: string | null
  /** 备用存储位置现在匹配到的存储位置的名字。 */
  fallbackMatched: string[]
  /** 现在有副本放在备用存储位置上的 object 数和字节数。 */
  fallbackObjectCount: number
  fallbackBytes: number
  /** 按现在的存储位置看得出的矛盾和需要知道的后果。 */
  warnings: { code: string; text: string }[]
}

/** 要保存的各项；空串表示不用（不分散、按存储位置计、不用缓存）。 */
export interface FsPolicyChange {
  copies: number
  spread: string
  minCopies: number
  countBy: string
  concurrentCopies: number | 'all'
  readCache: string
  writeCache: string
  cacheTtl: number
  fallback: string
}

const query = (c: FsPolicyChange) => ({
  copies: c.copies,
  spread: c.spread,
  min_copies: c.minCopies,
  count_by: c.countBy,
  concurrent_copies: c.concurrentCopies,
  read_cache: c.readCache,
  write_cache: c.writeCache,
  cache_ttl: c.cacheTtl,
  fallback: c.fallback,
})

export const getPolicy = () => get<FsPolicy>('/api/policy')

/** 保存；不合理的设置被拒绝（抛出原因），提示随结果返回。 */
export const savePolicy = (c: FsPolicyChange) => post<FsPolicy>('/api/policy', query(c))

/** 只核对：返回改完会是什么样和提示，不保存；不合理时抛出原因。 */
export const checkPolicy = (c: FsPolicyChange) => post<FsPolicy>('/api/policy', { ...query(c), check: 1 })
