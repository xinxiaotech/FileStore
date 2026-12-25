import { countedAgo, dateTime, savedText, size, span } from '../format'
import {
  ACTION_LABEL,
  actionsOf,
  drainDone,
  drainOfflineText,
  drainProtectedText,
  drainStuckByNaming,
  drainUnplacedText,
  drainUnreachableText,
  indexMemoryText,
  RESERVE_LAYER_LABEL,
  autoOnlineText,
  checkEveryText,
  writeBlock,
  type LocationAction,
  type LocationInfo,
} from '../model/location'
import { leftText } from '../model/encryption'
import { reserveText } from '../model/units'
import { clauseText } from './clause'
import type { WaitingAt } from '../model/waiting'
import { DesiredChip, ObservedChips } from './LocationChips'
import { PendingHere } from './PendingDelete'
import { MergeHere, SegmentsHere, SpaceUse, spaceNote } from './SpaceUse'
import { BenchmarkSection } from './Benchmark'
import { Bar, Card, Chip, HoverTip, InfoTip, Note, Pending, TagChip } from './parts'
import { WaitingHere } from './WaitingView'

function Tags({ tags }: { tags: Record<string, string> }) {
  const e = Object.entries(tags)
  if (!e.length) return <span className="muted">没有标签</span>
  return (
    <span className="row" style={{ gap: 6 }}>
      {e.map(([k, v]) => (
        <TagChip key={k} k={k} v={v} />
      ))}
    </span>
  )
}

export interface LocationsViewProps {
  locations: LocationInfo[]
  selectedId?: string
  /** 当前时间（毫秒）；由调用方传入，视图不读时钟。 */
  now: number
  onSelect: (id: string) => void
  onAction: (action: LocationAction, l: LocationInfo) => void
  onAdd: () => void
  /** 点详情里匹配的副本要求：到放置策略页，选中这个副本要求。 */
  onOpenRequirement: (name: string) => void
  /** 到放置策略页，改掉点名它的设置。 */
  onOpenPolicy: () => void
  /** 到这个存储位置的段文件页。 */
  onOpenSegments: (l: LocationInfo) => void
  /** 宽限期（毫秒），和是不是在恢复后保护期间（不删除任何文件）。 */
  graceMs: number
  held?: boolean
  /** 不等宽限期，现在就删这个存储位置上等着删除的旧数据（对话框由调用方弹出）。 */
  onDeleteNow: (l: LocationInfo) => void
  /** 等存储位置上线才能删的副本；没有时是空的。 */
  waiting?: WaitingAt[]
  /** 不等了，直接删（对话框由调用方弹出）。 */
  onDeleteWaiting: (w: WaitingAt) => void
}

