import { useState } from 'react'
import type { MovePicker } from '../model/fileOps'
import type { FileTag } from '../model/files'
import type { NewFileRules } from '../model/policy'
import { tagsProblem, type Tag } from '../model/tag'
import { Dialog, Field, Note } from './parts'
import { TagsField } from './TagsField'

/** 编辑一个文件的标签。改过的规则标签就不算规则打的了；删掉标签就是真的删掉。 */
export function EditFileTagsDialog(p: { name: string; fileTags: FileTag[]; busy?: boolean; error?: string; onCancel: () => void; onSave: (fileTags: Tag[], note: string) => void }) {
  const [rows, setRows] = useState<Tag[]>(p.fileTags.map((l) => ({ key: l.key, value: l.value })))
  const [note, setNote] = useState('')
  /** 和规则打的一模一样的才还算规则打的；改过就不算了。 */
  const byRule = (t: Tag) => p.fileTags.some((l) => l.byRule && l.key === t.key && l.value === t.value)
  const problem = tagsProblem(rows, 'file')
  const removedRule = p.fileTags.filter((l) => l.byRule && !rows.some((r) => r.key === l.key))
  return (
    <Dialog
      title={`编辑“${p.name}”的标签`}
      error={p.error}
      why={problem && '有标签写得不对，见上面'}
      foot={<><button type="button" className="btn" onClick={p.onCancel}>取消</button><button type="button" className="btn primary" disabled={p.busy || !!problem} onClick={() => p.onSave(rows, note)}>{p.busy ? '正在保存…' : '保存'}</button></>}
    >
      <TagsField label="文件标签" kind="file" tags={rows} onChange={setRows} valueOptional extra={(t) => byRule(t) ? <span className="muted">规则</span> : null} />
      <Field label="说明（可选）" value={note} onChange={setNote} hint="记在这次改动的标签上，以后能看出为什么这样设。" />
      {removedRule.length > 0 && (
        <Note kind="info">{`${removedRule.map((l) => l.key).join('、')} 是规则打的。删掉后规则不会自己再打上；以后对所在目录执行“对已有文件应用”时会列出来，由你决定是否重新打上。`}</Note>
      )}
      <Note kind="info">一个键只有一个值。改过的规则标签就不算规则打的了，“对已有文件应用”默认不会改它。标签变了，这个文件会按新的绑定重新放置。</Note>
    </Dialog>
  )
}

