import type { Connection, DeleteTarget, DownloadProblem, Notice, UploadConflict, UploadItem } from '../model/fileOps'
import { NOW } from './locations'

const MiB = 1024 ** 2
const GiB = 1024 ** 3
const dir = '/照片/2024'

/** 往 /照片/2024 传一批：两个传完，一个在传，两个排队，一个同名停下，一个失败。 */
export const uploadsBusy: UploadItem[] = [
  { id: 'u1', name: 'IMG_2045.CR3', dir, size: 30.6 * MiB, sent: 30.6 * MiB, state: 'done' },
  { id: 'u2', name: 'IMG_2046.CR3', dir, size: 29.1 * MiB, sent: 29.1 * MiB, state: 'done' },
  { id: 'u3', name: 'IMG_2047.CR3', dir, size: 31.2 * MiB, sent: 12.4 * MiB, state: 'uploading' },
  { id: 'u4', name: 'IMG_2048.CR3', dir, size: 28.7 * MiB, sent: 0, state: 'queued' },
  { id: 'u5', name: '旅行剪辑 4K.mp4', dir, size: 2.4 * GiB, sent: 0, state: 'queued' },
  { id: 'u6', name: 'IMG_2041.CR3', dir, size: 31.4 * MiB, sent: 0, state: 'exists' },
  // 和保底份数的细则一致：说明要几份、凑出了几份、缺在哪里。
  { id: 'u7', name: 'IMG_2049.CR3', dir, size: 30.0 * MiB, sent: 0, state: 'failed', error: '凑不够保底份数：要 2 份（按 disk 计），只写成 1 份；外置盘 WD-8T 离线，没有设备用存储位置。' },
]

/** 全部结束：一个跳过、一个失败（上传途中连接断了）。 */
export const uploadsDone: UploadItem[] = [
  ...uploadsBusy.slice(0, 2),
  { ...uploadsBusy[2], sent: uploadsBusy[2].size, state: 'done' },
  { ...uploadsBusy[3], sent: uploadsBusy[3].size, state: 'done' },
  { ...uploadsBusy[4], sent: 0.9 * GiB, state: 'failed', error: '上传途中连接断了。' },
  { ...uploadsBusy[5], state: 'skipped' },
]

export const uploadConflicts: UploadConflict[] = [
  { id: 'u6', name: 'IMG_2041.CR3', existing: { size: 31.4 * MiB, mtime: NOW - 73 * 24 * 3600_000 }, incoming: { size: 31.4 * MiB, mtime: NOW - 2 * 3600_000 } },
  { id: 'u8', name: 'IMG_2042.CR3', existing: { size: 29.8 * MiB, mtime: NOW - 73 * 24 * 3600_000 }, incoming: { size: 30.2 * MiB, mtime: NOW - 2 * 3600_000 } },
]

export const deleteFile: DeleteTarget = { path: '/照片/2024/IMG_2041.CR3', kind: 'file', bytes: 31.4 * MiB, fileCount: 0, dirCount: 0 }

/** 原片目录：611 个文件的数据只在离线的 WD-8T 上（和文件页顶部的提示一致）。 */
export const deleteDir: DeleteTarget = {
  path: '/照片/2024/原片',
  kind: 'dir',
  bytes: 18.6 * GiB,
  fileCount: 640,
  dirCount: 3,
  offline: { fileCount: 611, location: '外置盘 WD-8T' },
}

export const deleteEmptyDir: DeleteTarget = { path: '/照片/2024/待整理', kind: 'dir', bytes: 0, fileCount: 0, dirCount: 0 }

/** 移动用的目录树（只列目录）。键是从根开始的路径，根是空串。 */
export const dirTree: Record<string, string[]> = {
  '': ['照片', '录播', '文档', '下载'],
  '照片': ['2023', '2024'],
  '照片/2023': [],
  '照片/2024': ['春节', '旅行', '原片'],
  '照片/2024/春节': [],
  '照片/2024/旅行': [],
  '照片/2024/原片': [],
  '录播': ['2023', '2024', '2025'],
  '录播/2023': [],
  '录播/2024': [],
  '录播/2025': [],
  '文档': ['合同'],
  '文档/合同': [],
  '下载': [],
}

export const downloadOffline: DownloadProblem = {
  name: 'IMG_2043.CR3',
  reason: '这个文件的数据只在外置盘 WD-8T 上，它已经离线 3 天。',
  locations: ['外置盘 WD-8T'],
}

export const notices: Notice[] = [
  { id: 'n1', kind: 'ok', text: '已把“IMG_2041.CR3”移到 /照片/2023。' },
  { id: 'n2', kind: 'bad', text: '改名失败：这个目录里已经有叫“IMG_2042.CR3”的文件。' },
]

export const connectionLost: Connection = { state: 'lost', lastOk: NOW - 40_000, retrying: false }
