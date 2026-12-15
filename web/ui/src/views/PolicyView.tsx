import { size } from '../format'
import type { AckMode, PolicyPreview, RuleDraft, RuleRow } from '../model/policy'
import { Card, Check, Chip, Field, Note, PageHead, Pending, Select } from './parts'

export interface PolicyViewProps {
  rules: RuleRow[]
  /** 正在编辑的规则；没有就不显示编辑区。 */
  draft?: RuleDraft
  preview?: PolicyPreview
  /** 正在编辑的是哪条规则，例如“#1 “照片””；新建时为空。 */
  draftLabel?: string
  onDraft: (d: RuleDraft) => void
  onNewRule: () => void
  onEdit: (id: string) => void
  onSave: () => void
  onCancel: () => void
}

const ACK: { value: AckMode; label: string }[] = [
  { value: 'k-copies', label: '持久副本达到 1 份' },
  { value: 'all-persistent', label: '全部持久副本写好' },
  { value: 'write-cache', label: '写缓存完成（有持久性窗口）' },
]

export function PolicyView(p: PolicyViewProps) {
  const d = p.draft
  const set = <K extends keyof RuleDraft>(k: K, v: RuleDraft[K]) => d && p.onDraft({ ...d, [k]: v })
  return (
    <div className="fs">
      <PageHead title="放置策略" lead="决定数据放在哪些存储位置、读写时怎样用缓存。规则按条件算出每个文件的策略；你的手动指令优先于规则，规则优先于默认值。">
        <button type="button" className="btn" onClick={p.onNewRule}>新建规则</button>
        <button type="button" className="btn primary" onClick={p.onSave} disabled={!p.draft}>预览改动</button>
      </PageHead>
      <div className="stack">
        <Note kind="warn">放置规则的语法（条件、优先级、手动指令怎么表达）还没有定，下面的规则编辑器只是示意。</Note>
        <Card title="规则" right={<Chip kind="mute">{`共 ${p.rules.length - 1} 条 + 默认`}</Chip>}>
          <div className="table-wrap">
            <table style={{ minWidth: 860 }}>
              <thead><tr><th>优先级</th><th>条件</th><th>预期位置（持久副本）</th><th>缓存与读写</th><th>状态</th><th /></tr></thead>
              <tbody>
                {p.rules.map((r) => (
                  <tr key={r.id}>
                    <td><b>{r.label}</b></td>
                    <td>{r.condition}</td>
                    <td>{r.requirements.map((q) => <div key={q}>{q}</div>)}</td>
                    <td>{r.cacheText}</td>
                    <td><Chip kind={r.status.kind}>{r.status.text}</Chip></td>
                    <td><button type="button" className="btn small" onClick={() => p.onEdit(r.id)}>编辑</button></td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        </Card>
        {d && (
          <Card
            title={`规则编辑${p.draftLabel ? ` · ${p.draftLabel}` : ''}`}
            right={
              <>
                <button type="button" className="btn small" onClick={p.onCancel}>取消</button>
                <button type="button" className="btn small primary" onClick={p.onSave}>保存</button>
              </>
            }
          >
            <div className="grid3" style={{ gap: 28 }}>
              <div className="stack" style={{ gap: 12 }}>
                <Field label="条件" value={d.condition} onChange={(v) => set('condition', v)} />
                <div style={{ fontWeight: 500, fontSize: 13 }}>预期位置</div>
                {d.requirements.map((r, i) => (
                  <div className="row" key={i}>
                    <Chip kind="info">{`${r.n} of`}</Chip>
                    <Chip kind="mute">{r.selector}</Chip>
                    {r.spread && <Chip kind="mute">{`分散于 ${r.spread}`}</Chip>}
                    <button type="button" className="btn small" onClick={() => set('requirements', d.requirements.filter((_, j) => j !== i))}>删除</button>
                  </div>
                ))}
                <div><button type="button" className="btn small" onClick={() => set('requirements', [...d.requirements, { n: '1', selector: '', spread: '' }])}>＋ 添加要求</button></div>
                <Note kind="info">选择器只按标签筛选，不看在线状态和可用空间，拔掉一块盘不会让预期变化、引起来回搬数据。</Note>
              </div>
              <div className="stack" style={{ gap: 12 }}>
                <div style={{ fontWeight: 500, fontSize: 13 }}>读策略</div>
                <Check label="读到没有缓存副本的数据时建缓存" hint={d.readCacheText} checked={d.readCache} onChange={(v) => set('readCache', v)} />
                <div style={{ fontWeight: 500, fontSize: 13 }}>写策略</div>
                <Check label="先写到写缓存" checked={d.writeCache} onChange={(v) => set('writeCache', v)} />
                <Select label="何时回报写完成" value={d.ack} options={ACK} onChange={(v) => set('ack', v as AckMode)} />
                <Note kind="warn">回报条件无法满足时（例如要求全部副本但目标盘离线），写入会报错，不会悄悄降低持久性。</Note>
              </div>
              <div className="stack" style={{ gap: 12 }}>
                <div style={{ fontWeight: 500, fontSize: 13 }}>存储形态（只影响之后新写入的数据）</div>
                <Field label="object 最大大小" value={d.objectMax} onChange={(v) => set('objectMax', v)} />
                <Check label="压缩" checked={d.compress} onChange={(v) => set('compress', v)} hint={<Pending>未实现</Pending>} />
                <Check label="加密" checked={d.encrypt} onChange={(v) => set('encrypt', v)} hint={<Pending>未实现，需要先设计密钥管理</Pending>} />
                <span className="muted">规则里的“大小”“修改时间”会随文件变化；变化后何时重新评估待定。</span>
              </div>
            </div>
          </Card>
        )}
        {p.preview && (
          <Card title="保存前预览">
            <div className="grid4">
              <div><div className="muted">受影响对象</div><div className="big">{p.preview.objects.toLocaleString()}</div></div>
              <div><div className="muted">需要复制</div><div className="big">{size(p.preview.bytes)}</div></div>
              <div><div className="muted">从哪里到哪里</div><div style={{ marginTop: 6 }}>{p.preview.from}<br />→ {p.preview.to}</div></div>
              <div><div className="muted">目标空间</div><div style={{ marginTop: 6 }}><Chip kind={p.preview.space.ok ? 'ok' : 'bad'}>{p.preview.space.text}</Chip></div></div>
            </div>
            <div style={{ marginTop: 14 }}>
              <Note kind="info">硬链接的多个路径命中不同规则时，命名层把它们合并成一个策略；你可以在文件详情里看到合并的来源。</Note>
            </div>
          </Card>
        )}
      </div>
    </div>
  )
}
