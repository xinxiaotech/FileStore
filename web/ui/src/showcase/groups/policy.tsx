import { useState } from 'react'
import { applyNothing, applyRecordings, impactOf } from '../../fixtures/applyRules'
import { bindings, bindingsNow, draftConflict, draftFs, draftFsNamed, draftRecording, draftRecordingOffsite, draftWriteCache, draftZeroNoCache, defaultPolicy, defaultPolicyNow, manyOrphans, matchingLocations, newFileRules, pendingDelete, pendingMove, pickable, preview, previewConflict, previewNoSpace, replicaRequirements, requirementNamesRemoved, requirementNamesRemovedDraining, requirementNamesRemovedMet, requirementPreview, writeCacheNotes, zeroNoCacheNotes } from '../../fixtures/policy'
import { ReattachRulesDialog } from '../../views/FileTagDialogs'
import type { BindingDraft, DraftNote, NewFileRules, PendingChange, PolicyPreview, ReplicaRequirement } from '../../model/policy'
import { PolicyView, type PolicyViewProps, type RequirementPart } from '../../views/PolicyView'
import type { ApplyDir, ApplyGroupId, ApplyRulesData } from '../../model/applyRules'
import { ApplyRulesView } from '../../views/ApplyRulesView'
import { Framed } from '../Framed'
import type { StoryGroup } from '../groups'
import { noop } from '../shared'

