import type { EncryptionInfo, ExportedKey, LocationEncryption, MasterKeyInfo } from '../model/encryption'
import { NOW } from './locations'

const DAY = 24 * 3600_000

const key: MasterKeyInfo = { id: '7c41e09ab25d6f1388e2a4c90b7d5e16', shortId: '7c41e09a', createdAt: NOW - 90 * DAY, confirmed: true, present: true }
const nextKey: MasterKeyInfo = { id: 'd20f7a635be14c8996a01c3f47e8b25d', shortId: 'd20f7a63', createdAt: NOW - DAY, confirmed: false, present: true }

const plain = (id: string, name: string): LocationEncryption => ({ id, name, encrypted: false, leftCount: 0, leftBytes: 0, behind: [], plainSnapshots: false, unchecked: false, unopened: [], plainQuarantined: 0, leaked: false, leakedQuarantined: 0, oldContent: null })
const sealed = (id: string, name: string): LocationEncryption => ({ ...plain(id, name), encrypted: true })

/** 还没有用过加密。 */
export const encryptionNever: EncryptionInfo = {
  current: null,
  pending: null,
  wanted: [],
  problem: null,
  locations: [plain('1', '内置 SSD'), plain('2', 'WD 8T'), plain('3', '网盘')],
  snapshotsEncrypted: false,
  leak: null,
  oldBackups: null,
  lost: null,
  rewrite: { running: null, queued: false, last: null, held: false },
  keyGroups: 13,
}

/** 主密钥备份好了，还没有启用。 */
export const encryptionReady: EncryptionInfo = { ...encryptionNever, pending: { ...key, createdAt: NOW - 60_000 } }

/** 平常的样子：网盘和移动盘加密，都换完了。 */
export const encryptionOn: EncryptionInfo = {
  ...encryptionNever,
  current: key,
  locations: [plain('1', '内置 SSD'), sealed('2', '移动盘'), sealed('3', '网盘')],
  snapshotsEncrypted: true,
}

const GiB = 1024 ** 3
const half: LocationEncryption[] = [plain('1', '内置 SSD'), { ...sealed('2', '移动盘'), leftCount: 8_412, leftBytes: 61 * GiB }, sealed('3', '网盘')]

