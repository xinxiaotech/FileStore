import { useEffect, useRef, type ReactNode } from 'react'
import { date, size } from '../format'
import type { BindingDraft, BindingRow, DraftNote, DefaultPolicy, NewFileRules, PendingChange, PolicyParts, PolicyPreview, ReplicaRequirement, ReplicaRequirementClause } from '../model/policy'
import { tagsText } from '../model/tag'
import { clauseText, namedText } from './clause'
import { LocationSelector, type PickableLocation } from './LocationSelector'
import { TagsField } from './TagsField'
import { Card, Check, Chip, CountField, DurationField, Field, InfoTip, Note, PageHead, Pending, Select, SizeField, TagChip } from './parts'

export interface PolicyViewProps {
  /** 按先后顺序；后端还没有绑定时不给（这时所有文件都用默认策略）。 */
  bindings?: BindingRow[]
  defaultPolicy: DefaultPolicy
  /** 现在生效的默认策略按当前存储位置算出的提示，例如保底份数凑不出；没有就是空。 */
  notes?: DraftNote[]
  /** 起了名字的副本要求；后端还没有时不给。 */
  replicaRequirements?: ReplicaRequirement[]
  /** 新文件规则：设在目录上的，和失效的（目录已删除）。 */
  newFileRules: NewFileRules[]
  /** 正在编辑的绑定或默认策略；没有就不显示编辑区。 */
  draft?: BindingDraft
  /** 编辑的是一条绑定，还是默认策略。默认策略没有文件标签条件，不设置的部分用内置默认。默认是绑定。 */
  draftTarget?: 'binding' | 'fs'
  /** 正在编辑的是哪条绑定，例如“第 3 条”；新建时为空。 */
  draftLabel?: string
  /** 正在编辑的绑定的 id（默认策略是 'fs'），表格里高亮这一行；新建时为空。 */
  draftId?: string
  /** 正在编辑的绑定按当前存储位置算出的提示，例如持久性窗口、没有写缓存却同时写 0 份；没有就是空。 */
  draftNotes?: DraftNote[]
  /** 保存后会怎样；还在算时不给，同时 previewLoading 为真，这时不能保存。 */
  preview?: PolicyPreview
  previewLoading?: boolean
  /** 点了就要做的改动（调整顺序、删除）：先显示预览，确认后才保存；没有就不显示。 */
  pending?: PendingChange
  /** 上次没有保存成的原因，写在那一处的按钮上面；填的都还在。 */
  failed?: { at: 'draft' | 'requirement' | 'pending'; text: string }
  /** 正在保存：整页先不能改，也不能取消或换去编辑别的；没有保存成的原因要写回同一处。 */
  saving?: boolean
  onConfirmPending?: () => void
  onCancelPending?: () => void
  onDraft: (d: BindingDraft) => void
  onNewBinding: () => void
  /** id 是绑定的 id，或 'fs'（默认策略）。 */
  onEdit: (id: string) => void
  /** 调整先后顺序：by 为 -1 上移，1 下移。 */
  onMove: (id: string, by: -1 | 1) => void
  onSave: () => void
  onCancel: () => void
  /** 删除正在编辑的绑定；新建的绑定和默认策略不给。 */
  onDelete?: () => void
  onNewReplicaRequirement: () => void
  /** 在编辑区的下拉框里选了“新建副本要求…”：打开下面的副本要求编辑器，保存后填回这一项。 */
  onNewReplicaRequirementFor: (part: RequirementPart) => void
  /** 正在新建的副本要求保存后要填回编辑区的哪一项；不是从下拉框来的为空。 */
  replicaRequirementFor?: RequirementPart
  /** 编辑默认策略时，备用存储位置的选择器现在匹配到的存储位置。 */
  fallbackMatched?: string[]
  /** 有的存储位置加密、有的不加密时，不加密的那些的名字。 */
  notEncrypted?: string[]
  /** 现有的存储位置，点名时从里面勾选。 */
  locations: PickableLocation[]
  onEditReplicaRequirement: (name: string) => void
  /**
   * 从别的页面点了某个副本要求过来（例如存储位置详情）：这一行加底色。
   * 滚到它由切换页面的外层做（行上有 data-requirement），视图不在挂载时滚动页面。
   */
  focusRequirement?: string
  /** 正在编辑的副本要求；没有就不显示编辑区。 */
  replicaRequirementDraft?: ReplicaRequirement
  onReplicaRequirementDraft: (d: ReplicaRequirement) => void
  /** 正在编辑的副本要求保存后会怎样；新建的没有文件受影响，不给。 */
  replicaRequirementPreview?: PolicyPreview
  replicaRequirementPreviewLoading?: boolean
  /** 正在编辑的副本要求的提示，例如名字重复、条目写得不对；bad 的不能保存。 */
  replicaRequirementNotes?: DraftNote[]
  onSaveReplicaRequirement: () => void
  onCancelReplicaRequirement: () => void
  /** 删除正在编辑的副本要求；新建的不给。还被引用时按钮不可点。 */
  onDeleteReplicaRequirement?: () => void
  onEditRules: (rules: NewFileRules) => void
  /** 对这个目录下已有的文件按规则打一遍标签。 */
  onApplyRules: (rules: NewFileRules) => void
  /** 删除一条失效的规则（目录已删除）。它打过的标签保留。 */
  onDeleteRules: (rules: NewFileRules) => void
  /** 把一条失效的规则重新设到另一个目录上。 */
  onReattachRules: (rules: NewFileRules) => void
}

