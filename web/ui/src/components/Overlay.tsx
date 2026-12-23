import { useEffect, useRef, useState, type ReactNode } from 'react'
import { Dialog } from '../views/parts'

type Typed = HTMLInputElement | HTMLTextAreaElement | HTMLSelectElement

/** 能打字或选值的框；勾选框和单选不算，重新点一下就有。 */
const isTyped = (t: EventTarget): t is Typed =>
  t instanceof HTMLTextAreaElement || t instanceof HTMLSelectElement || (t instanceof HTMLInputElement && t.type !== 'checkbox' && t.type !== 'radio')

/**
 * 把一个对话框（views 里的 Dialog）盖在页面上。点遮罩不关；按 Esc 关闭，填过东西的先问一句，免得填了一半的被误关。
 * 用按钮删掉一行（按钮带 data-edits）也算改过。
 * dirty：打开时就已经填过东西（几步的对话框里，前面几步填的）。
 * 打开时把焦点放到第一个输入框（没有输入框就放到对话框上，Tab 从里面开始走），关掉后还给原来的元素。
 * 在单行输入框里按回车相当于点主要按钮；删除之类的危险按钮不算主要按钮，要自己点。
 */
export function Overlay({ onClose, dirty = false, children }: { onClose: () => void; dirty?: boolean; children: ReactNode }) {
  const box = useRef<HTMLDivElement>(null)
  // 每个框原来的值，和现在与原来不一样的框。换了一步、框不在了的也算填过。
  const before = useRef(new Map<Typed, string>())
  const changed = useRef(new Set<Typed>())
  const removed = useRef(false)
  const [asking, setAsking] = useState(false)
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== 'Escape') return
      if (asking) setAsking(false)
      else if (dirty || removed.current || changed.current.size > 0) setAsking(true)
      else onClose()
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [onClose, dirty, asking])
  useEffect(() => {
    const last = document.activeElement
    const first = box.current?.querySelector<HTMLElement>('input:not([type=hidden]):not([type=checkbox]):not([type=radio]):not(:disabled), textarea:not(:disabled)')
    ;(first ?? box.current)?.focus()
    if (first instanceof HTMLInputElement) first.select()
    return () => {
      if (last instanceof HTMLElement && last.isConnected) last.focus()
    }
  }, [])
  return (
    <>
      <div className="fs-overlay">
        <div
          ref={box}
          tabIndex={-1}
          style={{ outline: 'none' }}
          onFocusCapture={(e) => {
            if (isTyped(e.target) && !before.current.has(e.target)) before.current.set(e.target, e.target.value)
          }}
          onClickCapture={(e) => {
            if (e.target instanceof Element && e.target.closest('[data-edits]')) removed.current = true
          }}
          onChange={(e) => {
            const t = e.target
            if (!isTyped(t)) return
            if (t.value === before.current.get(t)) changed.current.delete(t)
            else changed.current.add(t)
          }}
          onKeyDown={(e) => {
            // 输入法正在组字时的回车是选字，不是提交。
            if (e.key !== 'Enter' || e.nativeEvent.isComposing) return
            const t = e.target
            if (!(t instanceof HTMLInputElement) || t.type === 'checkbox' || t.type === 'radio') return
            const primary = box.current?.querySelector<HTMLButtonElement>('.dialog-foot .btn.primary:not(:disabled)')
            if (!primary) return
            e.preventDefault()
            primary.click()
          }}
        >
          {children}
        </div>
      </div>
      {asking && <DiscardAsk onKeep={() => setAsking(false)} onDiscard={onClose} />}
    </>
  )
}

/** 填过东西的对话框按了 Esc：问一句再关。焦点放在“继续填”上，关掉后回到原来的框。 */
function DiscardAsk({ onKeep, onDiscard }: { onKeep: () => void; onDiscard: () => void }) {
  const keep = useRef<HTMLDivElement>(null)
  useEffect(() => {
    const last = document.activeElement
    keep.current?.querySelector<HTMLElement>('.btn.primary')?.focus()
    return () => {
      if (last instanceof HTMLElement && last.isConnected) last.focus()
    }
  }, [])
  return (
    <div className="fs-overlay">
      <div ref={keep}>
        <DiscardDialog onKeep={onKeep} onDiscard={onDiscard} />
      </div>
    </div>
  )
}

export function DiscardDialog({ onKeep, onDiscard }: { onKeep: () => void; onDiscard: () => void }) {
  return (
    <Dialog
      title="不要填的内容了？"
      foot={
        <>
          <button type="button" className="btn" onClick={onDiscard}>不要了，关掉</button>
          <button type="button" className="btn primary" onClick={onKeep}>继续填</button>
        </>
      }
    >
      <span>关掉的话，刚才填的内容不会保存。</span>
    </Dialog>
  )
}
