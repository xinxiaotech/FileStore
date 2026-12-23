import { useState } from 'react'
import { errorText } from '../api'
import { getEncryption, setLocationEncryption } from '../api/encryption'
import { useApp } from '../app'
import { useLoad } from '../hooks'
import { canEncrypt, isLastEncrypted } from '../model/encryption'
import { SwitchEncryptionDialog } from '../views/EncryptionView'
import { MasterKeyFlow } from './MasterKeyFlow'
import { Overlay } from './Overlay'

/** 启用或停用一个存储位置的加密；第一次用时先备份主密钥，备份好了接着启用。加密页和存储位置的详情都用它。 */
export function SwitchEncryption({ name, on, onDone, onClose }: { name: string; on: boolean; onDone: () => void; onClose: () => void }) {
  const { locations, notify, reload } = useApp()
  const info = useLoad(getEncryption, [])
  const [backingUp, setBackingUp] = useState(false)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string>()
  const l = locations.find((x) => x.name === name)
  const needsBackup = on && info.data != null && info.data.current == null && !canEncrypt(info.data)

  const apply = async () => {
    setBusy(true)
    setError(undefined)
    try {
      const { leftCount } = await setLocationEncryption(name, on)
      const later = leftCount > 0 ? `已有的 ${leftCount.toLocaleString()} 份在后台换过来，进度在加密页。` : ''
      notify('ok', on ? `“${name}”启用了加密，之后写进去的都加密。${later}` : `“${name}”停用了加密，之后写进去的不加密。${later}`)
      onDone()
    } catch (e) {
      setError(errorText(e))
      setBusy(false)
    } finally {
      reload()
    }
  }

  if (backingUp) {
    return (
      <MasterKeyFlow
        purpose="start"
        onClose={onClose}
        onDone={() => {
          setBackingUp(false)
          void info.reload().then(apply)
        }}
      />
    )
  }
  return (
    <Overlay onClose={onClose}>
      <SwitchEncryptionDialog
        name={name}
        on={on}
        objectCount={l?.objectCount ?? 0}
        network={l?.speedTest?.network}
        needsBackup={needsBackup}
        last={!on && info.data != null && isLastEncrypted(info.data, name)}
        busy={busy || (info.data == null && info.error == null)}
        error={error ?? info.error}
        onCancel={onClose}
        onConfirm={() => (needsBackup ? setBackingUp(true) : void apply())}
      />
    </Overlay>
  )
}