/** 编辑区里选副本要求的三处。 */
export type RequirementPart = 'durable' | 'readCache' | 'writeCache'
const REQUIREMENT_PART_LABEL: Record<RequirementPart, string> = { durable: '持久副本要求', readCache: '读缓存', writeCache: '写缓存' }
/** 下拉框里“新建副本要求…”的值；副本要求的名字不会是它。 */
const NEW_REQUIREMENT = '__new__'

const PARTS: { key: keyof PolicyParts; label: string }[] = [
  { key: 'durable', label: '持久副本要求' },
  { key: 'minCopies', label: '保底份数' },
  { key: 'read', label: '读策略' },
  { key: 'write', label: '写策略' },
  { key: 'form', label: '存储形态' },
]


/** 失效的规则不超过这么多条时直接列出，更多就折叠。 */
const ORPHANS_SHOWN = 3

const unset = <span className="muted">—</span>

function PartSwitch(p: { label: string; on: boolean; offText: string; onChange: (v: boolean) => void; children: ReactNode }) {
  return (
    <div className="stack" style={{ gap: 12 }}>
      <Check label={<b>{`设置${p.label}`}</b>} checked={p.on} onChange={p.onChange} />
      {p.on ? p.children : <span className="muted">{p.offText}</span>}
    </div>
  )
}

