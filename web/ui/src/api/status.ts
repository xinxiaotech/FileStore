import { get } from '../api'

/** 常驻进程和文件系统的整体状态（`/api/status`）。 */
export interface Status {
  /** 文件系统名称；没起过名字时是空串。 */
  name: string
  /** 所有者（根目录的属主）；取不到时为 null。 */
  ownerUid: number | null
  ownerGid: number | null
  /** 创建时间（毫秒）；较早创建的文件系统没有记，为 null。 */
  createdAt: number | null
  /** 还在内存里、没有存到盘上的字节数。 */
  dirtyBytes: number
  cacheOnlyObjectCount: number
  cacheOnlyBytes: number
  locationCount: number
  onlineLocationCount: number
  capacityTotal: number
  capacityFree: number
  dbPath: string
  /** 元数据库文件的大小；取不到时为 null。 */
  dbBytes: number | null
  webdav: boolean
  /** 运行常驻进程的机器。 */
  host: string
  platform: 'linux' | 'macos' | 'windows'
  /** 网页监听的地址。 */
  listen: string
  /** 是否设置了登录。 */
  auth: boolean
  mountCount: number
  tileSize: number | null
  /** 元数据库的结构版本。 */
  schemaVersion: number
}

export const getStatus = () => get<Status>('/api/status')

/** 还没有文件系统时，服务只提供创建页。 */
export interface SetupInfo {
  needed: boolean
  defaultTileSize?: number
  dbPath?: string
  canChoosePath?: boolean
}

export const getSetup = () => get<SetupInfo>('/api/setup')
