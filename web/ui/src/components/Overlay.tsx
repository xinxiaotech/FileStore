import { useEffect, useRef, type ReactNode } from 'react'

/**
 * 把一个对话框（views 里的 Dialog）盖在页面上。按 Esc 关闭；点遮罩不关，免得填了一半的表单被误关。
 * 打开时把焦点放到第一个输入框（没有输入框就放到对话框上，Tab 从里面开始走），关掉后还给原来的元素。
 * 在单行输入框里按回车相当于点主要按钮；删除之类的危险按钮不算主要按钮，要自己点。
 */
export function Overlay({ onClose, children }: { onClose: () => void; children: ReactNode }) {
  const box = useRef<HTMLDivElement>(null)
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => e.key === 'Escape' && onClose()
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [onClose])
  useEffect(() => {
    const before = document.activeElement
    const first = box.current?.querySelector<HTMLElement>('input:not([type=hidden]):not([type=checkbox]):not([type=radio]):not(:disabled), textarea:not(:disabled)')
    ;(first ?? box.current)?.focus()
    if (first instanceof HTMLInputElement) first.select()
    return () => {
      if (before instanceof HTMLElement && before.isConnected) before.focus()
    }
  }, [])
  return (
    <div className="fs-overlay">
      <div
        ref={box}
        tabIndex={-1}
        style={{ outline: 'none' }}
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
  )
}
