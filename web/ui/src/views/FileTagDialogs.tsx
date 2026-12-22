import { useState } from 'react'
import type { FileTag } from '../model/files'
import type { NewFileRules } from '../model/policy'
import type { Tag } from '../model/tag'
import { Dialog, Field, Note } from './parts'
import { TagsField } from './TagsField'

/** 编辑一个文件的标签。改过的规则标签就不算规则打的了；删掉标签就是真的删掉。 */
export function EditFileTagsDialog(p: { name: string; fileTags: FileTag[]; onCancel: () => void; onSave: (fileTags: Tag[], note: string) => void }) {
  const [rows, setRows] = useState<Tag[]>(p.fileTags.map((l) => ({ key: l.key, value: l.value })))
  const [note, setNote] = useState('')
  /** 和规则打的一模一样的才还算规则打的；改过就不算了。 */
  const byRule = (t: Tag) => p.fileTags.some((l) => l.byRule && l.key === t.key && l.value === t.value)
  const removedRule = p.fileTags.filter((l) => l.byRule && !rows.some((r) => r.key === l.key))
  return (
    <Dialog
      title={`编辑“${p.name}”的标签`}
      foot={<><button type="button" className="btn" onClick={p.onCancel}>取消</button><button type="button" className="btn primary" onClick={() => p.onSave(rows, note)}>保存</button></>}
    >
      <TagsField label="文件标签" tags={rows} onChange={setRows} valueOptional extra={(t) => byRule(t) ? <span className="muted">规则</span> : null} />
      <Field label="说明（可选）" value={note} onChange={setNote} hint="记在这次改动的标签上，以后能看出为什么这样设。" />
      {removedRule.length > 0 && (
        <Note kind="info">{`${removedRule.map((l) => l.key).join('、')} 是规则打的。删掉后规则不会自己再打上；以后对所在目录执行“对已有文件应用”时会列出来，由你决定是否重新打上。`}</Note>
      )}
      <Note kind="info">一个键只有一个值。改过的规则标签就不算规则打的了，“对已有文件应用”默认不会改它。标签变了，这个文件会按新的绑定重新放置。</Note>
    </Dialog>
  )
}

/** 把第 i 项和它前面（by = -1）或后面（by = 1）的一项对调。 */
function move<T>(xs: T[], i: number, by: -1 | 1): T[] {
  const ys = [...xs]
  ;[ys[i], ys[i + by]] = [ys[i + by], ys[i]]
  return ys
}

/** 编辑一个目录的新文件规则。保存不改动已有的文件；thenApply：保存后进入“对已有文件应用”的确认页。 */
export function NewFileRulesDialog(p: { rules: NewFileRules; taggedFiles: number; onCancel: () => void; onSave: (rules: { extensions: string; fileTags: Tag[] }[], thenApply: boolean) => void }) {
  const [rows, setRows] = useState(p.rules.rules.map((r) => ({ extensions: r.extensions, fileTags: r.fileTags })))
  const edit = (i: number, patch: { extensions?: string; fileTags?: Tag[] }) => setRows(rows.map((r, j) => (j === i ? { ...r, ...patch } : r)))
  return (
    <Dialog
      title={`编辑“${p.rules.dir}”的新文件规则`}
      foot={
        <>
          <button type="button" className="btn" onClick={p.onCancel}>取消</button>
          <button type="button" className="btn" onClick={() => p.onSave(rows, true)}>保存并对已有文件应用…</button>
          <button type="button" className="btn primary" onClick={() => p.onSave(rows, false)}>保存</button>
        </>
      }
    >
      {rows.map((r, i) => (
        <div className="stack rule-block" key={i} style={{ gap: 10 }}>
          <div className="row" style={{ alignItems: 'flex-end', flexWrap: 'nowrap' }}>
            <div style={{ flex: 1 }}><Field label={`第 ${i + 1} 条 · 扩展名`} mono value={r.extensions} onChange={(v) => edit(i, { extensions: v })} placeholder="留空：其他所有文件" /></div>
            <button type="button" className="btn" aria-label={`第 ${i + 1} 条上移`} disabled={i === 0} onClick={() => setRows(move(rows, i, -1))}>↑</button>
            <button type="button" className="btn" aria-label={`第 ${i + 1} 条下移`} disabled={i === rows.length - 1} onClick={() => setRows(move(rows, i, 1))}>↓</button>
            <button type="button" className="btn" aria-label={`删除第 ${i + 1} 条`} onClick={() => setRows(rows.filter((_, j) => j !== i))}>删除这条</button>
          </div>
          <TagsField label="自动加的标签" name={`第 ${i + 1} 条自动加的标签`} tags={r.fileTags} onChange={(v) => edit(i, { fileTags: v })} valueOptional />
        </div>
      ))}
      <div><button type="button" className="btn small" onClick={() => setRows([...rows, { extensions: '', fileTags: [] }])}>＋ 添加一条规则</button></div>
      <Note kind="info">
        <ul className="note-list">
          <li>在这个目录及其子目录里新建的普通文件，按第一条符合的规则加标签（↑↓ 调整先后）；带扩展名的总是先于“其他所有文件”。</li>
          <li>子目录另有规则时，同一个键以子目录的为准。</li>
          <li>规则只在文件新建时打一次标签，之后改名、移动都不会再算。例如先写成 <span className="mono">电影.mkv.part</span>、完成后才改名的下载，<span className="mono">.mkv</span> 的规则不会命中；从别的目录移进来的文件也不会得到这里的标签。</li>
          <li>{`保存不改动已有的文件。其中 ${p.taggedFiles.toLocaleString()} 个带着这里的规则以前打的标签；要按新规则重算或补上，用“保存并对已有文件应用…”，在确认页里查看和挑选。`}</li>
        </ul>
      </Note>
    </Dialog>
  )
}
