import { useState } from 'react'
import type { FileLabel } from '../model/files'
import type { NewFileRules } from '../model/policy'
import { Check, Chip, Dialog, Field, Note } from './parts'

/** 编辑一个文件的标签。规则打的标签改了之后就算手动的，规则不再改动它；删掉规则打的标签会记成“手动设为无”。 */
export function EditLabelsDialog(p: { name: string; labels: FileLabel[]; onCancel: () => void; onSave: (labels: { key: string; value: string }[], note: string) => void }) {
  const [rows, setRows] = useState(p.labels.filter((l) => !l.removed).map((l) => ({ key: l.key, value: l.value, byRule: l.byRule })))
  const [note, setNote] = useState('')
  const edit = (i: number, patch: { key?: string; value?: string }) => setRows(rows.map((r, j) => (j === i ? { ...r, ...patch, byRule: false } : r)))
  const removedRule = p.labels.filter((l) => l.byRule && !rows.some((r) => r.key === l.key))
  return (
    <Dialog
      title={`编辑标签：${p.name}`}
      foot={<><button type="button" className="btn" onClick={p.onCancel}>取消</button><button type="button" className="btn primary" onClick={() => p.onSave(rows.map(({ key, value }) => ({ key, value })), note)}>保存</button></>}
    >
      {rows.map((r, i) => (
        <div className="row" key={i} style={{ alignItems: 'flex-end', flexWrap: 'nowrap' }}>
          <div style={{ flex: 1 }}><Field label={i ? '' : '键'} mono value={r.key} onChange={(v) => edit(i, { key: v })} /></div>
          <div style={{ flex: 1 }}><Field label={i ? '' : '值（可以留空）'} mono value={r.value} onChange={(v) => edit(i, { value: v })} /></div>
          <div style={{ flex: '0 0 76px' }}>{r.byRule ? <Chip kind="info">规则</Chip> : <Chip kind="mute">手动</Chip>}</div>
          <button type="button" className="btn" aria-label={`删除标签 ${r.key}`} onClick={() => setRows(rows.filter((_, j) => j !== i))}>删除</button>
        </div>
      ))}
      <div><button type="button" className="btn small" onClick={() => setRows([...rows, { key: '', value: '', byRule: false }])}>＋ 添加标签</button></div>
      <Field label="说明（可选）" value={note} onChange={setNote} hint="记在这次改动的标签上，以后能看出为什么这样设。" />
      {removedRule.length > 0 && (
        <Note kind="warn">{`${removedRule.map((l) => l.key).join('、')} 是规则打的。删掉后会记成“已手动移除”，规则不会再把它打回来；之后可以在文件详情里“恢复由规则管理”。`}</Note>
      )}
      <Note kind="info">一个键只有一个值。改动规则打的标签后，它就算手动的，规则不再改动它。标签变了，这个文件会按新的绑定重新放置。</Note>
    </Dialog>
  )
}

/** 编辑一个目录的新文件规则，并可以对已有的文件应用。 */
export function NewFileRulesDialog(p: { rules: NewFileRules; existingFiles: number; labelledFiles: number; onCancel: () => void; onSave: (rules: { extensions: string; labels: string }[], applyToExisting: boolean) => void }) {
  const [rows, setRows] = useState(p.rules.rules.map((r) => ({ extensions: r.extensions, labels: r.labels.join(', ') })))
  const [apply, setApply] = useState(false)
  const edit = (i: number, patch: { extensions?: string; labels?: string }) => setRows(rows.map((r, j) => (j === i ? { ...r, ...patch } : r)))
  return (
    <Dialog
      title={`新文件规则：${p.rules.dir}`}
      foot={<><button type="button" className="btn" onClick={p.onCancel}>取消</button><button type="button" className="btn primary" onClick={() => p.onSave(rows, apply)}>保存</button></>}
    >
      {rows.map((r, i) => (
        <div className="row" key={i} style={{ alignItems: 'flex-end', flexWrap: 'nowrap' }}>
          <div style={{ flex: '0 0 150px' }}><Field label={i ? '' : '扩展名'} mono value={r.extensions} onChange={(v) => edit(i, { extensions: v })} placeholder="留空：其他所有文件" /></div>
          <div style={{ flex: 1 }}><Field label={i ? '' : '自动加的标签'} mono value={r.labels} onChange={(v) => edit(i, { labels: v })} placeholder="键=值，多个用逗号隔开" /></div>
          <button type="button" className="btn" aria-label={`删除第 ${i + 1} 条`} onClick={() => setRows(rows.filter((_, j) => j !== i))}>删除</button>
        </div>
      ))}
      <div><button type="button" className="btn small" onClick={() => setRows([...rows, { extensions: '', labels: '' }])}>＋ 添加一条</button></div>
      <Note kind="info">在这个目录及其子目录里新建的普通文件按第一条符合的规则加标签，带扩展名的先于“其他所有文件”。子目录另有规则时，同一个键以子目录的为准。文件自己改名或移动时重新算；移动整个目录不会改动里面文件的标签。</Note>
      <Check
        label={`保存后对已有的 ${p.existingFiles.toLocaleString()} 个文件应用`}
        hint={`其中 ${p.labelledFiles.toLocaleString()} 个带着这里的规则以前打的标签。不勾：它们保持原样，等文件自己改名或移动时才按新规则重算。勾上：现在就按新规则重算，规则不再给出的标签会被去掉；手动打的和“已手动移除”的不动。作为后台任务执行，可以在任务页看进度。`}
        checked={apply}
        onChange={setApply}
      />
    </Dialog>
  )
}
