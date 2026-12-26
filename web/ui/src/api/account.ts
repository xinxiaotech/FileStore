import { get, post } from '../api'
import type { Account } from '../model/account'

/** 查 `1000`、`1000:1000`、`user`、`user:group` 是谁；没有这个用户时失败。 */
export const getAccount = (owner: string) => get<Account>('/api/account', { owner })

/** 改根目录的 uid、gid。 */
export const setRootOwner = (owner: string) => post('/api/fs/root-owner', { owner })
