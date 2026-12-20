import { get, post } from '../api'
import type { TileCheck, VerifyPhase, VerifyRun } from '../model/verify'
import { pathOf } from './files'

/** `/api/file/verify` 的回应：一个文件的核对进度和结果；没核对过时只有要读多少。 */
interface ApiVerify {
  phase: VerifyPhase
  plan: { replicaCount: number; bytes: number }
  done: number
  /** 只有写过的 tile；没核对过时是空的。 */
  tiles: { index: number; check: TileCheck }[]
  counts: { ok: number; corrupt: number; missing: number; unreachable: number }
  unreachableAt: string[]
  problems: { tile: number; objectId: string; location: string; state: 'missing' | 'corrupt'; hasGood: boolean; waiting: boolean }[]
}

/**
 * 接口的核对状态 → 界面的数据形状。tileCount 是这个文件一共多少格（没写过的格子是 null）。
 * 后端还没有自动修复（隔离）：只报告，所以没有被隔离的副本；另有好副本的那些标成“没有修复”。
 * 哪些存储位置在网络上（读出要流量）接口也没有；现在只有本地目录这一种驱动，都不在网络上。
 */
function toRun(v: ApiVerify, tileCount: number): VerifyRun {
  const tiles: (TileCheck | null)[] = Array.from({ length: tileCount }, () => null)
  for (const t of v.tiles) if (t.index < tileCount) tiles[t.index] = t.check
  return {
    phase: v.phase,
    plan: { replicaCount: v.plan.replicaCount, bytes: v.plan.bytes, remote: [] },
    done: v.done,
    tiles,
    counts: v.counts,
    unreachableAt: v.unreachableAt,
    problems: v.problems.map((p) => ({ tile: p.tile, objectId: p.objectId, location: p.location, state: p.state, quarantined: false, unrepaired: p.hasGood, waiting: p.waiting })),
    quarantined: 0,
    autoRepair: false,
  }
}

export const getVerify = async (path: string[], tileCount: number) => toRun(await get<ApiVerify>('/api/file/verify', { path: pathOf(path) }), tileCount)

/** 开始核对、取消，或者关闭结果；返回之后的状态。 */
export const verifyControl = async (path: string[], action: 'start' | 'cancel' | 'close', tileCount: number) =>
  toRun(await post<ApiVerify>(`/api/file/verify/${action}`, { path: pathOf(path) }), tileCount)
