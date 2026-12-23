import type { ObjectInfo, ObjectReplica, TileDetail } from '../model/structure'
import { tileCheckOf, type ReplicaCheck, type VerifyPhase, type VerifyProblem, type VerifyRun } from '../model/verify'
import type { FullDetail } from './files'
import type { BlobFixture } from './structure'

/**
 * 在某个示意文件上摆出一次核对的某个时刻。
 * 核对的顺序是 tile、object、副本；已经被完全遮住的 object（仍被引用的字节为 0）读不到，不核对。
 */
export interface Scenario {
  phase: VerifyPhase
  /** 已核对的比例（running、cancelled 用）。 */
  progress?: number
  /** 示意数据里外置盘 WD-8T 是离线的；这里让它在线，才有“全部无误”和“已自动修复”的样子。 */
  allOnline?: boolean
  /** 哪些副本有问题：tile 编号、这一格里第几个 object、第几个副本。 */
  faults?: (tile: number, obj: number, rep: number) => 'missing' | 'corrupt' | undefined
  /** 开始前提示会产生流量的网络存储位置。 */
  remote?: string[]
  /** 丢失的副本所在的存储位置暂停了自动修复（一次丢失大量副本）：丢失的副本不隔离，也不让 object 被判为丢失。 */
  paused?: boolean
}

export interface VerifyFixture {
  run: VerifyRun
  tile: (i: number) => TileDetail
  /** 左边的基本信息：allOnline 时把离线的副本也改成在线，和右边的核对结果一致。 */
  detail: FullDetail
}

interface Item { tile: number; obj: ObjectInfo; objIdx: number; rep: ObjectReplica; repIdx: number }

export function verifyOf(blob: BlobFixture, sc: Scenario): VerifyFixture {
  const st = blob.detail.structure!
  const items: Item[] = []
  const details = new Map<number, TileDetail>()
  for (const t of st.tiles) {
    if (t.sliceCount === 0) continue
    const d = blob.tile(t.index)
    details.set(t.index, d)
    d.objects.forEach((obj, objIdx) => {
      if (obj.liveBytes === 0) return
      obj.replicas.forEach((rep, repIdx) => items.push({ tile: t.index, obj, objIdx, rep, repIdx }))
    })
  }
  const total = items.length
  const doneN = sc.phase === 'idle' ? 0 : sc.phase === 'running' || sc.phase === 'cancelled' ? Math.floor(total * (sc.progress ?? 0.4)) : total

  const online = (it: Item) => sc.allOnline || it.rep.status === 'online'
  const fault = (it: Item) => sc.faults?.(it.tile, it.objIdx, it.repIdx)
  const base = (it: Item): ReplicaCheck => (!online(it) ? 'unreachable' : (fault(it) ?? 'ok'))
  // 这个 object 另有一份当下通过的副本，坏的那份才能修。
  const repairable = (it: Item) => items.some((o) => o.tile === it.tile && o.objIdx === it.objIdx && o !== it && base(o) === 'ok')

  const state = new Map<Item, ReplicaCheck>()
  const problems: VerifyProblem[] = []
  const counts = { ok: 0, corrupt: 0, missing: 0, unreachable: 0 }
  const unreachableAt = new Set<string>()
  let quarantined = 0
  items.forEach((it, i) => {
    if (i >= doneN) {
      state.set(it, i === doneN && sc.phase === 'running' ? 'checking' : 'pending')
      return
    }
    const b = base(it)
    if (b === 'ok') counts.ok++
    else if (b === 'unreachable') { counts.unreachable++; unreachableAt.add(it.rep.location) }
    else {
      if (b === 'corrupt') counts.corrupt++
      else counts.missing++
      // 核对完才修复（修复前会重新核对一次）：完成时可修复的已被隔离。
      const held = sc.phase === 'done' && !!sc.paused && b === 'missing'
      const q = sc.phase === 'done' && repairable(it) && !held
      const unknown = (o: Item) => base(o) === 'unreachable' || (!!sc.paused && base(o) === 'missing')
      const waiting = !repairable(it) && items.some((o) => o.tile === it.tile && o.objIdx === it.objIdx && unknown(o))
      problems.push({ tile: it.tile, objectId: it.obj.id, location: it.rep.location, state: b as 'missing' | 'corrupt', quarantined: q, unrepaired: held && repairable(it), held, waiting })
      if (q) {
        quarantined++
        state.set(it, 'quarantined')
        return
      }
    }
    state.set(it, b)
  })

  const tiles = st.tiles.map((t) => (t.sliceCount === 0 ? null : tileCheckOf(items.filter((x) => x.tile === t.index).map((x) => state.get(x)!))))
  const run: VerifyRun = {
    phase: sc.phase,
    plan: { replicaCount: total, bytes: items.reduce((n, x) => n + x.obj.storedSize, 0), remote: sc.remote ?? [] },
    done: doneN,
    tiles,
    counts,
    unreachableAt: [...unreachableAt],
    problems,
    undecodable: [],
    quarantined,
  }
  const tile = (i: number): TileDetail => {
    const d = details.get(i) ?? blob.tile(i)
    return {
      ...d,
      objects: d.objects.map((o) => ({
        ...o,
        replicas: o.replicas.map((r) => {
          const it = items.find((x) => x.rep === r)
          const status: ObjectReplica['status'] = sc.allOnline ? 'online' : r.status
          return { ...r, status, check: it ? state.get(it) : undefined }
        }),
      })),
    }
  }
  const detail: FullDetail = sc.allOnline
    ? {
        ...blob.detail,
        replicas: blob.detail.replicas.map((r) => ({ ...r, status: 'online', note: r.role === 'cache' ? r.note : '持久' })),
        placement: blob.detail.placement.map((p) => ({ ...p, online: p.have, onlineNote: undefined })),
      }
    : blob.detail
  return { run, tile, detail }
}
