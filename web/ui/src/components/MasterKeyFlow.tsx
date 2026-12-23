import { useEffect, useRef, useState } from 'react'
import { NoAnswer } from '../api'
import { changeMasterKey, confirmMasterKey, exportMasterKey, getEncryption, prepareMasterKey } from '../api/encryption'
import { groupsToAsk, type ExportedKey, type LostKeys, type OldMasterUse, type TypedGroup } from '../model/encryption'
import { BackupMasterKeyDialog, ChangeMasterKeyDialog, StartOverDialog } from '../views/EncryptionView'
import { Overlay } from './Overlay'
import { useSubmit } from './useSubmit'

/** 现在用着的已经是这一把：换成了，返回旧的还有什么用得上；还不是就是 undefined。 */
async function alreadyChanged(id: string): Promise<OldMasterUse | undefined> {
  const e = await getEncryption()
  if (e.current?.id !== id) return undefined
  return { behind: e.locations.filter((l) => l.behind.length > 0).map((l) => ({ name: l.name, what: l.behind })), oldBackups: e.oldBackups }
}

/**
 * 备份主密钥，需要时接着换上它。
 * purpose：start 是用加密之前的第一次备份（已经备份好的直接完成）；again 是再看一次在用的；change 是换主密钥；
 * leaked 是怀疑旧的泄露了，总是另做一把新的；lost 是旧的找不回来了，用新的重新开始，lost 是因此读不出来的。
 * offline：现在离线的加密的存储位置，换之前说明。做完回调 onDone；换了的带上旧的还有什么用得上；shown：对话框还开着，由调用方关掉。
 */
export function MasterKeyFlow({ purpose, offline = [], lost = null, onDone, onClose }: { purpose: 'start' | 'again' | 'change' | 'leaked' | 'lost'; offline?: string[]; lost?: LostKeys | null; onDone: (old: OldMasterUse | undefined, shown: boolean) => void; onClose: () => void }) {
  const changing = purpose === 'change' || purpose === 'leaked' || purpose === 'lost'
  const [explained, setExplained] = useState(!changing)
  const [keyData, setKeyData] = useState<ExportedKey>()
  // 准备好了、等用户同意经过没有加密的网络取出来的那一把。
  const [waiting, setWaiting] = useState<string>()
  const [ask, setAsk] = useState<[number, number] | null>(null)
  // 发过换上的请求、没有收到回应：可能已经换上了。
  const [unsure, setUnsure] = useState(false)
  const sent = useSubmit()
  const { submit } = sent

  const show = (id: string) => submit(exportMasterKey(id), '取不出主密钥', (k) => {
    setKeyData(k)
    setWaiting(undefined)
  })

  /**
   * 没有收到回应时再来一次就行：准备好的还没有用，start、change 沿用它；leaked、lost 另做一把，没有确认过备份的那把丢掉。
   */
  const begin = () => {
    const prepare = async () => {
      const e = await getEncryption()
      const id = purpose === 'again' && e.current ? e.current.id : (await prepareMasterKey(purpose === 'leaked' || purpose === 'lost')).id
      const known = [e.current, e.pending].find((m) => m?.id === id)
      const ask = known?.confirmed && purpose !== 'change' ? null : groupsToAsk(e.keyGroups)
      return { id, ask, key: window.isSecureContext ? await exportMasterKey(id) : undefined }
    }
    submit(prepare(), '没有准备好主密钥', (r) => {
      setAsk(r.ask)
      setKeyData(r.key)
      setWaiting(r.key ? undefined : r.id)
      setExplained(true)
    })
  }

  // 不用先说明的，打开就开始。开发时 effect 会跑两遍：推到下一刻再做，第一遍的取消掉，主密钥只准备一次。
  const start = useRef(begin)
  start.current = begin
  useEffect(() => {
    if (changing) return
    const t = setTimeout(() => start.current(), 0)
    return () => clearTimeout(t)
  }, [changing])

  const save = () => {
    if (!keyData) return
    const url = URL.createObjectURL(new Blob([keyData.fileText], { type: 'text/plain' }))
    const a = document.createElement('a')
    a.href = url
    a.download = keyData.fileName
    a.click()
    URL.revokeObjectURL(url)
  }

  /** 确认备份可以重来；换主密钥不行：换成了再换一次会说没有等着换上的，所以先看现在用的是哪一把。 */
  const finish = async (id: string, typed: TypedGroup[]): Promise<OldMasterUse | undefined> => {
    const done = unsure ? await alreadyChanged(id) : undefined
    if (done) return done
    await confirmMasterKey(id, typed)
    if (!changing) return undefined
    try {
      return await changeMasterKey(purpose === 'leaked' || purpose === 'lost' ? purpose : 'plain')
    } catch (e) {
      if (!(e instanceof NoAnswer)) throw e
      const now = await alreadyChanged(id).catch(() => undefined)
      if (now) return now
      setUnsure(true)
      throw e
    }
  }
  const confirm = (typed: TypedGroup[]) => {
    if (!keyData || sent.sending.current) return
    submit(finish(keyData.id, typed), changing ? '没有换上' : '没有确认', (old, shown) => onDone(old, shown))
  }

  return (
    <Overlay onClose={onClose}>
      {explained ? (
        <BackupMasterKeyDialog keyData={keyData} ask={ask} replacing={changing} onShowAnyway={waiting ? () => show(waiting) : undefined} unsure={unsure} busy={sent.busy} error={sent.error} onSaveFile={save} onCancel={onClose} onConfirm={confirm} />
      ) : purpose === 'lost' ? (
        <StartOverDialog lost={lost} busy={sent.busy} error={sent.error} onCancel={onClose} onNext={begin} />
      ) : (
        <ChangeMasterKeyDialog leaked={purpose === 'leaked'} offline={offline} busy={sent.busy} error={sent.error} onCancel={onClose} onNext={begin} />
      )}
    </Overlay>
  )
}
