import { get } from '../api'

/**
 * 现在生效的放置策略（`/api/policy`，旧接口）：整个文件系统一个策略。
 * 新的放置策略（按文件标签绑定、副本要求）做出来之后这个接口会换掉，这里只读它。
 */
export interface CurrentPolicy {
  /** 每个 object 存几份持久副本；0 表示每个存储位置各一份。 */
  copies: number
  /** 分散键：这个标签取值相同的存储位置至多放一份；没有就是 null。 */
  spread: string | null
  /** 读缓存、写缓存放在哪些存储位置，写成“键=值”（几个条件用逗号隔开）；不用就是 null。 */
  readCache: string | null
  writeCache: string | null
  /** 写入时同时写几份：数字，或 all。配了写缓存时不起作用。 */
  writeFirst: string
  /** 同步写成的少于这么多份时写入失败：数字，或 all。配了写缓存时不起作用。 */
  writeAtLeast: string
  /** 缓存副本的有效期（秒），从最后一次读取起算。 */
  cacheTtl: number
}

export const getPolicy = () => get<CurrentPolicy>('/api/policy')
