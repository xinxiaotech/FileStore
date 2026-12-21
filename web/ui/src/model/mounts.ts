/** 挂载页的数据形状。挂载发生在运行服务的那台机器上。写着“后端还没有时不给”的字段留空（undefined）时，视图在那里标“未实现”。 */

export interface MountRow {
  mountpoint: string
  /** 挂载的子目录；根目录表示整个文件系统。 */
  subtree: string
  readOnly: boolean
  /** 是否允许其他用户访问。Windows 的挂载没有这个选项，总是 false。 */
  allowOther: boolean
  /** 是否开机自动挂载；后端还没有时不给。 */
  autoMount?: boolean
  /** 报告剩余空间（df）时扣掉保留空间。界面上只在不扣时标出来。后端还没有时不给。 */
  dfMinusReserve?: boolean
  status: 'mounted' | 'unmounted-externally'
}

export interface MountForm {
  mountpoint: string
  subtree: string
  readOnly: boolean
  allowOther: boolean
  /** 开机自动挂载；后端还没有时不给，这一项不能选。 */
  autoMount?: boolean
  /** 报告剩余空间时扣掉保留空间；后端还没有时不给，这一项不能选。 */
  dfMinusReserve?: boolean
}

export interface DirEntry {
  name: string
  /** free：空目录，可用；busy：已被占用；notEmpty：目录不空；plain：还不知道（没有查过）。 */
  state: 'free' | 'busy' | 'notEmpty' | 'plain'
}

export interface MountsData {
  host: string
  platform: 'linux' | 'macos' | 'windows'
  /**
   * 这里为什么不能管理挂载；能管理时不给。
   * unsupported：这个版本在这个系统上不能挂载；forbidden：没有设置登录，而请求不是从本机来的。
   */
  unavailable?: 'unsupported' | 'forbidden'
  /** WebDAV 的地址，没开就是 null；不能挂载时提示可以改用它。 */
  webdav?: string | null
  mounts: MountRow[]
  /** 挂载列表是否存在本机配置里（常驻进程重启后还在、用于开机自动挂载）；后端还没有时不给，这时列表只在常驻进程运行期间有。 */
  persisted?: boolean
  form: MountForm
  /** loading：正在读这个目录；error：读不了的原因（entries 仍是上一个读到的目录）。 */
  picker: { path: string; entries: DirEntry[]; selected: string | null; loading?: boolean; error?: string }
}
