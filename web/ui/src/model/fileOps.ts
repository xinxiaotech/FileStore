/** 文件页的操作（上传、删除、新建目录、改名、移动、下载失败）在界面里的数据形状。 */

/**
 * 一个上传中的文件。exists：同名文件已存在，等用户决定覆盖还是跳过；
 * failed：没有传完，error 是原因（服务端给的说明，例如凑不够保底份数）。
 */
export interface UploadItem {
  id: string
  name: string
  /** 上传到的目录。 */
  dir: string
  size: number
  /** 已传的字节数。 */
  sent: number
  state: 'queued' | 'uploading' | 'done' | 'exists' | 'skipped' | 'failed'
  error?: string
}

/** 同名文件：已存在的那个和要上传的那个。 */
export interface UploadConflict {
  id: string
  name: string
  existing: { size: number; mtime: number }
  incoming: { size: number; mtime: number }
}

/** 要删除的东西。目录给出里面有多少，非空目录要输入目录名确认。 */
export interface DeleteTarget {
  path: string
  kind: 'file' | 'dir'
  /** 目录是不是空的（只看它的下一层就知道）；文件不用给。 */
  empty?: boolean
  /** 文件的大小，或目录里所有文件加起来的大小。目录各层的统计后端还没有时不给。 */
  bytes?: number
  /** 目录里的文件数、子目录数（含各层）；文件为 0。目录各层的统计后端还没有时不给。 */
  fileCount?: number
  dirCount?: number
  /** 其中数据只在离线存储位置上的文件：记录马上删，数据等那个存储位置上线后才清理。 */
  offline?: { fileCount: number; location: string }
}

/** 移动时目录选择器的一屏：当前目录和它的子目录。 */
export interface MovePicker {
  /** 当前看的目录，从根开始的各段；根是空数组。 */
  path: string[]
  dirs: string[]
}

/** 下载前检查发现读不了：说明原因，能去处理的给出入口。 */
export interface DownloadProblem {
  name: string
  reason: string
  /** 读不了是因为这些存储位置不可用。 */
  locations: string[]
}

/** 页面顶部的操作结果：成功的几秒后自己消失，失败的留着直到关掉。 */
export interface Notice {
  id: string
  kind: 'ok' | 'bad'
  text: string
}

/**
 * 网页和常驻进程的连接。lost：连续几次请求失败，可能进程已停止或网络断了；
 * 页面上的数据停在 lastOk 那一刻。
 */
export type Connection = { state: 'ok' } | { state: 'lost'; lastOk: number; retrying: boolean }
