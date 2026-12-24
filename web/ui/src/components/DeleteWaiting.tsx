import { useState } from 'react'
import { ApiError, failText } from '../api'
import { startedHere } from '../api/tasks'
import { deleteWaiting, getWaiting } from '../api/waiting'
import { useApp } from '../app'
import type { DropKinds, WaitingAt } from '../model/waiting'
import { DeleteWaitingDialog } from '../views/WaitingView'
import { Overlay } from './Overlay'

/** 确认“不等了，直接删”并开始。看着的时候那一批变了，换成现在的，请用户重新看。 */
export function DeleteWaiting({ w: first, onClose, onStarted, onForceRemove }: { w: WaitingAt; onClose: () => void; onStarted: () => void; onForceRemove: () => void }) {
  const { notify } = useApp()
  const [w, setW] = useState(first)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string>()
  const confirm = async (kinds: DropKinds) => {
    setBusy(true)
    setError(undefined)
    try {
      const s = await deleteWaiting(w.location, kinds, w.batch.confirm)
      startedHere.add(s.id)
      notify('ok', '已经开始删，进度在任务页的“后台任务”里。')
      onStarted()
    } catch (e) {
      if (e instanceof ApiError && e.status === 409) {
        const now = await getWaiting(true).then((r) => r.locations.find((x) => x.locationId === w.locationId), () => undefined)
        if (now) {
          setW(now)
          setError('这期间等着的副本变了，什么都没有删。上面已经换成现在的，请重新看过再决定。')
        } else setError('这期间情况变了，什么都没有删：现在没有在等它的副本。')
      } else setError(failText('没能开始', e))
      setBusy(false)
    }
  }
  return (
    <Overlay onClose={onClose}>
      <DeleteWaitingDialog key={w.batch.confirm} w={w} busy={busy} error={error} onCancel={onClose} onConfirm={(k) => void confirm(k)} onForceRemove={onForceRemove} />
    </Overlay>
  )
}
