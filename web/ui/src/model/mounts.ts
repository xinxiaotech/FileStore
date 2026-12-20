/** 挂载页的数据形状。挂载发生在运行服务的那台机器上。 */

export interface MountRow {
  mountpoint: string
  /** 挂载的子目录；根目录表示整个文件系统。 */
  subtree: string
  readOnly: boolean
  allowOthers: boolean
  autoMount: boolean
  /** 报告剩余空间（df）时扣掉保留空间。界面上只在不扣时标出来。 */
  dfMinusReserve: boolean
  /** 这个挂载开着加速模式时，写它的档位名。 */
  boost: string | null
  status: 'mounted' | 'unmounted-externally'
}

export interface MountForm {
  mountpoint: string
  subtree: string
  readOnly: boolean
  allowOthers: boolean
  autoMount: boolean
  dfMinusReserve: boolean
}

export interface DirEntry {
  name: string
  /** free：空目录，可用；busy：已被占用；notEmpty：目录不空。 */
  state: 'free' | 'busy' | 'notEmpty' | 'plain'
}

export interface MountsData {
  host: string
  platform: 'linux' | 'macos' | 'windows'
  mounts: MountRow[]
  form: MountForm
  picker: { path: string; entries: DirEntry[]; selected: string | null }
}
