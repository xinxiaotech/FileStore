import { get } from '../api'
import { span } from '../format'
import type { Account } from '../model/account'
import type { RecoveryHold } from '../model/tasks'
import type { LastCheckInfo, RepairPauseInfo } from './tasks'

/** 常驻进程和文件系统的整体状态（`/api/status`）。 */
export interface Status {
  /** 文件系统名称；没起过名字时是空串。 */
  name: string
  /** 根目录的 uid、gid；取不到时为 null。 */
  rootOwner: Account | null
  /** 创建时间（毫秒）；较早创建的文件系统没有记，为 null。 */
  createdAt: number | null
  /** 还在内存里、没有存到盘上的字节数。 */
  dirtyBytes: number
  /** 下面几个数是什么时候数的（毫秒）；没数出来时，它和那几个数都为 null。 */
  countedAt: number | null
  cacheOnlyObjectCount: number | null
  cacheOnlyBytes: number | null
  /** 副本不足的 object 有几个、一共多大，和其中按现在的存储位置（都在线、可写）也补不齐的有几个。 */
  shortObjectCount: number | null
  shortBytes: number | null
  unfillableObjectCount: number | null
  locationCount: number
  onlineLocationCount: number
  capacityTotal: number
  capacityFree: number
  dbPath: string
  /** 元数据库文件的大小；取不到时为 null。 */
  dbBytes: number | null
  webdav: boolean
  /** 这次启动带了 `--webdav`。 */
  webdavByFlag: boolean
  /** 本机配置里记着打开：不带 `--webdav` 启动也会打开。 */
  webdavRecorded: boolean
  /** 运行常驻进程的机器。 */
  host: string
  platform: 'linux' | 'macos' | 'windows'
  /** 网页监听的地址。 */
  listen: string
  /** 是否设置了登录。 */
  auth: boolean
  /** 只监听本机。 */
  listenLocal: boolean
  mountCount: number
  tileSize: number | null
  /** 元数据库的结构版本。 */
  schemaVersion: number
  /** 不再用的旧数据留多久才删（毫秒）。 */
  reclaimGrace: number
  /** 上次备份元数据库的时间（毫秒）和备份到的文件；没有备份过时都是 null。 */
  backup: { last: number | null; target: string | null }
  /** 元数据库快照的间隔（毫秒，0 是不定期做）和最近一次成功的时间；读不出时是 null。 */
  snapshot: { every: number; lastOk: number | null } | null
  /** 这次启动以来最近一次检查元数据库的结果；没检查过是 null。 */
  dbCheck: { at: number; ok: boolean; message: string } | null
  /** 能不能从网页停止常驻进程。 */
  canStop: boolean
  /** 上次做完的完整性检查的结果；没有做完过是 null。 */
  lastCheck: LastCheckInfo | null
  /** 现在被隔离、还没删除的副本数。 */
  quarantinedCount: number
  /** 暂停了自动修复的存储位置。 */
  repairPaused: RepairPauseInfo[]
  /** 点名了已经移除的存储位置的设置，每个这样的存储位置一句，例如“副本要求 归档（第 3 条 · 持久副本要求） 点名的已移除的存储位置 3d5a90c1”。 */
  namedRemoved: string[]
  /** 副本完好、却解不开的 object 数。 */
  undecodableObjectCount: number
  /** 要用、但这台机器上没有的主密钥的编号：加密的存储位置打不开；不缺时是 null。 */
  masterKeyMissing: string | null
  /** 这台机器上存主密钥的文件读不出来的原因。 */
  masterKeyProblem: string | null
  /** 恢复后保护；没有是 null。 */
  recoveryHold: RecoveryHold | null
}

export const getStatus = () => get<Status>('/api/status')

/** 检查元数据库的结果写成一句话。 */
export function dbCheckText(check: Status['dbCheck'], now: number): string {
  if (!check) return '这次启动以来还没有检查过'
  return check.ok ? `完好（${span(Math.max(0, now - check.at))}前检查）` : `有问题：${check.message}`
}

/** 上次完整性检查的结果写成一句话。 */
export function lastCheckText(c: LastCheckInfo | null, now: number): string {
  if (!c) return '从未检查'
  const bad = c.corrupt + c.missing
  const isolated = c.quarantinedCount > 0 ? `（已隔离 ${c.quarantinedCount.toLocaleString()} 份）` : ''
  const found = c.lostObjectCount > 0 ? `${c.lostObjectCount.toLocaleString()} 个 object 没有好副本` : bad > 0 ? `${bad.toLocaleString()} 份副本损坏或丢失${isolated}` : '全部通过'
  return `${span(Math.max(0, now - c.at))}前 · ${found}${c.unreachable > 0 ? ` · ${c.unreachable.toLocaleString()} 份读不到` : ''}`
}

/** 还没有文件系统时，服务只提供创建页。 */
export interface SetupInfo {
  needed: boolean
  defaultTileSize?: number
  dbPath?: string
  /** 根目录的 uid、gid 没填时用的，就是运行服务的用户；服务在 Windows 上时为 null。 */
  defaultOwner?: Account | null
  canChoosePath?: boolean
}

export const getSetup = () => get<SetupInfo>('/api/setup')
