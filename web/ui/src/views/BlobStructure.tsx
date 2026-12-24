import { createContext, useContext, useState, type ReactNode } from 'react'
import { size, span } from '../format'
import { visibleSegments, type BlobStructure, type ObjectInfo, type Readable, type TileDetail, type TileInfo } from '../model/structure'
import { REPLICA_CHECK_TEXT, TILE_CHECK_TEXT, tileCheckOf, worstCheck, type ReplicaCheck, type TileCheck } from '../model/verify'
import { Chip, Note, type Kind } from './parts'
import { UnreachableTip } from './VerifyTips'

const READ_TEXT: Record<Readable, string> = { all: '可读', partial: '部分可读', none: '暂不可读' }
/** 格子数不超过这个就一格一个 tile 全铺开；超过才按组缩小。 */
export const MAX_CELLS = 1500

/** 格子按什么着色：能不能读，还是核对状态。 */
export type ColorBy = 'read' | 'verify'

function cellClass(t: Pick<TileInfo, 'sliceCount' | 'readable' | 'fragmented'>, check?: TileCheck | null, by: ColorBy = 'read') {
  if (t.sliceCount === 0) return 'sparse'
  if (by === 'verify' && check) return `v-${check}`
  return `r-${t.readable}${t.fragmented ? ' frag' : ''}`
}
function cellText(t: TileInfo, check: TileCheck | null | undefined, by: ColorBy, texts: Record<TileCheck, string>) {
  if (t.sliceCount === 0) return '没写过'
  if (by === 'verify' && check) return `${texts[check]} · ${t.sliceCount} 个 slice`
  return `${READ_TEXT[t.readable]}${t.fragmented ? ' · 待整理' : ''} · ${t.sliceCount} 个 slice`
}

/** 状态的小标记，让条的状态不只靠颜色。 */
const MARK: Partial<Record<TileCheck, string>> = { problem: '!', unreachable: '?', refill: '↻' }

/** 各状态的文字。还没轮到的副本，进行中叫“等待核对”，取消之后叫“本次未核对”，由使用者给。 */
const TextCtx = createContext({ tile: TILE_CHECK_TEXT, replica: REPLICA_CHECK_TEXT })

/**
 * 格子很多（几百到上万个），每格放一个 ⓘ 不现实，所以整个格子区共用一个说明框：鼠标移到格子上或键盘聚焦到格子时立即显示，
 * 不用浏览器自带的悬停提示（它有延迟）。触屏没有悬停，点一格之后下面会显示这一格的细节。
 */
function TipGrid({ label, children }: { label: string; children: ReactNode }) {
  const [tip, setTip] = useState<{ text: string; x: number; y: number; edge: 'left' | 'right' | 'mid' } | null>(null)
  const show = (el: HTMLElement | null, wrap: HTMLElement) => {
    const text = el?.dataset.tip
    if (!el || !text) return setTip(null)
    const x = el.offsetLeft + el.offsetWidth / 2
    setTip({ text, x, y: el.offsetTop, edge: x < 120 ? 'left' : x > wrap.clientWidth - 120 ? 'right' : 'mid' })
  }
  return (
    <div
      style={{ position: 'relative' }}
      onPointerOver={(e) => e.pointerType === 'mouse' && show((e.target as HTMLElement).closest<HTMLElement>('[data-tip]'), e.currentTarget)}
      onPointerLeave={() => setTip(null)}
      onFocus={(e) => show((e.target as HTMLElement).closest<HTMLElement>('[data-tip]'), e.currentTarget)}
      onBlur={() => setTip(null)}
    >
      <div className="tilegrid" role="group" aria-label={label}>{children}</div>
      {tip && <span className={`gridtip ${tip.edge}`} style={{ left: tip.x, top: tip.y }} aria-hidden="true">{tip.text}</span>}
    </div>
  )
}

