import { useEffect, useRef, type ReactNode } from 'react'
import { date, size } from '../format'
import type { BindingDraft, BindingRow, DraftNote, FsLevelSettings, NewFileRules, PolicyParts, PolicyPreview, ReplicaRequirement, ReplicaRequirementClause } from '../model/policy'
import { tagsText } from '../model/tag'
import { clauseText } from './clause'
import { TagsField } from './TagsField'
import { Card, Check, Chip, CountField, DurationField, Field, Note, PageHead, Pending, Select, SizeField, TagChip } from './parts'

export interface PolicyViewProps {
  /** 按先后顺序；后端还没有绑定时不给（这时所有文件都用文件系统级设置）。 */
  bindings?: BindingRow[]
  fsLevel: FsLevelSettings
  /** 现在生效的文件系统级设置按当前存储位置算出的提示，例如保底份数凑不出；没有就是空。 */
  notes?: DraftNote[]
  /** 起了名字的副本要求；后端还没有时不给（这时预期位置和缓存在编辑区里直接填，见 BindingDraft.inline）。 */
  replicaRequirements?: ReplicaRequirement[]
  /** 新文件规则；后端还没有时不给。 */
  newFileRules?: NewFileRules[]
  /** 正在编辑的绑定或文件系统级设置；没有就不显示编辑区。 */
  draft?: BindingDraft
  /** 编辑的是一条绑定，还是文件系统级设置。文件系统级设置没有文件标签条件，不设置的部分用内置默认。默认是绑定。 */
  draftTarget?: 'binding' | 'fs'
  /** 正在编辑的是哪条绑定，例如“第 3 条”；新建时为空。 */
  draftLabel?: string
  /** 正在编辑的绑定的 id（文件系统级设置是 'fs'），表格里高亮这一行；新建时为空。 */
  draftId?: string
  /** 正在编辑的绑定按当前存储位置算出的提示，例如持久性窗口、没有写缓存却同时写 0 份；没有就是空。 */
  draftNotes?: DraftNote[]
  preview?: PolicyPreview
  onDraft: (d: BindingDraft) => void
  onNewBinding: () => void
  /** id 是绑定的 id，或 'fs'（文件系统级设置）。 */
  onEdit: (id: string) => void
  /** 调整先后顺序：by 为 -1 上移，1 下移。 */
  onMove: (id: string, by: -1 | 1) => void
  onSave: () => void
  onCancel: () => void
  /** 删除正在编辑的绑定；新建的绑定和文件系统级设置不给。 */
  onDelete?: () => void
  onNewReplicaRequirement: () => void
  /** 在编辑区的下拉框里选了“新建副本要求…”：打开下面的副本要求编辑器，保存后填回这一项。 */
  onNewReplicaRequirementFor: (part: RequirementPart) => void
  /** 正在新建的副本要求保存后要填回编辑区的哪一项；不是从下拉框来的为空。 */
  replicaRequirementFor?: RequirementPart
  /** 编辑文件系统级设置时，备用存储位置的选择器现在匹配到的存储位置。 */
  fallbackMatched?: string[]
  onEditReplicaRequirement: (name: string) => void
  /**
   * 从别的页面点了某个副本要求过来（例如存储位置详情）：这一行加底色。
   * 滚到它由切换页面的外层做（行上有 data-requirement），视图不在挂载时滚动页面。
   */
  focusRequirement?: string
  /** 正在编辑的副本要求；没有就不显示编辑区。 */
  replicaRequirementDraft?: ReplicaRequirement
  onReplicaRequirementDraft: (d: ReplicaRequirement) => void
  onSaveReplicaRequirement: () => void
  onCancelReplicaRequirement: () => void
  /** 删除正在编辑的副本要求；新建的不给。还被引用时按钮不可点。 */
  onDeleteReplicaRequirement?: () => void
  onEditRules: (dir: string) => void
  /** 对这个目录下已有的文件按规则打一遍标签。 */
  onApplyRules: (dir: string) => void
  /** 删除一条失效的规则（目录已删除）。它打过的标签保留。 */
  onDeleteRules: (dir: string) => void
  /** 把一条失效的规则重新设到另一个目录上。 */
  onReattachRules: (dir: string) => void
}

