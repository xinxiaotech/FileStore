import { size, span } from '../format'
import {
  ACTION_LABEL,
  INTENT_LABEL,
  OBSERVATION_LABEL,
  actionsOf,
  reserveHit,
  writeBlock,
  type Intent,
  type LocationAction,
  type LocationInfo,
  type Observation,
} from '../model/location'
import { Bar, Card, Chip, Note, type Kind } from './parts'

const INTENT_KIND: Record<Intent, Kind> = { pending: 'mute', enabled: 'ok', 'read-only': 'info', offline: 'mute', draining: 'info' }
const OBS_KIND: Record<Observation, Kind> = { online: 'ok', offline: 'bad', 'needs-action': 'warn', 'read-only': 'info', degraded: 'warn' }

function Tags({ tags }: { tags: Record<string, string> }) {
  const e = Object.entries(tags)
  if (!e.length) return <span className="muted">没有标签</span>
  return (
    <span className="row" style={{ gap: 6 }}>
      {e.map(([k, v]) => (
        <Chip key={k} kind="mute">{`${k}=${v}`}</Chip>
      ))}
    </span>
  )
}

function IntentChip({ l }: { l: LocationInfo }) {
  const p = l.progress?.percent
  return <Chip kind={INTENT_KIND[l.intent]}>{INTENT_LABEL[l.intent] + (l.intent === 'draining' && p != null ? ` ${p}%` : '')}</Chip>
}

function ObservationChips({ l, now }: { l: LocationInfo; now: number }) {
  const since = l.since && l.observation !== 'online' ? ` ${span(now - l.since)}` : ''
  return (
    <span className="row" style={{ gap: 6 }}>
      <Chip kind={OBS_KIND[l.observation]}>{OBSERVATION_LABEL[l.observation] + since}</Chip>
      {reserveHit(l) && <Chip kind="warn">触到保留空间</Chip>}
    </span>
  )
}

function usedPercent(l: LocationInfo): number {
  return l.total && l.free != null ? (1 - l.free / l.total) * 100 : 0
}

export interface LocationsViewProps {
  locations: LocationInfo[]
  selectedId?: string
  /** 当前时间（毫秒）；由调用方传入，视图不读时钟。 */
  now: number
  onSelect: (id: string) => void
  onAction: (action: LocationAction, l: LocationInfo) => void
  onAdd: () => void
}

