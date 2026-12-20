import { get, post } from '../api'

/**
 * 运行服务的那台机器上的一个目录（`/api/browse`）。浏览器自己的文件选择器拿不到服务器上的路径，所以由服务端列。
 * 只对可信的请求开放：设置了登录，或者请求来自本机；否则接口回 403 并说明原因。
 */
export interface ServerDir {
  /** 列出的目录；Windows 上不带路径去问时是空串，dirs 是各盘符。 */
  path: string
  /** 上一级目录；已经到顶时为 null。 */
  parent: string | null
  /** 子目录的名字（不含隐藏的）；列盘符时是 `C:\` 这样的完整路径。 */
  dirs: string[]
  /** 目录是不是空的。 */
  empty: boolean
}

/** 列出一个目录的子目录。path 为空串时从服务端的默认目录开始（用户目录；Windows 上是盘符列表）。 */
export const browseDir = (path: string) => get<ServerDir>('/api/browse', { path })

/** 在 path 里新建一个名为 name 的目录。 */
export const makeServerDir = (path: string, name: string) => post('/api/browse/mkdir', { path, name })

/** 目录 dir 里名为 name 的子目录的路径；分隔符跟着 dir 用的走。dir 为空串（在列盘符）时 name 本身就是路径。 */
export function joinServerPath(dir: string, name: string): string {
  if (!dir) return name
  const sep = dir.includes('\\') ? '\\' : '/'
  return dir.endsWith(sep) ? dir + name : dir + sep + name
}

/** 路径的最后一段，用来给新添加的存储位置起个默认名字。 */
export function lastSegment(path: string): string {
  return path.split(/[\\/]/).filter(Boolean).pop() ?? ''
}
