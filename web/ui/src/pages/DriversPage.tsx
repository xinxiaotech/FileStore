import { useState } from 'react'
import { ApiError, errorText } from '../api'
import { disableDriver, enableDriver, getDriversData } from '../api/drivers'
import { useApp } from '../app'
import { Overlay } from '../components/Overlay'
import { useLoad } from '../hooks'
import { navigate } from '../route'
import { enabledNote } from '../model/driver'
import { DisableDriverDialog, DriversView, EnableDriverDialog } from '../views/DriversView'
import { LoadFailed, Loading } from '../views/parts'

/** 对话框里的是打开它时的那个驱动：启用交回的指纹要是用户看过的那一份，不能跟着刷新变。 */
type Open = { what: 'enable' | 'disable'; name: string; fingerprint: string | null }

export function DriversPage() {
  const { status, locations, notify, reload } = useApp()
  const drivers = useLoad(() => getDriversData(status.host), [status.host], 5000)
  const [open, setOpen] = useState<Open>()
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string>()

  const data = drivers.data
  if (!data) return drivers.error ? <LoadFailed what="驱动" error={drivers.error} onRetry={drivers.reload} /> : <Loading what="驱动" />

  const show = (o?: Open) => {
    setOpen(o)
    setError(undefined)
  }
  const openLocation = (name: string) => {
    const l = locations.find((x) => x.name === name)
    navigate('locations', l ? [l.id] : [])
  }
  const run = (request: Promise<unknown>, done: string, refused?: string) => {
    if (busy) return
    setBusy(true)
    setError(undefined)
    request
      .then(
        () => {
          show(undefined)
          notify('ok', done)
          reload()
        },
        // 从别处打开的网页在更早的地方就可能被拒绝，那时的说明里没有怎么办。
        (e: unknown) => setError(refused && e instanceof ApiError && e.status === 403 && !e.message.includes('filestore driver') ? `${errorText(e)}。${refused}` : errorText(e)),
      )
      .then(() => drivers.reload())
      .finally(() => setBusy(false))
  }

  const d = open && data.drivers.find((x) => x.name === open.name)
  const changed = open?.what === 'enable' && d && d.fingerprint !== open.fingerprint
  return (
    <>
      <DriversView
        data={data}
        locations={locations}
        onRefresh={() => void drivers.reload()}
        onEnable={(x) => show({ what: 'enable', name: x.name, fingerprint: x.fingerprint })}
        onDisable={(x) => show({ what: 'disable', name: x.name, fingerprint: x.fingerprint })}
        onOpenLocation={openLocation}
      />
      {open?.what === 'enable' && d && (
        <Overlay onClose={() => show(undefined)}>
          <EnableDriverDialog
            d={d}
            host={data.host}
            cannotEnable={data.cannotEnable}
            busy={busy}
            error={error ?? (changed ? '打开这个对话框之后程序又变了，关掉它重新看一遍' : undefined)}
            onCancel={() => show(undefined)}
            onConfirm={() => run(enableDriver(d.name, open.fingerprint ?? ''), `已启用驱动“${d.title}”。${enabledNote(d, locations)}`, `在 ${data.host} 的终端里运行 filestore driver enable ${d.name}`)}
          />
        </Overlay>
      )}
      {open?.what === 'disable' && d && (
        <Overlay onClose={() => show(undefined)}>
          <DisableDriverDialog
            d={d}
            inUse={locations.filter((l) => d.usedBy.includes(l.name) && l.desired !== 'offline').map((l) => l.name)}
            busy={busy}
            error={error}
            onCancel={() => show(undefined)}
            onConfirm={() => run(disableDriver(d.name), `已停用驱动“${d.title}”。`)}
            onOpenLocation={openLocation}
          />
        </Overlay>
      )}
    </>
  )
}
