import { useState } from 'react'
import { errorText } from '../api'
import { getEncryption, importMasterKey } from '../api/encryption'
import { useApp } from '../app'
import { MasterKeyFlow } from '../components/MasterKeyFlow'
import { Overlay } from '../components/Overlay'
import { SwitchEncryption } from '../components/SwitchEncryption'
import { useLoad } from '../hooks'
import { oldBackupsText, type LocationEncryption, type OldMasterUse } from '../model/encryption'
import { navigate } from '../route'
import { EncryptionView, ImportMasterKeyDialog } from '../views/EncryptionView'
import { LoadFailed, Loading } from '../views/parts'

type Open = { what: 'backup' | 'change' | 'leaked' | 'import' } | { what: 'switch'; l: LocationEncryption }

export function EncryptionPage() {
  const { locations, notify, reload } = useApp()
  const info = useLoad(getEncryption, [], 3000)
  const [open, setOpen] = useState<Open>()
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string>()
  const d = info.data
  if (!d) return info.error ? <LoadFailed what="加密的情况" error={info.error} onRetry={() => void info.reload()} /> : <Loading what="加密的情况" />

  const show = (o?: Open) => {
    setBusy(false)
    setError(undefined)
    setOpen(o)
  }
  const done = () => {
    show(undefined)
    void info.reload()
    reload()
  }
  const importKey = async (text: string) => {
    setBusy(true)
    setError(undefined)
    try {
      const r = await importMasterKey(text)
      const failed = r.failed.map((f) => `${f.location}（${f.reason}）`).join('；')
      notify(failed ? 'bad' : 'ok', `主密钥（编号 ${r.shortId}）导入了。${r.attached.length > 0 ? `${r.attached.join('、')} 接入了。` : ''}${failed ? `还没有接入的：${failed}` : ''}`)
      done()
    } catch (e) {
      setError(errorText(e))
      setBusy(false)
    }
  }
  const changed = (leaked: boolean, old?: OldMasterUse) => {
    const still = [...(old?.behind.map((l) => l.name) ?? []), ...(old?.oldBackups ? [oldBackupsText(old.oldBackups)] : [])]
    const wait = still.length > 0 ? `旧主密钥的备份先别扔，还要用它打开：${still.join('、')}。` : '旧主密钥的备份可以不要了。'
    notify('ok', `换上了新的主密钥。${leaked ? '已有的数据在后台重写，进度在这一页。' : ''}${wait}`)
    done()
  }
  const offline = d.locations.filter((l) => l.encrypted && locations.find((x) => x.id === l.id)?.observed === 'offline').map((l) => l.name)

  return (
    <>
      <EncryptionView
        data={d}
        onBackup={() => show({ what: 'backup' })}
        onImport={() => show({ what: 'import' })}
        onChange={(leaked) => show({ what: leaked ? 'leaked' : 'change' })}
        onSwitch={(l) => show({ what: 'switch', l })}
        onOpenLocation={(id) => navigate('locations', [id])}
        onOpenTasks={() => navigate('tasks')}
      />
      {open?.what === 'backup' && (
        <MasterKeyFlow
          purpose={d.current ? 'again' : 'start'}
          onClose={done}
          onDone={() => {
            notify('ok', '主密钥备份好了。')
            done()
          }}
        />
      )}
      {(open?.what === 'change' || open?.what === 'leaked') && <MasterKeyFlow key={open.what} purpose={open.what} offline={offline} onClose={done} onDone={(old) => changed(open.what === 'leaked', old)} />}
      {open?.what === 'import' && (
        <Overlay onClose={() => show(undefined)}>
          <ImportMasterKeyDialog wanted={d.wanted} busy={busy} error={error} onCancel={() => show(undefined)} onImport={(t) => void importKey(t)} />
        </Overlay>
      )}
      {open?.what === 'switch' && <SwitchEncryption name={open.l.name} on={!open.l.encrypted} onDone={done} onClose={() => show(undefined)} />}
    </>
  )
}
