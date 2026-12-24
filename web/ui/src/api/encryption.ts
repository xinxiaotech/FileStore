import { ask, get, post } from '../api'
import type { EncryptionInfo, ExportedKey, OldMasterUse, TypedGroup } from '../model/encryption'

export const getEncryption = () => get<EncryptionInfo>('/api/encryption')

/** 准备一把主密钥等用户备份；已经有一把没有用上的沿用它，fresh 时总是另做一把。 */
export const prepareMasterKey = (fresh: boolean) => post<{ id: string; shortId: string }>('/api/encryption/master/prepare', { fresh })

/** 取出主密钥给用户备份；什么也不改。 */
export const exportMasterKey = (id: string) => ask<ExportedKey>('/api/encryption/master/export', { id })

/** 用户照着备份输回来的几组；对不上时出错。内容放在请求体里，不进地址。 */
export const confirmMasterKey = (id: string, typed: TypedGroup[]) =>
  post('/api/encryption/master/confirm', { id }, new URLSearchParams(typed.map((t) => ['group', `${t.group}:${t.text.trim()}`])))

/** 导入主密钥的备份；收下之后没有接入的存储位置会再接入一次。 */
export const importMasterKey = (key: string) =>
  post<{ shortId: string; attached: string[]; failed: { location: string; reason: string }[] }>('/api/encryption/master/import', {}, new URLSearchParams({ key }))

/** 换上确认过备份的新主密钥；leaked：旧的可能泄露了，连它保护着的一起换掉；lost：旧的找不回来了，重新开始。返回旧的还有什么用得上。 */
export const changeMasterKey = (why: 'plain' | 'leaked' | 'lost') => post<OldMasterUse>('/api/encryption/master/change', { leaked: why === 'leaked', lost: why === 'lost' })

/** 启用或停用一个存储位置的加密；返回要在后台换过来的副本。 */
export const setLocationEncryption = (name: string, on: boolean) => post<{ leftCount: number; leftBytes: number }>('/api/location/encryption', { name, to: on ? 'on' : 'off' })
