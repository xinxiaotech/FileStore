import type { DriverInfo, DriversData, DriverSetting, DriverUse } from '../model/driver'
import { NOW } from './locations'

const DIR = '/home/user/.config/filestore/drivers'

const setting = (s: Partial<DriverSetting> & Pick<DriverSetting, 'key' | 'label' | 'kind'>): DriverSetting => ({ choices: [], required: false, default: null, help: '', ...s })

export const localDir: DriverInfo = {
  name: 'local-dir',
  builtin: true,
  title: '本地目录',
  version: null,
  description: '把 object 存成本地目录下的文件',
  state: 'enabled',
  problem: null,
  command: null,
  dir: null,
  fingerprint: null,
  settings: [setting({ key: 'path', label: '目录', kind: 'path', required: true })],
  network: false,
  unknownSpace: false,
  lastError: null,
  usedBy: ['内置 SSD', 'Seagate-4T', 'WD-8T'],
}

export const rclone: DriverInfo = {
  name: 'rclone',
  builtin: false,
  title: 'rclone（网盘和对象存储）',
  version: '0.1.0',
  description: '经 rclone 把数据存到网盘、对象存储、SFTP、WebDAV 等。需要这台机器上装有 rclone，并先用 rclone config 配好一个远端',
  state: 'enabled',
  problem: null,
  command: 'filestore-driver-rclone',
  dir: `${DIR}/rclone`,
  fingerprint: '6f1c0e8a5b9d4c27e3f8a1b2c4d5e6f70819a2b3c4d5e6f7a8b9c0d1e2f3a4b5',
  settings: [
    setting({ key: 'remote', label: '远端名称', kind: 'text', required: true, help: '用 rclone config 配好的远端的名字，rclone listremotes 能列出来。FileStore 现在不加密，网盘服务商看得到内容：建议先在 rclone 里建一个 crypt 远端套在外面，这里填那个 crypt 远端' }),
    setting({ key: 'path', label: '远端里的目录', kind: 'text', required: true, help: '专门给 FileStore 用的一个目录，没有时会建；对象存储要带上桶名，例如 我的桶/filestore' }),
  ],
  network: true,
  unknownSpace: false,
  lastError: null,
  usedBy: ['网盘'],
}

/** 各种配置项都有的一个驱动。 */
export const exampleKinds: DriverInfo = {
  ...rclone,
  name: 'office-nas',
  title: '办公室 NAS',
  version: '2.3',
  description: '存到办公室的存储系统',
  command: `python3 ${DIR}/office-nas/driver.py`,
  dir: `${DIR}/office-nas`,
  settings: [
    setting({ key: 'server', label: '服务器', kind: 'text', required: true, help: '主机名或地址' }),
    setting({ key: 'port', label: '端口', kind: 'number', default: '9000' }),
    setting({ key: 'mode', label: '连接方式', kind: 'choice', choices: ['加密', '不加密'], required: true, default: '加密' }),
    setting({ key: 'token', label: '访问令牌', kind: 'secret', required: true, help: '在存储系统的设置里生成' }),
    setting({ key: 'cert', label: '证书所在的目录', kind: 'path' }),
  ],
  unknownSpace: true,
  usedBy: [],
}

const data = (drivers: DriverInfo[], more: Partial<DriversData> = {}): DriversData => ({ host: 'nas-home', dir: DIR, problem: null, cannotEnable: null, drivers: [localDir, ...drivers], ...more })

export const disabled: DriverInfo = { ...rclone, state: 'disabled', usedBy: [] }
export const changed: DriverInfo = { ...rclone, usedBy: ['网盘', '公司网盘', '旧网盘'], state: 'changed', problem: '程序和启用时不一样了（改了 filestore-driver-rclone、driver.json）', lastError: { message: '驱动 rclone 的程序和启用时不一样了，没有运行它', at: NOW - 12 * 60_000 } }

const autoBack = { waitMs: 10_000, inMs: null }
/** 用外部驱动的存储位置：一个还开着，一个等着自动恢复，一个是用户下线的，别的都离线。 */
export const driverUsers: DriverUse[] = [
  { name: '网盘', desired: 'enabled', observed: 'online' },
  { name: '公司网盘', desired: 'enabled', observed: 'offline', autoBack },
  { name: '旧网盘', desired: 'offline', observed: 'offline' },
  { name: '办公室', desired: 'enabled', observed: 'offline', autoBack },
  { name: '旧的桶', desired: 'enabled', observed: 'offline', autoBack },
]

export const driversNone = data([])
export const driversWorking = data([rclone])
export const driversFresh = data([disabled])
export const driversChanged = data([changed])
export const driversTrouble = data([
  { ...rclone, lastError: { message: '驱动没有在运行：它退出了（它最后说：rclone 自己退出了）', at: NOW - 3 * 3600_000 } },
  { ...exampleKinds, state: 'broken', problem: 'driver.json 不对：缺少 version', title: 'office-nas', version: null, description: '', command: null, settings: [], usedBy: ['办公室'] },
  { ...exampleKinds, name: 's3-direct', title: 's3-direct', version: null, description: '', dir: null, state: 'missing', settings: [], command: null, fingerprint: null, usedBy: ['旧的桶'] },
])
export const driversUnreadable = data([], { problem: '读不了驱动目录 /home/user/.config/filestore/drivers：权限不够' })
