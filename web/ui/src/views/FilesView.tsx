import type { ReactNode } from 'react'
import { date, size } from '../format'
import type { FileDetail, FileEntry, FileFilter, FileTag, Health, OfflineNotice } from '../model/files'
import { Card, Chip, Kv, Note, PageHead, Pending, TagChip, type Kind } from './parts'

function health(h: Health): { kind: Kind; text: string } {
  switch (h.state) {
    case 'ok': return h.unavailable ? { kind: 'warn', text: `${h.have} / ${h.need} 份 · ${h.unavailable} 份暂不可用` } : { kind: 'ok', text: `${h.have} / ${h.need} 份` }
    case 'partial': return { kind: 'warn', text: `${h.have} / ${h.need} 份${h.repairing ? ' · 补齐中' : ''}` }
    case 'unreadable': return { kind: 'bad', text: '暂不可读 · 存储位置离线' }
    case 'undecodable': return { kind: 'bad', text: '有内容解不开' }
    case 'partly-unreadable': return { kind: 'bad', text: '部分暂不可读' }
    case 'cache-only': return { kind: 'warn', text: '还没有持久副本' }
    case 'unmet-dir': return { kind: 'warn', text: '部分未达成' }
    case 'offline-dir': return { kind: 'bad', text: '含离线数据' }
  }
}

function KindIcon({ kind }: { kind: 'dir' | 'file' }) {
  return (
    <svg className="ico" width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" strokeLinejoin="round" aria-label={kind === 'dir' ? '目录' : '文件'} role="img">
      <path d={kind === 'dir' ? 'M3 6a2 2 0 012-2h4l2 2h8a2 2 0 012 2v9a2 2 0 01-2 2H5a2 2 0 01-2-2z' : 'M6 3h8l5 5v13H6zM14 3v5h5'} />
    </svg>
  )
}


export interface FilesViewProps {
  /** 路径各段；最后一段是当前目录。 */
  path: string[]
  entries: FileEntry[]
  selected?: string
  detail?: FileDetail
  offline?: OfflineNotice
  /** 打开完整详情页（含存储结构）。 */
  onOpenDetail?: () => void
  /** 进入所选目录（双击或回车）。 */
  onEnter?: (name: string) => void
  onOpenDir: (pathIndex: number) => void
  onSelect: (name: string) => void
  /** 列表的筛选：按名字搜索、只看有问题的。entries 是筛选之后的。 */
  filter: FileFilter
  onFilter: (f: FileFilter) => void
  /** 目录还没读到或读取失败时，代替列表显示的内容（读取中、读取失败）；路径和页头照常显示，可以走到别的目录。 */
  placeholder?: ReactNode
  /** 上传队列（UploadPanel），放在页头下面；没有上传时不给。 */
  uploads?: ReactNode
  /** rules：打开目录的新文件规则。 */
  onAction: (action: 'download' | 'rename' | 'move' | 'tags' | 'rules' | 'delete' | 'mkdir' | 'upload', name?: string) => void
}

