import { get, post } from '../api'
import type { MountRow } from '../model/mounts'

/** 接口给出的一个挂载：`MountRow` 里后端现在有的那几项。 */
type ApiMount = Pick<MountRow, 'mountpoint' | 'subtree' | 'readOnly' | 'allowOther' | 'status'>

/** `/api/mounts`：这台机器能不能挂载、这个请求能不能管理挂载，以及挂载列表。 */
export interface MountsInfo {
  /** 这个版本在这个系统上能不能挂载。 */
  supported: boolean
  /** 这个请求能不能管理挂载：设置了登录，或请求来自本机。 */
  allowed: boolean
  platform: 'linux' | 'macos' | 'windows'
  host: string
  mounts: ApiMount[]
  /** Windows 上还没被占用的盘符。 */
  freeDrives: string[]
}

/**
 * 后端给出列表里每个挂载的挂载点、子目录、是否只读、是否允许其他用户访问和状态，被外部卸载的也在里面；
 * 开机自动挂载、df 的口径都不给，列表也只在常驻进程的内存里，视图在那里标“未实现”。
 */
export const getMounts = () => get<MountsInfo>('/api/mounts')

export const mount = (q: { mountpoint: string; subtree: string; readOnly: boolean; allowOther: boolean }) =>
  post('/api/mounts/mount', { mountpoint: q.mountpoint, subtree: q.subtree, read_only: q.readOnly, allow_other: q.allowOther })

export const unmount = (mountpoint: string) => post('/api/mounts/umount', { mountpoint })

/** 把一个被外部卸载的挂载按原来的选项重新挂上。 */
export const remount = (mountpoint: string) => post('/api/mounts/remount', { mountpoint })

/** 清除一个被外部卸载的挂载的记录。 */
export const forget = (mountpoint: string) => post('/api/mounts/forget', { mountpoint })

/** 服务器上一个目录的子目录（隐藏的不列）。empty：这个目录里什么都没有（文件也没有）。 */
export interface ServerDir {
  path: string
  /** 上一级目录；已经是根目录时为 null。 */
  parent: string | null
  dirs: string[]
  empty: boolean
}

/** 列出服务器上的一个目录；不给路径时从运行服务的用户的家目录开始。 */
export const browse = (path?: string) => get<ServerDir>('/api/browse', { path })

/** 在服务器上的 path 里新建一个目录。 */
export const makeServerDir = (path: string, name: string) => post('/api/browse/mkdir', { path, name })
