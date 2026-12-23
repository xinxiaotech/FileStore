/** 份数和大小。 */
export interface Amount {
  count: number
  bytes: number
}

/**
 * 等待确认的副本：该移除、该淘汰，但别的副本所在的存储位置离线，确认不了那里的副本完好，先不删。
 * 按在等哪个存储位置汇总，这是其中一个；它上线之后自动确认、自动删除。
 */
export interface WaitingAt {
  /** 在等的存储位置的 ID 和名字。 */
  locationId: string
  location: string
  /** 到期的缓存副本、多余的副本各多少。 */
  cache: Amount
  surplus: Amount
  /** 其中只有它上线还不够、要和 others 一起上线的。 */
  withOthers: Amount
  others: string[]
  /** 这些副本现在占着哪些存储位置。 */
  on: (Amount & { location: string })[]
  /** 涉及几个文件，和其中几个的路径。 */
  fileCount: number
  files: string[]
  /** 只等它的那一批：用户可以选不等，直接删。 */
  batch: {
    cache: Amount
    surplus: Amount
    /** 只删缓存副本、只删多余的副本、两类都删之后，各有几个文件只剩它上面的副本。 */
    onlyThereCache: number
    onlyThereSurplus: number
    onlyThereBoth: number
    /** 这一批、和上面几个数的摘要，确认时原样带回：变了就不删。 */
    confirm: string
  }
}

export interface Waiting {
  /** 从什么时候开始数的（毫秒）。 */
  countedAt: number
  locations: WaitingAt[]
  /** 触到保留空间的存储位置上，有多少缓存副本因此腾不出来，和在等哪些存储位置。 */
  short: (Amount & { location: string; waitingFor: string[] })[]
  /** 不是在等哪个存储位置，是别的副本读不出来，因而没有删的。 */
  unread: Unread
}

/** 多余或到期、但其他副本读不出来（丢失、损坏、读出错），先留着的：几个 object、多大（各算一份）。 */
export interface Unread extends Amount {
  /** 读不出来的副本在哪里，各几份。 */
  at: { location: string; count: number }[]
  /** 读不出来的太多，暂时不再读它们来确认的存储位置。 */
  tooMany: string[]
}

/** 删哪几类。 */
export interface DropKinds {
  cache: boolean
  surplus: boolean
}

/** 按勾选的类别，删完之后几个文件只剩那个存储位置上的副本。 */
export function onlyThere(b: WaitingAt['batch'], k: DropKinds): number {
  return k.cache && k.surplus ? b.onlyThereBoth : k.cache ? b.onlyThereCache : k.surplus ? b.onlyThereSurplus : 0
}
