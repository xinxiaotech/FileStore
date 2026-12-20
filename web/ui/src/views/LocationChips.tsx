import { span } from '../format'
import { INTENT_LABEL, OBSERVATION_LABEL, reserveHit, type Intent, type LocationInfo, type Observation } from '../model/location'
import { Chip, type Kind } from './parts'

const INTENT_KIND: Record<Intent, Kind> = { pending: 'mute', enabled: 'ok', 'read-only': 'info', offline: 'mute', draining: 'info' }
const OBS_KIND: Record<Observation, Kind> = { online: 'ok', offline: 'bad', 'needs-action': 'warn', 'read-only': 'info', degraded: 'warn' }

/** 存储位置的意图：用户想要它怎样。 */
export function IntentChip({ l }: { l: LocationInfo }) {
  const p = l.progress?.percent
  return <Chip kind={INTENT_KIND[l.intent]}>{INTENT_LABEL[l.intent] + (l.intent === 'draining' && p != null ? ` ${p}%` : '')}</Chip>
}

/** 存储位置的观察状态：系统看到它现在怎样，触到保留空间时另加一个。 */
export function ObservationChips({ l, now }: { l: LocationInfo; now: number }) {
  const since = l.since && l.observation !== 'online' ? ` · 已 ${span(now - l.since)}` : ''
  return (
    <span className="row" style={{ gap: 6 }}>
      <Chip kind={OBS_KIND[l.observation]}>{OBSERVATION_LABEL[l.observation] + since}</Chip>
      {reserveHit(l) && <Chip kind="warn">触到保留空间</Chip>}
    </span>
  )
}
