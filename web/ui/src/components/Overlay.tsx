import { useEffect, type ReactNode } from 'react'

/**
 * 把一个对话框（views 里的 Dialog）盖在页面上。按 Esc 关闭；点遮罩不关，免得填了一半的表单被误关。
 */
export function Overlay({ onClose, children }: { onClose: () => void; children: ReactNode }) {
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => e.key === 'Escape' && onClose()
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [onClose])
  return (
    <div className="fs-overlay">
      <div>{children}</div>
    </div>
  )
}
