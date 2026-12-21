/** 挂载页的数据形状。挂载发生在运行服务的那台机器上。写着“后端还没有时不给”的字段留空（undefined）时，视图在那里标“未实现”。 */

export interface MountRow {
  mountpoint: string
  /** 挂载的子目录；根目录表示整个文件系统。 */
  subtree: string
  readOnly: boolean
  /** 是否允许其他用户访问。Windows 的挂载没有这个选项，总是 false。 */
  allowOther: boolean
  /** 自动挂载：记在本机配置里，常驻进程启动时挂上。 */
  autoMount: boolean
  /** 前台运行的 mount 在命令行上给的挂载：只在这次运行里有效，不能勾选自动挂载。 */
  thisRunOnly: boolean
  /** 报告剩余空间（df）时扣掉保留空间。界面上只在不扣时标出来。后端还没有时不给。 */
  dfMinusReserve?: boolean
  /** 已挂载；被外部卸载；没有挂上（常驻进程启动时自动挂载失败，原因在 error）。 */
  status: 'mounted' | 'unmounted-externally' | 'not-mounted'
  /** 没有挂上的原因。 */
  error?: string | null
}

export interface MountForm {
  mountpoint: string
  subtree: string
  readOnly: boolean
  allowOther: boolean
  /** 自动挂载：记进本机配置，常驻进程启动时挂上。 */
  autoMount: boolean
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
  /** 自动挂载的记录在本机配置的哪个文件里；本机配置用不了时没有。 */
  configFile?: string | null
  /** 本机配置用不了的原因（读不了、看不懂、找不到配置目录）；这时不能勾选自动挂载。 */
  configError?: string | null
  form: MountForm
  /** loading：正在读这个目录；error：读不了的原因（entries 仍是上一个读到的目录）。 */
  picker: { path: string; entries: DirEntry[]; selected: string | null; loading?: boolean; error?: string }
}
