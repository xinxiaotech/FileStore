import { size } from '../format'
import type { FileDetail } from '../model/files'
import type { TileDetail } from '../model/structure'
import type { VerifyRun } from '../model/verify'
import { BlobStructurePanel, type ColorBy } from './BlobStructure'
import { VerifyPanel, type VerifyAction } from './VerifyPanel'
import { ActionBar, LabelsBlock, MetaBlock, PlacementBlock, PolicyBlock, ReplicaBlock } from './FilesView'
import { Card, PageHead, Pending } from './parts'

export interface FileDetailViewProps {
  detail: FileDetail
  /** 存储结构里选中的 tile 的细节。 */
  tile?: TileDetail
  onSelectTile: (index: number | undefined) => void
  now: number
  /** 有核对任务（包括还没开始的）时给出；没有就不显示核对。 */
  verify?: VerifyRun
  /** 后端还没有核对时给 true：核对那一块照常占位，标“未实现”。 */
  verifyPending?: boolean
  colorBy?: ColorBy
  onColorBy?: (by: ColorBy) => void
  onVerify?: (a: VerifyAction) => void
  /** 回到文件列表（所在目录）。 */
  onBack: () => void
  onAction: (action: 'download' | 'rename' | 'move' | 'labels' | 'delete', name: string) => void
}

/** 单独的文件详情页：左边是放置、副本等基本信息，右边是只读的存储结构。 */
export function FileDetailView({ detail: d, tile, onSelectTile, now, verify, verifyPending, colorBy, onColorBy, onVerify, onBack, onAction }: FileDetailViewProps) {
  const dir = d.path.slice(0, d.path.lastIndexOf('/')) || '/'
  return (
    <div className="fs">
      <p style={{ margin: '0 0 8px' }}><a href="#back" onClick={(e) => { e.preventDefault(); onBack() }}>← 返回 {dir}</a></p>
      <PageHead title={d.name} lead={<><span className="mono">{d.path}</span> · {size(d.size)}</>}>
        <ActionBar d={d} onAction={onAction} />
      </PageHead>
      <div className="detailcols">
        <div className="stack">
          <Card title="基本信息">
            <div className="stack" style={{ gap: 14 }}>
              <LabelsBlock d={d} sources />
              <PolicyBlock d={d} />
              <PlacementBlock d={d} />
              <ReplicaBlock d={d} />
              <MetaBlock d={d} />
            </div>
          </Card>
          {verify && onVerify && <VerifyPanel run={verify} onAction={onVerify} onSelectTile={onSelectTile} />}
          {!verify && verifyPending && <Card title="完整性检查"><Pending state="未实现" /></Card>}
        </div>
        {!d.structure && <Card title="存储结构" right={<span className="muted">只读</span>}><Pending state="未实现" /></Card>}
        {d.structure && (
          <Card title="存储结构" right={<span className="muted">只读</span>}>
            <BlobStructurePanel s={d.structure} tile={tile} onSelectTile={onSelectTile} now={now} checks={verify && verify.phase !== 'idle' ? verify.tiles : undefined} pending={verify?.phase === 'cancelled' ? '本次未核对' : '等待核对'} colorBy={colorBy} onColorBy={onColorBy} />
          </Card>
        )}
      </div>
    </div>
  )
}
