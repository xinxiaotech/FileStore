import type { ReactNode } from 'react'
import { size } from '../format'
import { reserveHit, spaceUnknownText, spaceUse, type LocationInfo } from '../model/location'

const names = (list: string[]) => list.map((n) => `“${n}”`).join('、')

/** 一块盘分成三段：这里存了、其他占用、还剩（留白）。 */
export function SpaceBar({ l }: { l: LocationInfo }) {
  const u = spaceUse(l)
  const pct = (n: number) => (u.total ? Math.min(100, (n / u.total) * 100) : 0)
  const label = `这里存了 ${size(u.here)}` + (u.other != null ? `，其他占用 ${size(u.other)}，还剩 ${size(l.free)}` : '')
  return (
    <div className={'bar space' + (l.observed === 'offline' ? ' off' : '')} role="img" aria-label={label}>
      <b style={{ width: `${pct(u.here)}%`, minWidth: u.here > 0 ? 3 : 0 }} />
      {u.other != null && <b className="other" style={{ width: `${pct(u.other)}%` }} />}
    </div>
  )
}

const Part = ({ sw, children, warn }: { sw: 'here' | 'other' | 'free'; children: ReactNode; warn?: boolean }) => (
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
        {u.other != null ? (
          <><Part sw="other">{`其他占用 ${size(u.other)}`}</Part><Part sw="free" warn={reserveHit(l)}>{`还剩 ${size(l.free)}`}</Part></>
        ) : spaceUnknownText(l)}
      </div>
      {l.sameDisk && l.sameDisk.length > 0 && <div className="muted">{`和${names(l.sameDisk)}在同一块盘上`}</div>}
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