export function PolicyView(p: PolicyViewProps) {
  const d = p.draft
  const set = <K extends keyof BindingDraft>(k: K, v: BindingDraft[K]) => d && p.onDraft({ ...d, [k]: v })
  const todo = <Pending state="未实现" />
  const requirements = p.replicaRequirements ?? []
  const bindings = p.bindings ?? []
  const find = (name: string) => requirements.find((x) => x.name === name)
  const fs = p.draftTarget === 'fs'
  const offText = (k: keyof PolicyParts) => (fs ? `不设置：用内置默认（${p.defaultPolicy.builtin[k]}）。` : '不设置：由排在后面的绑定或默认策略决定。')
  const options = [...requirements.map((x) => ({ value: x.name, label: x.name })), { value: NEW_REQUIREMENT, label: '新建副本要求…' }]
  const pick = (part: RequirementPart) => (v: string) => (v === NEW_REQUIREMENT ? p.onNewReplicaRequirementFor(part) : set(part, v))
  const live = p.newFileRules.filter((x) => x.orphanedAt === undefined)
  const orphans = p.newFileRules.filter((x) => x.orphanedAt !== undefined)
  const rulesOf = (x: NewFileRules) => (
    <div key={x.id} style={{ borderTop: '1px solid var(--line-soft)', paddingTop: 12 }}>
      <div className="row" style={{ justifyContent: 'space-between' }}>
        <div className="row">
          <span className="mono row-title">{x.dir}</span>
          {x.orphanedAt !== undefined && <Chip kind="warn">{`目录已于 ${date(x.orphanedAt)} 删除，规则已失效`}</Chip>}
        </div>
        {x.orphanedAt === undefined ? (
          <div className="row">
            <button type="button" className="btn small" onClick={() => p.onEditRules(x)}>编辑</button>
            <button type="button" className="btn small" onClick={() => p.onApplyRules(x)}>对已有文件应用…</button>
          </div>
        ) : (
          <div className="row">
            <button type="button" className="btn small" onClick={() => p.onReattachRules(x)}>重新设到别的目录</button>
            <button type="button" className="btn small danger" onClick={() => p.onDeleteRules(x)}>删除规则</button>
          </div>
        )}
      </div>
      <div className="table-wrap">
        <table style={{ minWidth: 520, tableLayout: 'fixed' }}>
          <colgroup><col style={{ width: '28%' }} /><col /><col style={{ width: 150 }} /></colgroup>
          <thead><tr><th>扩展名</th><th>自动加的标签</th><th>带着这些标签的文件</th></tr></thead>
          <tbody>
            {x.rules.map((r) => (
              <tr key={r.extensions}>
                <td>{r.extensions ? <span className="mono">{r.extensions}</span> : '其他所有文件'}</td>
                <td><div className="row" style={{ gap: 6 }}>{r.fileTags.map((l) => <TagChip key={l.key} k={l.key} v={l.value} />)}</div></td>
                <td>{r.fileCount.toLocaleString()}</td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </div>
  )
  return (
    <fieldset className="fs plain" disabled={p.saving}>
      <PageHead title="放置策略" lead="决定数据放在哪些存储位置、读写时怎样用缓存。给文件打标签，再把标签绑定到策略；没有绑定管到的部分用默认策略。">
        <button type="button" className="btn primary" onClick={p.onNewBinding}>新建绑定</button>
      </PageHead>
      <div className="stack">
        <Card title="绑定" right={p.bindings ? <Chip kind="mute">{`共 ${p.bindings.length} 条`}</Chip> : <Pending state="未实现">按文件标签绑定</Pending>}>
          <div className="stack" style={{ gap: 12 }}>
            {p.bindings
              ? <Note kind="info">五个部分分别决定：每一部分用排在最前面、命中并且设置了它的那条绑定；都没有就用默认策略。“—”表示这条绑定不管这一部分。</Note>
              : <Note kind="info">按文件标签给文件绑定策略还没有实现：现在所有文件都用下面的默认策略。</Note>}
            <div className="table-wrap">
              <table className="narrow" style={{ minWidth: 860 }}>
                <thead>
                  <tr>
                    <th>顺序</th><th>文件标签</th>
                    {PARTS.map((x) => <th key={x.key} style={{ minWidth: 76 }}>{x.label}{x.key === 'durable' && <InfoTip label="持久副本要求">持久副本放几份、放在哪里。和缓存副本不同，持久副本一直留着。</InfoTip>}</th>)}
                    <th>命中的文件</th><th />
                  </tr>
                </thead>
                <tbody>
                  {bindings.map((r, i) => (
                    <tr key={r.id} className={d && p.draftId === r.id ? 'selected' : undefined}>
                      <td>
                        <div className="row" style={{ flexWrap: 'nowrap', gap: 4 }}>
                          <b style={{ minWidth: 14 }}>{i + 1}</b>
                          <button type="button" className="btn small" aria-label={`第 ${i + 1} 条上移`} disabled={i === 0} onClick={() => p.onMove(r.id, -1)}>↑</button>
                          <button type="button" className="btn small" aria-label={`第 ${i + 1} 条下移`} disabled={i === bindings.length - 1} onClick={() => p.onMove(r.id, 1)}>↓</button>
                        </div>
                      </td>
                      <td data-label="文件标签" style={{ whiteSpace: 'nowrap' }}>{tagsText(r.condition)}</td>
                      {PARTS.map((x) => <td key={x.key} data-label={x.label} style={x.key === 'durable' ? { whiteSpace: 'nowrap' } : undefined}>{r.parts[x.key] ?? unset}</td>)}
                      <td data-label="命中的文件">
                        <div className="stack" style={{ gap: 4, alignItems: 'flex-start' }}>
                          {r.fileCount.toLocaleString()}
                          {r.placement === undefined ? <Pending state="未实现">持久副本要求是否达成</Pending> : <PlacementState s={r.placement} files={r.fileCount} />}
                        </div>
                      </td>
                      <td><button type="button" className="btn small" onClick={() => p.onEdit(r.id)}>编辑</button></td>
                    </tr>
                  ))}
                  <tr className={d && p.draftId === 'fs' ? 'selected' : undefined}>
                    <td style={{ whiteSpace: 'nowrap' }}><b>最后</b></td>
                    <td style={{ whiteSpace: 'nowrap' }}>默认策略</td>
                    {PARTS.map((x) => (
                      <td key={x.key} data-label={x.label} style={p.defaultPolicy.parts[x.key] == null ? { whiteSpace: 'nowrap' } : undefined}>
                        <div>
                          {p.defaultPolicy.parts[x.key] ?? todo}
                          {p.defaultPolicy.fromBuiltin.includes(x.key) && <div className="muted">内置默认</div>}
                        </div>
                      </td>
                    ))}
                    <td data-label="命中的文件" style={{ whiteSpace: 'nowrap' }}>{p.defaultPolicy.fileCount != null ? <div>{p.defaultPolicy.fileCount.toLocaleString()}<div className="muted">一条绑定都没命中{p.defaultPolicy.filesAgo && <><br />{`文件数是 ${p.defaultPolicy.filesAgo}数的`}</>}</div></div> : todo}</td>
                    <td><button type="button" className="btn small" onClick={() => p.onEdit('fs')}>编辑</button></td>
                  </tr>
                </tbody>
              </table>
            </div>
            {p.notes?.map((x) => <Note key={x.text} kind={x.kind}>{x.text}</Note>)}
            {p.defaultPolicy.fallback ? (
              <div className="muted">
                {p.defaultPolicy.fallback.named
                  ? `备用存储位置：${namedText(p.defaultPolicy.fallback.named)}。`
                  : p.defaultPolicy.fallback.selector
                  ? `备用存储位置：${p.defaultPolicy.fallback.selector}（现在匹配：${p.defaultPolicy.fallback.matched.join('、') || '没有'}）。`
                  : '备用存储位置：不用。持久副本要求和写缓存凑不够保底份数时，写入会失败。'}
                {p.defaultPolicy.onFallback && `现在有 ${p.defaultPolicy.onFallback.objectCount.toLocaleString()} 个 object（${size(p.defaultPolicy.onFallback.bytes)}）临时放在那里${p.defaultPolicy.onFallback.ago ? `（${p.defaultPolicy.onFallback.ago}数的）` : ''}。`}
                {' 在默认策略里修改。'}
              </div>
            ) : (
              <div className="row"><span className="muted">备用存储位置：持久副本要求和写缓存凑不够保底份数时临时放副本的地方。现在凑不够时写入会失败。</span>{todo}</div>
            )}
          </div>
        </Card>

        {p.pending && (
          <Card title={`确认：${p.pending.title}`}>
            <div className="stack">
              {p.pending.error ? <Note kind="bad">{p.pending.error}</Note> : <PreviewBlock preview={p.pending.preview} />}
              {p.failed?.at === 'pending' && <Note kind="bad">{p.failed.text}</Note>}
              <div className="row">
                <span style={{ flex: 1 }} />
                <button type="button" className="btn" onClick={p.onCancelPending}>取消</button>
                <button type="button" className="btn primary" disabled={!p.pending.preview || !!p.pending.error} onClick={p.onConfirmPending}>{p.saving ? '正在保存…' : '确认'}</button>
              </div>
            </div>
          </Card>
        )}

        {d && (
          <Card
            title={fs ? '编辑默认策略' : `绑定编辑${p.draftLabel ? ` · ${p.draftLabel}` : ''}`}
          >
            <div className="stack">
              {!fs && <TagsField label="文件标签条件" kind="file" tags={d.condition} onChange={(v) => set('condition', v)} addLabel="＋ 添加一个条件" hint="文件的标签全部符合才命中。" />}
              <div className="grid2" style={{ gap: 28 }}>
                <PartSwitch offText={offText('durable')} label="持久副本要求" on={d.setDurable} onChange={(v) => set('setDurable', v)}>
                  <Select label="用哪个副本要求" value={d.durable} options={d.durable ? options : [{ value: '', label: '选一个副本要求' }, ...options]} onChange={pick('durable')} />
                  <Picked of={find(d.durable)} />
                </PartSwitch>
                <PartSwitch offText={offText('minCopies')} label="保底份数" on={d.setMinCopies} onChange={(v) => set('setMinCopies', v)}>
                  <CountField label="至少保有几份" min={1} allowAll={false} value={d.minCopies} onChange={(v) => set('minCopies', v === 'all' ? 1 : v)} hint="持久副本和缓存副本都算。写入要达到它才算写好；淘汰缓存、移除多余的副本都不会让副本少于它。" />
                  <Field label="按哪个存储位置标签计" mono value={d.countBy} onChange={(v) => set('countBy', v)} placeholder="例如 disk；留空按存储位置计" hint="这个标签相同的存储位置只算一份。没有这个标签的存储位置各算一份：每个存储位置本来就是独立的设备时不用打；同一块物理盘上的多个存储位置要打上相同的标签。" />
                  <Note kind="info">持久副本要求和写缓存凑不够时（包括存储位置离线或写满），用备用存储位置补；还凑不够，写入会失败，不会悄悄少存。</Note>
                </PartSwitch>
                <PartSwitch offText={offText('read')} label="读策略" on={d.setRead} onChange={(v) => set('setRead', v)}>
                  <Select label="读缓存" value={d.readCache} options={[{ value: '', label: '不建缓存' }, ...options]} onChange={pick('readCache')} hint="读到的数据不在所选副本要求的存储位置上时，在后台按它建缓存副本，过了有效期淘汰。" />
                  {d.readCache && (
                    <>
                      <Picked of={find(d.readCache)} />
                      <DurationField label="读缓存有效期" value={d.readTtl} onChange={(v) => set('readTtl', v)} hint="从最后一次读取起算：读到读缓存这里的副本时续期，写缓存写下的也算。" />
                    </>
                  )}
                </PartSwitch>
                <PartSwitch offText={offText('write')} label="写策略" on={d.setWrite} onChange={(v) => set('setWrite', v)}>
                  <CountField label="同时写几份持久副本" min={0} value={d.concurrentCopies} onChange={(v) => set('concurrentCopies', v)} hint="“全部”是持久副本要求的份数。写成的副本达到保底份数就算写好，其余在后台接着写，没有同时写的由后台补齐。配了写缓存时可以填 0：写入时只写写缓存，不直接写任何持久副本，持久副本由后台从写缓存复制。" />
                  <Select label="写缓存" value={d.writeCache} options={[{ value: '', label: '不用写缓存' }, ...options]} onChange={pick('writeCache')} hint="写入时总是同时全部写到这里，不算在上面的份数里；写缓存的副本算进保底份数。写缓存的存储位置不接收新数据时（写满、触到保留空间、离线），改为直接写持久副本。" />
                  {d.writeCache && (
                    <>
                      <Picked of={find(d.writeCache)} />
                      <DurationField label="写缓存有效期" value={d.writeTtl} onChange={(v) => set('writeTtl', v)} hint="从写入时起算，不随读取续期。到期后，副本少于保底份数时仍不淘汰。" />
                    </>
                  )}
                </PartSwitch>
                {p.defaultPolicy.parts.form == null ? (
                  <div className="stack" style={{ gap: 12 }}>
                    <b>存储形态</b>
                    <div className="row"><span className="muted">object 最大大小</span>{todo}</div>
                  </div>
                ) : (
                  <PartSwitch offText={offText('form')} label="存储形态" on={d.setForm} onChange={(v) => set('setForm', v)}>
                    <SizeField label="object 最大大小" value={d.objectMax} onChange={(v) => set('objectMax', v)} hint="只影响之后新写入的数据。" />
                  </PartSwitch>
                )}
              </div>
              {fs && !p.defaultPolicy.fallback && <div className="row"><span className="muted">备用存储位置</span>{todo}</div>}
              {fs && p.defaultPolicy.fallback && (
                <div className="stack" style={{ gap: 6 }}>
                  <LocationSelector label="备用存储位置" selector={d.fallback} named={d.fallbackNamed} locations={p.locations} placeholder="键=值，几个用逗号分隔；留空表示不用" onChange={(v) => p.onDraft({ ...d, fallback: v.selector, fallbackNamed: v.named })} />
                  <small className="hint">持久副本要求和写缓存凑不够保底份数时（例如存储位置离线或写满），临时把副本放到这里，持久副本补齐之后淘汰。不用时凑不够就写入失败。不会自动包括以后新加的存储位置，除非按标签写而标签正好符合。</small>
                  {!d.fallbackNamed && d.fallback.trim() ? <span className="muted">{p.fallbackMatched?.length ? `现在匹配：${p.fallbackMatched.join('、')}` : '现在没有存储位置符合'}</span> : null}
                </div>
              )}
              {p.notEncrypted && p.notEncrypted.length > 0 && <Note kind="info">{`没有加密的存储位置：${p.notEncrypted.join('、')}。持久副本要求、读缓存、写缓存${fs ? '、备用存储位置' : '和默认策略里的备用存储位置'}用到它们时，放到那里的副本不加密。`}</Note>}
              {p.draftNotes?.map((x) => <Note key={x.text} kind={x.kind}>{x.text}</Note>)}
              {(p.preview || p.previewLoading) && <PreviewBlock preview={p.preview} />}
              {p.failed?.at === 'draft' && <Note kind="bad">{p.failed.text}</Note>}

              <div className="row">
                {p.onDelete && !fs && <button type="button" className="btn danger" onClick={p.onDelete}>删除这条绑定</button>}
                <span style={{ flex: 1 }} />
                <button type="button" className="btn" onClick={p.onCancel}>取消</button>
                <button type="button" className="btn primary" disabled={p.previewLoading || p.draftNotes?.some((x) => x.kind === 'bad')} title={p.previewLoading ? '算出保存后会怎样之后才能保存' : undefined} onClick={p.onSave}>{p.saving ? '正在保存…' : '保存'}</button>
              </div>
            </div>
          </Card>
        )}

        {!p.replicaRequirements && (
          <Card title="副本要求" right={todo}>
            <span className="muted">起了名字的副本要求：用几个条目描述在哪些存储位置各放几份，给持久副本要求、读缓存、写缓存选用。现在持久副本要求和缓存直接在默认策略里填。</span>
          </Card>
        )}
        {p.replicaRequirements && (
        <Card title="副本要求" right={<button type="button" className="btn small" onClick={p.onNewReplicaRequirement}>新建</button>}>
          <div className="stack" style={{ gap: 0 }}>
            <Note kind="info">副本要求描述在哪些存储位置各放一份。持久副本要求、读缓存、写缓存都从这里选。</Note>
            {requirements.map((x) => (
              <div key={x.name} data-requirement={x.name} className={'row' + (x.name === p.focusRequirement ? ' focused' : '')} style={{ padding: '12px 0', borderBottom: '1px solid var(--line-soft)', alignItems: 'flex-start', flexWrap: 'nowrap', gap: 16 }}>
                <div style={{ flex: '0 0 clamp(96px, 22%, 200px)', overflowWrap: 'anywhere' }}>
                  <div className="row-title">{x.name}</div>
                  <span className="muted">{x.usedBy.length ? x.usedBy.map((u) => <div key={u}>{u}</div>) : '没有用到'}</span>
                </div>
                <div style={{ flex: 1, minWidth: 0 }}><ClauseList clauses={x.clauses} /></div>
                <button type="button" className="btn small" onClick={() => p.onEditReplicaRequirement(x.name)}>编辑</button>
              </div>
            ))}
            {p.replicaRequirementDraft && <ReplicaRequirementEditor saving={p.saving} failed={p.failed?.at === 'requirement' ? p.failed.text : undefined} d={p.replicaRequirementDraft} fillsIn={p.replicaRequirementFor && REQUIREMENT_PART_LABEL[p.replicaRequirementFor]} notes={p.replicaRequirementNotes} preview={p.replicaRequirementPreview} previewLoading={p.replicaRequirementPreviewLoading} onChange={p.onReplicaRequirementDraft} onSave={p.onSaveReplicaRequirement} onCancel={p.onCancelReplicaRequirement} onDelete={p.onDeleteReplicaRequirement} locations={p.locations} />}
          </div>
        </Card>
        )}

        <Card title="新文件规则" right={<span className="muted">设在目录上，在文件页里对目录设置</span>}>
          <div className="stack" style={{ gap: 12 }}>
            <Note kind="info">在这些目录及其子目录里新建的普通文件会自动带上标签。规则只在文件新建时打一次，之后改名、移动都不会再算；已有的文件和移进来的文件不受影响，要用“对已有文件应用”。不是规则打的标签（在网页、挂载、命令行或别的程序里打的）规则不会去改。目录被删除后规则不会跟着消失，而是列在这里等你处理；同名目录重建后不会自动接回。删除规则不会去掉它打过的标签。</Note>
            {p.newFileRules.length === 0 && <span className="muted">还没有目录设新文件规则。在文件页选中一个目录，点“新文件规则…”。</span>}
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
    </fieldset>
  )
}

/** 保存后会怎样：受影响的文件、要复制和回收的数据、目标空间。preview 还在算时不给。 */
function PreviewBlock({ preview: v }: { preview?: PolicyPreview }) {
  if (!v) {
    return (
      <div className="stack preview" style={{ gap: 10 }}>
        <div className="label">保存后会怎样</div>
        <span className="muted">正在估算…</span>
      </div>
    )
  }
  return (
    <div className="stack preview" style={{ gap: 14 }}>
      <div className="label">保存后会怎样</div>
      {v.conflict && <Note kind="warn">{v.conflict}</Note>}
      {v.space && !v.space.ok && <Note kind="bad">{v.space.text}</Note>}
      {v.fewerCopies && <Note kind="warn">{v.fewerCopies}</Note>}
      {v.later && <Note kind="warn">{v.later}</Note>}
      <div className="grid4">
        <div><div className="muted">受影响的文件</div><div className="big">{v.fileCount.toLocaleString()}</div></div>
        <div>
          <div className="muted">要复制</div>
          <div className="big">{v.copyBytes ? size(v.copyBytes) : '不用复制'}</div>
          {v.moves.length > 0 && <div className="muted">{v.moves.join('；')}</div>}
        </div>
        <div>
          <div className="muted">要移除</div>
          <div className="big">{v.reclaimBytes ? size(v.reclaimBytes) : '没有'}</div>
          {v.reclaimFrom.length > 0 && <div className="muted">{`多出的副本，在 ${v.reclaimFrom.join('、')} 上`}</div>}
        </div>
        <div><div className="muted">目标空间</div><div style={{ marginTop: 6 }}>{v.space ? <Chip kind={v.space.ok ? 'ok' : 'bad'}>{v.space.ok ? v.space.text : '不足'}</Chip> : <span className="muted">不用复制</span>}</div></div>
      </div>
      <Note kind="info">新写入马上按新的设置放；已有的文件保存后会尽快做一次全量调和来搬。新副本建好之前，旧副本不会删。</Note>
    </div>
  )
}

/** 选中的副本要求有哪些条目；没选中就不显示。 */
function Picked({ of }: { of?: ReplicaRequirement }) {
  return of ? <ClauseList clauses={of.clauses} /> : null
}

function ClauseList({ clauses }: { clauses: ReplicaRequirementClause[] }) {
  return (
    <div className="stack" style={{ gap: 8 }}>
      {clauses.map((r, i) => (
        <div key={i}>
          <div>{clauseText(r)}</div>
          <Matched c={r} />
        </div>
      ))}
    </div>
  )
}

/** 编辑一个副本要求：每个条目是一句填空的话，旁边列出选择器现在匹配到的存储位置。 */
function ReplicaRequirementEditor({ saving, failed, d, fillsIn, notes, preview, previewLoading, onChange, onSave, onCancel, onDelete, locations }: { saving?: boolean; failed?: string; d: ReplicaRequirement; fillsIn?: string; notes?: DraftNote[]; preview?: PolicyPreview; previewLoading?: boolean; onChange: (d: ReplicaRequirement) => void; onSave: () => void; onCancel: () => void; onDelete?: () => void; locations: PickableLocation[] }) {
  const edit = (i: number, patch: Partial<ReplicaRequirementClause>) => onChange({ ...d, clauses: d.clauses.map((r, j) => (j === i ? { ...r, ...patch } : r)) })
  const box = useRef<HTMLDivElement>(null)
  // 从上面的下拉框跳过来的：滚到编辑器这里。
  useEffect(() => { if (fillsIn) box.current?.scrollIntoView({ block: 'nearest' }) }, [fillsIn])
  return (
    <div ref={box} className="stack" style={{ gap: 14, paddingTop: 16 }}>
      {fillsIn && <Note kind="info">{`保存后会填到上面正在编辑的“${fillsIn}”里。`}</Note>}
      <Field label="名称" value={d.name} onChange={(v) => onChange({ ...d, name: v })} />
      {d.clauses.map((r, i) => (
        <div key={i} className="stack" style={{ gap: 6 }}>
          <div className="row" style={{ alignItems: 'flex-end' }}>
            <div style={{ flex: '0 0 auto' }}><CountField label="存几份" min={1} value={r.n} onChange={(v) => edit(i, { n: v })} /></div>
            <div style={{ flex: '1 1 160px' }}><Field label="这个标签相同的至多一份" mono value={r.spreadBy} onChange={(v) => edit(i, { spreadBy: v })} placeholder="例如 disk；留空不限" /></div>
            <button type="button" className="btn" disabled={d.clauses.length === 1} title={d.clauses.length === 1 ? '至少要有一个条目' : undefined} onClick={() => onChange({ ...d, clauses: d.clauses.filter((_, j) => j !== i) })}>删除</button>
          </div>
          <LocationSelector label="放在哪些存储位置" selector={r.selector} named={r.named} locations={locations} placeholder="键=值，几个用逗号分隔；留空表示任意存储位置" onChange={(v) => edit(i, { selector: v.selector, named: v.named })} />
          <Matched c={r} />
        </div>
      ))}
      <Note kind="info">“存几份”选“全部”是符合的每个存储位置各一份。“放在哪些存储位置”按标签时填存储位置标签（键=值），几个用逗号分隔、全部符合才算；点名时从列表里勾选，之后改名不受影响。只看标签和点名，不看在线状态和可用空间：拔掉一块盘不会让预期变化、引起来回搬数据。“这个标签相同的至多一份”里，没有这个标签的存储位置各自算一组；同一块物理盘上的多个存储位置要打上相同的标签。</Note>
      {notes?.map((x) => <Note key={x.text} kind={x.kind}>{x.text}</Note>)}
      {(preview || previewLoading) && <PreviewBlock preview={preview} />}
      {failed && <Note kind="bad">{failed}</Note>}
      <div className="row">
        <button type="button" className="btn" onClick={() => onChange({ ...d, clauses: [...d.clauses, { n: 1, selector: '', spreadBy: '', matched: [] }] })}>＋ 添加一个条目</button>
        {onDelete && <button type="button" className="btn danger" disabled={d.usedBy.length > 0} onClick={onDelete}>删除这个副本要求</button>}
        <span style={{ flex: 1 }} />
        <button type="button" className="btn" onClick={onCancel}>取消</button>
        <button type="button" className="btn primary" disabled={previewLoading || notes?.some((x) => x.kind === 'bad')} title={previewLoading ? '算出保存后会怎样之后才能保存' : undefined} onClick={onSave}>{saving ? '正在保存…' : '保存'}</button>
      </div>
      {onDelete && d.usedBy.length > 0 && <span className="muted">{`还在用：${d.usedBy.join('、')}。改掉这些引用后才能删除。`}</span>}
    </div>
  )
}

/** 绑定的持久副本要求是否达成。没有设置持久副本要求的绑定不谈达成。 */
function PlacementState({ s, files }: { s: NonNullable<BindingRow['placement']> | null; files: number }) {
  if (s == null) return <span className="muted" title="这条绑定没有设置持久副本要求">—</span>
  if (files === 0) return <Chip kind="mute">还没有文件</Chip>
  if (s.state === 'met') return <Chip kind="ok">已达成</Chip>
  if (s.state === 'met-unavailable') {
    return (
      <>
        <Chip kind="warn">已达成 · 部分暂不可用</Chip>
        {s.files < files && <span className="muted">{`其中 ${s.files.toLocaleString()} 个文件有副本暂不可用`}</span>}
      </>
    )
  }
  return <Chip kind="warn">{`${s.files.toLocaleString()} 个文件未达成`}</Chip>
}

/**
 * 条目现在匹配到的存储位置。选择器留空时匹配任意存储位置，新加的条目在算出匹配之前也这样说。
 * 点名的已经写在条目里，只说有几个已经移除。
 */
function Matched({ c }: { c: ReplicaRequirementClause }) {
  if (c.named) {
    const removed = c.named.length - c.matched.length
    if (!c.named.length) return <span className="muted">至少选一个存储位置</span>
    return removed > 0 ? <div className="matched"><Chip kind="warn">{`点名的有 ${removed} 个已经移除${c.canFill === false ? '，剩下的凑不满要的份数，这个条目算未达成' : '，去掉或换掉它'}`}</Chip></div> : null
  }
  if (!c.selector.trim()) return <span className="muted">没写条件：任意存储位置都符合</span>
  if (!c.matched.length) return <div className="matched"><Chip kind="warn">现在没有存储位置符合，这个条目达不成</Chip></div>
  return <span className="muted">现在匹配：{c.matched.join('、')}</span>
}
