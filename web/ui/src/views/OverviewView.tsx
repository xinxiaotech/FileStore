import { useState } from 'react'
import { size, span } from '../format'
import { DESIRED_LABEL } from '../model/location'
import type { OverviewData } from '../model/overview'
import { snapshotLevel } from '../model/settings'
import type { PageId } from '../model/shell'
import { DesiredChip, ObservedChips } from './LocationChips'
import { MaintainTip } from './MaintainTip'
import { Card, Chip, InfoTip, Kv, PageHead, Pending, Stat } from './parts'
import { SpaceUse } from './SpaceUse'

/** “需要你处理”先列出几件。 */
const ATTENTION_SHOWN = 3

export interface OverviewViewProps {
  data: OverviewData
  now: number
  /** 去一个页面；locationId 是到存储位置页时要选中的那个。 */
  onGo: (page: PageId, locationId?: string) => void
  onUpload: () => void
  onAddLocation: () => void
  onBackup: () => void
}

const shortText = (count: number, unfillable: number) =>
  !count ? '没有' : !unfillable ? '等补齐' : unfillable === count ? '按现在的存储位置补不齐' : `其中 ${unfillable.toLocaleString()} 个按现在的存储位置补不齐`

/** 没有数出来：不当成零。 */
const uncounted = <Chip kind="warn">没有数出来</Chip>

