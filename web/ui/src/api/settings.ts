import { ask, get, post } from '../api'
import type { ServiceInfo, SnapshotInfo } from '../model/settings'
import type { Status } from './status'

/** 检查元数据库的完整性。有问题不算请求失败，结果在返回值里。 */
export const checkMetadata = () => ask<NonNullable<Status['dbCheck']>>('/api/metadata/check')

/** plain：有存储位置启用了加密时，备份默认也加密；这是不加密。 */
/** 把元数据库备份到运行服务的机器上的一个文件；这个文件已经存在时服务端回 409，不覆盖。 */
export const backupMetadata = (path: string, plain: boolean) => post<Status['backup']>('/api/metadata/backup', { path, plain })

/** 给文件系统起名或改名；空串是去掉名字。 */
export const setFsName = (name: string) => post('/api/fs/name', { name })

/** 让常驻进程停止：先卸载全部挂载，再退出。之后网页就连不上了。 */
export const stopDaemon = () => post('/api/stop')

/** 服务有没有登记成自动启动。 */
export const getService = () => get<ServiceInfo>('/api/service')

/** 把正在运行的服务登记成登录后自动启动；不影响正在运行的。 */
export const registerService = () => post('/api/service/register')

/** 接口给的元数据库快照的情况（字段已转成小驼峰）。间隔 0 是不定期做。 */
interface SnapshotsReply {
  every: number
  everyBuiltin: boolean
  keep: number
  keepBuiltin: boolean
  builtinEvery: number
  builtinKeep: number
  fsId: string
  last: {
    at: number
    name: string
    size: number
    written: string[]
    unchanged: string[]
    recent: string[]
    skipped: { location: string; reason: string }[]
    failed: { location: string; reason: string }[]
    pruned: number
    newer: { location: string; count: number }[]
    cancelled: boolean
    error: string | null
  } | null
  lastOk: number | null
  next: number | null
  running: boolean
  locations: { location: string; count: number; newest: number | null; error: string | null }[]
}

/** 元数据库快照的设置、最近的结果和各存储位置上的快照，以及内置默认的间隔和份数。 */
export async function getSnapshots(): Promise<{ info: SnapshotInfo; builtin: { every: number; keep: number } }> {
  const r = await get<SnapshotsReply>('/api/metadata/snapshots')
  return {
    info: {
      every: r.every === 0 ? null : r.every,
      everyBuiltin: r.everyBuiltin,
      keep: r.keep,
      keepBuiltin: r.keepBuiltin,
      fsId: r.fsId,
      last: r.last,
      lastOk: r.lastOk,
      next: r.next,
      running: r.running,
      locations: r.locations,
    },
    builtin: { every: r.builtinEvery, keep: r.builtinKeep },
  }
}

/** 改快照的间隔（毫秒，null 是不定期做）和保留份数；'builtin' 改回内置默认。 */
export const setSnapshotSettings = (v: { every: number | null | 'builtin'; keep: number | 'builtin' }) =>
  post('/api/metadata/snapshot/settings', {
    ...(v.every === 'builtin' ? { every_builtin: true } : { every: v.every ?? 0 }),
    ...(v.keep === 'builtin' ? { keep_builtin: true } : { keep: v.keep }),
  })

/** 压缩的总开关；set：是用户设的，不是内置默认。 */
export interface CompressionSetting {
  on: boolean
  set: boolean
  builtin: boolean
}

export const getCompression = () => get<CompressionSetting>('/api/fs/compression')

export const setCompression = (on: boolean) => post<CompressionSetting>('/api/fs/compression', { state: on ? 'on' : 'off' })
