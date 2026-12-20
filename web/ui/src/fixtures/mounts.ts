import type { MountsData } from '../model/mounts'

export const mountsData: MountsData = {
  host: 'nas-home',
  platform: 'linux',
  mounts: [
    { mountpoint: '/mnt/filestore', subtree: '/', readOnly: false, allowOthers: true, autoMount: true, dfMinusReserve: true, status: 'mounted' },
    { mountpoint: '/mnt/build', subtree: '/构建', readOnly: false, allowOthers: false, autoMount: false, dfMinusReserve: true, status: 'mounted' },
    { mountpoint: '/mnt/photos-ro', subtree: '/照片', readOnly: true, allowOthers: false, autoMount: true, dfMinusReserve: false, status: 'unmounted-externally' },
  ],
  form: { mountpoint: '/mnt/archive', subtree: '/档案', readOnly: false, allowOthers: false, autoMount: true, dfMinusReserve: true },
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
  mounts: [{ mountpoint: 'Z:', subtree: '/', readOnly: false, allowOthers: false, autoMount: true, dfMinusReserve: true, status: 'mounted' }],
  form: { ...mountsData.form, mountpoint: 'Y:', subtree: '' },
  picker: { path: '可用盘符', entries: [{ name: 'Y:', state: 'free' }, { name: 'X:', state: 'free' }, { name: 'W:', state: 'free' }], selected: 'Y:' },
}

/** macOS：挂载前端是 macFUSE。 */
export const mountsMac: MountsData = { ...mountsData, host: 'mac-mini', platform: 'macos', mounts: [{ ...mountsData.mounts[0], mountpoint: '/Users/user/FileStore', allowOthers: false }] }