function PolicyStory({ requirements = replicaRequirements, draft: first, target: firstTarget = 'binding', label, notes, preview: pv, requirement, requirementPreview, rules, focus, pending: firstPending, now, failed, saving }: { saving?: boolean; failed?: PolicyViewProps['failed']; requirements?: ReplicaRequirement[]; draft?: BindingDraft; target?: 'binding' | 'fs'; label?: string; notes?: DraftNote[]; preview?: PolicyPreview; requirement?: ReplicaRequirement; requirementPreview?: PolicyPreview; rules?: NewFileRules[]; focus?: string; pending?: PendingChange; now?: boolean }) {
  const [draft, setDraft] = useState<BindingDraft | undefined>(first)
  const [target, setTarget] = useState(firstTarget)
  const [rows, setRows] = useState(now ? bindingsNow : bindings)
  const [pending, setPending] = useState<{ change: PendingChange; apply: () => void } | undefined>(firstPending && { change: firstPending, apply: () => {} })
  const [editing, setEditing] = useState<ReplicaRequirement | undefined>(requirement)
  const [fillsIn, setFillsIn] = useState<RequirementPart | undefined>()
  const [reqs, setReqs] = useState(requirements)
  const [last, setLast] = useState('')
  const blank = (): ReplicaRequirement => ({ name: '', clauses: [{ n: 1, selector: '', spreadBy: '', matched: matchingLocations('') }], usedBy: [] })
  // 调整顺序、删除先给出预览，确认后才做；预览用示意数据。
  const move = (id: string, by: -1 | 1) => {
    const i = rows.findIndex((r) => r.id === id)
    const title = `第 ${i + 1} 条${by < 0 ? '上移' : '下移'}`
    setLast(`${title}：先预览`)
    setPending({
      change: { ...pendingMove, title },
      apply: () => {
        const next = [...rows]
        ;[next[i], next[i + by]] = [next[i + by], next[i]]
        setRows(next)
      },
    })
  }
  return (
    <Framed active="policy" last={last}>
      <PolicyView
        bindings={rows}
        defaultPolicy={now ? defaultPolicyNow : defaultPolicy}
        replicaRequirements={reqs}
        focusRequirement={focus}
        newFileRules={rules ?? newFileRules}
        pending={pending?.change}
        failed={failed}
        saving={saving}
        onConfirmPending={() => { pending?.apply(); setPending(undefined); setLast(`确认：${pending?.change.title}`) }}
        onCancelPending={() => { setPending(undefined); setLast('取消') }}
        replicaRequirementPreview={editing ? requirementPreview : undefined}
        draft={draft}
        draftTarget={target}
        draftLabel={draft ? label : undefined}
        draftId={target === 'fs' ? 'fs' : label?.match(/\d+/)?.[0]}
        draftNotes={draft ? notes : undefined}
        preview={draft ? pv : undefined}
        onDraft={setDraft}
        onNewBinding={() => { setDraft({ ...draftRecording, condition: [] }); setTarget('binding'); setLast('新建绑定') }}
        onEdit={(id) => { setDraft(id === 'fs' ? draftFs : draftRecording); setTarget(id === 'fs' ? 'fs' : 'binding'); setLast(id === 'fs' ? '编辑文件系统级设置' : `编辑绑定 ${id}`) }}
        onMove={move}
        onSave={() => setLast('保存绑定')}
        onCancel={() => { setDraft(undefined); setLast('取消') }}
        onDelete={draft && target === 'binding' && label ? () => { setDraft(undefined); setPending({ change: { ...pendingDelete, title: `删除${label}绑定` }, apply: () => {} }); setLast('删除绑定：先预览') } : undefined}
        onNewReplicaRequirement={() => { setEditing(blank()); setFillsIn(undefined); setLast('新建副本要求') }}
        onNewReplicaRequirementFor={(part) => { setEditing(blank()); setFillsIn(part); setLast(`新建副本要求，保存后填回${{ durable: '预期位置', readCache: '读缓存', writeCache: '写缓存' }[part]}`) }}
        replicaRequirementFor={editing ? fillsIn : undefined}
        notEncrypted={['内置 SSD']}
        fallbackMatched={draft ? matchingLocations(draft.fallback) : undefined}
        locations={pickable}
        onEditReplicaRequirement={(name) => { setEditing(reqs.find((x) => x.name === name)); setLast(`编辑副本要求 ${name}`) }}
        replicaRequirementDraft={editing}
        onReplicaRequirementDraft={(d) => setEditing({ ...d, clauses: d.clauses.map((c) => ({ ...c, matched: matchingLocations(c.selector, c.named) })) })}
        onSaveReplicaRequirement={() => {
          if (editing && editing.name && !reqs.some((x) => x.name === editing.name)) setReqs([...reqs, editing])
          if (fillsIn && draft && editing) setDraft({ ...draft, [fillsIn]: editing.name })
          setEditing(undefined)
          setFillsIn(undefined)
          setLast('保存副本要求')
        }}
        onCancelReplicaRequirement={() => { setEditing(undefined); setFillsIn(undefined); setLast('取消') }}
        onDeleteReplicaRequirement={editing && reqs.some((x) => x.name === editing.name) ? () => { setEditing(undefined); setLast(`删除副本要求 ${editing.name}`) } : undefined}
        onEditRules={(r) => setLast(`编辑 ${r.dir} 的新文件规则`)}
        onApplyRules={(r) => setLast(`对 ${r.dir} 里已有的文件应用`)}
        onDeleteRules={(r) => setLast(`删除失效的规则 ${r.dir}`)}
        onReattachRules={(r) => setLast(`把 ${r.dir} 的规则重新设到别的目录（先弹出选目录的对话框）`)}
      />
    </Framed>
  )
}

/** 对已有文件应用的确认页：勾选在这里记着，改了选择后放置影响稍后重算。 */
function ApplyRulesStory({ data: first, open = [] }: { data: ApplyRulesData; open?: string[] }) {
  const [data, setData] = useState(first)
  const [expanded, setExpanded] = useState(open)
  const [last, setLast] = useState('')
  const update = (id: ApplyGroupId, fn: (d: ApplyDir) => ApplyDir) => {
    const groups = data.groups.map((g) => (g.id === id ? { ...g, dirs: g.dirs.map(fn) } : g))
    setData({ ...data, groups, impact: null })
    setTimeout(() => setData((d) => ({ ...d, impact: impactOf(d.groups) })), 600)
  }
  const all = (d: ApplyDir, on: boolean): ApplyDir => ({ ...d, onCount: on ? d.fileCount : 0, files: d.files?.map((f) => ({ ...f, on })) })
  return (
    <Framed active="policy" last={last}>
      <ApplyRulesView
        data={data}
        expanded={expanded}
        onGroup={(id, on) => update(id, (d) => all(d, on))}
        onDir={(id, path, on) => update(id, (d) => (d.path === path ? all(d, on) : d))}
        onFile={(id, path, name, on) =>
          update(id, (d) => (d.path === path ? { ...d, onCount: d.onCount + (on ? 1 : -1), files: d.files?.map((f) => (f.name === name ? { ...f, on } : f)) } : d))
        }
        onExpand={(id, path) => { const k = `${id}:${path}`; setExpanded(expanded.includes(k) ? expanded.filter((x) => x !== k) : [...expanded, k]) }}
        onBack={() => setLast('返回放置策略')}
        onStart={() => setLast('开始应用（后台任务）')}
      />
    </Framed>
  )
}