export function OverviewView({ data: d, now, onGo, onUpload, onAddLocation, onBackup }: OverviewViewProps) {
  const lastBackup = d.metadata.backup?.last ?? null
  const snapshot = d.metadata.snapshot
  // 有近期的快照时，没有另外备份不算问题。
  const covered = snapshot != null && snapshotLevel(snapshot, now) === 'ok'
  const backupKind = lastBackup == null ? 'bad' : covered ? 'mute' : now - lastBackup > 3 * 24 * 3600_000 ? 'warn' : 'ok'
  const todo = <Pending state="未实现" />
  // 要紧的排在前面；多的先收起，下面的存储位置不用翻很久才看得到。
  const [allShown, setAllShown] = useState(false)
  const order = { bad: 0, warn: 1, info: 2 }
  const attention = [...d.attention].sort((a, b) => order[a.level] - order[b.level])
  const shown = allShown || attention.length <= ATTENTION_SHOWN + 1 ? attention : attention.slice(0, ATTENTION_SHOWN)
  return (
    <div className="fs">
      <PageHead title="概览" lead="这个文件系统的整体状态。存储位置离线时目录仍可浏览，只有副本都在离线的存储位置上的数据读不了。">
        <button type="button" className="btn primary" onClick={onUpload}>上传文件</button>
        <button type="button" className="btn" onClick={onAddLocation}>添加存储位置</button>
      </PageHead>
      <div className="stack">
        {d.quickStart && (
          <Card title="快速开始">
            <div className="stack" style={{ gap: 12 }}>
              {d.quickStart.map((s, i) => (
                <div key={s.text} className="row" style={{ alignItems: 'flex-start', flexWrap: 'nowrap', gap: 12 }}>
                  <Chip kind={s.done ? 'ok' : 'info'}>{`${'①②③④⑤'[i]} ${s.done ? '已完成' : '待完成'}`}</Chip>
                  <div style={{ flex: 1, minWidth: 0 }}>
                    <div>{s.text}</div>
                    {!s.done && s.detail && <div className="muted">{s.detail}</div>}
                  </div>
                  {!s.done && s.actions?.map((a) => <button key={a.label} type="button" className="btn small" onClick={() => onGo(a.page)}>{a.label}</button>)}
                </div>
              ))}
            </div>
            <p className="muted" style={{ marginTop: 10 }}>全部完成后这个清单自动收起。</p>
          </Card>
        )}
        <div className="stats">
          <Stat label="存储位置在线" value={`${d.onlineLocationCount} / ${d.locationCount}`} chip={<Chip kind={d.onlineLocationCount < d.locationCount ? 'warn' : 'ok'}>{d.locationsNote}</Chip>} />
          <Stat label="可用空间" value={size(d.freeBytes)} chip={<span className="muted">{`共 ${size(d.totalBytes)}${d.freeMinusReserve ? '，已扣保留空间' : ''}${d.locations.some((l) => l.sameDisk?.length) ? '，已知在同一块盘上的只算一次' : ''}`}</span>} />
          <Stat
            label={<>还没有持久副本的数据 <InfoTip label="什么是还没有持久副本的数据">已经存到盘上，但只在写缓存或备用存储位置里，还没复制成持久副本。复制完成后就不再算在这里。</InfoTip></>}
            value={d.cacheOnlyBytes == null ? '—' : size(d.cacheOnlyBytes)}
            chip={d.cacheOnlyBytes == null ? uncounted : <Chip kind={d.cacheOnlyBytes ? 'info' : 'ok'}>{d.cacheOnlyBytes ? (d.cacheOnlyAt ? `${d.cacheOnlyAt.join('、')} 上，等复制` : '等复制') : '没有'}{d.cacheOnlyAgo && ` · ${d.cacheOnlyAgo}数的`}</Chip>}
          />
          <Stat
            label={<>副本不足的 object <InfoTip label="什么是副本不足的 object">持久副本还没有放够的 object，按各文件自己的策略算。object 是存数据的单位：文件内容切成一段段（最大几 MiB），每段是一个 object，在几个存储位置上各放一份副本。补不齐的，要改持久副本要求，或者添加、启用存储位置。</InfoTip></>}
            value={d.shortObjectCount?.toLocaleString() ?? '—'}
            chip={d.shortObjectCount == null ? uncounted : <Chip kind={d.shortObjectCount ? 'warn' : 'ok'}>{d.shortObjectCount > 0 && d.shortBytes != null && `共 ${size(d.shortBytes)} · `}{shortText(d.shortObjectCount, d.unfillableObjectCount ?? 0)}{d.cacheOnlyAgo && ` · ${d.cacheOnlyAgo}数的`}</Chip>}
          />
        </div>
        <Card title="需要你处理" right={<span className="muted">{attention.length} 项</span>}>
          {attention.length === 0 && <p style={{ margin: 0 }}>没有需要处理的事。</p>}
          <div className="items">
            {shown.map((a) => (
              <div className="item" key={a.title}>
                <Chip kind={a.level}>{{ bad: '数据风险', warn: '需要处理', info: '提示' }[a.level]}</Chip>
                <div className="grow">
                  <div className="title">{a.title}</div>
                  <div className="desc">{a.detail}</div>
                </div>
                <button type="button" className="btn small" onClick={() => onGo(a.action.page, a.action.locationId)}>{a.action.label}</button>
              </div>
            ))}
          </div>
          {shown.length < attention.length && <p style={{ margin: '12px 0 0' }}><button type="button" className="btn small" onClick={() => setAllShown(true)}>{`显示其余 ${attention.length - shown.length} 项`}</button></p>}
        </Card>
        <Card title="存储位置" right={<a href="#locations" onClick={(e) => { e.preventDefault(); onGo('locations') }}>管理</a>}>
          {d.locations.length === 0 && <p style={{ margin: 0 }}>还没有存储位置。</p>}
          <div>
            {d.locations.map((l) => (
              <div className="loc-row" key={l.id}>
                <div>
                  <div className="row-title">{l.name}</div>
                  <div className="muted">{l.driver}</div>
                </div>
                <div>
                  <SpaceUse l={l} />
                  {l.desired === 'drained' && <div className="muted">{l.progress?.label ?? DESIRED_LABEL[l.desired]}</div>}
                </div>
                <div className="row" style={{ gap: 6 }}>
                  {l.desired !== 'enabled' && <DesiredChip l={l} />}
                  <ObservedChips l={l} now={now} brief />
                </div>
              </div>
            ))}
          </div>
        </Card>
        <div className="grid3">
          <Card title={<>后台任务 <MaintainTip /></>} foot={<button type="button" className="btn small" onClick={() => onGo('tasks')}>任务与维护</button>}>
            {d.tasks == null ? todo : d.tasks.length ? <Kv label={84} rows={d.tasks.map((t) => [t.label, t.value ?? <Pending state="未实现" key={t.label} />])} /> : <span className="muted">没有后台任务。</span>}
          </Card>
          <Card title="元数据库" foot={<button type="button" className="btn small" onClick={onBackup}>立即备份</button>}>
            <Kv
              label={84}
              rows={[
                ['路径', <span className="mono" key="p">{d.metadata.path}</span>],
                ['大小', size(d.metadata.size)],
                ['快照', !snapshot ? '读不到' : <Chip kind={snapshot.lastOk == null && d.locationCount === 0 ? 'mute' : snapshotLevel(snapshot, now)} key="s">{snapshot.lastOk == null ? '还没有' : `${span(Math.max(0, now - snapshot.lastOk))}前`}</Chip>],
                ['备份', !d.metadata.backup ? todo : lastBackup == null ? <Chip kind={covered || d.locationCount === 0 ? 'mute' : 'bad'} key="b">{covered ? '没有' : '从未备份'}</Chip> : <Chip kind={backupKind} key="b">{`${span(now - lastBackup)}前`}</Chip>],
                ['检查元数据库', d.metadata.integrity ?? todo],
              ]}
            />
          </Card>
          <Card title="访问方式" foot={<button type="button" className="btn small" onClick={() => onGo('mounts')}>管理</button>}>
            <Kv
              label={84}
              rows={[
                ['网页', d.access.web],
                ['WebDAV', d.access.webdav ? `已开启 · ${d.access.webdav}` : '未开启'],
                ['挂载', `${d.access.mountCount} 个，在 ${d.access.mountHost} 上`],
                ['加速模式', d.access.boost == null ? todo : <Chip kind={d.access.boost ? 'warn' : 'mute'} key="x">{d.access.boost ? '开启' : '关闭'}</Chip>],
              ]}
            />
          </Card>
        </div>
      </div>
    </div>
  )
}
