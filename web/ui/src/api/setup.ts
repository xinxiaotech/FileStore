import { post } from '../api'

/** 创建文件系统（只在还没有文件系统时可用）。成功后服务片刻之内在同一个地址换成正常模式。 */
export const createFilesystem = (q: {
  /** tile 大小，字节。 */
  tileSize: number
  /** 元数据库路径（绝对路径）；不给就用服务启动时定的。只有服务监听本机地址时才能给。 */
  path?: string
  /** 文件系统名称；不给就是没有起名字。 */
  name?: string
  /** 所有者：数字的 UID 或 UID:GID；不给就是运行服务的用户。 */
  owner?: string
}) => post('/api/setup/create', { tile_size: q.tileSize, path: q.path, name: q.name, owner: q.owner })
