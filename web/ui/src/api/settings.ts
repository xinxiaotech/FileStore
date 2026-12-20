import { post } from '../api'
import type { Status } from './status'

/** 检查元数据库的完整性。有问题不算请求失败，结果在返回值里。 */
export const verifyMetadata = () => post<NonNullable<Status['dbCheck']>>('/api/metadata/verify')

/** 把元数据库备份到运行服务的机器上的一个文件；这个文件已经存在时服务端回 409，不覆盖。 */
export const backupMetadata = (path: string) => post<Status['backup']>('/api/metadata/backup', { path })

/** 给文件系统起名或改名；空串是去掉名字。 */
export const setFsName = (name: string) => post('/api/fs/name', { name })

/** 让常驻进程停止：先卸载全部挂载，再退出。之后网页就连不上了。 */
export const stopDaemon = () => post('/api/stop')
