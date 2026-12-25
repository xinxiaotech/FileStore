import { useState } from 'react'
import { failText } from '../api'
import { getEncryption, importMasterKey } from '../api/encryption'
import { mergeLocation } from '../api/locations'
import { useApp } from '../app'
import { MasterKeyFlow } from '../components/MasterKeyFlow'
import { Overlay } from '../components/Overlay'
import { SwitchEncryption } from '../components/SwitchEncryption'
import { useSubmit } from '../components/useSubmit'
import { useLoad } from '../hooks'
import { lostText, oldBackupsText, type LocationEncryption, type OldMasterUse } from '../model/encryption'
import { navigate } from '../route'
import { EncryptionView, ImportMasterKeyDialog } from '../views/EncryptionView'
import { LoadFailed, Loading } from '../views/parts'

type Open = { what: 'backup' | 'change' | 'leaked' | 'lost' | 'import' } | { what: 'switch'; l: LocationEncryption }

export function EncryptionPage() {
  const { locations, notify, reload } = useApp()
  const info = useLoad(getEncryption, [], 3000)
  const [open, setOpen] = useState<Open>()
  const sent = useSubmit(() => void info.reload())
  const d = info.data
  if (!d) return info.error ? <LoadFailed what="加密的情况" error={info.error} onRetry={() => void info.reload()} /> : <Loading what="加密的情况" />

  const show = (o?: Open) => {
    sent.reset()
    setOpen(o)
  }
  /** 做完了；对话框已经关掉（可能又开了别的）时只重读。 */
  const done = (shown = true) => {
    if (shown) show(undefined)
    void info.reload()
    reload()
  }
  const merge = async (l: LocationEncryption) => {
    try {
      await mergeLocation(l.name)
      notify('ok', `“${l.name}”开始合并，进度在它的详情和任务页里。`)
    } catch (e) {
      notify('bad', failText(`合并“${l.name}”失败`, e))
    }
    void info.reload()
    reload()
  }
  // 再导入一次同一把没有关系。
  const importKey = (text: string) => {
    if (sent.sending.current) return
    sent.submit(importMasterKey(text), '没有导入', (r, shown) => {
      const failed = r.failed.map((f) => `${f.location}（${f.reason}）`).join('；')
      notify(failed ? 'bad' : 'ok', `主密钥（编号 ${r.shortId}）导入了。${r.attached.length > 0 ? `${r.attached.join('、')} 接入了。` : ''}${failed ? `还没有接入的：${failed}` : ''}`)
      done(shown)
    })
  }
  const changed = (why: 'change' | 'leaked' | 'lost', old: OldMasterUse | undefined, shown: boolean) => {
    if (why === 'lost') {
      notify('ok', '换上了新的主密钥，重新开始用加密。读不出来的都留着，这一页列着。')
      return done(shown)
    }
    const still = [...(old?.behind.map((l) => l.name) ?? []), ...(old?.oldBackups ? [oldBackupsText(old.oldBackups)] : [])]
    const wait = still.length > 0 ? `旧主密钥的备份先别扔，还要用它打开：${still.join('、')}。` : `旧主密钥的备份可以不要了；自己另外留的旧拷贝（整盘的镜像、拷走的元数据库备份）除外，它们仍然要用旧的打开。${d.lost ? lostText(d.lost) : ''}`
    notify('ok', `换上了新的主密钥。${why === 'leaked' ? '已有的数据在后台重写，进度在这一页。' : ''}${wait}`)
    done(shown)
  }
  const why = open?.what === 'change' || open?.what === 'leaked' || open?.what === 'lost' ? open.what : undefined
  const offline = d.locations.filter((l) => l.encrypted && locations.find((x) => x.id === l.id)?.observed === 'offline').map((l) => l.name)

  return (
    <>
      <EncryptionView
        data={d}
        onBackup={() => show({ what: 'backup' })}
        onImport={() => show({ what: 'import' })}
        onChange={(leaked) => show({ what: leaked ? 'leaked' : 'change' })}
        onStartOver={() => show({ what: 'lost' })}
        onSwitch={(l) => show({ what: 'switch', l })}
        onOpenLocation={(id) => navigate('locations', [id])}
        onOpenTasks={() => navigate('tasks')}
        onMerge={(l) => void merge(l)}
      />
      {open?.what === 'backup' && (
        <MasterKeyFlow
          purpose={d.current ? 'again' : 'start'}
          onClose={() => done()}
          onDone={(_, shown) => {
            notify('ok', '主密钥备份好了。')
            done(shown)
          }}
        />
      )}
      {why && <MasterKeyFlow key={why} purpose={why} offline={offline} lost={d.lost} onClose={() => done()} onDone={(old, shown) => changed(why, old, shown)} />}
      {open?.what === 'import' && (
        <Overlay onClose={() => show(undefined)}>
          <ImportMasterKeyDialog wanted={d.wanted} busy={sent.busy} error={sent.error} onCancel={() => show(undefined)} onImport={(t) => importKey(t)} />
        </Overlay>
      )}
      {open?.what === 'switch' && <SwitchEncryption name={open.l.name} on={!open.l.encrypted} onDone={() => done()} onClose={() => show(undefined)} />}
    </>
  )
}
