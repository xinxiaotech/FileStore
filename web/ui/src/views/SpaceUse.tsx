import type { ReactNode } from 'react'
import { Bar, Note } from './parts'
import { size } from '../format'
import { mergeUnderWay, reserveHit, spaceUnknownText, spaceUse, type LocationInfo, type MergeCase } from '../model/location'

const names = (list: string[]) => list.map((n) => `“${n}”`).join('、')

/** 一块盘分成几段：这里存了、删掉了还占着（要合并的驱动才有）、其他占用、还剩（留白）。 */
export function SpaceBar({ l }: { l: LocationInfo }) {
  const u = spaceUse(l)
  const pct = (n: number) => (u.total ? Math.min(100, (n / u.total) * 100) : 0)
  const label = `这里存了 ${size(u.here)}` + (u.deleted > 0 ? `，删掉了、还占着 ${size(u.deleted)}` : '') + (u.other != null ? `，其他占用 ${size(u.other)}，还剩 ${size(l.free)}` : '')
  return (
    <div className={'bar space' + (l.observed === 'offline' ? ' off' : '')} role="img" aria-label={label}>
      <b style={{ width: `${pct(u.here)}%`, minWidth: u.here > 0 ? 3 : 0 }} />
      {u.deleted > 0 && <b className="deleted" style={{ width: `${pct(u.deleted)}%`, minWidth: 3 }} />}
      {u.other != null && <b className="other" style={{ width: `${pct(u.other)}%` }} />}
    </div>
  )
}

const Part = ({ sw, children, warn }: { sw: 'here' | 'deleted' | 'other' | 'free'; children: ReactNode; warn?: boolean }) => (
  <span className={'space-part' + (warn ? ' warn' : '')}><i className={`sw space-${sw}`} aria-hidden="true" />{children}</span>
)

/**
 * 一个存储位置的空间：主要的数是 FileStore 在这里存了多少，另外写出这块盘上其他的占了多少、还剩多少。
 * 离线的、驱动给不出的说明不知道；和别的存储位置在同一块盘上的写明，免得以为各有各的空间。
 */
export function SpaceUse({ l }: { l: LocationInfo }) {
  const u = spaceUse(l)
  return (
    <div className="space-use">
      <div className="space-main"><Part sw="here">这里存了 <b>{size(u.here)}</b></Part></div>
      {u.total != null && <SpaceBar l={l} />}
      <div className="muted space-parts">
        {u.deleted > 0 && <Part sw="deleted">{`删掉了、还占着 ${size(u.deleted)}`}</Part>}
        {u.other != null ? (
          <><Part sw="other">{`其他占用 ${size(u.other)}`}</Part><Part sw="free" warn={reserveHit(l)}>{`还剩 ${size(l.free)}`}</Part></>
        ) : spaceUnknownText(l)}
      </div>
      {l.sameDisk && l.sameDisk.length > 0 && <div className="muted">{`和${names(l.sameDisk)}在同一块盘上`}</div>}
    </div>
  )
}

const waits = new Set<MergeCase>(['no_room', 'failed'])

/**
 * 删掉了、还占着的：在段文件里，合并之后才腾出来。写明现在是哪种情形：正在合并（带进度），或者为什么现在不腾、
 * 什么时候腾；有读不出来、合并不了的段文件时另外写。
 * 可能还有删掉了的旧内容时，没有还占着的也显示，也能要求合并。
 * 删掉就腾出空间的驱动没有这一项，什么都不显示；没有要腾出的、也没有话要说时也不显示。
 */
export function MergeHere({ l, onMerge }: { l: LocationInfo; onMerge: () => void }) {
  const m = l.merge
  const held = spaceUse(l).deleted
  if (!m || l.observed === 'offline' || (held === 0 && m.case !== 'running' && !m.problem && !m.oldContent)) return null
  const whole = m.freed + m.remaining
  const doing = m.case === 'running' || m.case === 'gave_way' || m.case === 'paused'
  return (
    <div>
      <div className="label">{held > 0 ? `删掉了、还占着 ${size(held)}` : '合并'}</div>
      <div className="stack" style={{ gap: 8 }}>
        {held > 0 && <span className="muted">在段文件（驱动用来装很多 object 的大文件）里，合并之后才腾出来：把还在用的抄进新的段文件，删掉旧的。</span>}
        {doing && whole > 0 && <Bar percent={(m.freed / whole) * 100} label="已腾出" />}
        {held === 0 && m.oldContent && <span className="muted">删掉了的旧内容可能还留在段文件（驱动用来装很多 object 的大文件）里，完整地合并一遍之后才确定没有。</span>}
        {m.text && (waits.has(m.case) ? <Note kind="warn">{`${m.text}。`}</Note> : <span>{`${m.text}。`}</span>)}
        {doing && whole > 0 && <span className="muted">{`还有 ${size(m.remaining)}。可以到任务页暂停、继续、限速或取消。`}</span>}
        {m.problem && <Note kind="warn">{`有合并不了的：${m.problem.replace(/。$/, '')}。`}</Note>}
        {!mergeUnderWay(m) && (held > 0 || m.oldContent) && <div className="row"><button type="button" className="btn small" aria-label={`现在就合并“${l.name}”`} onClick={onMerge}>现在就合并</button></div>}
      </div>
    </div>
  )
}

/** 用段文件的：有几个坏了，和去看全部段文件。别的驱动、离线的什么都不显示。 */
export function SegmentsHere({ l, onOpen }: { l: LocationInfo; onOpen: () => void }) {
  if (!l.merge || l.observed === 'offline') return null
  const n = l.merge.damaged
  return (
    <div>
      <div className="label">段文件</div>
      <div className="stack" style={{ gap: 8 }}>
        {n > 0 && <Note kind="bad">{`有 ${n.toLocaleString()} 个段文件有读不出来、认不出来的地方，里面的 object 可能丢了这一份。`}</Note>}
        <div className="row"><button type="button" className="btn small" aria-label={`查看“${l.name}”的段文件`} onClick={onOpen}>查看段文件</button></div>
      </div>
    </div>
  )
}

/** 详情里对这几个数的说明。 */
export function spaceNote(l: LocationInfo): string {
  if (spaceUse(l).other == null) return ''
  const also = l.sameDisk?.length ? `${names(l.sameDisk)}存的、` : ''
  const held = l.quarantinedCount ? `被隔离的 ${l.quarantinedCount.toLocaleString()} 份副本、` : ''
  return `“其他占用”是这块盘上别的东西：别的程序的文件、${also}等着删除的旧数据、${held}FileStore 自己的其他文件（元数据库快照、正在写的）。${l.sameDisk?.length ? `“还剩”由同一块盘上的几个存储位置共用，不能加起来。` : ''}`
}
