import { useId } from 'react'
import type { NamedLocation } from '../model/policy'
import { removedText } from './clause'
import { Check, Chip } from './parts'

/** 可以勾选的存储位置。note 是它现在的状态，正常使用时不给，例如“离线”“排空”。 */
export interface PickableLocation {
  id: string
  name: string
  note?: string
}

/**
 * 选择器：按存储位置标签写条件，或者从现有的存储位置里勾选（点名），二选一。
 * named 给了就是点名；已经移除的列在最后，只能去掉。换到点名时写过的条件留着，换回来还在。
 */
export function LocationSelector(p: {
  label: string
  selector: string
  named?: NamedLocation[]
  locations: PickableLocation[]
  placeholder: string
  onChange: (v: { selector: string; named?: NamedLocation[] }) => void
}) {
  const name = useId()
  const { selector, named } = p
  const removed = named?.filter((x) => !p.locations.some((l) => l.id === x.id)) ?? []
  const drop = (id: string) => p.onChange({ selector, named: named?.filter((x) => x.id !== id) })
  return (
    <div className="stack" role="group" aria-label={p.label} style={{ gap: 8 }}>
      <div className="row" style={{ gap: 14 }}>
        <span style={{ fontSize: 13, fontWeight: 500 }}>{p.label}</span>
        <div className="row" role="radiogroup" aria-label={`${p.label}：怎样选`} style={{ gap: 14 }}>
          <label className="radio" style={{ minHeight: 28, alignItems: 'center' }}><input type="radio" name={name} checked={!named} onChange={() => p.onChange({ selector })} /><span>按标签</span></label>
          <label className="radio" style={{ minHeight: 28, alignItems: 'center' }}><input type="radio" name={name} checked={!!named} onChange={() => p.onChange({ selector, named: named ?? [] })} /><span>点名存储位置</span></label>
        </div>
      </div>
      {!named ? (
        <label className="field"><input type="text" className="mono" aria-label={`${p.label}：标签条件`} value={selector} placeholder={p.placeholder} onChange={(e) => p.onChange({ selector: e.target.value })} /></label>
      ) : (
        <div className="row" style={{ gap: '8px 18px' }}>
          {p.locations.map((l) => (
            <Check
              key={l.id}
              label={<>{l.name}{l.note && <span className="muted">{`（${l.note}）`}</span>}</>}
              checked={named.some((x) => x.id === l.id)}
              onChange={(on) => (on ? p.onChange({ selector, named: [...named, { id: l.id, name: l.name }] }) : drop(l.id))}
            />
          ))}
          {removed.map((x) => <Check key={x.id} label={<Chip kind="warn">{removedText(x.id)}</Chip>} checked onChange={() => drop(x.id)} />)}
          {p.locations.length === 0 && removed.length === 0 && <span className="muted">还没有存储位置可选</span>}
        </div>
      )}
    </div>
  )
}
