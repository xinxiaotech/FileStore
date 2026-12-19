import type { ReactNode } from 'react'
import { size } from '../format'
import type { BindingDraft, BindingRow, FsLevel, NamedPlacement, NewFileRules, PolicyParts, PolicyPreview, Requirement } from '../model/policy'
import { Card, Check, Chip, Field, Note, PageHead, Pending, Select } from './parts'

export interface PolicyViewProps {
  /** 按先后顺序。 */
  bindings: BindingRow[]
  fsLevel: FsLevel
  placements: NamedPlacement[]
  newFileRules: NewFileRules[]
  /** 正在编辑的绑定；没有就不显示编辑区。 */
  draft?: BindingDraft
  /** 正在编辑的是哪条绑定，例如“第 3 条”；新建时为空。 */
  draftLabel?: string
  preview?: PolicyPreview
  onDraft: (d: BindingDraft) => void
  onNewBinding: () => void
  /** id 是绑定的 id，或 'fs'（文件系统级设置）。 */
  onEdit: (id: string) => void
  /** 调整先后顺序：by 为 -1 上移，1 下移。 */
  onMove: (id: string, by: -1 | 1) => void
  onSave: () => void
  onCancel: () => void
  onNewPlacement: () => void
  onEditPlacement: (name: string) => void
  /** 正在编辑的命名预期位置；没有就不显示编辑区。 */
  placementDraft?: NamedPlacement
  onPlacementDraft: (d: NamedPlacement) => void
  onSavePlacement: () => void
  onCancelPlacement: () => void
  onEditRules: (dir: string) => void
  /** 对这个目录下已有的文件按规则打一遍标签。 */
  onApplyRules: (dir: string) => void
  /** 删除一条失效的规则（目录已删除）。它打过的标签保留。 */
  onDeleteRules: (dir: string) => void
  /** 把一条失效的规则重新设到另一个目录上。 */
  onReattachRules: (dir: string) => void
}

const PARTS: { key: keyof PolicyParts; label: string }[] = [
  { key: 'placement', label: '预期位置' },
  { key: 'read', label: '读策略' },
  { key: 'write', label: '写策略' },
  { key: 'form', label: '存储形态' },
]

/** 一条副本要求写成一句话。 */
export function requirementText(r: Requirement): string {
  const count = r.n === 'all' ? '每个各一份' : `${r.n} 份`
  const where = r.selector ? `放在 ${r.selector}` : '放在任意存储位置'
  return `${count}，${where}${r.spread ? `，${r.spread} 相同的至多一份` : ''}`
}

/** 失效的规则不超过这么多条时直接列出，更多就折叠。 */
const ORPHANS_SHOWN = 3

const unset = <span className="muted">—</span>

function PartSwitch(p: { label: string; on: boolean; onChange: (v: boolean) => void; children: ReactNode }) {
  return (
    <div className="stack" style={{ gap: 12 }}>
      <Check label={<b>{`设置${p.label}`}</b>} checked={p.on} onChange={p.onChange} />
      {p.on ? p.children : <span className="muted">不设置：由排在后面的绑定或文件系统级设置决定。</span>}
    </div>
  )
}

