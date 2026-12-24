import { useState } from 'react'
import { getEncryption, setLocationEncryption } from '../api/encryption'
import { useApp } from '../app'
import { useLoad } from '../hooks'
import { canEncrypt, isLastEncrypted } from '../model/encryption'
import { SwitchEncryptionDialog } from '../views/EncryptionView'
import { MasterKeyFlow } from './MasterKeyFlow'
import { Overlay } from './Overlay'
import { useSubmit } from './useSubmit'

/** 启用或停用一个存储位置的加密；第一次用时先备份主密钥，备份好了接着启用。加密页和存储位置的详情都用它。 */
export function SwitchEncryption({ name, on, onDone, onClose }: { name: string; on: boolean; onDone: () => void; onClose: () => void }) {
  const { locations, notify, reload } = useApp()
  const info = useLoad(getEncryption, [])
  const [backingUp, setBackingUp] = useState(false)
  const sent = useSubmit(() => void info.reload())
  const l = locations.find((x) => x.name === name)
  const needsBackup = on && info.data != null && info.data.current == null && !canEncrypt(info.data)

  // 没有收到回应时可以再点一次：已经是要的样子就什么也不做。
  const apply = () => {
    if (sent.sending.current) return
    sent.submit(setLocationEncryption(name, on), on ? '没有启用' : '没有停用', ({ leftCount }, shown) => {
      const later = leftCount > 0 ? `已有的 ${leftCount.toLocaleString()} 份在后台换过来，进度在加密页。` : ''
      notify('ok', on ? `“${name}”启用了加密，之后写进去的都加密。${later}` : `“${name}”停用了加密，之后写进去的不加密。${later}`)
      reload()
      if (shown) onDone()
    })
  }

  if (backingUp) {
    return (
      <MasterKeyFlow
        purpose="start"
        onClose={onClose}
        onDone={(_, shown) => {
          if (!shown) return notify('ok', '主密钥备份好了。')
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
        network={l?.benchmark?.network}
        needsBackup={needsBackup}
        last={!on && info.data != null && isLastEncrypted(info.data, name)}
        busy={sent.busy || (info.data == null && info.error == null)}
        error={sent.error ?? info.error}
        onCancel={onClose}
        onConfirm={() => (needsBackup ? setBackingUp(true) : apply())}
      />
    </Overlay>
  )
}
