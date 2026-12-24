/** 核对单个文件：从文件出发，逐个副本读出并核对大小和校验和。核对完自动修复，规则同整体检查。 */

/** 一份副本的核对状态。quarantined：修复时已被隔离（不再算数），等调和器补齐。 */
export type ReplicaCheck = 'pending' | 'checking' | 'ok' | 'missing' | 'corrupt' | 'unreachable' | 'quarantined'

/**
 * 一格 tile 的核对状态，取这一格里最差的：有问题 > 等待补齐 > 接入不上 > 还没完成 > 全部无误。
 * 接入不上的副本不能说无误也不能说有问题，单独一类。
 */
export type TileCheck = 'problem' | 'refill' | 'unreachable' | 'checking' | 'pending' | 'ok'

const ORDER: TileCheck[] = ['problem', 'refill', 'unreachable', 'checking', 'pending', 'ok']

export function worstCheck(states: TileCheck[]): TileCheck {
  return ORDER.find((s) => states.includes(s)) ?? 'pending'
}

/** 由一格里各副本的状态得出这一格的状态。部分核对完、部分没有时算“核对中”。 */
export function tileCheckOf(replicas: ReplicaCheck[]): TileCheck {
  const has = (...s: ReplicaCheck[]) => replicas.some((r) => s.includes(r))
  if (has('missing', 'corrupt')) return 'problem'
  if (has('quarantined')) return 'refill'
  if (has('unreachable')) return 'unreachable'
  if (has('checking')) return 'checking'
  if (has('pending')) return has('ok') ? 'checking' : 'pending'
  return 'ok'
}

export interface VerifyProblem {
  tile: number
  objectId: string
  location: string
  state: 'missing' | 'corrupt'
  /** 核对完已自动修复（隔离）：这个 object 另有一份当下通过核对的副本。核对还没完成时为 false。 */
  quarantined: boolean
  /**
   * 这个 object 另有一份通过核对的副本，数据还在，但有问题的这份没有被隔离：所在的存储位置暂停了自动修复（held），
   * 或者修复前重新核对时情况变了（它又好了、好的那份读不到了）。
   */
  unrepaired?: boolean
  /** 所在的存储位置暂停了自动修复（一次丢失大量副本），没有隔离。 */
  held?: boolean
  /**
   * 不能修复，但这个 object 还有接入不上的副本，或者在暂停了自动修复的存储位置上丢失的副本：可能还在，恢复后再核对。
   * 有 unopened 的也算。不能修复又不是这种情况的，object 已丢失。
   */
  waiting: boolean
  /** 没有好副本，但坏了的那份旁边还有这个 object 的一个文件说不准好不好（多半是缺打开它的主密钥）：原因。 */
  unopened?: string
}

/** 开始前要告诉用户的开销。 */
export interface VerifyPlan {
  /** 要读出的副本数、总字节数。 */
  replicaCount: number
  bytes: number
  /** 其中在网络上的存储位置（读出会产生流量）。 */
  remote: string[]
}

export type VerifyPhase = 'idle' | 'running' | 'cancelled' | 'done'

export interface VerifyRun {
  phase: VerifyPhase
  plan: VerifyPlan
  /** 已核对的副本数（含接入不上、有问题的）。 */
  done: number
  /** 按 tile 编号排；没写过的是 null。 */
  tiles: (TileCheck | null)[]
  /** 已核对的副本按结论计数（被隔离的按发现时的结论计）。 */
  counts: { ok: number; corrupt: number; missing: number; unreachable: number }
  /** 接入不上的副本在哪些存储位置上。 */
  unreachableAt: string[]
  problems: VerifyProblem[]
  /** 副本完好、却解不开的 object：所在的第一个 tile 和原因。每份副本都一样，不隔离。 */
  undecodable: { tile: number; objectId: string; why: string }[]
  /** 核对完自动隔离的副本数。 */
  quarantined: number
}

export const REPLICA_CHECK_TEXT: Record<ReplicaCheck, string> = {
  pending: '本次未核对',
  checking: '核对中',
  ok: '无误',
  missing: '丢失',
  corrupt: '损坏',
  unreachable: '接入不上',
  quarantined: '已隔离，等待补齐',
}

export const TILE_CHECK_TEXT: Record<TileCheck, string> = {
  problem: '有问题',
  refill: '等待补齐',
  unreachable: '接入不上',
  checking: '核对中',
  pending: '本次未核对',
  ok: '无误',
}
