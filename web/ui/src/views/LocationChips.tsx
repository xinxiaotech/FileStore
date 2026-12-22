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

/** 离线的又能访问了：接下来会怎样。自动恢复没有成功过的、卡住了的要用户看看，不说成等着就行。 */
function ReachableChip({ l, brief }: { l: LocationInfo; brief?: boolean }) {
  const soon = autoBackSoon(l)
  if (l.autoBack?.stuck) return <Chip kind="warn">{brief ? '正在接入' : '正在接入，还没有回应'}</Chip>
  if (brief) return <Chip kind="info">又能访问了</Chip>
  if (soon && l.autoBack?.failed) return <Chip kind="warn">{`自动恢复没有成功，${soon}再试`}</Chip>
  return <Chip kind="info">{soon ? `又能访问了，${soon}自动恢复` : '又能访问了，等你上线'}</Chip>
}

/** 存储位置的观察状态：系统看到它现在怎样，触到保留空间时另加一个。brief：地方窄，只说又能访问了，不说接下来怎样。 */
export function ObservedChips({ l, now, brief }: { l: LocationInfo; now: number; brief?: boolean }) {
  const since = l.since && l.observed !== 'online' ? ` · 已 ${span(now - l.since)}` : ''
  return (
    <span className="row" style={{ gap: 6 }}>
      <Chip kind={OBSERVED_KIND[l.observed]}>{OBSERVED_LABEL[l.observed] + since}</Chip>
      {l.observed === 'offline' && l.reachable && <ReachableChip l={l} brief={brief} />}
      {reserveHit(l) && <Chip kind="warn">触到保留空间</Chip>}
    </span>
  )
}
