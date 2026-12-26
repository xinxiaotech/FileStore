import { useState } from 'react'
import { failText } from '../api'
import { createFilesystem } from '../api/setup'
import { getSetup, type SetupInfo } from '../api/status'
import { useAccountCheck } from '../components/useAccountCheck'
import { accountIds } from '../model/account'
import { TILE_SIZES } from '../model/create'
import { CreateView, type CreateForm } from '../views/CreateView'

/** 创建成功后，隔这么久问一次服务换好了没有，最多问这么多次。 */
const POLL_MS = 500
const POLL_TIMES = 60

/** 等服务换成正常模式：切换的一瞬间连不上，接着等。换好了返回 true，等不到返回 false。 */
async function waitForService(): Promise<boolean> {
  for (let i = 0; i < POLL_TIMES; i++) {
    await new Promise((r) => setTimeout(r, POLL_MS))
    try {
      if (!(await getSetup()).needed) return true
    } catch {
      // 还没起来
    }
  }
  return false
}

/** 还没有文件系统时的创建页。 */
export function SetupPage({ info }: { info: SetupInfo }) {
  const defaultPath = info.dbPath ?? ''
  const defaultTile = TILE_SIZES.find((t) => t.bytes === info.defaultTileSize) ?? TILE_SIZES[0]
  const [form, setForm] = useState<CreateForm>({ name: '', dbPath: defaultPath, owner: info.defaultOwner ? accountIds(info.defaultOwner) : '', tileSize: defaultTile.label })
  const [busy, setBusy] = useState<'creating' | 'starting'>()
  const [error, setError] = useState<string>()
  const ownerCheck = useAccountCheck(form.owner)
  const canChoosePath = info.canChoosePath ?? false

  const create = async () => {
    setBusy('creating')
    setError(undefined)
    const path = form.dbPath.trim()
    try {
      await createFilesystem({
        tileSize: (TILE_SIZES.find((t) => t.label === form.tileSize) ?? defaultTile).bytes,
        // 没改路径就不带，由服务用它启动时定的那个。
        path: canChoosePath && path && path !== defaultPath ? path : undefined,
        name: form.name.trim() || undefined,
        owner: form.owner.trim() || undefined,
      })
    } catch (e) {
      setError(failText('创建失败', e))
      setBusy(undefined)
      return
    }
    setBusy('starting')
    if (await waitForService()) return location.reload()
    setError('文件系统已经创建，但等服务换成正常的界面超时了。请刷新页面；还是不行就看一下服务的输出。')
    setBusy(undefined)
  }

  return <CreateView form={form} onForm={setForm} onCreate={() => void create()} pathEditable={canChoosePath} ownerCheck={ownerCheck} windows={info.defaultOwner === null} busy={busy} error={error} />
}
