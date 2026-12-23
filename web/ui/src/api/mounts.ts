import { get, post } from '../api'
import type { MountRow } from '../model/mounts'

/** 接口给出的一个挂载：`MountRow` 里后端现在有的那几项（没有 df 的口径）。 */
type ApiMount = Pick<MountRow, 'mountpoint' | 'subtree' | 'readOnly' | 'allowOther' | 'freshContents' | 'autoMount' | 'thisRunOnly' | 'status' | 'error'>

/** `/api/mounts`：这台机器能不能挂载、这个请求能不能管理挂载，以及挂载列表。 */
export interface MountsInfo {
  /** 这个版本在这个系统上能不能挂载。 */
  supported: boolean
  /** 这个请求能不能管理挂载：设置了登录，或请求来自本机。 */
  allowed: boolean
  platform: 'linux' | 'macos' | 'windows'
  host: string
  mounts: ApiMount[]
  /** 自动挂载的记录在本机配置的哪个文件里；用不了时为 null。 */
  configFile: string | null
  /** 本机配置用不了的原因。 */
  configError: string | null
  /** Windows 上还没被占用的盘符。 */
  freeDrives: string[]
}

/**
 * 后端给出列表里每个挂载的挂载点、子目录、选项（包括自动挂载）和状态，没有挂着的也在里面；
 * df 的口径不给。
 */
export const getMounts = () => get<MountsInfo>('/api/mounts')

export const mount = (q: { mountpoint: string; subtree: string; readOnly: boolean; allowOther: boolean; freshContents: boolean; autoMount: boolean }) =>
  post('/api/mounts/mount', { mountpoint: q.mountpoint, subtree: q.subtree, read_only: q.readOnly, allow_other: q.allowOther, fresh_contents: q.freshContents, auto_mount: q.autoMount })

/** 让列表里的一个挂载自动挂载，或不再自动挂载（只改本机配置里的记录，不挂载也不卸载）。 */
export const setAutoMount = (mountpoint: string, on: boolean) => post('/api/mounts/auto-mount', { mountpoint, auto_mount: on })

export const unmount = (mountpoint: string) => post('/api/mounts/umount', { mountpoint })

/** 把一个没有挂着的挂载（被外部卸载、没有挂上）按原来的选项重新挂上。 */
export const remount = (mountpoint: string) => post('/api/mounts/remount', { mountpoint })

/** 清除一个没有挂着的挂载的记录（自动挂载的记录也去掉）。 */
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
