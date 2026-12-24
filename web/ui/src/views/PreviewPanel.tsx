import { size } from '../format'
import type { Amount, LocationPreview, Loss, Obstacle, PreviewState } from '../model/locationPreview'
import { nothingMoves } from '../model/locationPreview'
import { laterText } from '../model/policy'
import { Bar, Note } from './parts'

export type PreviewKind = 'drain' | 'tags' | 'enable' | 'remove'

/** 最多逐条列出几条路线，多的合成一句。 */
const ROUTES = 6

const n = (x: number) => x.toLocaleString()
const sum = (all: Amount[]): Amount => all.reduce((t, a) => ({ count: t.count + a.count, bytes: t.bytes + a.bytes }), { count: 0, bytes: 0 })
const copies = (a: Amount) => `${n(a.count)} 份（${size(a.bytes)}）`

/** 没有什么要搬时的一句话。 */
const NOTHING: Record<PreviewKind, string> = {
  drain: '这里没有要搬的数据。',
  tags: '改成这些标签不用搬数据。',
  enable: '没有要复制的数据：启用后开始接收新数据。',
  remove: '移除后别处不用补副本。',
}

/** 搬不走、补不上时用户可以做什么；原因那句里已经说了的不写。 */
const WHAT_TO_DO: Partial<Record<Obstacle, string>> = {
  no_match: '添加或启用符合条件的存储位置，或者到放置策略页改要求。',
  no_room: '腾出空间或调低保留空间。',
  unwritable: '让它们上线或恢复读写。',
  unreadable: '让它们上线。',
  held: '到任务页处理。',
}

/**
 * 改动存储位置之前的预览：确认之前说清会复制、移除什么，什么搬不走、为什么。放在各个对话框里。
 * noFallback：这次排空不用备用存储位置，“保底份数还要它们”的原因因此不同。
 * onAgain：重新算；onStop：不等了。
 */
export function PreviewPanel({ state, kind, noFallback, onAgain, onStop }: { state: PreviewState; kind: PreviewKind; noFallback?: boolean; onAgain: () => void; onStop: () => void }) {
  const again = <div style={{ marginTop: 8 }}><button type="button" className="btn small" onClick={onAgain}>重新算</button></div>
  const removing = kind === 'remove'
  switch (state.at) {
    case 'computing':
      return <Computing s={state} what={removing ? '会读不到哪些数据' : '要搬多少数据'} onStop={onStop} />
    case 'failed':
      return (
        <Note kind={removing ? 'bad' : 'warn'}>
          <b>{removing ? '没算出会读不到哪些数据，现在不能移除：' : '没算出要搬多少数据：'}</b>{state.error}{!removing && '。不影响这次操作，可以直接继续。'}
          {again}
        </Note>
      )
    case 'stopped':
      return (
        <Note kind={removing ? 'bad' : 'warn'}>
          {removing ? '没有算完，不知道会读不到哪些数据，现在不能移除。' : '没有算完，不知道要搬多少数据。可以直接继续。'}
          {again}
        </Note>
      )
    case 'ready':
      return (
        <>
          {state.stale && (
            <Note kind="warn">
              算好之后，有存储位置的状态或设置变了，下面的数字可能不对。{again}
            </Note>
          )}
          {removing && <Losses p={state.preview} />}
          <Moves p={state.preview} kind={kind} noFallback={noFallback} />
        </>
      )
  }
}

function Computing({ s, what, onStop }: { s: Extract<PreviewState, { at: 'computing' }>; what: string; onStop: () => void }) {
  const percent = s.total > 0 ? (s.done / s.total) * 100 : null
  return (
    <div className="preview" role="status">
      <div className="row" style={{ justifyContent: 'space-between', flexWrap: 'nowrap' }}>
        <span>{s.queued ? '在排队：另一个预览还没算完…' : `正在算${what}…`}</span>
        <button type="button" className="btn small" onClick={onStop}>不等了</button>
      </div>
      {percent != null && !s.queued && (
        <>
          <Bar percent={percent} label="已看过" />
          <span className="muted">{`看过 ${n(s.done)} / ${n(s.total)} 个 object`}</span>
        </>
      )}
    </div>
  )
}

/** 从哪里到哪里、多少，一行一条，数字靠右。 */
function Lines({ rows }: { rows: { key: string; what: string; a: Amount }[] }) {
  const shown = [...rows].sort((x, y) => y.a.bytes - x.a.bytes).slice(0, rows.length > ROUTES ? ROUTES - 1 : ROUTES)
  const more = rows.filter((r) => !shown.includes(r))
  const rest = sum(more.map((r) => r.a))
  // 只有一行时，数字就是标题里的那个，不重复。
  if (rows.length === 1) return <span className="preview-one">{rows[0].what}</span>
  return (
    <ul className="preview-lines">
      {shown.map((r) => <li key={r.key}><span>{r.what}</span><span>{copies(r.a)}</span></li>)}
      {more.length > 0 && <li className="muted"><span>{`另外 ${more.length} 处`}</span><span>{copies(rest)}</span></li>}
    </ul>
  )
}

