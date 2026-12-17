import { useState } from 'react'
import { size, span } from '../format'
import { visibleSegments, type BlobStructure, type Readable, type TileDetail, type TileInfo } from '../model/structure'
import { Chip } from './parts'

const READ_TEXT: Record<Readable, string> = { all: '可读', partial: '部分可读', none: '暂不可读' }
/** 格子数不超过这个就一格一个 tile 全铺开；超过才按组缩小。 */
export const MAX_CELLS = 1500

function cellClass(t: Pick<TileInfo, 'slices' | 'readable' | 'fragmented'>) {
  return t.slices === 0 ? 'sparse' : `r-${t.readable}${t.fragmented ? ' frag' : ''}`
}
function cellText(t: TileInfo) {
  if (t.slices === 0) return '没写过'
  return `${READ_TEXT[t.readable]}${t.fragmented ? ' · 待整理' : ''} · ${t.slices} 个 slice`
}

export interface BlobStructureProps {
  s: BlobStructure
  /** 选中格子的细节；由使用者按 onSelectTile 取来。 */
  tile?: TileDetail
  onSelectTile: (index: number | undefined) => void
  /** 当前时间（毫秒），用来写“核对于几天前”。 */
  now: number
}

export function BlobStructurePanel({ s, tile, onSelectTile, now }: BlobStructureProps) {
  const n = (f: (t: TileInfo) => boolean) => s.tiles.filter(f).length
  return (
    <div className="stack" style={{ gap: 14 }}>
      <div className="muted">
        这个文件是一个 blob，被切成 {s.tiles.length.toLocaleString('en-US')} 个 tile（每个 {size(s.tileSize)}，格式化时定死）。每个 tile 里是若干 slice，每个 slice 指向一个不可变的 object（不超过 {size(s.maxObjectSize)}）。下面一格是一个 tile，从左到右、从上到下是文件从头到尾。
      </div>
      <div className="row" style={{ gap: 14 }}>
        <span className="legend"><i className="tile sparse" aria-hidden="true" />没写过 {n((t) => t.slices === 0)}</span>
        <span className="legend"><i className="tile r-all" aria-hidden="true" />可读 {n((t) => t.slices > 0 && t.readable === 'all')}</span>
        <span className="legend"><i className="tile r-partial" aria-hidden="true" />部分可读 {n((t) => t.slices > 0 && t.readable === 'partial')}</span>
        <span className="legend"><i className="tile r-none" aria-hidden="true" />暂不可读 {n((t) => t.slices > 0 && t.readable === 'none')}</span>
        <span className="legend"><i className="tile r-all frag" aria-hidden="true" />右上角橙色：待整理 {n((t) => t.fragmented)}</span>
      </div>
      <TileMap tiles={s.tiles} selected={tile?.index} onSelect={onSelectTile} />
      {tile ? <TilePanel key={tile.index} t={tile} compactAt={s.compactAt} now={now} /> : <div className="muted">点一格看它的 slice。</div>}
    </div>
  )
}

function Cells({ tiles, selected, onSelect }: { tiles: TileInfo[]; selected?: number; onSelect: (i: number | undefined) => void }) {
  return (
    <div className="tilegrid" role="group" aria-label="tile">
      {tiles.map((t) => (
        <button
          key={t.index}
          type="button"
          className={`tile ${cellClass(t)}${t.index === selected ? ' on' : ''}`}
          title={`tile ${t.index} · ${cellText(t)}`}
          aria-label={`tile ${t.index}，${cellText(t)}`}
          aria-pressed={t.index === selected}
          onClick={() => onSelect(t.index === selected ? undefined : t.index)}
        />
      ))}
    </div>
  )
}