export function LocationsView(p: LocationsViewProps) {
  const selected = p.locations.find((l) => l.id === p.selectedId)
  const ago = countedAgo(p.locations[0]?.countedAt, p.now)
  return (
    <div className="fs">
      <header className="page-head">
        <div>
          <h1>存储位置</h1>
          <p className="lead">
            一块盘、一个分区或一个网盘。期望状态是你想让它怎样，观察状态是系统看到的实际情况；能否写入取决于两者。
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
              <table className="narrow">
                <thead>
                  <tr>
                    <th>名称 · 驱动 · 标签</th>
                    <th>期望状态 <InfoTip label="期望状态">你想让它怎样：启用、只读、下线、排空。由你设定。</InfoTip></th>
                    <th>观察状态 <InfoTip label="观察状态">系统看到它实际怎样：在线、离线、需要处理、降级、设备只读。由系统判断。</InfoTip></th>
                    <th>空间 <InfoTip label="空间">“这里存了”是 FileStore 在这里的数据，压缩之后的大小。“其他占用”是这块盘上别的东西。“删掉了、还占着”只有用段文件的存储位置有，合并之后腾出来。</InfoTip></th>
                    <th className="num">唯一副本 <InfoTip label="唯一副本" align="right">只在这里有、别处没有副本的数据。这里坏了或被移除，这些数据就没了。</InfoTip></th>
                  </tr>
                </thead>
                <tbody>
                  {p.locations.map((l) => (
                    <tr key={l.id} className={'pick' + (l.id === p.selectedId ? ' selected' : '')} onClick={() => p.onSelect(l.id)}>
                      <td>
                        <button type="button" className="row-title row-pick" aria-label={`${l.name} 的详情`} aria-pressed={l.id === p.selectedId} onClick={(e) => { e.stopPropagation(); p.onSelect(l.id) }}>{l.name}</button>
                        <div className="row" style={{ gap: 6, marginTop: 4 }}>
                          <span className="muted">{l.driver}</span>
                          {l.encrypted && <Chip kind="mute">加密</Chip>}
                          <Tags tags={l.tags} />
                        </div>
                      </td>
                      <td data-label="期望状态"><DesiredChip l={l} /></td>
                      <td data-label="观察状态"><ObservedChips l={l} now={p.now} /></td>
                      <td data-label="空间">
                        <div>
                          <SpaceUse l={l} />
                          {l.merge != null && l.merge.damaged > 0 && l.observed !== 'offline' && <div style={{ marginTop: 4 }}><Chip kind="bad">{`${l.merge.damaged.toLocaleString()} 个段文件有坏的地方`}</Chip></div>}
                          {l.pendingDelete && <div className="muted" style={{ marginTop: 4 }}>{`另有 ${l.pendingDelete.count.toLocaleString()} 份旧数据等待删除${l.pendingDelete.problem ? '，有的删不掉' : ''}`}</div>}
                        </div>
                      </td>
                      <td className="num" data-label="唯一副本">{l.onlyCopyBytes > 0 ? size(l.onlyCopyBytes) : <span className="muted">0 B</span>}</td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
            {ago && <p className="muted" style={{ margin: '10px 0 0' }}>{`副本很多，份数和大小隔一会儿才重新数一次：现在显示的是 ${ago}的。`}</p>}
          </Card>
          {selected ? <LocationDetail l={selected} waiting={p.waiting?.find((w) => w.locationId === selected.id)} onDeleteWaiting={p.onDeleteWaiting} graceMs={p.graceMs} held={p.held} onDeleteNow={p.onDeleteNow} onOpenSegments={p.onOpenSegments} now={p.now} onAction={p.onAction} onOpenRequirement={p.onOpenRequirement} onOpenPolicy={p.onOpenPolicy} /> : <p className="muted" style={{ margin: 0 }}>点一个存储位置，查看它的详情和可以做的操作。</p>}
        </div>
      )}
    </div>
  )
}

function LocationDetail({ l, now, waiting, onAction, onOpenRequirement, onOpenPolicy, onDeleteWaiting, graceMs, held, onDeleteNow, onOpenSegments }: { l: LocationInfo; now: number; waiting?: WaitingAt } & Pick<LocationsViewProps, 'onAction' | 'onOpenRequirement' | 'onOpenPolicy' | 'onDeleteWaiting' | 'graceMs' | 'held' | 'onDeleteNow' | 'onOpenSegments'>) {
  const why = writeBlock(l)
  const unique = l.onlyCopyBytes > 0
  const ago = countedAgo(l.countedAt, now)
  const saved = l.contentBytes != null && savedText(l.contentBytes, l.bytes)
  return (
    <Card title={`${l.name} 的详情`} right={<ObservedChips l={l} now={now} />}>
      <div className="stack">
        {why && (drainDone(l) && !l.namedBy?.length ? <Note kind="info">{why}</Note> : <Note kind={l.observed === 'offline' ? 'bad' : 'warn'}>
            <b>{drainDone(l) ? '还不能移除：' : l.observed === 'offline' || l.observed === 'confirming' || l.observed === 'needs-action' ? '现在读写不了：' : '为什么现在不能写入：'}</b>
            {why}
          </Note>)}
        {l.progress && (
          <div>
            <div className="label">进度</div>
            {l.progress.percent != null && <Bar percent={l.progress.percent} label="已完成" />}
            <div className="muted" style={{ marginTop: 6 }}>{l.progress.label}</div>
            {l.desired === 'drained' && drainOfflineText(l) && <Note kind="warn">{drainOfflineText(l)}</Note>}
            {drainUnplacedText(l) && (
              <Note kind="warn">
                {drainUnplacedText(l)}
                {drainStuckByNaming(l) && <div style={{ marginTop: 8 }}><button type="button" className="btn small" onClick={onOpenPolicy}>到放置策略页</button></div>}
              </Note>
            )}
            {drainUnreachableText(l) && <Note kind="warn">{drainUnreachableText(l)}</Note>}
            {drainProtectedText(l) && <Note kind="warn">{drainProtectedText(l)}</Note>}
          </div>
        )}
        <div className="row">
          {actionsOf(l).map((a) => (
            <button
              key={a}
              type="button"
              className={'btn' + (a === 'online' || a === 'enable' || a === 'resolve' || (a === 'remove' && drainDone(l) && !l.namedBy?.length && !l.pendingDelete) ? ' primary' : a === 'remove' || a === 'force-remove' ? ' danger' : '')}
              onClick={() => onAction(a, l)}
            >
              {ACTION_LABEL[a]}
            </button>
          ))}
        </div>
      </div>
      <div className="split sep" style={{ marginTop: 16, paddingTop: 20 }}>
        <div className="stack">
          <dl className="kv">
            <dt>名称</dt>
            <dd className="row">{l.name}<button type="button" className="btn small" onClick={() => onAction('rename', l)}>改名</button></dd>
            <dt>标签</dt>
            <dd className="row"><Tags tags={l.tags} /><button type="button" className="btn small" onClick={() => onAction('edit-tags', l)}>编辑</button></dd>
            <dt>存储位置 ID</dt><dd className="mono">{l.id}</dd>
            <dt>驱动</dt><dd>{l.driver}</dd>
            <dt>加密</dt>
            <dd>
              {l.encrypted == null ? <Pending state="未实现" /> : (
                <>
                  <span className="row">{l.encrypted ? '加密' : '不加密'}<button type="button" className="btn small" aria-label={`${l.encrypted ? '停用' : '启用'}“${l.name}”的加密`} onClick={() => onAction('toggle-encryption', l)}>{l.encrypted ? '停用' : '启用'}</button></span>
                  {l.encryptionLeft ? <span className="muted" style={{ display: 'block', marginTop: 4 }}>{leftText({ encrypted: l.encrypted, leftCount: l.encryptionLeft })}，在后台进行。</span> : null}
                </>
              )}
            </dd>
            <dt>保留空间</dt>
            <dd className="row">
              {l.reserveFrom == null ? <Pending state="未实现" /> : <>{l.reserve == null ? (l.reserveShareUnknown ? '总空间不知道，暂按 0 算' : '不保留') : l.reserveShareUnknown ? `${size(l.reserve)}（总空间不知道，比例暂不算）` : size(l.reserve)}<span className="muted">{RESERVE_LAYER_LABEL[l.reserveFrom]}{l.reserveFrom === 'location' && l.reserveSetting?.percent != null ? `：${reserveText(l.reserveSetting)}` : ''}</span><button type="button" className="btn small" onClick={() => onAction('set-reserve', l)}>设置</button></>}
            </dd>
            <dt>定期检查</dt>
            <dd>
              {l.checkEvery == null || l.checkEveryFrom == null ? <Pending state="未实现" /> : (
                <>
                  <span className="row">{checkEveryText(l.checkEvery)}<span className="muted">{RESERVE_LAYER_LABEL[l.checkEveryFrom]}</span><button type="button" className="btn small" onClick={() => onAction('set-check-every', l)}>设置</button></span>
                  {l.checkEvery === 'off' && <span className="muted" style={{ display: 'block', marginTop: 4 }}>这里长期不读的数据坏了不会被发现，只有读到或手动检查时才发现。</span>}
                </>
              )}
            </dd>
            <dt>离线后自动上线</dt>
            <dd>
              {l.autoOnline == null ? <Pending state="未实现" /> : (
                <>
                  <span className="row">{l.autoOnline ? '开' : '关'}<button type="button" className="btn small" aria-label={`${l.autoOnline ? '关掉' : '打开'}“${l.name}”的自动上线`} onClick={() => onAction('toggle-auto-online', l)}>{l.autoOnline ? '关掉' : '打开'}</button></span>
                  <span className="muted" style={{ display: 'block', marginTop: 4 }}>{autoOnlineText(l.autoOnline)}</span>
                </>
              )}
            </dd>
            <dt>匹配的副本要求</dt>
            <dd>
              {l.matched == null ? <Pending state="未实现" /> : l.matched.length ? (
                <span className="row" style={{ gap: 4 }}>
                  {l.matched.map((m, i) => (
                    <span key={m.name}>
                      <HoverTip tip={m.clauses.map((c, j) => <div key={j}>{m.hit.includes(j) ? <b>{clauseText(c)}（匹配这里）</b> : clauseText(c)}</div>)}>
                        {(tipId) => <a href="#policy" aria-describedby={tipId} onClick={(e) => { e.preventDefault(); onOpenRequirement(m.name) }}>{m.name}</a>}
                      </HoverTip>
                      {i < (l.matched?.length ?? 0) - 1 && '、'}
                    </span>
                  ))}
                </span>
              ) : <span className="muted">没有副本要求匹配到它</span>}
              {l.matched != null && l.matched.length > 0 && l.desired === 'drained' && !drainDone(l) && <div className="muted">排空中：这里的副本不再算满足这些条目，不会往这里放新副本。</div>}
            </dd>
          </dl>
        </div>
        <div className="stack">
          <div>
            <div className="label">空间</div>
            <SpaceUse l={l} />
            <div className="muted" style={{ marginTop: 6 }}>
              {`${l.objectCount.toLocaleString()} 个 object`}{saved && `，${saved}`}{ago && `（${ago}数的）`}。{spaceNote(l)}
            </div>
            {indexMemoryText(l) && <div className="muted" style={{ marginTop: 6 }}>{indexMemoryText(l)}</div>}
          </div>
          <MergeHere l={l} onMerge={() => onAction('merge', l)} />
          <SegmentsHere l={l} onOpen={() => onOpenSegments(l)} />
          {l.pendingDelete && <PendingHere pending={l.pendingDelete} offline={l.observed === 'offline'} graceMs={graceMs} held={held ?? false} now={now} onDeleteNow={() => onDeleteNow(l)} />}
          <div>
            <div className="label">唯一副本（这里不可用时读不到{ago && `；${ago}数的`}）</div>
            {unique ? (
              <Chip kind="bad">{size(l.onlyCopyBytes) + (l.onlyCopyFileCount == null ? '' : ` · ${l.onlyCopyFileCount.toLocaleString()} 个文件`)}</Chip>
            ) : (
              <Chip kind="ok">没有，别处都有副本</Chip>
            )}
          </div>
          {waiting && <WaitingHere w={waiting} onDrop={() => onDeleteWaiting(waiting)} />}
          {l.fallbackReplicaCount != null && l.fallbackReplicaCount > 0 && (
            <div>
              <div className="label">备用副本（凑不够保底份数时临时放在这里）</div>
              <Chip kind="info">{`${l.fallbackReplicaCount.toLocaleString()} 份 · ${size(l.fallbackReplicaBytes ?? 0)}`}</Chip>
              <div className="muted" style={{ marginTop: 6 }}>持久副本补齐之后，这些副本由淘汰去掉；文件详情里写着各自为什么放在这里。</div>
            </div>
          )}
          <BenchmarkSection l={l} now={now} onAction={onAction} />
          <dl className="kv">
            <dt>最近错误</dt>
            <dd>{l.lastError ? <span>{l.lastError}{(l.lastErrorAt != null || l.lastErrorResolved) && <span className="muted">{l.lastErrorAt != null ? ` · ${span(Math.max(0, now - l.lastErrorAt))}前` : ''}{l.lastErrorResolved ? ' · 之后的操作已经成功' : ''}</span>}</span> : <span className="muted">没有</span>}</dd>
            <dt>进行中的任务</dt>
            <dd>{l.tasks == null ? <Pending state="未实现" /> : l.tasks.length ? l.tasks.map((t) => <div key={t}>{t}</div>) : <span className="muted">没有</span>}</dd>
            <dt>状态历史</dt>
            <dd>
              {l.history == null ? <Pending state="未实现" /> : l.history.length ? (
              <table style={{ minWidth: 0 }}>
                <tbody>
                  {l.history.map((h) => (
                    <tr key={h.at}>
                      <td className="muted" style={{ width: 110 }}>{dateTime(h.at)}</td>
                      <td>{h.text}</td>
                    </tr>
                  ))}
                </tbody>
              </table>
            ) : (
              <span className="muted">没有变化记录</span>
            )}
            </dd>
          </dl>
        </div>
      </div>
    </Card>
  )
}