export function FilesView(p: FilesViewProps) {
  const selectedDir = p.entries.find((e) => e.name === p.selected && e.kind === 'dir')
  // 后端还没有副本状况时，在表头标一次“未实现”，不在每一行里标。
  // 副本状况后端还没有时在表头标出来：文件的没有就整列标；只有目录的没有（目录里有没有未达成、离线的数据）就只标目录的汇总。
  const noFileHealth = p.entries.some((e) => e.kind === 'file' && !e.health)
  const noDirHealth = p.entries.some((e) => e.kind === 'dir' && !e.health)
  return (
    <div className="fs">
      <PageHead title="文件" lead="浏览、上传、下载和管理文件。存储位置离线时，名字、大小和属性照常可看，只在那里的内容读不了，显示成灰色。">
        <button type="button" className="btn" onClick={() => p.onAction('mkdir')}>新建目录</button>
        <button type="button" className="btn primary" onClick={() => p.onAction('upload')}>上传</button>
      </PageHead>
      {p.uploads && <div style={{ marginBottom: 14 }}>{p.uploads}</div>}
      <div className="row" style={{ gap: 12, marginBottom: 14 }}>
        <nav className="crumbs" aria-label="路径" style={{ flex: 1, minWidth: 240 }}>
          <a href="#root" onClick={(e) => { e.preventDefault(); p.onOpenDir(0) }}>根目录</a>
          {p.path.map((seg, i) => (
            <span key={i} className="row" style={{ gap: 6 }}>
              <span className="muted">/</span>
              {i === p.path.length - 1 ? <b>{seg}</b> : <a href={`#${seg}`} onClick={(e) => { e.preventDefault(); p.onOpenDir(i + 1) }}>{seg}</a>}
            </span>
          ))}
        </nav>
        <input className="search" type="text" placeholder="搜索名字" aria-label="搜索名字" value={p.filter.query} onChange={(e) => p.onFilter({ ...p.filter, query: e.target.value })} />
        <button type="button" className={`btn${p.filter.problemsOnly ? ' on' : ''}`} aria-pressed={p.filter.problemsOnly} onClick={() => p.onFilter({ ...p.filter, problemsOnly: !p.filter.problemsOnly })}>只看有问题的</button>
      </div>
      {p.offline && (
        <Note kind="bad">
          <b>{p.offline.dir}</b> 里有 {p.offline.fileCount} 个文件的数据只在离线的 <b>{p.offline.location}</b> 上。接回、恢复使用后即可读取；在此之前下载会失败并说明原因。
        </Note>
      )}
      {p.placeholder}
      {!p.placeholder && <div className="files">
        <div className="list">
          <Card>
            <div className="table-wrap">
              <table className="narrow file-list">
                <thead><tr><th>名称</th><th className="num">大小</th><th>修改时间</th><th>副本状态{noFileHealth ? <> <Pending state="未实现" /></> : noDirHealth && <> <Pending state="未实现">目录的汇总</Pending></>}</th></tr></thead>
                <tbody>
                  {p.entries.length === 0 && (
                    <tr><td colSpan={4} className="muted">{p.filter.query.trim() || p.filter.problemsOnly ? '没有符合筛选条件的文件或目录。' : '这个目录是空的。点“上传”或把文件拖进来。'}</td></tr>
                  )}
                  {p.entries.map((e) => {
                    const h = e.health && health(e.health)
                    return (
                      <tr
                        key={e.name}
                        className={'pick ' + (e.name === p.selected ? 'selected ' : '') + (e.health?.state === 'unreadable' ? 'dim' : '')}
                        onClick={() => p.onSelect(e.name)}
                        onDoubleClick={() => e.kind === 'dir' && p.onEnter?.(e.name)}
                      >
                        <td>
                          <button
                            type="button"
                            className="row-pick"
                            style={{ display: 'flex', alignItems: 'center', gap: 8, minHeight: 32 }}
                            aria-pressed={e.name === p.selected}
                            onKeyDown={(ev) => { if (ev.key === 'Enter' && e.kind === 'dir') { ev.preventDefault(); p.onEnter?.(e.name) } }}
                          >
                            <KindIcon kind={e.kind} />
                            {e.name}
                          </button>
                        </td>
                        <td className="muted num">{e.size == null ? '—' : size(e.size)}</td>
                        <td className="muted" style={{ whiteSpace: 'nowrap' }}>{date(e.mtime)}</td>
                        <td>
                          {h ? <Chip kind={h.kind}>{h.text}</Chip> : <span className="muted">—</span>}
                          {e.health && 'namesRemoved' in e.health && e.health.namesRemoved && <div className="muted" style={{ marginTop: 4 }}>点名的存储位置有的已移除</div>}
                        </td>
                      </tr>
                    )
                  })}
                </tbody>
              </table>
            </div>
          </Card>
        </div>
        {!p.detail && selectedDir && (
          <aside className="side-detail">
            <Card title="详情" right={<Chip kind="info">已选 1 项</Chip>}>
              <div className="stack" style={{ gap: 14 }}>
                <div>
                  <div style={{ fontWeight: 600, fontSize: 15, wordBreak: 'break-all' }}>{selectedDir.name}</div>
                  <span className="muted">目录{selectedDir.health && ` · ${health(selectedDir.health).text}`}</span>
                </div>
                <div className="stack" style={{ gap: 8 }}>
                  <div className="row">
                    <button type="button" className="btn primary" onClick={() => p.onEnter?.(selectedDir.name)}>打开</button>
                    <button type="button" className="btn" onClick={() => p.onAction('rename', selectedDir.name)}>改名</button>
                    <button type="button" className="btn" onClick={() => p.onAction('move', selectedDir.name)}>移动</button>
                  </div>
                  <div className="row">
                    <button type="button" className="btn" onClick={() => p.onAction('rules', selectedDir.name)}>新文件规则…</button>
                    <button type="button" className="btn danger" style={{ marginLeft: 'auto' }} onClick={() => p.onAction('delete', selectedDir.name)}>删除</button>
                  </div>
                </div>
              </div>
            </Card>
          </aside>
        )}
        {p.detail && (
          <aside className="side-detail">
            <Card title="详情" right={<Chip kind="info">已选 1 项</Chip>}>
              <FileDetailPanel d={p.detail} onAction={p.onAction} onOpenDetail={p.onOpenDetail} />
            </Card>
          </aside>
        )}
      </div>}
    </div>
  )
}