/** 编辑区里选副本要求的三处。 */
export type RequirementPart = 'placement' | 'readCache' | 'writeCache'
const REQUIREMENT_PART_LABEL: Record<RequirementPart, string> = { placement: '预期位置', readCache: '读缓存', writeCache: '写缓存' }
/** 下拉框里“新建副本要求…”的值；副本要求的名字不会是它。 */
const NEW_REQUIREMENT = '__new__'

const PARTS: { key: keyof PolicyParts; label: string }[] = [
  { key: 'placement', label: '预期位置' },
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
  const inline = d?.inline
  const setInline = (patch: Partial<NonNullable<BindingDraft['inline']>>) => d && inline && p.onDraft({ ...d, inline: { ...inline, ...patch } })
  const cacheTtl = (label: string) => d && <DurationField label={label} value={d.readTtl} onChange={(v) => set('readTtl', v)} hint="读缓存和写缓存共用一个有效期（分开设置还没有实现）。过期的缓存副本会被淘汰；副本少于保底份数时不淘汰。" />
  const fs = p.draftTarget === 'fs'
  const offText = (k: keyof PolicyParts) => (fs ? `不设置：用内置默认（${p.fsLevel.builtin[k]}）。` : '不设置：由排在后面的绑定或文件系统级设置决定。')
  const options = [...requirements.map((x) => ({ value: x.name, label: x.name })), { value: NEW_REQUIREMENT, label: '新建副本要求…' }]
  const pick = (part: RequirementPart) => (v: string) => (v === NEW_REQUIREMENT ? p.onNewReplicaRequirementFor(part) : set(part, v))
  const live = (p.newFileRules ?? []).filter((x) => x.orphanedAt === undefined)
  const orphans = (p.newFileRules ?? []).filter((x) => x.orphanedAt !== undefined)
  const rulesOf = (x: NewFileRules) => (
    <div key={x.dir} style={{ borderTop: '1px solid var(--line-soft)', paddingTop: 12 }}>
      <div className="row" style={{ justifyContent: 'space-between' }}>
        <div className="row">
          <span className="mono row-title">{x.dir}</span>
          {x.orphanedAt !== undefined && <Chip kind="warn">{`目录已于 ${date(x.orphanedAt)} 删除，规则已失效`}</Chip>}
        </div>
        {x.orphanedAt === undefined ? (
          <div className="row">
            <button type="button" className="btn small" onClick={() => p.onEditRules(x.dir)}>编辑</button>
            <button type="button" className="btn small" onClick={() => p.onApplyRules(x.dir)}>对已有文件应用…</button>
          </div>
        ) : (
          <div className="row">
            <button type="button" className="btn small" onClick={() => p.onReattachRules(x.dir)}>重新设到别的目录</button>
            <button type="button" className="btn small danger" onClick={() => p.onDeleteRules(x.dir)}>删除规则</button>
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
                <td><div className="row" style={{ gap: 6 }}>{r.labels.map((l) => <TagChip key={l.key} k={l.key} v={l.value} />)}</div></td>
                <td>{r.fileCount.toLocaleString()}</td>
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
        <Card title="绑定" right={p.bindings ? <Chip kind="mute">{`共 ${p.bindings.length} 条`}</Chip> : <Pending state="未实现">按文件标签绑定</Pending>}>
          <div className="stack" style={{ gap: 12 }}>
            {p.bindings
              ? <Note kind="info">五个部分分别决定：每一部分用排在最前面、命中并且设置了它的那条绑定；都没有就用文件系统级设置。“—”表示这条绑定不管这一部分。</Note>
              : <Note kind="info">按文件标签给文件绑定策略还没有实现：现在所有文件都用下面的文件系统级设置。</Note>}
            <div className="table-wrap">
              <table style={{ minWidth: 860 }}>
                <thead>
                  <tr>
                    <th>顺序</th><th>文件标签</th>
                    {PARTS.map((x) => <th key={x.key} style={{ minWidth: 76 }}>{x.label}</th>)}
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
                      <td style={{ whiteSpace: 'nowrap' }}>{tagsText(r.condition)}</td>
                      {PARTS.map((x) => <td key={x.key} style={x.key === 'placement' ? { whiteSpace: 'nowrap' } : undefined}>{r.parts[x.key] ?? unset}</td>)}
                      <td>
                        <div className="stack" style={{ gap: 4, alignItems: 'flex-start' }}>
                          {r.fileCount.toLocaleString()}
                          <PlacementState s={r.placement} files={r.fileCount} />
                        </div>
                      </td>
                      <td><button type="button" className="btn small" onClick={() => p.onEdit(r.id)}>编辑</button></td>
                    </tr>
                  ))}
                  <tr className={d && p.draftId === 'fs' ? 'selected' : undefined}>
                    <td style={{ whiteSpace: 'nowrap' }}><b>最后</b></td>
                    <td style={{ whiteSpace: 'nowrap' }}>文件系统级设置</td>
                    {PARTS.map((x) => (
                      <td key={x.key} style={p.fsLevel.parts[x.key] == null ? { whiteSpace: 'nowrap' } : undefined}>
                        {p.fsLevel.parts[x.key] ?? todo}
                        {p.fsLevel.fromBuiltin.includes(x.key) && <div className="muted">内置默认</div>}
                      </td>
                    ))}
                    <td style={{ whiteSpace: 'nowrap' }}>{p.fsLevel.fileCount != null ? <>{p.fsLevel.fileCount.toLocaleString()}<div className="muted">一条绑定都没命中</div></> : todo}</td>
                    <td><button type="button" className="btn small" onClick={() => p.onEdit('fs')}>编辑</button></td>
                  </tr>
                </tbody>
              </table>
            </div>
            {p.notes?.map((x) => <Note key={x.text} kind={x.kind}>{x.text}</Note>)}
            {p.fsLevel.fallback ? (
              <div className="muted">
                {p.fsLevel.fallback.selector
                  ? `备用存储位置：${p.fsLevel.fallback.selector}（现在匹配：${p.fsLevel.fallback.matched.join('、') || '没有'}）。`
                  : '备用存储位置：不用。预期位置和写缓存凑不够保底份数时，写入会失败。'}
                {p.fsLevel.onFallback && `现在有 ${p.fsLevel.onFallback.objectCount.toLocaleString()} 个 object（${size(p.fsLevel.onFallback.bytes)}）临时放在那里。`}
                {' 在文件系统级设置里修改。'}
              </div>
            ) : (
              <div className="row"><span className="muted">备用存储位置：预期位置和写缓存凑不够保底份数时临时放副本的地方。现在凑不够时写入会失败。</span>{todo}</div>
            )}
          </div>
        </Card>

        {d && (
          <Card
            title={fs ? '编辑文件系统级设置' : `绑定编辑${p.draftLabel ? ` · ${p.draftLabel}` : ''}`}
          >
            <div className="stack">
              {!fs && <TagsField label="文件标签条件" tags={d.condition} onChange={(v) => set('condition', v)} addLabel="＋ 添加一个条件" hint="文件的标签全部符合才命中。" />}
              <div className="grid2" style={{ gap: 28 }}>
                <PartSwitch offText={offText('placement')} label="预期位置" on={d.setPlacement} onChange={(v) => set('setPlacement', v)}>
                  {inline ? (
                    <>
                      <CountField label="存几份持久副本" min={1} allowAll={false} value={inline.copies} onChange={(v) => setInline({ copies: v === 'all' ? 1 : v })} hint="放在任意存储位置上。按标签挑存储位置、分成几个条目的副本要求还没有实现。" />
                      <Field label="这个标签相同的至多一份" mono value={inline.spreadBy} onChange={(v) => setInline({ spreadBy: v })} placeholder="例如 disk；留空不限" hint="填存储位置标签的键。没有这个标签的存储位置各自算一组。" />
                    </>
                  ) : (
                    <>
                      <Select label="用哪个副本要求" value={d.placement} options={options} onChange={pick('placement')} />
                      <Picked of={find(d.placement)} />
                    </>
                  )}
                </PartSwitch>
                <PartSwitch offText={offText('minCopies')} label="保底份数" on={d.setMinCopies} onChange={(v) => set('setMinCopies', v)}>
                  <CountField label="至少保有几份" min={1} allowAll={false} value={d.minCopies} onChange={(v) => set('minCopies', v === 'all' ? 1 : v)} hint="持久副本和缓存副本都算。写入要达到它才算写好；淘汰缓存、回收多余的副本都不会让副本少于它。" />
                  <Field label="按哪个存储位置标签计" mono value={d.countBy} onChange={(v) => set('countBy', v)} placeholder="例如 disk；留空按存储位置计" hint="这个标签相同的存储位置只算一份。没有这个标签的存储位置各算一份：每个存储位置本来就是独立的设备时不用打；同一块物理盘上的多个存储位置要打上相同的标签。" />
                  <Note kind="info">预期位置和写缓存凑不够时（包括存储位置离线或写满），用备用存储位置补；还凑不够，写入会失败，不会悄悄少存。</Note>
                </PartSwitch>
                <PartSwitch offText={offText('read')} label="读策略" on={d.setRead} onChange={(v) => set('setRead', v)}>
                  {inline && (
                    <>
                      <Field label="读缓存放在哪些存储位置" mono value={inline.readCache} onChange={(v) => setInline({ readCache: v })} placeholder="例如 media=ssd；留空表示不建缓存" hint="填一个存储位置标签（键=值）。读到的数据不在这些存储位置上时，在后台建一份缓存副本，过了有效期淘汰。" />
                      {inline.readCache.trim() && <MatchedNames names={inline.readCacheMatched} />}
                      {inline.readCache.trim() && cacheTtl('缓存有效期')}
                    </>
                  )}
                  {!inline && <Select label="读缓存" value={d.readCache} options={[{ value: '', label: '不建缓存' }, ...options]} onChange={pick('readCache')} hint="读到的数据不在所选副本要求的存储位置上时，在后台按它建缓存副本，过了有效期淘汰。" />}
                  {!inline && d.readCache && (
                    <>
                      <Picked of={find(d.readCache)} />
                      <DurationField label="读缓存有效期" value={d.readTtl} onChange={(v) => set('readTtl', v)} hint="从最后一次读取起算：读到读缓存这里的副本时续期，写缓存写下的也算。" />
                    </>
                  )}
                </PartSwitch>
                <PartSwitch offText={offText('write')} label="写策略" on={d.setWrite} onChange={(v) => set('setWrite', v)}>
                  <CountField label="同时写几份持久副本" min={0} value={d.concurrentCopies} onChange={(v) => set('concurrentCopies', v)} hint="“全部”是预期位置要求的份数。写成的副本达到保底份数就算写好，其余在后台接着写，没有同时写的由后台补齐。配了写缓存时可以填 0：写入时只写写缓存，不直接写任何持久副本，持久副本由后台从写缓存复制。" />
                  {inline && (
                    <>
                      <Field label="写缓存放在哪些存储位置" mono value={inline.writeCache} onChange={(v) => setInline({ writeCache: v })} placeholder="例如 media=ssd；留空表示不用写缓存" hint="填一个存储位置标签（键=值）。写入时总是同时写一份到这里，不算在上面的份数里；写缓存的副本算进保底份数。写缓存的存储位置不接收新数据时（写满、离线），改为直接写持久副本。" />
                      {inline.writeCache.trim() && <MatchedNames names={inline.writeCacheMatched} />}
                      {inline.writeCache.trim() && (inline.readCache.trim() ? <span className="muted">有效期和读缓存共用，在读策略里改。</span> : cacheTtl('缓存有效期'))}
                    </>
                  )}
                  {!inline && <Select label="写缓存" value={d.writeCache} options={[{ value: '', label: '不用写缓存' }, ...options]} onChange={pick('writeCache')} hint="写入时总是同时全部写到这里，不算在上面的份数里；写缓存的副本算进保底份数。写缓存的存储位置不接收新数据时（写满、触到保留空间、离线），改为直接写持久副本。" />}
                  {!inline && d.writeCache && (
                    <>
                      <Picked of={find(d.writeCache)} />
                      <DurationField label="写缓存有效期" value={d.writeTtl} onChange={(v) => set('writeTtl', v)} hint="从写入时起算，不随读取续期。到期后，副本少于保底份数时仍不淘汰。" />
                    </>
                  )}
                </PartSwitch>
                {p.fsLevel.parts.form == null && fs ? (
                  <div className="stack" style={{ gap: 12 }}>
                    <b>存储形态</b>
                    <div className="row"><span className="muted">object 最大大小、压缩、加密</span>{todo}</div>
                  </div>
                ) : (
                  <PartSwitch offText={offText('form')} label="存储形态" on={d.setForm} onChange={(v) => set('setForm', v)}>
                    <SizeField label="object 最大大小" value={d.objectMax} onChange={(v) => set('objectMax', v)} hint="只影响之后新写入的数据。" />
                    <Check label="压缩" checked={d.compress} onChange={(v) => set('compress', v)} hint={<Pending state="未实现" />} />
                    <Check label="加密" checked={d.encrypt} onChange={(v) => set('encrypt', v)} hint={<Pending state="待设计">密钥管理</Pending>} />
                  </PartSwitch>
                )}
              </div>
              {fs && !p.fsLevel.fallback && <div className="row"><span className="muted">备用存储位置</span>{todo}</div>}
              {fs && p.fsLevel.fallback && (
                <div className="stack" style={{ gap: 6 }}>
                  <Field label="备用存储位置" mono value={d.fallback} onChange={(v) => set('fallback', v)} placeholder="留空表示不用" hint={`预期位置和写缓存凑不够保底份数时（例如存储位置离线或写满），临时把副本放到这里，预期位置补上之后淘汰。留空时凑不够就写入失败。${inline ? '填存储位置标签，写成 键=值，几个条件用逗号分隔，全部符合才算；直接点名存储位置还没有实现。' : '填存储位置标签（键=值），或直接点名存储位置；不会自动包括以后新加的存储位置，除非标签正好符合。'}`} />
                  {d.fallback.trim() ? <span className="muted">{p.fallbackMatched?.length ? `现在匹配：${p.fallbackMatched.join('、')}` : '现在没有存储位置符合'}</span> : null}
                </div>
              )}
              {p.draftNotes?.map((x) => <Note key={x.text} kind={x.kind}>{x.text}</Note>)}
              {!p.preview && inline && (
                <div className="stack preview" style={{ gap: 10 }}>
                  <div className="label">保存后会怎样</div>
                  <div className="row"><span className="muted">受影响的文件、要复制和回收的数据、目标空间够不够</span>{todo}</div>
                  <Note kind="info">新写入马上按新的设置放。已有的文件要等下一次调和才按新设置补齐和清理：常驻进程定期做，也可以在任务与维护页点“重新规划”。新副本建好之前，旧副本不会删。</Note>
                </div>
              )}
              {p.preview && (
                <div className="stack preview" style={{ gap: 14 }}>
                  <div className="label">保存后会怎样</div>
                  {p.preview.conflict && <Note kind="warn">{p.preview.conflict}</Note>}
                  {p.preview.space && !p.preview.space.ok && <Note kind="bad">{p.preview.space.text}</Note>}
                  {p.preview.fewerCopies && <Note kind="warn">{p.preview.fewerCopies}</Note>}
                  <div className="grid4">
                    <div><div className="muted">受影响的文件</div><div className="big">{p.preview.fileCount.toLocaleString()}</div></div>
                    <div>
                      <div className="muted">要复制</div>
                      <div className="big">{p.preview.copyBytes ? size(p.preview.copyBytes) : '不用复制'}</div>
                      {p.preview.moves.length > 0 && <div className="muted">{p.preview.moves.join('；')}</div>}
                    </div>
                    <div>
                      <div className="muted">要回收</div>
                      <div className="big">{p.preview.reclaimBytes ? size(p.preview.reclaimBytes) : '没有'}</div>
                      {p.preview.reclaimFrom.length > 0 && <div className="muted">{`多出的副本，在 ${p.preview.reclaimFrom.join('、')} 上`}</div>}
                    </div>
                    <div><div className="muted">目标空间</div><div style={{ marginTop: 6 }}>{p.preview.space ? <Chip kind={p.preview.space.ok ? 'ok' : 'bad'}>{p.preview.space.ok ? p.preview.space.text : '不足'}</Chip> : <span className="muted">不用复制</span>}</div></div>
                  </div>
                  <Note kind="info">新写入马上按新的绑定放；已有的文件保存后会尽快做一次全量调和来搬。新副本建好之前，旧副本不会删。</Note>
                </div>
              )}

              <div className="row">
                {p.onDelete && !fs && <button type="button" className="btn danger" onClick={p.onDelete}>删除这条绑定</button>}
                <span style={{ flex: 1 }} />
                <button type="button" className="btn" onClick={p.onCancel}>取消</button>
                <button type="button" className="btn primary" disabled={p.draftNotes?.some((x) => x.kind === 'bad')} onClick={p.onSave}>保存</button>
              </div>
            </div>
          </Card>
        )}

        {!p.replicaRequirements && (
          <Card title="副本要求" right={todo}>
            <span className="muted">起了名字的副本要求：用几个条目描述在哪些存储位置各放几份，给预期位置、读缓存、写缓存选用。现在预期位置和缓存直接在文件系统级设置里填。</span>
          </Card>
        )}
        {p.replicaRequirements && (
        <Card title="副本要求" right={<button type="button" className="btn small" onClick={p.onNewReplicaRequirement}>新建</button>}>
          <div className="stack" style={{ gap: 0 }}>
            <Note kind="info">副本要求描述在哪些存储位置各放一份。预期位置、读缓存、写缓存都从这里选。</Note>
            {requirements.map((x) => (
              <div key={x.name} data-requirement={x.name} className={'row' + (x.name === p.focusRequirement ? ' focused' : '')} style={{ padding: '12px 0', borderBottom: '1px solid var(--line-soft)', alignItems: 'flex-start', flexWrap: 'nowrap', gap: 16 }}>
                <div style={{ flex: '0 0 96px' }}>
                  <div className="row-title">{x.name}</div>
                  <span className="muted">{x.usedBy.length ? x.usedBy.map((u) => <div key={u}>{u}</div>) : '没有用到'}</span>
                </div>
                <div style={{ flex: 1, minWidth: 0 }}><ClauseList clauses={x.clauses} /></div>
                <button type="button" className="btn small" onClick={() => p.onEditReplicaRequirement(x.name)}>编辑</button>
              </div>
            ))}
            {p.replicaRequirementDraft && <ReplicaRequirementEditor d={p.replicaRequirementDraft} fillsIn={p.replicaRequirementFor && REQUIREMENT_PART_LABEL[p.replicaRequirementFor]} onChange={p.onReplicaRequirementDraft} onSave={p.onSaveReplicaRequirement} onCancel={p.onCancelReplicaRequirement} onDelete={p.onDeleteReplicaRequirement} />}
          </div>
        </Card>
        )}

        {!p.newFileRules && (
          <Card title="新文件规则" right={todo}>
            <span className="muted">设在目录上：在这个目录及其子目录里新建的普通文件自动带上哪些标签。</span>
          </Card>
        )}
        {p.newFileRules && (
        <Card title="新文件规则" right={<span className="muted">设在目录上，在文件页里对目录设置</span>}>
          <div className="stack" style={{ gap: 12 }}>
            <Note kind="info">在这些目录及其子目录里新建的普通文件会自动带上标签。规则只在文件新建时打一次，之后改名、移动都不会再算；已有的文件和移进来的文件不受影响，要用“对已有文件应用”。不是规则打的标签（在网页、挂载、命令行或别的程序里打的）规则不会去改。目录被删除后规则不会跟着消失，而是列在这里等你处理；同名目录重建后不会自动接回。删除规则不会去掉它打过的标签。</Note>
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
        )}
      </div>
    </div>
  )
}

