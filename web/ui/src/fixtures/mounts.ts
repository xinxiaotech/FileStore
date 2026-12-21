import type { MountsData } from '../model/mounts'

export const mountsData: MountsData = {
  host: 'nas-home',
  platform: 'linux',
  mounts: [
    { mountpoint: '/mnt/filestore', subtree: '/', readOnly: false, allowOther: true, autoMount: true, thisRunOnly: false, dfMinusReserve: true, status: 'mounted' },
    { mountpoint: '/mnt/build', subtree: '/构建', readOnly: false, allowOther: false, autoMount: false, thisRunOnly: false, dfMinusReserve: true, status: 'mounted' },
    { mountpoint: '/mnt/photos-ro', subtree: '/照片', readOnly: true, allowOther: false, autoMount: true, thisRunOnly: false, dfMinusReserve: false, status: 'unmounted-externally' },
    { mountpoint: '/media/user/usb-backup', subtree: '/备份', readOnly: true, allowOther: false, autoMount: true, thisRunOnly: false, dfMinusReserve: true, status: 'not-mounted', error: '挂载点 /media/user/usb-backup：No such file or directory (os error 2)' },
  ],
  configFile: '/home/user/.config/filestore/mounts/fs-3f9a6c1e2b7d4a50.txt',
  form: { mountpoint: '/mnt/archive', subtree: '/档案', readOnly: false, allowOther: false, autoMount: true, dfMinusReserve: true },
  picker: {
    path: '/mnt/',
    entries: [
      { name: 'filestore', state: 'busy' },
      { name: 'build', state: 'busy' },
      { name: 'archive', state: 'free' },
      { name: 'backup-old', state: 'notEmpty' },
    ],
    selected: 'archive',
  },
}

/** 本机配置看不懂：启动时没有自动挂载，也不能勾选；这次运行里挂的照常列出。 */
export const mountsConfigError: MountsData = {
  ...mountsData,
  mounts: [{ ...mountsData.mounts[1] }],
  configFile: null,
  configError: '本机配置 /home/user/.config/filestore/mounts/fs-3f9a6c1e2b7d4a50.txt 看不懂（第 4 行看不懂）；没有改动它，修好或移走它之后重启常驻进程',
  form: { ...mountsData.form, autoMount: false },
}

/** 前台运行的 mount（没有 serve）：命令行上给的那个只在这次运行里有效，不能勾选自动挂载；本机配置里记着的照常自动挂上。 */
export const mountsForeground: MountsData = {
  ...mountsData,
  mounts: [
    { mountpoint: '/home/user/filestore', subtree: '/', readOnly: false, allowOther: false, autoMount: false, thisRunOnly: true, dfMinusReserve: true, status: 'mounted' },
    { ...mountsData.mounts[0] },
  ],
}

/** 还没有挂载：表单从空的子目录开始（挂整个文件系统），/mnt 下也没有被占用的目录。 */
export const mountsEmpty: MountsData = {
  ...mountsData,
  mounts: [],
  form: { ...mountsData.form, mountpoint: '/mnt/filestore', subtree: '' },
  picker: { path: '/mnt/', entries: [{ name: 'filestore', state: 'free' }, { name: 'backup-old', state: 'notEmpty' }], selected: 'filestore' },
}

/** Windows：挂载点是盘符。 */
export const mountsWindows: MountsData = {
  ...mountsData,
  host: 'DESKTOP-7K2',
  platform: 'windows',
  mounts: [{ mountpoint: 'Z:', subtree: '/', readOnly: false, allowOther: false, autoMount: true, thisRunOnly: false, dfMinusReserve: true, status: 'mounted' }],
  configFile: 'C:\\Users\\user\\AppData\\Local\\FileStore\\mounts\\fs-0c51d2e8a4b79f36.txt',
  form: { ...mountsData.form, mountpoint: 'Y:', subtree: '' },
  picker: { path: '可用盘符', entries: [{ name: 'Y:', state: 'free' }, { name: 'X:', state: 'free' }, { name: 'W:', state: 'free' }], selected: 'Y:' },
}

/** macOS：挂载前端是 macFUSE。 */
export const mountsMac: MountsData = {
  ...mountsData,
  host: 'mac-mini',
  platform: 'macos',
  mounts: [{ ...mountsData.mounts[0], mountpoint: '/Users/user/FileStore', allowOther: false }],
  configFile: '/Users/user/Library/Application Support/FileStore/mounts/fs-7e20b9c3d1a8f564.txt',
}

/** 这个版本不带挂载（Windows 上没有 WinFsp 特性的版本）；WebDAV 开着，提示可以改用它。 */
export const mountsUnsupported: MountsData = { ...mountsWindows, unavailable: 'unsupported', webdav: 'http://127.0.0.1:8080/dav/', mounts: [] }

/** 没有设置登录，页面又是从别的机器打开的：不能管理挂载，也不能浏览服务器上的目录。WebDAV 没开。 */
export const mountsForbidden: MountsData = { ...mountsData, unavailable: 'forbidden', webdav: null, mounts: [] }

/** 选挂载点：选中的目录不空，不能用；另一个目录读不了。 */
export const mountsPickerNotEmpty: MountsData = { ...mountsData, picker: { ...mountsData.picker, selected: 'backup-old' } }
export const mountsPickerError: MountsData = { ...mountsData, picker: { ...mountsData.picker, selected: null, error: '/mnt/private：Permission denied (os error 13)' } }