export function LocationsView(p: LocationsViewProps) {
  const selected = p.locations.find((l) => l.id === p.selectedId)
  return (
    <div className="fs">
      <header className="page-head">
        <div>
          <h1>存储位置</h1>
          <p className="lead">
            一块盘、一个分区或一个网盘。意图是你想让它怎样，观察是系统看到的实际情况；能否写入取决于两者。
          </p>
        </div>
        <button type="button" className="btn primary" onClick={p.onAdd}>添加存储位置</button>
      </header>
      {p.locations.length === 0 ? (
        <Card>
          <p style={{ margin: 0 }}>还没有存储位置。添加一块盘或一个网盘后，文件才有地方存放。</p>
        </Card>
      ) : (
        <div className="stack">
          <Card>
            <div className="table-wrap">
              <table>
                <thead>
                  <tr>
                    <th>名称 · 驱动 · 标签</th>
                    <th>意图</th>
                    <th>观察</th>
                    <th>空间</th>
                    <th>唯一副本</th>
                    <th />
                  </tr>
                </thead>
                <tbody>
                  {p.locations.map((l) => (
                    <tr key={l.id} className={l.id === p.selectedId ? 'selected' : ''}>
                      <td>
                        <div className="row-title">{l.name}</div>
                        <div className="muted">
                          {l.driver} · {Object.keys(l.tags).length ? Object.entries(l.tags).map(([k, v]) => `${k}=${v}`).join(' ') : '尚无标签'}
                        </div>
                      </td>
                      <td><IntentChip l={l} /></td>
                      <td><ObservationChips l={l} now={p.now} /></td>
                      <td>
                        <div className="muted" style={{ marginBottom: 4 }}>{size(l.free)} 空 / {size(l.total)}</div>
                        <Bar percent={usedPercent(l)} tone={l.observation === 'offline' ? 'off' : reserveHit(l) ? 'warn' : undefined} />
                      </td>
                      <td>{l.uniqueBytes > 0 ? size(l.uniqueBytes) : <span className="muted">0 B</span>}</td>
                      <td>
                        <button type="button" className="btn small" aria-label={`${l.name} 的详情`} onClick={() => p.onSelect(l.id)}>详情</button>
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          </Card>
          {selected && <LocationDetail l={selected} now={p.now} onAction={p.onAction} />}
        </div>
      )}
    </div>
  )
}

function LocationDetail({ l, now, onAction }: { l: LocationInfo; now: number; onAction: LocationsViewProps['onAction'] }) {
  const why = writeBlock(l)
  const unique = l.uniqueBytes > 0
  return (
    <div className="cols">
      <Card title={`${l.name} 的详情`} right={<ObservationChips l={l} now={now} />}>
        <div className="stack" style={{ gap: 16 }}>
          {why && <Note kind={l.observation === 'offline' ? 'bad' : 'warn'}>
              <b>为什么现在不能写入：</b>
              {why}
            </Note>}
          <dl className="kv">
            <dt>名称</dt>
            <dd className="row">{l.name}<button type="button" className="btn small" onClick={() => onAction('rename', l)}>改名</button></dd>
            <dt>标签</dt>
            <dd className="row"><Tags tags={l.tags} /><button type="button" className="btn small" onClick={() => onAction('edit-tags', l)}>编辑</button></dd>
            <dt>location_id</dt><dd className="mono">{l.id}</dd>
            <dt>驱动</dt><dd>{l.driver}</dd>
            <dt>保留空间</dt>
            <dd className="row">{l.reserve == null ? '沿用全局' : size(l.reserve)}<button type="button" className="btn small" onClick={() => onAction('set-reserve', l)}>设置</button></dd>
            <dt>匹配的要求</dt>
            <dd>{l.matched.length ? l.matched.join('；') : <span className="muted">没有要求匹配到它</span>}</dd>
          </dl>
          <div>
            <div className="label">容量</div>
            <Bar percent={usedPercent(l)} tone={l.observation === 'offline' ? 'off' : reserveHit(l) ? 'warn' : undefined} />
            <div className="muted" style={{ marginTop: 6 }}>
              {l.observation === 'offline' ? '最后一次所见：' : ''}已用 {size(l.bytes)} / {size(l.total)} · {l.objects.toLocaleString()} 个对象
            </div>
          </div>
          {l.progress && (
            <div>
              <div className="label">进度</div>
              {l.progress.percent != null && <Bar percent={l.progress.percent} />}
              <div className="muted" style={{ marginTop: 6 }}>{l.progress.label}</div>
            </div>
          )}
          <div className="row">
            {actionsOf(l).map((a) => (
              <button
                key={a}
                type="button"
                className={'btn' + (a === 'online' || a === 'enable' ? ' primary' : a === 'remove' ? ' danger' : '')}
                onClick={() => onAction(a, l)}
              >
                {ACTION_LABEL[a]}
              </button>
            ))}
          </div>
        </div>
      </Card>
      <Card>
        <div className="stack" style={{ gap: 16 }}>
          <div>
            <div className="label">唯一副本（这里不可用时读不到）</div>
            {unique ? (
              <Chip kind="bad">{`${size(l.uniqueBytes)} · ${l.uniqueFiles.toLocaleString()} 个文件`}</Chip>
            ) : (
              <Chip kind="ok">没有，别处都有副本</Chip>
            )}
          </div>
          <div>
            <div className="label">状态历史</div>
            {l.history.length ? (
              <table style={{ minWidth: 0 }}>
                <tbody>
                  {l.history.map((h) => (
                    <tr key={h.at}>
                      <td className="muted" style={{ width: 110 }}>{new Date(h.at).toISOString().slice(5, 16).replace('T', ' ')}</td>
                      <td>{h.text}</td>
                    </tr>
                  ))}
                </tbody>
              </table>
            ) : (
              <span className="muted">没有变化记录</span>
            )}
          </div>
          <div>
            <div className="label">进行中的任务</div>
            {l.tasks.length ? l.tasks.map((t) => <div key={t}>{t}</div>) : <span className="muted">没有</span>}
          </div>
          <div>
            <div className="label">最近错误</div>
            {l.lastError ? <span>{l.lastError}</span> : <span className="muted">没有</span>}
          </div>
        </div>
      </Card>
    </div>
  )
}