/** 直接填的缓存条件现在匹配到的存储位置。 */
function MatchedNames({ names }: { names: string[] }) {
  return names.length ? <span className="muted">现在匹配：{names.join('、')}</span> : <Chip kind="warn">现在没有存储位置符合</Chip>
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
function ReplicaRequirementEditor({ d, fillsIn, onChange, onSave, onCancel, onDelete }: { d: ReplicaRequirement; fillsIn?: string; onChange: (d: ReplicaRequirement) => void; onSave: () => void; onCancel: () => void; onDelete?: () => void }) {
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
            <div style={{ flex: '1 1 200px' }}><Field label="放在哪些存储位置" mono value={r.selector} onChange={(v) => edit(i, { selector: v })} placeholder="留空表示任意存储位置" /></div>
            <div style={{ flex: '1 1 160px' }}><Field label="这个标签相同的至多一份" mono value={r.spreadBy} onChange={(v) => edit(i, { spreadBy: v })} placeholder="例如 disk；留空不限" /></div>
            <button type="button" className="btn" disabled={d.clauses.length === 1} title={d.clauses.length === 1 ? '至少要有一个条目' : undefined} onClick={() => onChange({ ...d, clauses: d.clauses.filter((_, j) => j !== i) })}>删除</button>
          </div>
          <Matched c={r} />
        </div>
      ))}
      <Note kind="info">“存几份”选“全部”是符合的每个存储位置各一份。“放在哪些存储位置”填存储位置标签（键=值），或直接点名存储位置。只按标签和名字挑，不看在线状态和可用空间：拔掉一块盘不会让预期变化、引起来回搬数据。“这个标签相同的至多一份”里，没有这个标签的存储位置各自算一组；同一块物理盘上的多个存储位置要打上相同的标签。</Note>
      <div className="row">
        <button type="button" className="btn" onClick={() => onChange({ ...d, clauses: [...d.clauses, { n: 1, selector: '', spreadBy: '', matched: [] }] })}>＋ 添加一个条目</button>
        {onDelete && <button type="button" className="btn danger" disabled={d.usedBy.length > 0} onClick={onDelete}>删除这个副本要求</button>}
        <span style={{ flex: 1 }} />
        <button type="button" className="btn" onClick={onCancel}>取消</button>
        <button type="button" className="btn primary" onClick={onSave}>保存</button>
      </div>
      {onDelete && d.usedBy.length > 0 && <span className="muted">{`还在用：${d.usedBy.join('、')}。改掉这些引用后才能删除。`}</span>}
    </div>
  )
}

/** 绑定的预期位置是否达成。没有设置预期位置的绑定不谈达成。 */
function PlacementState({ s, files }: { s: BindingRow['placement']; files: number }) {
  if (s == null) return <span className="muted" title="这条绑定没有设置预期位置">—</span>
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

/** 条目现在匹配到的存储位置。选择器留空时匹配任意存储位置，新加的条目在算出匹配之前也这样说。 */
function Matched({ c }: { c: ReplicaRequirementClause }) {
  if (!c.selector.trim()) return <span className="muted">没写条件：任意存储位置都符合</span>
  if (!c.matched.length) return <Chip kind="warn">现在没有存储位置符合，这个条目达不成</Chip>
  return <span className="muted">现在匹配：{c.matched.join('、')}</span>
}