export const encryptionRewriting: EncryptionInfo = { ...encryptionOn, locations: half, rewrite: { ...encryptionNever.rewrite, running: { id: 31, done: 3_120, total: 11_532, paused: false } } }
export const encryptionPaused: EncryptionInfo = { ...encryptionRewriting, rewrite: { ...encryptionRewriting.rewrite, running: { id: 31, done: 3_120, total: 11_532, paused: true } } }
export const encryptionQueued: EncryptionInfo = { ...encryptionRewriting, rewrite: { ...encryptionNever.rewrite, queued: true } }
export const encryptionWaiting: EncryptionInfo = {
  ...encryptionRewriting,
  rewrite: { ...encryptionNever.rewrite, last: { at: NOW - 12 * 60_000, ok: true, message: '重写副本：重写了 3120 份（22.4 GiB）；移动盘 上的还没有做完：放下新的一份之后会低于保留空间，等旧的回收、腾出空间再接着做' } },
}
export const encryptionFailed: EncryptionInfo = {
  ...encryptionRewriting,
  rewrite: { ...encryptionNever.rewrite, last: { at: NOW - 12 * 60_000, ok: false, message: '写元数据库失败：磁盘空间不足' } },
}
export const encryptionHeld: EncryptionInfo = { ...encryptionRewriting, rewrite: { ...encryptionNever.rewrite, held: true } }
export const encryptionTurningOff: EncryptionInfo = {
  ...encryptionOn,
  locations: [plain('1', '内置 SSD'), { ...plain('2', '移动盘'), leftCount: 640, leftBytes: 5 * GiB }, sealed('3', '网盘')],
}
export const encryptionBehind: EncryptionInfo = { ...encryptionOn, oldBackups: { count: 2, lastAt: NOW - 6 * DAY, lastName: 'fs.db.backup-20260929-093000' }, locations: [{ ...plain('1', '内置 SSD'), behind: ['snapshot'] }, { ...sealed('2', '移动盘'), behind: ['keys', 'snapshot'] }, sealed('3', '网盘')] }
export const encryptionLeaked: EncryptionInfo = {
  ...encryptionRewriting,
  locations: [plain('1', '内置 SSD'), { ...sealed('2', '移动盘'), behind: ['keys'], leaked: true, leftCount: 8_412, leftBytes: 61 * GiB }, { ...sealed('3', '网盘'), leaked: true, leftCount: 20_145, leftBytes: 212 * GiB }],
  leak: { at: NOW - 2 * 3600_000, snapshotsLeft: ['移动盘'], snapshotsNewer: [], waitingDeletion: 0 },
}
export const encryptionLeakNewer: EncryptionInfo = { ...encryptionOn, leak: { at: NOW - 5 * 3600_000, snapshotsLeft: ['移动盘'], snapshotsNewer: ['移动盘'], waitingDeletion: 0 } }
/** 启用加密时离线的：旧快照还没有换；还有以前隔离的、恢复之后没有查过的。 */
export const encryptionPlainLeft: EncryptionInfo = {
  ...encryptionOn,
  locations: [{ ...plain('1', '内置 SSD'), plainSnapshots: true }, { ...sealed('2', '移动盘'), unchecked: true, unopened: ['key-3f0c5e1b-00000004.json 坏了，读不懂'] }, { ...sealed('3', '网盘'), plainQuarantined: 3 }],
}
/** 换过主密钥，都更新了，只剩以前做的加密备份要旧的那把。 */
export const encryptionOldBackups: EncryptionInfo = { ...encryptionOn, oldBackups: encryptionBehind.oldBackups }
export const encryptionLeakEnding: EncryptionInfo = { ...encryptionOn, leak: { at: NOW - 5 * 3600_000, snapshotsLeft: [], snapshotsNewer: [], waitingDeletion: 8_412 } }
/** 只剩被隔离的副本挡着：要用户删。 */
export const encryptionLeakStuck: EncryptionInfo = { ...encryptionLeakEnding, locations: [plain('1', '内置 SSD'), { ...sealed('2', '移动盘'), leaked: true, leakedQuarantined: 2 }, sealed('3', '网盘')], leak: { at: NOW - 5 * 3600_000, snapshotsLeft: [], snapshotsNewer: [], waitingDeletion: 0 } }
export const encryptionPending: EncryptionInfo = { ...encryptionOn, pending: nextKey }
export const encryptionMissing: EncryptionInfo = { ...encryptionOn, current: { ...key, present: false, confirmed: false }, wanted: ['7c41e09a'], lost: { masters: ['7c41e09a'], locations: [{ name: '移动盘', count: 11_532, bytes: 83 * GiB }, { name: '网盘', count: 20_145, bytes: 212 * GiB }], onlyCount: 3_120, onlyBytes: 22 * GiB, backups: { count: 1, lastAt: NOW - 6 * DAY, lastName: 'fs.db.backup-20260929-093000' } } }
/** 放弃了旧的，换了新的重新开始：打不开的还列着。 */
export const encryptionStartedOver: EncryptionInfo = { ...encryptionOn, current: { ...nextKey, confirmed: true }, wanted: ['7c41e09a'], lost: { ...encryptionMissing.lost!, locations: [{ name: '移动盘', count: 3_120, bytes: 22 * GiB }], backups: null } }
/** 恢复元数据库时一路打开的主密钥，用户手里没有它的备份。 */
export const encryptionNotBackedUp: EncryptionInfo = { ...encryptionOn, current: { ...key, confirmed: false } }
/** 打不开的在别处都有好的。 */
export const lostElsewhere = { ...encryptionMissing.lost!, onlyCount: 0, onlyBytes: 0, backups: null }
export const encryptionProblem: EncryptionInfo = { ...encryptionOn, current: null, problem: '/home/user/.config/filestore/keys/3f0c.json：权限不够' }

/** 示意的主密钥，不是真的。 */
export const exampleKey: ExportedKey = {
  id: key.id,
  shortId: key.shortId,
  groups: ['7K3MX', 'Q0V8R', 'D2HWT', '9BNE4', 'XAF61', 'C8PJY', '5GTZ0', 'M4SKW', 'E7RQ2', 'V1HDN', '3YBX8', 'JT06P', 'W9FCM', 'K2AQ5'],
  fileName: 'filestore-master-key-7c41e09a.txt',
  fileText: '',
}

/** 副本都换过来了，删掉的旧内容还在段文件里，等着合并。 */
export const encryptionOldContent: EncryptionInfo = { ...encryptionOn, locations: [plain('1', '内置 SSD'), { ...sealed('2', '移动盘'), oldContent: { bytes: 61 * GiB, problem: null, merge: '该合并了，后台很快会做', canMerge: true } }, sealed('3', '网盘')] }
/** 用户取消了合并：没有还占着的了，旧内容还没有确定去掉，歇着。 */
export const encryptionOldContentCancelled: EncryptionInfo = {
  ...encryptionOn,
  locations: [plain('1', '内置 SSD'), { ...sealed('2', '移动盘'), oldContent: { bytes: 0, problem: null, merge: '合并取消了，约 42 分钟后自己再做；也可以要求现在就合并', canMerge: true } }, sealed('3', '网盘')],
}
/** 有一个段文件读不出来，里面的旧内容去不掉。 */
export const encryptionOldContentStuck: EncryptionInfo = {
  ...encryptionOn,
  locations: [plain('1', '内置 SSD'), { ...sealed('2', '移动盘'), oldContent: { bytes: 0, problem: '段文件 00000012-9f3a61c07be2d458.seg 内容读不出来：输入输出错误，留着没有动', merge: null, canMerge: true } }, sealed('3', '网盘')],
}
