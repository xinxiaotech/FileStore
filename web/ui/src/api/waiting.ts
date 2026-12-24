import { get, post } from '../api'
import type { DropKinds, Waiting } from '../model/waiting'
import type { Submitted } from './tasks'

/** 等待确认的副本，按在等哪个存储位置；都在线时没有。fresh：现数，不用上一次的。 */
export const getWaiting = (fresh = false) => get<Waiting>('/api/waiting', fresh ? { fresh: 1 } : {})

/** 不等 location 上线，把看过的那一批（confirm）删掉，立刻返回任务编号。那一批变了时服务端回 409。 */
export const deleteWaiting = (location: string, kinds: DropKinds, confirm: string) =>
  post<Submitted>('/api/waiting/delete', { location, confirm, ...(kinds.cache ? { cache: 1 } : {}), ...(kinds.surplus ? { surplus: 1 } : {}) })

/** 核对有效期（毫秒，0 是每次都重读）；set：是用户设的，不是内置默认。 */
export interface CheckValidFor {
  ms: number
  set: boolean
  builtin: number
  max: number
}

export const getCheckValidFor = () => get<CheckValidFor>('/api/fs/check-valid-for')

export const setCheckValidFor = (ms: number) => post<CheckValidFor>('/api/fs/check-valid-for', { ms })
