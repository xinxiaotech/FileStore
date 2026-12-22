import { size, span } from '../format'
import { DESIRED_LABEL, reserveHit, spaceText, usedPercent } from '../model/location'
import type { OverviewData } from '../model/overview'
import { snapshotLevel } from '../model/settings'
import type { PageId } from '../model/shell'
import { DesiredChip, ObservedChips } from './LocationChips'
import { Bar, Card, Chip, InfoTip, Kv, PageHead, Pending, Stat } from './parts'

export interface OverviewViewProps {
  data: OverviewData
  now: number
  /** 去一个页面；locationId 是到存储位置页时要选中的那个。 */
  onGo: (page: PageId, locationId?: string) => void
  onUpload: () => void
  onAddLocation: () => void
  onBackup: () => void
}

export function OverviewView({ data: d, now, onGo, onUpload, onAddLocation, onBackup }: OverviewViewProps) {
  const lastBackup = d.metadata.backup?.last ?? null
  const snapshot = d.metadata.snapshot
  // 有近期的快照时，没有另外备份不算问题。
  const covered = snapshot != null && snapshotLevel(snapshot, now) === 'ok'
  const backupKind = lastBackup == null ? 'bad' : covered ? 'mute' : now - lastBackup > 3 * 24 * 3600_000 ? 'warn' : 'ok'
  const todo = <Pending state="未实现" />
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
        <div className="grid4">
          <Stat label="存储位置在线" value={`${d.onlineLocationCount} / ${d.locationCount}`} chip={<Chip kind={d.onlineLocationCount < d.locationCount ? 'warn' : 'ok'}>{d.locationsNote}</Chip>} />
          <Stat label="可用空间" value={size(d.freeBytes)} chip={<Chip kind="mute">{`共 ${size(d.totalBytes)}${d.freeMinusReserve ? ' · 已扣保留空间' : ''}`}</Chip>} />
          <Stat
            label={<>还没有持久副本的数据 <InfoTip label="什么是还没有持久副本的数据">已经存到盘上，但只在写缓存或备用存储位置里，还没复制到预期位置。复制完成后就不再算在这里。</InfoTip></>}
            value={size(d.cacheOnlyBytes)}
            chip={<Chip kind={d.cacheOnlyBytes ? 'info' : 'ok'}>{d.cacheOnlyBytes ? (d.cacheOnlyAt ? `${d.cacheOnlyAt.join('、')} 上，等复制` : '等复制') : '没有'}{d.cacheOnlyAgo && ` · ${d.cacheOnlyAgo}数的`}</Chip>}
          />
          <Stat label="放置未达成的 object" value={d.unmet ? d.unmet.objectCount.toLocaleString() : '—'} chip={d.unmet ? <Chip kind={d.unmet.objectCount ? 'warn' : 'ok'}>{d.unmet.note}</Chip> : todo} />
        </div>
        <div className="grid2">
          <Card title="需要你处理" right={<span className="muted">{d.attention.length} 项</span>}>
            {d.attention.length === 0 && <p style={{ margin: 0 }}>没有需要处理的事。</p>}
            {d.attention.map((a) => (
              <div className="item" key={a.title}>
                <Chip kind={a.level === 'info' ? 'info' : a.level}>{{ bad: '数据风险', warn: '需要处理', info: '提示' }[a.level]}</Chip>
                <div className="grow">
                  <div className="title">{a.title}</div>
                  <div className="desc">{a.detail}</div>
                </div>
                <button type="button" className="btn small" onClick={() => onGo(a.action.page, a.action.locationId)}>{a.action.label}</button>
              </div>
            ))}
          </Card>
          <Card title="存储位置" right={<a href="#locations" onClick={(e) => { e.preventDefault(); onGo('locations') }}>管理</a>}>
            {d.locations.map((l) => (
              <div className="item" key={l.id} style={{ alignItems: 'center' }}>
                <div className="grow">
                  <div className="title">{l.name}</div>
                  <div className="muted">{l.driver}</div>
                </div>
                <div style={{ width: 120 }}>
                  <Bar percent={usedPercent(l)} tone={l.observed === 'offline' ? 'off' : reserveHit(l) ? 'warn' : undefined} />
                  <div className="muted" style={{ marginTop: 4 }}>
                    {l.desired === 'drained' ? (l.progress?.label ?? DESIRED_LABEL[l.desired]) : spaceText(l)}
                  </div>
                </div>
                <div className="stack" style={{ width: 130, gap: 4, alignItems: 'flex-end', textAlign: 'right' }}>
                  {l.desired !== 'enabled' && <DesiredChip l={l} />}
                  <ObservedChips l={l} now={now} brief />
                </div>
              </div>
            ))}
          </Card>
        </div>
        <div className="grid3">
          <Card title="后台任务">
            {d.tasks == null ? todo : d.tasks.length ? <Kv label={84} rows={d.tasks.map((t) => [t.label, t.value ?? <Pending state="未实现" key={t.label} />])} /> : <span className="muted">没有后台任务。</span>}
            <p style={{ marginBottom: 0 }}><a href="#tasks" onClick={(e) => { e.preventDefault(); onGo('tasks') }}>任务与维护 →</a></p>
          </Card>
          <Card title="元数据库">
            <Kv
              label={84}
              rows={[
                ['路径', <span className="mono" key="p">{d.metadata.path}</span>],
                ['大小', size(d.metadata.size)],
                ['快照', !snapshot ? '读不到' : <Chip kind={snapshot.lastOk == null && d.locationCount === 0 ? 'mute' : snapshotLevel(snapshot, now)} key="s">{snapshot.lastOk == null ? '还没有' : `${span(Math.max(0, now - snapshot.lastOk))}前`}</Chip>],
                ['另外备份', !d.metadata.backup ? todo : lastBackup == null ? <Chip kind={covered || d.locationCount === 0 ? 'mute' : 'bad'} key="b">{covered ? '没有' : '从未备份'}</Chip> : <Chip kind={backupKind} key="b">{`${span(now - lastBackup)}前`}</Chip>],
                ['数据库自检', d.metadata.integrity ?? todo],
              ]}
            />
            <p style={{ marginBottom: 0 }}><button type="button" className="btn small" onClick={onBackup}>立即备份</button></p>
          </Card>
          <Card title="访问方式">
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