function Moves({ p, kind, noFallback }: { p: LocationPreview; kind: PreviewKind; noFallback?: boolean }) {
  if (p.settingsUnreadable) return <Note kind="warn">{`放置设置读不懂（${p.settingsUnreadable}），算不出移除后别处要补多少副本。`}</Note>
  const nothing = nothingMoves(p)
  const stuck = sum(p.stuck)
  // 会丢失的文件上面已经说了：只有它们的副本变少时不再说一遍。
  const beyond = (count: number) => (count > p.lost.fileCount ? count : 0)
  const belowMin = beyond(p.belowMinFileCount)
  const belowPolicy = beyond(p.belowPolicyFileCount)
  const fewer = p.fewer && beyond(p.fewer.files) > 0 ? p.fewer : null
  const tight = p.targets.filter((t) => t.room != null)
  return (
    <>
      {nothing && !p.cannotWrite && <span>{NOTHING[kind]}</span>}
      {p.copy.count > 0 && (
        <div className="preview">
          <b>{`${kind === 'remove' ? '移除后在别处补' : '要复制'} ${copies(p.copy)}`}</b>
          <Lines rows={p.routes.map((r) => ({ key: `${r.from}\n${r.to}`, what: `${r.from} → ${r.to}`, a: r }))} />
          {p.toFallback.count > 0 && <span className="muted">{`其中 ${copies(p.toFallback)}放到备用存储位置，持久副本放得下之后再搬走。`}</span>}
          {tight.length > 0 && <span className="muted">{`现在还能放：${tight.map((t) => `${t.location} ${size(t.room)}`).join('，')}。`}</span>}
        </div>
      )}
      {p.reclaim.count > 0 && (
        <div className="preview">
          <b>{`要移除 ${copies(p.reclaim)}`}</b>
          <Lines rows={p.reclaimFrom.map((r) => ({ key: r.location, what: r.location, a: r }))} />
          {p.copy.count > 0 && <span className="muted">新副本写好之后才移除旧的。</span>}
        </div>
      )}
      {stuck.count > 0 && (
        <Note kind="warn">
          <b>{kind === 'drain' ? `有 ${copies(stuck)}现在搬不走，留在这里，排空不会完成：` : `有 ${n(stuck.count)} 个 object（${size(stuck.bytes)}）会缺副本，现在补不上：`}</b>
          {p.stuck.length === 1 ? stuckText(p.stuck[0], noFallback) : (
            <ul className="preview-why">
              {p.stuck.map((s) => <li key={s.why}>{`${n(s.count)} ${kind === 'drain' ? '份' : '个'}（${size(s.bytes)}）：${stuckText(s, noFallback)}`}</li>)}
            </ul>
          )}
          {noFallback && <div>勾上下面那一项，其中保底份数需要的就可以放到备用存储位置。</div>}
        </Note>
      )}
      {(belowMin > 0 || belowPolicy > 0 || fewer) && (
        <Note kind="warn">
          {fewer && <div>{`${n(fewer.files)} 个文件的持久副本会从 ${fewer.from} 份减到 ${fewer.to} 份。`}</div>}
          {belowPolicy > 0 && <div>{kind === 'drain' ? `${n(belowPolicy)} 个文件会算作未达成：排空中的存储位置上的副本不算满足要求。` : `${n(belowPolicy)} 个文件的副本会少于策略要求的。`}</div>}
          {belowMin > 0 && <div>{`${n(belowMin)} 个文件的副本会少于保底份数。`}</div>}
        </Note>
      )}
      {p.later && <span className="muted">{laterText(p.later)}</span>}
      {p.cannotWrite && <Note kind="warn">{`它现在放不了新副本（${p.cannotWrite}）。能放之后，按放置策略还可能往这里复制，要复制多少现在算不出来。`}</Note>}
    </>
  )
}

function stuckText(s: LocationPreview['stuck'][number], noFallback?: boolean): string {
  if (s.why === 'min_copies' && noFallback) return '保底份数还要它们，别处放不下，这次又不用备用存储位置。'
  const text = /[。！]$/.test(s.text) ? s.text : `${s.text}。`
  return text + (WHAT_TO_DO[s.why] ?? '')
}

/** 强制移除会让哪些数据读不到。 */
function Losses({ p }: { p: LocationPreview }) {
  if (p.lost.count + p.unreadable.count + p.quarantinedOnly.count === 0) return <Note kind="info">没有数据只靠这里的副本，移除不会让文件读不到。</Note>
  return (
    <>
      {p.lost.count > 0 && <LossNote kind="bad" head={`${lossWho(p.lost)}会永久读不到`} why="别处没有好的副本。文件名还在，内容读不出来。" l={p.lost} />}
      {p.unreadable.count > 0 && <LossNote kind="warn" head={`${lossWho(p.unreadable)}暂时读不到`} why={`别处的好副本都在现在读不到的 ${p.unreadable.at.join('、')} 上，等它们上线才读得到。`} l={p.unreadable} />}
      {p.quarantinedOnly.count > 0 && <LossNote kind="warn" head={`${lossWho(p.quarantinedOnly)}不能再从这里恢复`} why="它们现在就没有好的副本，只有这里被隔离的副本。" l={p.quarantinedOnly} />}
    </>
  )
}

function lossWho(l: Loss): string {
  const who = [l.fileCount > 0 && `${n(l.fileCount)} 个文件`, l.orphanBlobCount > 0 && `${n(l.orphanBlobCount)} 个不属于任何文件的 blob`].filter(Boolean).join('和 ')
  // 英文词后面空一格。
  return l.orphanBlobCount > 0 || !who ? `${who || `${n(l.count)} 个 object`} ` : who
}

function LossNote({ kind, head, why, l }: { kind: 'bad' | 'warn'; head: string; why: string; l: Loss }) {
  const more = l.fileCount - l.paths.length
  return (
    <Note kind={kind}>
      <b>{head}</b>{`（${n(l.count)} 个 object，${size(l.bytes)}）：${why}`}
      {l.paths.length > 0 && (
        <ul className="preview-paths mono" tabIndex={0} aria-label="涉及的文件">
          {l.paths.map((p) => <li key={p}>{p}</li>)}
          {more > 0 && <li>{`……还有 ${n(more)} 个`}</li>}
        </ul>
      )}
    </Note>
  )
}
