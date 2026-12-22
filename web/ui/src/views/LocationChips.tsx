import { span } from '../format'
import { DESIRED_LABEL, OBSERVED_LABEL, autoBackSoon, drainDone, reserveHit, type DesiredState, type LocationInfo, type ObservedState } from '../model/location'
import { Chip, type Kind } from './parts'

const DESIRED_KIND: Record<DesiredState, Kind> = { pending: 'mute', enabled: 'ok', 'read-only': 'info', offline: 'mute', drained: 'info' }
const OBSERVED_KIND: Record<ObservedState, Kind> = { online: 'ok', confirming: 'warn', offline: 'bad', 'needs-action': 'warn', 'read-only': 'info', degraded: 'warn' }

/** 存储位置的期望状态：用户想要它怎样。 */
export function DesiredChip({ l }: { l: LocationInfo }) {
  const p = l.progress?.percent
  const extra = drainDone(l) ? ' · 完成' : l.desired === 'drained' && p != null ? ` ${p}%` : ''
  return <Chip kind={drainDone(l) ? 'ok' : DESIRED_KIND[l.desired]}>{DESIRED_LABEL[l.desired] + extra}</Chip>
}

/** 存储位置的观察状态：系统看到它现在怎样，触到保留空间时另加一个。brief：地方窄，只说又能访问了，不说接下来怎样。 */
export function ObservedChips({ l, now, brief }: { l: LocationInfo; now: number; brief?: boolean }) {
  const since = l.since && l.observed !== 'online' ? ` · 已 ${span(now - l.since)}` : ''
  return (
    <span className="row" style={{ gap: 6 }}>
      <Chip kind={OBSERVED_KIND[l.observed]}>{OBSERVED_LABEL[l.observed] + since}</Chip>
      {l.observed === 'offline' && l.reachable && <Chip kind="info">{brief ? '又能访问了' : autoBackSoon(l) ? `又能访问了，${autoBackSoon(l)}自动恢复` : '又能访问了，等你上线'}</Chip>}
      {reserveHit(l) && <Chip kind="warn">触到保留空间</Chip>}
    </span>
  )
}
