/** 改动存储位置之前的预览（迁移预览）的数据形状：排空、改标签、启用、强制移除共用。 */

/** 几份副本（或几个 object），一共多少字节。 */
export interface Amount {
  count: number
  bytes: number
}

/** 强制移除之后读不到的数据。count、bytes 是 object 数和字节数。 */
export interface Loss extends Amount {
  fileCount: number
  /** 涉及的、不属于任何文件的 blob 数。 */
  orphanBlobCount: number
  /** 其中一些文件的路径，最多 20 个。 */
  paths: string[]
  /** 剩下的副本在哪些现在读不到的存储位置上；真的丢失的是空的。 */
  at: string[]
}

/** 副本为什么搬不走、缺的副本为什么补不上。 */
export type Obstacle = 'named' | 'no_match' | 'quarantined' | 'no_room' | 'unwritable' | 'unreadable' | 'unreachable' | 'held' | 'recovery_hold' | 'min_copies'

export interface Stuck extends Amount {
  why: Obstacle
  /** 后端给的一句原因。 */
  text: string
  /** 和原因有关的存储位置。 */
  at: string[]
}

export interface LocationPreview {
  /** 要复制的副本，和从哪里到哪里。 */
  copy: Amount
  routes: (Amount & { from: string; to: string })[]
  /** copy 里放到备用存储位置上的。 */
  toFallback: Amount
  /** 接收副本的存储位置：要放多少，扣掉保留空间还能放多少（不知道时为 null）。 */
  targets: (Amount & { location: string; room: number | null })[]
  /** 会移除的副本，和在哪里。 */
  reclaim: Amount
  reclaimFrom: (Amount & { location: string })[]
  /** 排空时是搬不走、留在这里的副本；别的改动是会缺副本、现在补不上的 object。 */
  stuck: Stuck[]
  /** 持久副本会变少的文件数和变化前后的份数；没有时为 null。 */
  fewer: { files: number; from: number; to: number } | null
  /** 现在留着、以后才会移除的多余副本；没有时为 null。 */
  later: { bytes: number; waiting: string[]; onHold: boolean } | null
  /** 改动之后副本少于策略要求的、少于保底份数的文件数。 */
  belowPolicyFileCount: number
  belowMinFileCount: number
  /** 强制移除：别处没有好副本的。 */
  lost: Loss
  /** 强制移除：别处的好副本都在现在读不到的存储位置上的。 */
  unreadable: Loss
  /** 强制移除：现在就没有好的副本、但这里有被隔离的副本的。 */
  quarantinedOnly: Loss
  /** 强制移除：确认看过上面三种时原样带回去，会读不到的数据和那时不一样服务端就拒绝。 */
  confirm: string
  /** 启用、改标签之后它现在还是放不了新副本的原因；放得了为 null。 */
  cannotWrite: string | null
  /** 强制移除、放置设置读不懂时的原因：这时只有上面三种读不到的是算出来的。 */
  settingsUnreadable: string | null
}

/** 预览算到哪里了。 */
export type PreviewState =
  /** 正在算；queued：别的预览还没算完，在排队；total 是 0 表示还不知道有多少。 */
  | { at: 'computing'; queued: boolean; done: number; total: number }
  | { at: 'failed'; error: string }
  /** 用户不等了。 */
  | { at: 'stopped' }
  /** stale：算好之后有存储位置的状态变了，数字可能已经不对。 */
  | { at: 'ready'; preview: LocationPreview; stale?: boolean }

/** 这次改动不引起任何复制、移除，也没有要提醒的（不看读不到的数据，那只有强制移除时有）。 */
export const nothingMoves = (p: LocationPreview): boolean =>
  p.copy.count === 0 && p.reclaim.count === 0 && p.stuck.length === 0 && p.later == null && p.fewer == null && p.belowPolicyFileCount === 0 && p.belowMinFileCount === 0

/** 启用它没有要复制的、也没有要提醒的：添加之后不用再问，直接启用。 */
export const enableWithoutAsking = (p: LocationPreview): boolean => nothingMoves(p) && p.cannotWrite == null

/** 强制移除会让一些数据读不到（丢失、要等别的存储位置上线，或者不能再从被隔离的副本恢复）。 */
export const losesData = (p: LocationPreview): boolean => p.lost.count + p.unreadable.count + p.quarantinedOnly.count > 0
