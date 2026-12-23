import { useCallback, useEffect, useRef, useState } from 'react'
import { errorText } from '../api'
import { changeMasterKey, confirmMasterKey, exportMasterKey, getEncryption, prepareMasterKey } from '../api/encryption'
import { groupsToAsk, type ExportedKey, type OldMasterUse, type TypedGroup } from '../model/encryption'
import { BackupMasterKeyDialog, ChangeMasterKeyDialog } from '../views/EncryptionView'
import { Overlay } from './Overlay'

/**
 * 备份主密钥，需要时接着换上它。
 * purpose：start 是用加密之前的第一次备份（已经备份好的直接完成）；again 是再看一次在用的；change 是换主密钥；
 * leaked 是怀疑旧的泄露了，总是另做一把新的。
 * offline：现在离线的加密的存储位置，换之前说明。做完回调 onDone；change 和 leaked 时带上旧的还有什么用得上。
 */
export function MasterKeyFlow({ purpose, offline = [], onDone, onClose }: { purpose: 'start' | 'again' | 'change' | 'leaked'; offline?: string[]; onDone: (old?: OldMasterUse) => void; onClose: () => void }) {
  const changing = purpose === 'change' || purpose === 'leaked'
  const [explained, setExplained] = useState(!changing)
  const [keyData, setKeyData] = useState<ExportedKey>()
  // 准备好了、等用户同意经过没有加密的网络取出来的那一把。
  const [waiting, setWaiting] = useState<string>()
  const [ask, setAsk] = useState<[number, number] | null>(null)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string>()
  // 开发时 effect 会跑两遍：主密钥只准备一次。
  const begun = useRef(false)

  const show = useCallback(async (id: string) => {
    setBusy(true)
    setError(undefined)
    try {
      setKeyData(await exportMasterKey(id))
      setWaiting(undefined)
    } catch (e) {
      setError(errorText(e))
    } finally {
      setBusy(false)
    }
  }, [])

  const begin = useCallback(async () => {
    setBusy(true)
    setError(undefined)
    try {
      const e = await getEncryption()
      const id = purpose === 'again' && e.current ? e.current.id : (await prepareMasterKey(purpose === 'leaked')).id
      const known = [e.current, e.pending].find((m) => m?.id === id)
      setAsk(known?.confirmed && purpose !== 'change' ? null : groupsToAsk(e.keyGroups))
      if (window.isSecureContext) setKeyData(await exportMasterKey(id))
      else setWaiting(id)
      setExplained(true)
    } catch (e) {
      setError(errorText(e))
    } finally {
      setBusy(false)
    }
  }, [purpose])

  useEffect(() => {
    if (changing || begun.current) return
    begun.current = true
    void begin()
  }, [changing, begin])

  const save = () => {
    if (!keyData) return
    const url = URL.createObjectURL(new Blob([keyData.fileText], { type: 'text/plain' }))
    const a = document.createElement('a')
    a.href = url
    a.download = keyData.fileName
    a.click()
    URL.revokeObjectURL(url)
  }

  const confirm = async (typed: TypedGroup[]) => {
    if (!keyData) return
    setBusy(true)
    setError(undefined)
    try {
      await confirmMasterKey(keyData.id, typed)
      onDone(changing ? await changeMasterKey(purpose === 'leaked') : undefined)
    } catch (e) {
      setError(errorText(e))
      setBusy(false)
    }
  }

  return (
    <Overlay onClose={onClose}>
      {explained ? (
        <BackupMasterKeyDialog keyData={keyData} ask={ask} replacing={changing} onShowAnyway={waiting ? () => void show(waiting) : undefined} busy={busy} error={error} onSaveFile={save} onCancel={onClose} onConfirm={(t) => void confirm(t)} />
      ) : (
        <ChangeMasterKeyDialog leaked={purpose === 'leaked'} offline={offline} busy={busy} error={error} onCancel={onClose} onNext={() => void begin()} />
      )}
    </Overlay>
  )
}