type Action = (action: 'download' | 'rename' | 'move' | 'tags' | 'delete', name: string) => void
const roleKind = { online: 'ok', offline: 'bad', 'needs-action': 'warn' } as const
/** 缓存副本（包括备用副本）离线只是暂时用不上，不像持久副本离线那样标成问题；需要处理时照样提示。 */
const cacheKind = { online: 'info', offline: 'mute', 'needs-action': 'warn' } as const

export function FileHeading({ d }: { d: FileDetail }) {
  return (
    <div>
      <div style={{ fontWeight: 600, fontSize: 15, wordBreak: 'break-all' }}>{d.name}</div>
      <span className="muted">{d.path} · {size(d.size)}</span>
    </div>
  )
}

export function PlacementBlock({ d }: { d: FileDetail }) {
  return (
    <div>
      <div className="label">放置状态</div>
      {!d.placement && <Pending state="未实现" />}
      {d.structure && d.structure.tiles.length > 1 && <div className="muted">文件分成多个 object 存放时，按最差的一个算。</div>}
      <div className="stack" style={{ gap: 0 }}>
        {d.placement?.map((r) => (
          <div key={r.requirement} style={{ padding: '10px 0', borderBottom: '1px solid var(--line-soft)' }}>
            <div>{r.requirement}</div>
            <div className="row" style={{ marginTop: 6, gap: 6 }}>
              <span className="muted">需要 {r.need} 份 · 已有 {r.have} 份</span>
              <Chip kind={r.online >= r.need ? 'ok' : 'warn'}>{`在线 ${r.online} 份${r.onlineNote ? ` · ${r.onlineNote}` : ''}`}</Chip>
            </div>
            {r.removed && <div className="muted" style={{ marginTop: 4 }}>{`${r.have >= r.need ? '已达成；另外，' : ''}点名的存储位置里有 ${r.removed} 个已经移除${r.have >= r.need ? '' : '，这个条目没有达成'}。到放置策略页去掉或换掉它。`}</div>}
            {r.missingKey && <div className="muted" style={{ marginTop: 4 }}>{r.missingKey}</div>}
          </div>
        ))}
        {d.minCopies && (
          <div style={{ padding: '10px 0', borderBottom: '1px solid var(--line-soft)' }}>
            <div>保底 {d.minCopies.text}</div>
            <div className="row" style={{ marginTop: 6, gap: 6 }}>
              <span className="muted">需要 {d.minCopies.need} 份</span>
              <Chip kind={d.minCopies.have >= d.minCopies.need ? 'ok' : 'warn'}>{`已有 ${d.minCopies.have} 份${d.minCopies.cached ? ` · 其中缓存副本 ${d.minCopies.cached} 份` : ''}`}</Chip>
            </div>
            {d.minCopies.missingKey && <div className="muted" style={{ marginTop: 4 }}>{d.minCopies.missingKey}</div>}
            {d.minCopies.fallbackNote && <div className="muted" style={{ marginTop: 4 }}>{d.minCopies.fallbackNote}</div>}
          </div>
        )}
      </div>
    </div>
  )
}

export function ReplicaBlock({ d }: { d: FileDetail }) {
  return (
    <div>
      <div className="label">副本所在的存储位置</div>
      {!d.replicas && <Pending state="未实现" />}
      <div className="stack" style={{ gap: 8 }}>
        {d.replicas?.map((r) => (
          <div className="row" key={`${r.location}:${r.role}`}>
            <Chip kind={r.role === 'persistent' ? roleKind[r.status] : cacheKind[r.status]}>{r.location}</Chip>
            <span className="muted">{r.note}</span>
          </div>
        ))}
      </div>
    </div>
  )
}