const REPLICA_KIND: Record<ReplicaCheck, Kind> = { pending: 'mute', checking: 'info', ok: 'ok', missing: 'bad', corrupt: 'bad', unreachable: 'warn', quarantined: 'warn' }

export interface BlobStructureProps {
  s: BlobStructure
  /** 选中格子的细节；由使用者按 onSelectTile 取来。 */
  tile?: TileDetail
  onSelectTile: (index: number | undefined) => void
  /** 当前时间（毫秒），用来写“核对于几天前”。 */
  now: number
  /** 有核对任务时给出每个 tile 的核对状态；没写过的 tile 是 null。 */
  checks?: (TileCheck | null)[]
  colorBy?: ColorBy
  onColorBy?: (by: ColorBy) => void
  /** “这次还没核对到”的说法；默认“本次未核对”。 */
  pending?: string
}

export function BlobStructurePanel(p: BlobStructureProps) {
  const { pending } = p
  const texts = pending ? { tile: { ...TILE_CHECK_TEXT, pending }, replica: { ...REPLICA_CHECK_TEXT, pending } } : { tile: TILE_CHECK_TEXT, replica: REPLICA_CHECK_TEXT }
  return <TextCtx.Provider value={texts}><StructureBody {...p} /></TextCtx.Provider>
}

function StructureBody({ s, tile, onSelectTile, now, checks, colorBy = 'read', onColorBy }: BlobStructureProps) {
  const texts = useContext(TextCtx)
  const by: ColorBy = checks ? colorBy : 'read'
  const n = (f: (t: TileInfo) => boolean) => s.tiles.filter(f).length
  const nc = (c: TileCheck) => (checks ?? []).filter((x) => x === c).length
  return (
    <div className="stack" style={{ gap: 14 }}>
      <div className="muted">
        这个文件是一个 blob，被切成 {s.tiles.length.toLocaleString('en-US')} 个 tile（每个 {size(s.tileSize)}，创建文件系统时定的，不能改）。每个 tile 里是若干 slice，每个 slice 指向一个不可变的 object（不超过 {size(s.maxObjectSize)}）。下面一格是一个 tile，从左到右、从上到下是文件从头到尾。
      </div>
      {checks && onColorBy && (
        <div className="row" role="group" aria-label="格子着色方式">
          <span className="muted">格子颜色表示：</span>
          <button type="button" className={`btn small${by === 'read' ? ' on' : ''}`} aria-pressed={by === 'read'} onClick={() => onColorBy('read')}>能不能读</button>
          <button type="button" className={`btn small${by === 'verify' ? ' on' : ''}`} aria-pressed={by === 'verify'} onClick={() => onColorBy('verify')}>核对状态</button>
        </div>
      )}
      <div className="row" style={{ gap: 14 }}>
        <span className="muted">按格子（tile）计：</span>
        <span className="legend"><i className="tile sparse" aria-hidden="true" />没写过 {n((t) => t.sliceCount === 0)}</span>
        {by === 'read' ? (
          <>
            <span className="legend"><i className="tile r-all" aria-hidden="true" />可读 {n((t) => t.sliceCount > 0 && t.readable === 'all')}</span>
            <span className="legend"><i className="tile r-partial" aria-hidden="true" />部分可读 {n((t) => t.sliceCount > 0 && t.readable === 'partial')}</span>
            <span className="legend"><i className="tile r-none" aria-hidden="true" />暂不可读 {n((t) => t.sliceCount > 0 && t.readable === 'none')}</span>
            <span className="legend"><i className="tile r-all frag" aria-hidden="true" />右上角橙色：待整理 {n((t) => t.fragmented)}</span>
          </>
        ) : (
          (['ok', 'pending', 'checking', 'unreachable', 'problem', 'refill'] as TileCheck[])
            .filter((c) => nc(c) > 0 || c === 'ok' || c === 'problem')
            .map((c) => <span className="legend" key={c}><i className={`tile v-${c}`} aria-hidden="true" />{texts.tile[c]} {nc(c)}{c === 'unreachable' && <UnreachableTip />}</span>)
        )}
      </div>
      <TileMap tiles={s.tiles} selected={tile?.index} onSelect={onSelectTile} checks={checks} by={by} />
      {tile ? <TilePanel key={tile.index} t={tile} compactAt={s.compactAt} now={now} by={by} /> : <div className="muted">点一格看它的 slice。</div>}
    </div>
  )
}