export function PolicyView(p: PolicyViewProps) {
  const d = p.draft
  const set = <K extends keyof BindingDraft>(k: K, v: BindingDraft[K]) => d && p.onDraft({ ...d, [k]: v })
  const picked = d && p.placements.find((x) => x.name === d.placement)
  const live = p.newFileRules.filter((x) => x.orphanedAt === undefined)
  const orphans = p.newFileRules.filter((x) => x.orphanedAt !== undefined)
  const rulesOf = (x: NewFileRules) => (
    <div key={x.dir} style={{ borderTop: '1px solid var(--line-soft)', paddingTop: 12 }}>
      <div className="row" style={{ justifyContent: 'space-between' }}>
        <div className="row">
          <span className="mono row-title">{x.dir}</span>
          {x.orphanedAt !== undefined && <Chip kind="warn">{`目录已于 ${new Date(x.orphanedAt).toISOString().slice(0, 10)} 删除，规则已失效`}</Chip>}
        </div>
        {x.orphanedAt === undefined ? (
          <div className="row">
            <button type="button" className="btn small" onClick={() => p.onEditRules(x.dir)}>编辑</button>
            <button type="button" className="btn small" onClick={() => p.onApplyRules(x.dir)}>对已有文件应用</button>
          </div>
        ) : (
          <div className="row">
            <button type="button" className="btn small" onClick={() => p.onReattachRules(x.dir)}>重新设到别的目录</button>
            <button type="button" className="btn small danger" onClick={() => p.onDeleteRules(x.dir)}>删除规则</button>
          </div>
        )}
      </div>
      <div className="table-wrap">
        <table style={{ minWidth: 520 }}>
          <thead><tr><th>扩展名</th><th>自动加的标签</th><th>带着这些标签的文件</th></tr></thead>
          <tbody>
            {x.rules.map((r) => (
              <tr key={r.extensions}>
                <td>{r.extensions ? <span className="mono">{r.extensions}</span> : '其他所有文件'}</td>
                <td><div className="row" style={{ gap: 6 }}>{r.labels.map((l) => <Chip key={l} kind="mute">{l}</Chip>)}</div></td>
                <td>{r.files.toLocaleString()}</td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </div>
  )
  return (
    <div className="fs">
      <PageHead title="放置策略" lead="决定数据放在哪些存储位置、读写时怎样用缓存。给文件打标签，再把标签绑定到策略；没有绑定管到的部分用文件系统级设置。">
        <button type="button" className="btn primary" onClick={p.onNewBinding}>新建绑定</button>
      </PageHead>
      <div className="stack">
        <Card title="绑定" right={<Chip kind="mute">{`共 ${p.bindings.length} 条`}</Chip>}>
          <div className="stack" style={{ gap: 12 }}>
            <Note kind="info">四个部分分别决定：每一部分用排在最前面、命中并且设置了它的那条绑定；都没有就用文件系统级设置。“—”表示这条绑定不管这一部分。</Note>
            <div className="table-wrap">
              <table style={{ minWidth: 860 }}>
                <thead>
                  <tr>
                    <th>顺序</th><th>文件标签</th>
                    {PARTS.map((x) => <th key={x.key}>{x.label}</th>)}
                    <th>命中的文件</th><th>状态</th><th />
                  </tr>
                </thead>
                <tbody>
                  {p.bindings.map((r, i) => (
                    <tr key={r.id}>
                      <td>
                        <div className="row" style={{ flexWrap: 'nowrap', gap: 4 }}>
                          <b style={{ minWidth: 14 }}>{i + 1}</b>
                          <button type="button" className="btn small" aria-label={`第 ${i + 1} 条上移`} disabled={i === 0} onClick={() => p.onMove(r.id, -1)}>↑</button>
                          <button type="button" className="btn small" aria-label={`第 ${i + 1} 条下移`} disabled={i === p.bindings.length - 1} onClick={() => p.onMove(r.id, 1)}>↓</button>
                        </div>
                      </td>
                      <td style={{ whiteSpace: 'nowrap' }}>{r.condition}</td>
                      {PARTS.map((x) => <td key={x.key} style={x.key === 'placement' ? { whiteSpace: 'nowrap' } : undefined}>{r.parts[x.key] ?? unset}</td>)}
                      <td>{r.files.toLocaleString()}</td>
                      <td><Chip kind={r.status.kind}>{r.status.text}</Chip></td>
                      <td><button type="button" className="btn small" onClick={() => p.onEdit(r.id)}>编辑</button></td>
                    </tr>
                  ))}
                  <tr>
                    <td><b>最后</b></td>
                    <td>文件系统级设置</td>
                    {PARTS.map((x) => (
                      <td key={x.key}>
                        {p.fsLevel.parts[x.key]}
                        {p.fsLevel.fromBuiltin.includes(x.key) && <div className="muted">内置默认</div>}
                      </td>
                    ))}
                    <td>{p.fsLevel.files.toLocaleString()}</td>
                    <td />
                    <td><button type="button" className="btn small" onClick={() => p.onEdit('fs')}>编辑</button></td>
                  </tr>
                </tbody>
              </table>
            </div>
          </div>
        </Card>

        {d && (
          <Card
            title={`绑定编辑${p.draftLabel ? ` · ${p.draftLabel}` : ''}`}
            right={
              <>
                <button type="button" className="btn small" onClick={p.onCancel}>取消</button>
                <button type="button" className="btn small primary" onClick={p.onSave}>保存</button>
              </>
            }
          >
            <div className="stack">
              <Field label="文件标签" mono value={d.condition} onChange={(v) => set('condition', v)} hint="写成 键=值；写多个用逗号隔开，文件的标签全部符合才命中。" />
              <div className="grid2" style={{ gap: 28 }}>
                <PartSwitch label="预期位置" on={d.setPlacement} onChange={(v) => set('setPlacement', v)}>
                  <Select label="用哪个预期位置" value={d.placement} options={p.placements.map((x) => ({ value: x.name, label: x.name }))} onChange={(v) => set('placement', v)} />
                  {picked && <RequirementList requirements={picked.requirements} />}
                </PartSwitch>
                <PartSwitch label="写策略" on={d.setWrite} onChange={(v) => set('setWrite', v)}>
                  <Field label="写入时先写几份" value={d.writeFirst} onChange={(v) => set('writeFirst', v)} hint="数字，或“全部”。其余的在后台补齐。" />
                  <Field label="写成的少于几份时写入失败" value={d.writeAtLeast} onChange={(v) => set('writeAtLeast', v)} hint="数字，或“全部”，不能大于上一项。" />
                  <Note kind="info">存储位置离线或写满时，这两个数不会自动降低：能写的不够“先写”时有几个写几个，不够“至少”时写入失败。大于预期位置的份数时按“全部”算。</Note>
                  <Check label="先写到写缓存" hint="写缓存写完即回报，这时还没有持久副本；上面两项不起作用。" checked={d.writeCache} onChange={(v) => set('writeCache', v)} />
                </PartSwitch>
                <PartSwitch label="读策略" on={d.setRead} onChange={(v) => set('setRead', v)}>
                  <Check label="读到没有缓存副本的数据时建缓存" hint={d.readCacheText} checked={d.readCache} onChange={(v) => set('readCache', v)} />
                </PartSwitch>
                <PartSwitch label="存储形态" on={d.setForm} onChange={(v) => set('setForm', v)}>
                  <Field label="object 最大大小" value={d.objectMax} onChange={(v) => set('objectMax', v)} hint="只影响之后新写入的数据。" />
                  <Check label="压缩" checked={d.compress} onChange={(v) => set('compress', v)} hint={<Pending>未实现</Pending>} />
                  <Check label="加密" checked={d.encrypt} onChange={(v) => set('encrypt', v)} hint={<Pending>未实现，需要先设计密钥管理</Pending>} />
                </PartSwitch>
              </div>
            </div>
          </Card>
        )}

        {p.preview && (
          <Card title="保存前预览">
            <div className="stack" style={{ gap: 14 }}>
              {p.preview.conflict && <Note kind="warn">{p.preview.conflict}</Note>}
              <div className="grid4">
                <div><div className="muted">受影响的文件</div><div className="big">{p.preview.files.toLocaleString()}</div></div>
                <div><div className="muted">涉及数据</div><div className="big">{size(p.preview.bytes)}</div></div>
                <div><div className="muted">从哪里到哪里</div><div style={{ marginTop: 6 }}>{p.preview.from}<br />→ {p.preview.to}</div></div>
                <div><div className="muted">目标空间</div><div style={{ marginTop: 6 }}><Chip kind={p.preview.space.ok ? 'ok' : 'bad'}>{p.preview.space.text}</Chip></div></div>
              </div>
              <Note kind="info">保存后不会立刻全部生效：新写入马上按新的绑定放，已有的文件等下一次全量调和时搬。搬完之前旧副本不会删。</Note>
            </div>
          </Card>
        )}

        <Card title="命名的预期位置" right={<button type="button" className="btn small" onClick={p.onNewPlacement}>新建</button>}>
          <div className="stack" style={{ gap: 0 }}>
            {p.placements.map((x) => (
              <div key={x.name} className="row" style={{ padding: '12px 0', borderBottom: '1px solid var(--line-soft)', alignItems: 'flex-start', flexWrap: 'nowrap', gap: 16 }}>
                <div style={{ flex: '0 0 96px' }}>
                  <div className="row-title">{x.name}</div>
                  <span className="muted">{x.usedBy ? `${x.usedBy} 处在用` : '没有用到'}</span>
                </div>
                <div style={{ flex: 1, minWidth: 0 }}><RequirementList requirements={x.requirements} /></div>
                <button type="button" className="btn small" onClick={() => p.onEditPlacement(x.name)}>编辑</button>
              </div>
            ))}
            {p.placementDraft && <PlacementEditor d={p.placementDraft} onChange={p.onPlacementDraft} onSave={p.onSavePlacement} onCancel={p.onCancelPlacement} />}
          </div>
        </Card>

        <Card title="新文件规则" right={<span className="muted">设在目录上，在文件页里对目录设置</span>}>
          <div className="stack" style={{ gap: 12 }}>
            <Note kind="info">在这些目录及其子目录里新建的普通文件会自动带上标签；文件自己改名或移动时按新名字和新目录重新算。已有的文件不受影响，要用“对已有文件应用”。手动打的标签不会被规则改动。目录被删除后规则不会跟着消失，而是列在这里等你处理；同名目录重建后不会自动接回。删除规则不会去掉它打过的标签。</Note>
            {live.map(rulesOf)}
            {orphans.length > 0 && orphans.length <= ORPHANS_SHOWN && orphans.map(rulesOf)}
            {orphans.length > ORPHANS_SHOWN && (
              <details style={{ borderTop: '1px solid var(--line-soft)', paddingTop: 12 }}>
                <summary style={{ cursor: 'pointer', fontWeight: 500 }}>{`失效的规则（${orphans.length} 条，目录已删除）`}</summary>
                <div className="stack" style={{ gap: 12, marginTop: 12 }}>{orphans.map(rulesOf)}</div>
              </details>
            )}
          </div>
        </Card>
      </div>
    </div>
  )
}

function RequirementList({ requirements }: { requirements: Requirement[] }) {
  return (
    <div className="stack" style={{ gap: 8 }}>
      {requirements.map((r, i) => (
        <div key={i}>
          <div>{requirementText(r)}</div>
          {r.matched.length ? <span className="muted">现在匹配：{r.matched.join('、')}</span> : <Chip kind="warn">没有存储位置符合，这一条永远达不成</Chip>}
        </div>
      ))}
    </div>
  )
}

/** 编辑一个命名的预期位置：每条要求是一句填空的话，旁边列出选择器现在匹配到的存储位置。 */
function PlacementEditor({ d, onChange, onSave, onCancel }: { d: NamedPlacement; onChange: (d: NamedPlacement) => void; onSave: () => void; onCancel: () => void }) {
  const edit = (i: number, patch: Partial<Requirement>) => onChange({ ...d, requirements: d.requirements.map((r, j) => (j === i ? { ...r, ...patch } : r)) })
  return (
    <div className="stack" style={{ gap: 14, paddingTop: 16 }}>
      <Field label="名称" value={d.name} onChange={(v) => onChange({ ...d, name: v })} />
      {d.requirements.map((r, i) => (
        <div key={i} className="stack" style={{ gap: 6 }}>
          <div className="row" style={{ alignItems: 'flex-end' }}>
            <div style={{ flex: '0 0 88px' }}><Field label="存几份" value={r.n} onChange={(v) => edit(i, { n: v })} /></div>
            <div style={{ flex: '1 1 200px' }}><Field label="放在哪些存储位置" mono value={r.selector} onChange={(v) => edit(i, { selector: v })} placeholder="留空表示任意存储位置" /></div>
            <div style={{ flex: '1 1 160px' }}><Field label="这个标签相同的至多一份" mono value={r.spread} onChange={(v) => edit(i, { spread: v })} placeholder="例如 disk；留空不限" /></div>
            <button type="button" className="btn" onClick={() => onChange({ ...d, requirements: d.requirements.filter((_, j) => j !== i) })}>删除</button>
          </div>
          {r.matched.length ? <span className="muted">现在匹配：{r.matched.join('、')}</span> : <Chip kind="warn">没有存储位置符合，这一条永远达不成</Chip>}
        </div>
      ))}
      <Note kind="info">“存几份”填数字，或 all（符合的每个存储位置各一份）。“放在哪些存储位置”填存储位置标签（键=值），或直接点名存储位置。只按标签和名字挑，不看在线状态和可用空间：拔掉一块盘不会让预期变化、引起来回搬数据。</Note>
      <div className="row">
        <button type="button" className="btn" onClick={() => onChange({ ...d, requirements: [...d.requirements, { n: '1', selector: '', spread: '', matched: [] }] })}>＋ 添加一条要求</button>
        <span style={{ flex: 1 }} />
        <button type="button" className="btn" onClick={onCancel}>取消</button>
        <button type="button" className="btn primary" onClick={onSave}>保存</button>
      </div>
    </div>
  )
}
