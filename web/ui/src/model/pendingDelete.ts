import { shortSpan, size } from '../format'

/**
 * 一个存储位置上等着删除的旧数据：删掉的文件、搬走的副本先留一段宽限期，让正在读它们的程序读完，
 * 到期之后由回收删掉，空间那时才腾出来。进行中的写入和复制不在里面。
 */
export interface PendingDelete {
  count: number
  /** 知道大小的一共多大。 */
  bytes: number
  /** 不知道大小的份数：已经删掉的文件，元数据库里没有留下它们的大小。 */
  unsizedCount: number
  /** 最早、最晚什么时候到期（毫秒时间戳）。 */
  firstDueAt: number
  lastDueAt: number
  /** 有的一直删不掉：给人看的一句（和命令行一样，说明原因、多久了、可以做什么），驱动说的原因，从什么时候起。都删得掉时没有。 */
  problem?: { text: string; why: string; since: number } | null
}

/** 任务页上的一行：哪个存储位置，离不离线。 */
export interface PendingDeleteAt extends PendingDelete {
  locationId: string
  location: string
  /** 现在读不到，要等它上线才删得了。 */
  offline: boolean
}

/** 多大：都知道时“共 1.2 GiB”，知道一部分时说出有几份知道，都不知道时说没有记下。 */
export function pendingSizeText(p: PendingDelete): string {
  if (p.unsizedCount === 0) return `共 ${size(p.bytes)}`
  const known = p.count - p.unsizedCount
  return known > 0 ? `其中 ${known.toLocaleString()} 份共 ${size(p.bytes)}，别的没有记大小` : '没有记大小'
}

/** 什么时候开始删。 */
export function pendingWhenText(p: PendingDelete, now: number, offline: boolean): string {
  if (offline) return '等它上线后删'
  if (p.problem && p.firstDueAt <= now) return '已经到期'
  return p.firstDueAt <= now ? '已经到期，约 1 分钟内开始删' : `最早约 ${shortSpan(p.firstDueAt - now)}后删`
}

export const pendingText = (p: PendingDelete, now: number, offline: boolean): string => `${p.count.toLocaleString()} 份，${pendingSizeText(p)}，${pendingWhenText(p, now, offline)}`

/** 为什么不马上删。 */
export const graceText = (graceMs: number): string => `删掉的文件、搬走的副本先留 ${shortSpan(graceMs)}（宽限期）再真正删除，让正在读它们的程序读完。空间在那之后才腾出来。`
