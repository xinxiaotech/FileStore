import type { Reserve } from './units'

/** 文件系统级设置：存储位置自己没设置时用的值。 */
export interface SettingsDefaults {
  /** null：文件系统级没设置，用内置默认（一个小的固定值，不是零）。 */
  reserve: Reserve | null
  /** 连续失败几次、且持续几秒，两个都满足才判定离线。后端还没有时不给。 */
  offlineThreshold?: { failures: number | null; seconds: number | null }
  /** 离线时是否通知。后端还没有时不给。 */
  notifyOffline?: boolean
}

/** 设置页的数据形状。写着“后端还没有时不给”的字段留空（undefined）时，视图在那里标“未实现”。 */
export interface SettingsData {
  fs: {
    /** 文件系统名称；没起过名字时是空串。 */
    name: string
    /** 所有者（根目录的属主），写成“UID:GID”，或者用户名；取不到时为 null。 */
    owner: string | null
    /** 所有者写的是用户名时，另给出它的 UID。 */
    uid: number | null
    tileSize: string
    version: number
    /** 创建时间（毫秒）；较早创建的文件系统没有记，为 null。 */
    createdAt: number | null
  }
  /**
   * size：元数据库文件的大小，取不到时为 null。integrity：数据库自检的结果，后端还没有时不给。
   * backup：上次备份的时间（null 是从未备份）和备份到哪里；后端还没有记录备份时整个不给。
   */
  metadata: { path: string; size: number | null; integrity?: string; backup?: { last: number | null; target: string | null } }
  access: { listen: string; auth: boolean; webdav: string | null }
  /** 文件系统级设置现在保存着的值；页面上正在改的在 SettingsDefaults 表单里。后端还没有时不给。 */
  defaults?: SettingsDefaults
  /** 读文件系统级设置没有成功时的原因；这时 defaults 不给，卡片上说明读不到，不当成没实现。 */
  defaultsError?: string
  /** 内置默认的保留空间；后端还没有时不给。 */
  builtinReserve?: Reserve
  /** 多机访问的节点；后端还没有时不给。 */
  nodes?: { name: string; role: string; subtree: string; status: string }[]
}