interface MapProps { checks?: (TileCheck | null)[]; by: ColorBy }

function Cells({ tiles, selected, onSelect, checks, by }: { tiles: TileInfo[]; selected?: number; onSelect: (i: number | undefined) => void } & MapProps) {
  const texts = useContext(TextCtx).tile
  return (
    <TipGrid label="tile">
      {tiles.map((t) => (
        <button
          key={t.index}
          type="button"
          className={`tile ${cellClass(t, checks?.[t.index], by)}${t.index === selected ? ' on' : ''}`}
          data-tip={`tile ${t.index} · ${cellText(t, checks?.[t.index], by, texts)}`}
          aria-label={`tile ${t.index}，${cellText(t, checks?.[t.index], by, texts)}`}
          aria-pressed={t.index === selected}
          onClick={() => onSelect(t.index === selected ? undefined : t.index)}
        />
      ))}
    </TipGrid>
  )
}

/** 一格一个 tile；格子太多时一格代表一组，颜色取这一组里最差的，点一组再展开。 */
function TileMap({ tiles, selected, onSelect, checks, by }: { tiles: TileInfo[]; selected?: number; onSelect: (i: number | undefined) => void } & MapProps) {
  const per = tiles.length <= MAX_CELLS ? 1 : Math.ceil(tiles.length / (MAX_CELLS * 0.8))
  const [open, setOpen] = useState<number | undefined>(selected == null ? undefined : Math.floor(selected / per))
  if (per === 1) return <Cells tiles={tiles} selected={selected} onSelect={onSelect} checks={checks} by={by} />
  const groups = Array.from({ length: Math.ceil(tiles.length / per) }, (_, g) => tiles.slice(g * per, (g + 1) * per))
  const opened = open == null ? undefined : groups[open]
  return (
    <div className="stack" style={{ gap: 10 }}>
      <div className="muted">文件很大，一格代表 {per} 个 tile。写过的 tile 全可读的组算可读，全不可读的算暂不可读，其余算部分可读；组里只要有待整理的就标橙角；整组都没写过的是虚线框。点一格展开。</div>
      <TipGrid label="tile 组">
        {groups.map((g, i) => {
          const written = g.filter((t) => t.sliceCount > 0)
          const aggCheck = checks && written.length > 0 ? worstCheck(written.map((t) => checks[t.index] ?? 'pending')) : null
          const agg = {
            sliceCount: written.length,
            readable: (written.every((t) => t.readable === 'all') ? 'all' : written.every((t) => t.readable === 'none') ? 'none' : 'partial') as Readable,
            fragmented: written.some((t) => t.fragmented),
          }
          return (
            <button
              key={i}
              type="button"
              className={`tile ${cellClass(agg, aggCheck, by)}${i === open ? ' on' : ''}`}
              data-tip={`tile ${g[0].index}–${g[g.length - 1].index}`}
              aria-label={`tile ${g[0].index} 到 ${g[g.length - 1].index}`}
              aria-pressed={i === open}
              onClick={() => { setOpen(i === open ? undefined : i); onSelect(i === open ? undefined : (g.find((t) => t.sliceCount > 0) ?? g[0]).index) }}
            />
          )
        })}
      </TipGrid>
      {opened && (
        <div className="stack" style={{ gap: 6 }}>
          <div className="label" style={{ margin: 0 }}>tile {opened[0].index}–{opened[opened.length - 1].index}</div>
          <Cells tiles={opened} selected={selected} onSelect={onSelect} checks={checks} by={by} />
        </div>
      )}
    </div>
  )
}

