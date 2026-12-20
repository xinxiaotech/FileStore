import { Fragment, type ReactNode } from 'react'
import type { Tag } from '../model/tag'

/**
 * 逐行编辑标签：每行一个“键 = 值”，可以删，可以加一行。各处输入标签都用它，不用“键=值，逗号隔开”的一整个文本框。
 * extra：每行末尾、删除按钮之前加的东西（例如文件标签的“规则”标记）。
 * 键重复或为空的行在这里标出来，能不能保存由调用方决定。
 */
export function TagsField(p: {
  label: string
  /** 读屏软件念的名字，同一个对话框里有几个同名的标签框时用来区分；默认同 label。 */
  name?: string
  tags: Tag[]
  onChange: (tags: Tag[]) => void
  /** 值可以留空时在值的表头写明。 */
  valueOptional?: boolean
  keyPlaceholder?: string
  valuePlaceholder?: string
  addLabel?: string
  hint?: ReactNode
  extra?: (t: Tag, i: number) => ReactNode
}) {
  const edit = (i: number, patch: Partial<Tag>) => p.onChange(p.tags.map((t, j) => (j === i ? { ...t, ...patch } : t)))
  const name = p.name ?? p.label
  const dup = (i: number) => p.tags.findIndex((t) => t.key === p.tags[i].key) !== i
  return (
    <div className="tags-field">
      <div className="tags-head"><span>{p.label}</span></div>
      {p.tags.length > 0 && (
        <div className="tags-grid">
          <span className="muted tags-col">键</span><span /><span className="muted tags-col">{p.valueOptional ? '值（可以留空）' : '值'}</span><span /><span />
          {p.tags.map((t, i) => (
            <Fragment key={i}>
              <input className="mono" aria-label={`${name}第 ${i + 1} 个的键`} value={t.key} placeholder={p.keyPlaceholder ?? '键'} onChange={(e) => edit(i, { key: e.target.value })} aria-invalid={!t.key.trim() || dup(i)} />
              <span className="muted">=</span>
              <input className="mono" aria-label={`${name}第 ${i + 1} 个的值`} value={t.value} placeholder={p.valuePlaceholder} onChange={(e) => edit(i, { value: e.target.value })} />
              <span>{p.extra?.(t, i)}</span>
              <button type="button" className="btn" aria-label={`删除${name} ${t.key}`} onClick={() => p.onChange(p.tags.filter((_, j) => j !== i))}>删除</button>
              {(dup(i) || (!t.key.trim() && t.value)) && <small className="tags-err">{dup(i) ? '这个键上面已经有了，一个键只有一个值' : '键不能为空'}</small>}
            </Fragment>
          ))}
        </div>
      )}
      <div><button type="button" className="btn small" onClick={() => p.onChange([...p.tags, { key: '', value: '' }])}>{p.addLabel ?? '＋ 添加一个标签'}</button></div>
      {p.hint && <small className="hint">{p.hint}</small>}
    </div>
  )
}