/** 编辑一个目录的新文件规则。保存不改动已有的文件；thenApply：保存后进入“对已有文件应用”的确认页。error：上次保存没成的原因。 */
export function NewFileRulesDialog(p: { rules: NewFileRules; taggedFiles: number; busy?: boolean; error?: string; onCancel: () => void; onSave: (rules: { extensions: string; fileTags: Tag[] }[], thenApply: boolean) => void }) {
  const [rows, setRows] = useState(p.rules.rules.map((r) => ({ extensions: r.extensions, fileTags: r.fileTags })))
  const bad = rows.findIndex((r) => tagsProblem(r.fileTags, 'file'))
  const stop = p.busy || bad >= 0
  const edit = (i: number, patch: { extensions?: string; fileTags?: Tag[] }) => setRows(rows.map((r, j) => (j === i ? { ...r, ...patch } : r)))
  return (
    <Dialog
      title={`编辑“${p.rules.dir}”的新文件规则`}
      error={p.error}
      why={bad >= 0 ? `第 ${bad + 1} 条里有标签写得不对` : null}
      foot={
        <>
          <button type="button" className="btn" onClick={p.onCancel}>取消</button>
          <button type="button" className="btn" disabled={stop} onClick={() => p.onSave(rows, true)}>保存并对已有文件应用…</button>
          <button type="button" className="btn primary" disabled={stop} onClick={() => p.onSave(rows, false)}>{p.busy ? '正在保存…' : '保存'}</button>
        </>
      }
    >
      {rows.map((r, i) => (
        <div className="stack rule-block" key={i} style={{ gap: 10 }}>
          <div className="row" style={{ alignItems: 'flex-end', flexWrap: 'nowrap' }}>
            <div style={{ flex: 1 }}><Field label={`第 ${i + 1} 条 · 扩展名`} mono value={r.extensions} onChange={(v) => edit(i, { extensions: v })} placeholder="留空：其他所有文件" /></div>
            <button type="button" className="btn" data-edits aria-label={`删除第 ${i + 1} 条`} onClick={() => setRows(rows.filter((_, j) => j !== i))}>删除这条</button>
          </div>
          <TagsField label="自动加的标签" name={`第 ${i + 1} 条自动加的标签`} kind="file" tags={r.fileTags} onChange={(v) => edit(i, { fileTags: v })} valueOptional />
        </div>
      ))}
      <div><button type="button" className="btn small" onClick={() => setRows([...rows, { extensions: '', fileTags: [] }])}>＋ 添加一条规则</button></div>
      <Note kind="info">
        <ul className="note-list">
          <li>在这个目录及其子目录里新建的普通文件，扩展名写在哪一条里就按哪一条加标签；哪条都没写到的，按扩展名留空的那条（“其他所有文件”，至多一条）。同一个扩展名只能写在一条里，所以各条的先后不影响结果。</li>
          <li>子目录另有规则时，同一个键以子目录的为准。</li>
          <li>规则只在文件新建时打一次标签，之后改名、移动都不会再算。例如先写成 <span className="mono">电影.mkv.part</span>、完成后才改名的下载，<span className="mono">.mkv</span> 的规则不会命中；从别的目录移进来的文件也不会得到这里的标签。</li>
          <li>把各条都删掉再保存，就是去掉这个目录的规则；它打过的标签保留，来源显示为“规则已删除”。</li>
          <li>{`保存不改动已有的文件。${p.taggedFiles > 0 ? `其中 ${p.taggedFiles.toLocaleString()} 个带着这里的规则以前打的标签；` : ''}要按新规则重算或补上，用“保存并对已有文件应用…”，在确认页里查看和挑选。`}</li>
        </ul>
      </Note>
    </Dialog>
  )
}

/**
 * 把一条失效的规则（目录已删除）重新设到另一个目录上：在文件系统里选一个目录。
 * taken：当前看的目录已经有自己的规则，不能再设。
 */
export function ReattachRulesDialog(p: { rules: NewFileRules; picker: MovePicker; taken?: boolean; busy?: boolean; error?: string; onOpen: (dir: string) => void; onUp: () => void; onCancel: () => void; onAttach: () => void }) {
  const here = '/' + p.picker.path.join('/')
  return (
    <Dialog
      title={`把“${p.rules.dir}”的规则重新设到别的目录`}
      foot={
        <>
          <button type="button" className="btn" onClick={p.onCancel}>取消</button>
          <button type="button" className="btn primary" disabled={p.taken || p.busy} onClick={p.onAttach}>{p.busy ? '正在设…' : `设到 ${here}`}</button>
        </>
      }
    >
      <span className="muted">{`原来的目录 ${p.rules.dir} 已删除。选一个目录：`}</span>
      <div className="picker">
        <div className="picker-head">
          <span className="mono">{here}</span>
          <button type="button" className="btn small" onClick={p.onUp} disabled={p.busy || p.picker.path.length === 0}>上一级</button>
        </div>
        <ul aria-label={`${here} 里的目录`}>
          {p.picker.dirs.length === 0 && <li className="muted">没有子目录</li>}
          {p.picker.dirs.map((d) => (
            <li key={d}>
              <span className="mono">{d}</span>
              <button type="button" className="btn small" aria-label={`打开 ${d}`} disabled={p.busy} onClick={() => p.onOpen(d)}>打开</button>
            </li>
          ))}
        </ul>
      </div>
      {p.taken && <span className="muted">{`${here} 已经有自己的新文件规则，换一个目录，或者先去改那里的规则。`}</span>}
      {p.error && <Note kind="bad">{p.error}</Note>}
      <span className="muted">设好后，在这个目录及其子目录里新建的文件按这些规则打标签。已有的文件不变，要按规则补上，用“对已有文件应用”。</span>
    </Dialog>
  )
}