/** 一格一个 tile；格子太多时一格代表一组，颜色取这一组里最差的，点一组再展开。 */
function TileMap({ tiles, selected, onSelect }: { tiles: TileInfo[]; selected?: number; onSelect: (i: number | undefined) => void }) {
  const per = tiles.length <= MAX_CELLS ? 1 : Math.ceil(tiles.length / (MAX_CELLS * 0.8))
  const [open, setOpen] = useState<number | undefined>(selected == null ? undefined : Math.floor(selected / per))
  if (per === 1) return <Cells tiles={tiles} selected={selected} onSelect={onSelect} />
  const groups = Array.from({ length: Math.ceil(tiles.length / per) }, (_, g) => tiles.slice(g * per, (g + 1) * per))
  const opened = open == null ? undefined : groups[open]
  return (
    <div className="stack" style={{ gap: 10 }}>
      <div className="muted">文件很大，一格代表 {per} 个 tile。写过的 tile 全可读的组算可读，全不可读的算暂不可读，其余算部分可读；组里只要有待整理的就标橙角；整组都没写过的是虚线框。点一格展开。</div>
      <div className="tilegrid" role="group" aria-label="tile 组">
        {groups.map((g, i) => {
          const written = g.filter((t) => t.slices > 0)
          const agg = {
            slices: written.length,
            readable: (written.every((t) => t.readable === 'all') ? 'all' : written.every((t) => t.readable === 'none') ? 'none' : 'partial') as Readable,
            fragmented: written.some((t) => t.fragmented),
          }
          return (
            <button
              key={i}
              type="button"
              className={`tile ${cellClass(agg)}${i === open ? ' on' : ''}`}
              title={`tile ${g[0].index}–${g[g.length - 1].index}`}
              aria-label={`tile ${g[0].index} 到 ${g[g.length - 1].index}`}
              aria-pressed={i === open}
              onClick={() => { setOpen(i === open ? undefined : i); onSelect(i === open ? undefined : (g.find((t) => t.slices > 0) ?? g[0]).index) }}
            />
          )
        })}
      </div>
      {opened && (
        <div className="stack" style={{ gap: 6 }}>
          <div className="label" style={{ margin: 0 }}>tile {opened[0].index}–{opened[opened.length - 1].index}</div>
          <Cells tiles={opened} selected={selected} onSelect={onSelect} />
        </div>
      )}
    </div>
  )
}

const hex = (id: string) => id.slice(0, 6)

function TilePanel({ t, compactAt, now }: { t: TileDetail; compactAt: number; now: number }) {
  const [sel, setSel] = useState<number | undefined>(t.slices[0]?.seq)
  const vis = visibleSegments(t.slices)
  const rows = [...t.slices].sort((a, b) => a.seq - b.seq)
  const hidden = t.slices.reduce((n, sl) => n + sl.length - (vis.get(sl.seq) ?? []).reduce((m, [a, b]) => m + b - a, 0), 0)
  const slice = t.slices.find((x) => x.seq === sel)
  const obj = slice && t.objects.find((o) => o.id === slice.objectId)
  const pct = (n: number) => `${(n / t.length) * 100}%`
  const lost = t.objects.filter((o) => o.replicas.every((r) => r.status === 'offline'))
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
            <div className="muted">
              从上到下是写入的先后，越往下越新，新的遮住旧的。实心是读到的部分，斜纹是被遮住的{hidden > 0 ? `（共 ${size(hidden)}，整理时回收）` : '（没有）'}。点一条看它的 object。
            </div>
            <div className="slices" role="group" aria-label="slice">
              {rows.map((sl) => {
                const o = t.objects.find((x) => x.id === sl.objectId)
                const down = o?.replicas.every((r) => r.status === 'offline')
                return (
                  <button
                    key={sl.seq}
                    type="button"
                    className={`slice${sl.seq === sel ? ' on' : ''}${down ? ' down' : ''}`}
                    aria-pressed={sl.seq === sel}
                    aria-label={`slice ${sl.seq}，object ${hex(sl.objectId)}，${size(sl.length)}${down ? '，副本都在离线的存储位置' : ''}`}
                    onClick={() => setSel(sl.seq === sel ? undefined : sl.seq)}
                  >
                    <span className="seq">#{sl.seq}</span>
                    <span className="track">
                      <span className="ghost" style={{ left: pct(sl.start), width: pct(sl.length) }} />
                      {(vis.get(sl.seq) ?? []).map(([a, b]) => <span key={a} className="seg" style={{ left: pct(a), width: pct(b - a) }} />)}
                    </span>
                  </button>
                )
              })}
            </div>
            {lost.length > 0 && <div className="muted">红色的条：这个 slice 的 object 副本都在离线的存储位置（{lost.length} 个）。</div>}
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
                  <dt>仍在用</dt><dd>{size(obj.liveBytes)}（{Math.round((obj.liveBytes / obj.size) * 100)}%）</dd>
                  <dt>校验和</dt><dd>{obj.checksumAlgo}</dd>
                </dl>
                <div className="label" style={{ margin: '10px 0 6px' }}>副本</div>
                <div className="stack" style={{ gap: 6 }}>
                  {obj.replicas.map((r) => (
                    <div className="row" key={r.location} style={{ gap: 8 }}>
                      <Chip kind={r.status === 'online' ? 'ok' : 'bad'}>{r.location}{r.status === 'offline' ? ' · 离线' : ''}</Chip>
                      <span className="muted">{r.verifiedAt == null ? '没核对过' : `核对于 ${span(now - r.verifiedAt)}前`}</span>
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
