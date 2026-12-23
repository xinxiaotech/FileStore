import { get, post } from '../api'
import type { DriverInfo, DriverSetting, DriversData } from '../model/driver'

/** `/api/drivers` 的一项：内置的和没有装的只给出一部分字段。 */
type ApiDriver = Pick<DriverInfo, 'name' | 'builtin' | 'description' | 'state' | 'usedBy'> & Partial<Omit<DriverInfo, 'title'>> & { title?: string | null }

const toDriver = (d: ApiDriver): DriverInfo => ({
  version: null,
  problem: null,
  command: null,
  dir: null,
  fingerprint: null,
  settings: [] as DriverSetting[],
  network: false,
  unknownSpace: false,
  lastError: null,
  ...d,
  title: d.title ?? d.name,
})

/** 内置的在前，装着的外部驱动在后，还有存储位置在用、这台机器上却没有的。 */
export const getDrivers = async () => (await get<ApiDriver[]>('/api/drivers')).map(toDriver)

export async function getDriversData(host: string): Promise<DriversData> {
  const [info, drivers] = await Promise.all([get<Pick<DriversData, 'dir' | 'problem' | 'cannotEnable'>>('/api/drivers/info'), getDrivers()])
  return { host, ...info, drivers }
}

/** 启用。fingerprint 是给用户看过的那一份的：这之间程序又变了会被拒绝。 */
export const enableDriver = (name: string, fingerprint: string) => post('/api/drivers/enable', { name, fingerprint })

export const disableDriver = (name: string) => post('/api/drivers/disable', { name })