const hex = (id: string) => id.slice(0, 6)

function TilePanel({ t, compactAt, now, by }: { t: TileDetail; compactAt: number; now: number; by: ColorBy }) {
  const texts = useContext(TextCtx)
  const [sel, setSel] = useState<number | undefined>(t.slices[0]?.seq)
  const vis = visibleSegments(t.slices)
  const rows = [...t.slices].sort((a, b) => a.seq - b.seq)
  const hidden = t.slices.reduce((n, sl) => n + sl.length - (vis.get(sl.seq) ?? []).reduce((m, [a, b]) => m + b - a, 0), 0)
  const slice = t.slices.find((x) => x.seq === sel)
  const obj = slice && t.objects.find((o) => o.id === slice.objectId)
  const pct = (n: number) => `${(n / t.length) * 100}%`
  const lost = t.objects.filter((o) => o.replicas.every((r) => r.status === 'offline'))
  /** 核对状态下，一条 slice 的颜色取它的 object 里最差的副本；被完全遮住的 object 不核对，没有状态。 */
  const stateOf = (o?: ObjectInfo): TileCheck | null => (o && o.replicas.length > 0 && o.replicas.every((r) => r.check) ? tileCheckOf(o.replicas.map((r) => r.check!)) : null)
  const sliceStates = t.slices.map((sl) => stateOf(t.objects.find((x) => x.id === sl.objectId))).filter((x): x is TileCheck => x !== null)
  return (
    <div className="stack" style={{ gap: 10 }}>
      <div className="sep">
        <b>tile {t.index}</b>
        <span className="muted"> · blob 偏移 {size(t.offset)} 起 · {size(t.length)} · {t.slices.length} 个 slice（达到 {compactAt} 个才可能整理）</span>
      </div>
      {t.slices.length === 0 ? (
        <div className="muted">没有 slice：这一格没写过，读出来全是零，不占存储位置的空间。</div>
      ) : (
        <div className="tilepanel">
          <div className="stack" style={{ gap: 8 }}>
            <div className="stack" style={{ gap: 3 }}>
              {by === 'read' ? (
                <>
                  <span className="legend"><i className="sw seg" aria-hidden="true" />读到的部分</span>
                  <span className="legend"><i className="sw ghost" aria-hidden="true" />被遮住的部分{hidden > 0 ? `（共 ${size(hidden)}，整理之后不再占空间）` : '（没有）'}</span>
                  <span className="legend"><i className="sw seg bad" aria-hidden="true" />副本都在离线的存储位置 {lost.length}</span>
                </>
              ) : (
                <>
                  {(['ok', 'pending', 'checking', 'unreachable', 'problem', 'refill'] as TileCheck[])
                    .filter((c) => sliceStates.includes(c))
                    .map((c) => <span className="legend" key={c}><i className={`sw seg v-${c}`} aria-hidden="true" />{texts.tile[c]}{c === 'unreachable' && <UnreachableTip />}</span>)}
                  <span className="legend"><i className="sw ghost" aria-hidden="true" />被遮住的部分，读不到，不核对</span>
                </>
              )}
            </div>
            <div className="slices" role="group" aria-label="slice">
              {rows.map((sl) => {
                const o = t.objects.find((x) => x.id === sl.objectId)
                const down = by === 'read' && o?.replicas.every((r) => r.status === 'offline')
                const st = by === 'verify' ? stateOf(o) : null
                return (
                  <button
                    key={sl.seq}
                    type="button"
                    className={`slice${sl.seq === sel ? ' on' : ''}${down ? ' down' : ''}${st ? ` v-${st}` : ''}`}
                    aria-pressed={sl.seq === sel}
                    aria-label={`slice ${sl.seq}，object ${hex(sl.objectId)}，${size(sl.length)}${down ? '，副本都在离线的存储位置' : ''}${st ? `，${texts.tile[st]}` : ''}`}
                    onClick={() => setSel(sl.seq === sel ? undefined : sl.seq)}
                  >
                    <span className="seq">#{sl.seq}{st && MARK[st] ? <b aria-hidden="true" className="mk">{MARK[st]}</b> : null}</span>
                    <span className="track">
                      <span className="ghost" style={{ left: pct(sl.start), width: pct(sl.length) }} />
                      {(vis.get(sl.seq) ?? []).map(([a, b]) => <span key={a} className="seg" style={{ left: pct(a), width: pct(b - a) }} />)}
                    </span>
                  </button>
                )
              })}
            </div>
            <div className="muted">从上到下是写入的先后，越往下越新，新的遮住旧的。点一条看它的 object。</div>
          </div>
          <div>
            {slice && obj ? (
              <div className="objbox">
                <div className="row" style={{ justifyContent: 'space-between' }}>
                  <b>slice #{slice.seq} → object <span className="mono">{hex(obj.id)}</span></b>
                  {obj.liveBytes < obj.size ? <Chip kind="warn">部分被遮住</Chip> : <Chip kind="ok">全部在用</Chip>}
                </div>
                <dl className="kv" style={{ gridTemplateColumns: '96px minmax(0, 1fr)' }}>
                  <dt>slice 范围</dt><dd>tile 内 {size(slice.start)} 起，长 {size(slice.length)}</dd>
                  <dt>object 范围</dt><dd>object 内 {size(slice.objectOffset)} 起</dd>
                  <dt>object 大小</dt><dd>{size(obj.size)}</dd>
                  <dt>存下的大小</dt><dd>{size(obj.storedSize)}（{obj.codec === 'none' ? '原样存的' : `${obj.codec} 压缩过`}）</dd>
                  <dt>仍在用</dt><dd>{size(obj.liveBytes)}（{Math.round((obj.liveBytes / obj.size) * 100)}%）</dd>
                  <dt>校验和</dt><dd>{obj.checksumAlgo}</dd>
                </dl>
                {obj.undecodable && <Note kind="bad">副本完好，但解不开：{obj.undecodable}。每份副本都一样，不是存储位置的问题。</Note>}
                <div className="label" style={{ margin: '10px 0 6px' }}>副本</div>
                <div className="stack" style={{ gap: 6 }}>
                  {obj.replicas.map((r) => (
                    <div className="row" key={r.location} style={{ gap: 8 }}>
                      <Chip kind={r.status === 'online' ? 'ok' : 'bad'}>{r.location}{r.status === 'offline' ? ' · 离线' : ''}</Chip>
                      {by === 'verify' ? (
                        r.check ? <><Chip kind={REPLICA_KIND[r.check]}>{texts.replica[r.check]}</Chip>{r.check === 'unreachable' && <UnreachableTip align="right" />}</> : <span className="muted">不核对（被完全遮住，读不到）</span>
                      ) : (
                        <span className="muted">{r.verifiedAt == null ? '没核对过' : `核对于 ${span(now - r.verifiedAt)}前`}</span>
                      )}
                    </div>
                  ))}
                  {obj.quarantined?.map((q) => (
                    <div className="row" key={`q-${q.location}`} style={{ gap: 8 }}>
                      <Chip kind="warn">{`${q.location} · 已隔离`}</Chip>
                      <span className="muted">{`${q.reason === 'corrupt' ? '损坏' : '丢失'}，${span(Math.max(0, now - q.at))}前隔离；不算数，读取不用，在任务页确认后删除`}</span>
                    </div>
                  ))}
                </div>
              </div>
            ) : <div className="muted">点左边一条 slice，这里显示它指向的 object。</div>}
          </div>
        </div>
      )}
    </div>
  )
}
