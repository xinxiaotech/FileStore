/** 一对 uid、gid，和它们在运行服务的机器上的名字（没有这个用户或组时为 null）。 */
export interface Account {
  uid: number
  gid: number
  user: string | null
  group: string | null
}

/** 填的用户查出来是谁，或者填的有什么不对；还在查时是 undefined。 */
export type AccountCheck = Account | { error: string } | undefined

/** 写成 `1000:1000`，填表和提交用。 */
export const accountIds = (a: Account) => `${a.uid}:${a.gid}`

/** 写成 `1000:1000（user:user）`；两个名字都没有就只写数字。 */
export const accountText = (a: Account) => accountIds(a) + (a.user || a.group ? `（${a.user ?? '?'}:${a.group ?? '?'}）` : '')
