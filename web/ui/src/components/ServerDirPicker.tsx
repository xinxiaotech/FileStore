import { useState } from 'react'
import { errorText } from '../api'
import { browseDir, joinServerPath, makeServerDir } from '../api/serverDirs'
import { useApp } from '../app'
import { useLoad } from '../hooks'
import { ServerDirDialog } from '../views/ServerDirDialog'
import { Overlay } from './Overlay'

/**
 * 选运行服务的那台机器上的一个目录，盖在页面上。start 是先打开哪个目录，不给或为空时从服务端的默认目录开始。
 * 选好后回调 onPick（由调用方关掉它）；取消或按 Esc 回调 onClose。
 */
export function ServerDirPicker({ title, start = '', onPick, onClose }: { title: string; start?: string; onPick: (path: string) => void; onClose: () => void }) {
  const { status } = useApp()
  const [path, setPath] = useState(start)
  const [busy, setBusy] = useState(false)
  const [failed, setFailed] = useState<string>()
  const dir = useLoad(() => browseDir(path), [path])
  const go = (to: string) => {
    setFailed(undefined)
    setPath(to)
  }
  const here = dir.data
  // Windows 上盘符的根目录没有上一级，再往上是盘符列表（不带路径去问）。
  const up = here ? (here.parent ?? (status.platform === 'windows' && here.path ? '' : null)) : null
  const mkdir = async (name: string) => {
    if (!here) return
    setBusy(true)
    setFailed(undefined)
    try {
      await makeServerDir(here.path, name)
      setPath(joinServerPath(here.path, name))
    } catch (e) {
      setFailed(`没有建成“${name}”：${errorText(e)}`)
    } finally {
      setBusy(false)
    }
  }
  return (
    <Overlay onClose={onClose}>
      <ServerDirDialog
        // 换了目录就重新开始：清掉新目录名的输入。
        key={here?.path ?? path}
        title={title}
        host={status.host}
        path={here?.path ?? path}
        dirs={here?.dirs}
        error={failed ?? dir.error}
        canUp={up != null}
        busy={busy}
        onUp={() => up != null && go(up)}
        onOpen={(name) => here && go(joinServerPath(here.path, name))}
        onHome={() => (path ? go('') : dir.reload())}
        onMkdir={mkdir}
        onChoose={onPick}
        onCancel={onClose}
      />
    </Overlay>
  )
}
