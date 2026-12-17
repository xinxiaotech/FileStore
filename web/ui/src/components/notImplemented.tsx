import { useEffect, useState } from 'react'
import { NotImplementedDialog } from '../views/NotImplementedDialog'

/**
 * 新界面里还没有后端的操作，在回调里调用 notImplemented(...)，弹出“尚未实现”的提示。
 * 功能做出来之后，把那一处换成真实调用即可。需要在页面外框里放一个 <NotImplementedHost />。
 */
interface Req { feature: string; reason?: string; alternative?: string }

let show: ((r: Req) => void) | undefined

export function notImplemented(feature: string, o: { reason?: string; alternative?: string } = {}) {
  show?.({ feature, ...o })
}

export function NotImplementedHost() {
  const [req, setReq] = useState<Req>()
  useEffect(() => {
    show = setReq
    return () => {
      show = undefined
    }
  }, [])
  useEffect(() => {
    if (!req) return
    const onKey = (e: KeyboardEvent) => e.key === 'Escape' && setReq(undefined)
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [req])
  if (!req) return null
  const close = () => setReq(undefined)
  return (
    <div className="fs-overlay" onClick={close}>
      <div onClick={(e) => e.stopPropagation()}>
        <NotImplementedDialog {...req} onClose={close} />
      </div>
    </div>
  )
}
