import type { ReactNode } from 'react'
import { Bar, Note } from './parts'
import { size } from '../format'
import { reserveHit, spaceUnknownText, spaceUse, type LocationInfo } from '../model/location'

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

/**
 * 删掉了、还占着的：在大文件里，合并之后才腾出来。正在合并时写进度，合并不了时写原因。
 * 删掉就腾出空间的驱动没有这一项，什么都不显示；没有要腾出的、也没有话要说时也不显示。
 */
export function MergeHere({ l, onMerge }: { l: LocationInfo; onMerge: () => void }) {
  const m = l.merge
  const held = spaceUse(l).deleted
  if (!m || l.observed === 'offline' || (held === 0 && !m.running && !m.problem)) return null
  const whole = m.freed + m.remaining
  return (
    <div>
      <div className="label">{held > 0 ? `删掉了、还占着 ${size(held)}` : '合并'}</div>
      <div className="stack" style={{ gap: 8 }}>
        {held > 0 && <span className="muted">在大文件里，后台合并之后腾出来：把还在用的抄进新的大文件，删掉旧的。</span>}
        {m.running && (
          <div>
            <Bar percent={whole > 0 ? (m.freed / whole) * 100 : 0} label="已腾出" />
            <div className="muted" style={{ marginTop: 6 }}>{`正在合并：已腾出 ${size(m.freed)}，还有 ${size(m.remaining)}。可以到任务页暂停、限速或取消。`}</div>
          </div>
        )}
        {m.problem && <Note kind="warn">{`${m.running ? '有的合并不了' : '合并没有做完'}：${m.problem.replace(/。$/, '')}。`}</Note>}
        {!m.running && held > 0 && <div className="row"><button type="button" className="btn small" aria-label={`现在就合并“${l.name}”`} onClick={onMerge}>现在就合并</button></div>}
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