/**
 * 文件标签。顺序：非规则的、规则打的、打它的规则已删除的。
 * sources：逐个写出来源（完整详情页用）；不写时只给规则打的加一个小“规则”（边栏用）。
 */
export function FileTagsBlock({ d, sources }: { d: FileDetail; sources?: boolean }) {
  const rank = (l: FileTag) => (!l.byRule ? 0 : l.ruleDeleted ? 2 : 1)
  const fileTags = [...(d.fileTags ?? [])].sort((a, b) => rank(a) - rank(b))
  const source = (l: FileTag) =>
    l.byRule
      ? `${l.ruleDeleted ? `规则已删除（原设在 ${l.sourceName}）` : l.ruleOrphaned ? `规则 ${l.sourceName}（目录已删除，规则已失效）` : `规则 ${l.sourceName}`} · ${date(l.time)}`
      : [l.entry, l.sourceName, date(l.time), l.note].filter(Boolean).join(' · ')
  return (
    <div>
      <div className="label">文件标签</div>
      {!d.fileTags && <Pending state="未实现" />}
      {d.fileTags && fileTags.length === 0 && <span className="muted">没有标签，策略全部来自默认策略。</span>}
      {sources ? (
        <div className="stack" style={{ gap: 8 }}>
          {fileTags.map((l) => (
            <div className="row" key={l.key} style={{ gap: 8 }}>
              <TagChip k={l.key} v={l.value} />
              <span className="muted">{source(l)}</span>
            </div>
          ))}
        </div>
      ) : (
        <div className="row" style={{ gap: 6 }}>
          {fileTags.map((l) => <TagChip key={l.key} k={l.key} v={l.value} rule={l.byRule} />)}
        </div>
      )}
    </div>
  )
}

/** 策略五部分各自的生效值，以及它来自哪条绑定、默认策略还是内置默认。 */
export function PolicyBlock({ d }: { d: FileDetail }) {
  return (
    <div>
      <div className="label">策略</div>
      {!d.policy && <Pending state="未实现" />}
      <Kv label={64} rows={(d.policy ?? []).map((x) => [x.part, <span key={x.part}>{x.value}<span className="muted"> · 来自{x.from}</span></span>])} />
    </div>
  )
}

export function MetaBlock({ d }: { d: FileDetail }) {
  return <Kv label={64} rows={[['所有者', <span key="o">{d.owner ?? <Pending state="未实现" />} · {d.mode}</span>]]} />
}

/** stacked：窄的边栏里分两行，删除靠右，免得按钮参差折行。 */
export function ActionBar({ d, onAction, stacked }: { d: FileDetail; onAction: Action; stacked?: boolean }) {
  const main = (
    <>
      <button type="button" className="btn primary" onClick={() => onAction('download', d.name)}>下载</button>
      <button type="button" className="btn" onClick={() => onAction('rename', d.name)}>改名</button>
      <button type="button" className="btn" onClick={() => onAction('move', d.name)}>移动</button>
    </>
  )
  const editTags = <button type="button" className="btn" onClick={() => onAction('tags', d.name)}>编辑标签</button>
  const del = <button type="button" className="btn danger" style={stacked ? { marginLeft: 'auto' } : undefined} onClick={() => onAction('delete', d.name)}>删除</button>
  if (!stacked) return <div className="row">{main}{editTags}{del}</div>
  return (
    <div className="stack" style={{ gap: 8 }}>
      <div className="row">{main}</div>
      <div className="row">{editTags}{del}</div>
    </div>
  )
}

function FileDetailPanel({ d, onAction, onOpenDetail }: { d: FileDetail; onAction: Action; onOpenDetail?: () => void }) {
  return (
    <div className="stack" style={{ gap: 14 }}>
      <FileHeading d={d} />
      <FileTagsBlock d={d} />
      <PolicyBlock d={d} />
      <PlacementBlock d={d} />
      <ReplicaBlock d={d} />
      <MetaBlock d={d} />
      {(!d.structure || d.structure.tiles.length > 0) && onOpenDetail && (
        <p style={{ margin: 0 }}><a href="#detail" onClick={(e) => { e.preventDefault(); onOpenDetail() }}>查看完整详情（存储结构）→</a></p>
      )}
      <ActionBar d={d} onAction={onAction} stacked />
    </div>
  )
}
