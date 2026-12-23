import type { Unread, WaitingAt } from '../model/waiting'
import { NOW, wd8t } from './locations'

const GiB = 1024 ** 3
const none = { count: 0, bytes: 0 }

/** 在等离线的外置盘上线。 */
export const waitingUsb: WaitingAt = {
  locationId: wd8t.id,
  location: wd8t.name,
  cache: { count: 1240, bytes: 9.2 * GiB },
  surplus: { count: 318, bytes: 2.1 * GiB },
  withOthers: none,
  others: [],
  on: [
    { location: '内置 SSD', count: 1240, bytes: 9.2 * GiB },
    { location: 'Seagate-4T', count: 318, bytes: 2.1 * GiB },
  ],
  fileCount: 412,
  files: ['/照片/2024/10/IMG_2041.jpg', '/照片/2024/10/IMG_2042.jpg', '/录播/2024-10-02.ts', '/文档/合同/2024.pdf'],
  batch: { cache: { count: 1240, bytes: 9.2 * GiB }, surplus: { count: 318, bytes: 2.1 * GiB }, onlyThereCache: 305, onlyThereSurplus: 0, onlyThereBoth: 412, confirm: '0'.repeat(32) },
}

/** 有一部分要两个存储位置一起上线才够。 */
export const waitingTogether: WaitingAt = {
  ...waitingUsb,
  withOthers: { count: 318, bytes: 2.1 * GiB },
  others: ['网盘'],
  batch: { ...waitingUsb.batch, surplus: none, onlyThereSurplus: 0, onlyThereBoth: 305 },
}

/** 全都要一起上线：没有可以单独不等的。 */
export const waitingOnlyTogether: WaitingAt = {
  ...waitingTogether,
  cache: none,
  on: [{ location: 'Seagate-4T', count: 318, bytes: 2.1 * GiB }],
  batch: { ...waitingUsb.batch, cache: none, surplus: none, onlyThereCache: 0, onlyThereBoth: 0 },
}

/** 外置盘上有一片读不出来：靠它确认的都先留着。 */
export const unreadSeagate: Unread = { count: 86, bytes: 640 * 1024 ** 2, at: [{ location: 'Seagate-4T', count: 86 }, { location: '内置 SSD', count: 2 }], tooMany: [] }

/** 整块盘都快坏了：读不出来的太多，不再去读它。 */
export const unreadTooMany: Unread = { count: 100_000, bytes: 760 * GiB, at: [{ location: 'Seagate-4T', count: 100_000 }], tooMany: ['Seagate-4T'] }

export const waitingCountedAt = NOW - 20_000
