import { size, span } from '../format'
import { INTENT_LABEL, OBSERVATION_LABEL, reserveHit, usedPercent, type LocationInfo } from '../model/location'
import type { OverviewData } from '../model/overview'
import type { PageId } from '../model/shell'
import { Bar, Card, Chip, Kv, PageHead, Stat } from './parts'

export interface OverviewViewProps {
  data: OverviewData
  now: number
  onGo: (page: PageId) => void
  onUpload: () => void
  onAddLocation: () => void
  onBackup: () => void
}

function stateChip(l: LocationInfo, now: number) {
  if (l.intent === 'draining') return <Chip kind="info">{`排空${l.progress?.percent != null ? ` ${l.progress.percent}%` : ''}`}</Chip>
  if (l.observation === 'offline') return <Chip kind="bad">{`离线${l.since ? ` ${span(now - l.since)}` : ''}`}</Chip>
  if (l.observation === 'needs-action') return <Chip kind="warn">需要处理</Chip>
  if (reserveHit(l)) return <Chip kind="warn">在线 · 触到保留</Chip>
  return <Chip kind="ok">{OBSERVATION_LABEL[l.observation]}</Chip>
}

export function OverviewView({ data: d, now, onGo, onUpload, onAddLocation, onBackup }: OverviewViewProps) {
  const backupKind = d.metadata.lastBackup == null ? 'bad' : now - d.metadata.lastBackup > 3 * 24 * 3600_000 ? 'warn' : 'ok'
  return (
    <div className="fs">
      <PageHead title="概览" lead="这个文件系统的整体状态。存储位置离线时目录仍可浏览，只有副本都在离线的存储位置上的数据读不了。">
        <button type="button" className="btn primary" onClick={onUpload}>上传文件</button>
        <button type="button" className="btn" onClick={onAddLocation}>添加存储位置</button>
      </PageHead>
      <div className="stack">
        {d.quickStart && (
          <Card title="快速开始">
            <div className="row" style={{ gap: 10 }}>
              {d.quickStart.map((s, i) => (
                <Chip key={s.text} kind={s.done ? 'ok' : 'info'}>{`${'①②③④⑤'[i]} ${s.done ? '已' : ''}${s.text}`}</Chip>
              ))}
            </div>
            <p className="muted" style={{ marginTop: 10 }}>全部完成后这个清单自动收起。只有一个存储位置时，页面会提示文件只有一份副本。</p>
          </Card>
        )}
        <div className="grid4">
          <Stat label="存储位置在线" value={`${d.onlineLocationCount} / ${d.locationCount}`} chip={<Chip kind={d.onlineLocationCount < d.locationCount ? 'warn' : 'ok'}>{d.locationsNote}</Chip>} />
          <Stat label="可用空间" value={size(d.freeBytes)} chip={<Chip kind="mute">{`共 ${size(d.totalBytes)} · 已扣保留空间`}</Chip>} />
          <Stat label="只在缓存里的数据" value={size(d.cacheOnlyBytes)} chip={<Chip kind={d.cacheOnlyBytes ? 'warn' : 'ok'}>{d.cacheOnlyBytes ? '还没有持久副本' : '没有'}</Chip>} />
          <Stat label="放置未达成" value={`${d.unmetObjectCount.toLocaleString()} 个 object`} chip={<Chip kind={d.unmetObjectCount ? 'warn' : 'ok'}>{d.unmetNote}</Chip>} />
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
                <button type="button" className="btn small" onClick={() => onGo(a.action.page)}>{a.action.label}</button>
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
                  <Bar percent={usedPercent(l)} tone={l.observation === 'offline' ? 'off' : reserveHit(l) ? 'warn' : undefined} />
                  <div className="muted" style={{ marginTop: 4 }}>
                    {l.intent === 'draining' ? (l.progress?.label ?? INTENT_LABEL[l.intent]) : `已用 ${size(l.bytes)} / ${size(l.total)}`}
                  </div>
                </div>
                <div style={{ width: 120, textAlign: 'right' }}>{stateChip(l, now)}</div>
              </div>
            ))}
          </Card>
        </div>
        <div className="grid3">
          <Card title="后台任务">
            {d.tasks.length ? <Kv label={84} rows={d.tasks.map((t) => [t.label, t.value])} /> : <span className="muted">没有后台任务。</span>}
            <p style={{ marginBottom: 0 }}><a href="#tasks" onClick={(e) => { e.preventDefault(); onGo('tasks') }}>任务与维护 →</a></p>
          </Card>
          <Card title="元数据库">
            <Kv
              label={84}
              rows={[
                ['路径', <span className="mono" key="p">{d.metadata.path}</span>],
                ['大小', size(d.metadata.size)],
                ['上次备份', d.metadata.lastBackup == null ? <Chip kind="bad" key="b">从未备份</Chip> : <Chip kind={backupKind} key="b">{`${span(now - d.metadata.lastBackup)}前`}</Chip>],
                ['完整性', d.metadata.integrity],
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
                ['加速模式', <Chip kind={d.access.boost ? 'warn' : 'mute'} key="x">{d.access.boost ? '开启' : '关闭'}</Chip>],
              ]}
            />
          </Card>
        </div>
      </div>
    </div>
  )
}