export default {
  id: 'policy',
  title: '放置策略',
  order: 130,
  stories: [
    { id: 'pol-list', title: '绑定、副本要求、新文件规则', desc: '文件标签绑定到策略的五个部分；每一部分用最前面命中并设置了它的绑定，都没有就用文件系统级设置。↑↓ 调整顺序。最后一条新文件规则的目录已被删除，规则失效，等用户处理。', el: <PolicyStory /> },
    { id: 'pol-edit', title: '编辑绑定：加上预期位置', desc: '第 3 条原来只设了不建读缓存，这次加上“只存一份”；其余三部分关着。保存按钮上方是保存后会怎样：有一份在离线的盘上，多余的现在不回收，单独说明以后会回收多少。', el: <PolicyStory draft={draftRecording} label="第 3 条" preview={preview} /> },
    { id: 'pol-saving', title: '正在保存', desc: '点了“保存”、还没有回应的这一会儿：整页先不能改，也不能取消或换去编辑别的，没有保存成的原因才有地方写。', el: <PolicyStory draft={draftRecording} label="第 1 条" preview={preview} saving /> },
    { id: 'pol-save-failed', title: '编辑绑定：没有保存', desc: '原因写在按钮上面，填的都还在。', el: <PolicyStory failed={{ at: 'draft', text: '没有保存：设置刚在别处改过，请重新预览' }} draft={draftRecording} label="第 3 条" preview={preview} /> },
    { id: 'pol-conflict', title: '编辑绑定：保底份数多于预期位置能凑出的', desc: '保存时提示，但可以保存：多出的份数靠写缓存或备用存储位置补，都凑不够时这些文件的写入失败，不悄悄少存。', el: <PolicyStory draft={draftConflict} label="第 3 条" preview={previewConflict} /> },
    { id: 'pol-nospace', title: '编辑绑定：目标空间不足', desc: '', el: <PolicyStory draft={draftRecordingOffsite} label="第 3 条" preview={previewNoSpace} /> },
    { id: 'pol-window', title: '编辑绑定：写回缓存', desc: '同时写 0 份持久副本、写缓存 SSD 一份、保底 1 份：写入只写写缓存，持久副本由后台复制；写好时还没有持久副本，提示持久性窗口。', el: <PolicyStory draft={draftWriteCache} label="第 4 条" notes={writeCacheNotes} /> },
    { id: 'pol-zero', title: '编辑绑定：没有写缓存却同时写 0 份', desc: '什么都不会写，报错，不能保存。', el: <PolicyStory draft={draftZeroNoCache} label="第 4 条" notes={zeroNoCacheNotes} /> },
    { id: 'pol-fs', title: '编辑文件系统级设置', desc: '没有文件标签条件；关着的部分用内置默认。', el: <PolicyStory draft={draftFs} target="fs" /> },
    { id: 'pol-now', title: '现在的后端', desc: '后端现在给得出的样子：绑定、副本要求、文件系统级设置和命中的文件数都有；绑定的“预期位置是否达成”、存储形态标“未实现”。备用存储位置和现在放在那里的副本写在表格下面。', el: <PolicyStory now /> },
    { id: 'pol-move', title: '调整顺序：先看预览', desc: '点 ↑↓ 不马上改，先在表格下面给出保存后会怎样，确认后才保存。这两条设置的部分不重叠，换顺序不影响任何文件。', el: <PolicyStory pending={pendingMove} /> },
    { id: 'pol-delete', title: '删除绑定：先看预览', desc: '删除也先给出预览：命中的文件改用排在后面的绑定或文件系统级设置，持久副本变少时单独提醒。', el: <PolicyStory pending={pendingDelete} /> },
    { id: 'pol-requirement-preview', title: '编辑副本要求：保存后会怎样', desc: '改一个正在用的副本要求，编辑器下面给出用到它的文件要复制和回收的数据；目标空间不够时提醒，照样可以保存。', el: <PolicyStory requirement={{ ...replicaRequirements.find((r) => r.name === '异地')!, clauses: [...replicaRequirements.find((r) => r.name === '异地')!.clauses, { n: 1, selector: 'media=ssd', spreadBy: '', matched: ['内置 SSD'] }] }} requirementPreview={requirementPreview} /> },
    { id: 'pol-requirement', title: '编辑副本要求', desc: '每个条目一句填空的话；有一个条目的选择器没有匹配到任何存储位置。', el: <PolicyStory requirement={replicaRequirements.find((r) => r.name === '磁带归档')!} /> },
    { id: 'pol-requirement-named', title: '编辑副本要求：点名存储位置', desc: '不写标签条件，从列表里勾选：记的是存储位置本身，之后改名不受影响。现在不能写的注明状态。', el: <PolicyStory requirement={replicaRequirements.find((r) => r.name === '随身和网盘')!} /> },
    { id: 'pol-requirement-named-removed', title: '编辑副本要求：点名的已经移除', desc: '点名的存储位置里有一个被强制移除了：显示“已移除的存储位置”，只能去掉；每个各一份的条目算未达成。', el: <PolicyStory requirement={requirementNamesRemoved} /> },
    { id: 'pol-list-named-removed', title: '副本要求点名的已经移除（列表）', desc: '强制移除之后，列表里照样看得出哪个副本要求还点名它：每个各一份的算未达成；挑一份的剩下的够，只提示去掉或换掉，剩下的在排空就也算未达成；窄屏上这句说明折行，不撑宽页面。', el: <PolicyStory requirements={[requirementNamesRemoved, requirementNamesRemovedMet, requirementNamesRemovedDraining, ...replicaRequirements]} /> },
    { id: 'pol-fs-named', title: '编辑文件系统级设置：备用存储位置点名', desc: '备用存储位置也可以从列表里勾选。', el: <PolicyStory draft={draftFsNamed} target="fs" /> },
    { id: 'pol-requirement-used', title: '编辑副本要求：还在用的不能删', desc: '被预期位置或缓存引用着，“删除”不可点，并说明要先改掉引用。', el: <PolicyStory requirement={replicaRequirements.find((r) => r.name === '异地')!} /> },
    { id: 'pol-focus', title: '从存储位置详情点了一个副本要求', desc: '存储位置详情里“匹配的副本要求”只写名字（悬停看完整定义），点了到这里，那个副本要求加底色；滚到它由切换页面的外层做。', el: <PolicyStory focus="异地" /> },
    { id: 'pol-orphans', title: '失效的规则很多', desc: '超过 3 条时折叠起来，只显示条数，点开再看。', el: <PolicyStory rules={manyOrphans} /> },
    { id: 'apply-rules', title: '对已有文件应用：确认改动', desc: '改动按组、按子目录汇总；“覆盖非规则的标签”和“硬链接的各条路径算出的不同”（只在有这样的文件时列出）默认不选。可以按组、子目录或单个文件取消（展开 2024 看文件）；改了选择后放置影响要重新算，算完才能开始。', el: <ApplyRulesStory data={applyRecordings} open={['add:2024']} /> },
    { id: 'apply-nothing', title: '对已有文件应用：没有要改的', desc: '', el: <ApplyRulesStory data={applyNothing} /> },
    { id: 'dlg-reattach-rules', title: '把失效的规则重新设到别的目录', desc: '在文件系统里选一个目录；已经有自己规则的目录不能选，说明原因。', bare: true, el: <ReattachRulesDialog rules={newFileRules[2]} picker={{ path: ['下载'], dirs: ['整理', '种子'] }} taken onOpen={noop} onUp={noop} onCancel={noop} onAttach={noop} /> },
  ],
} satisfies StoryGroup
