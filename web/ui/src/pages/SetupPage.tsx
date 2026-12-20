import type { SetupInfo } from '../api/status'
import { Loading } from '../views/parts'

/** 占位，等接线。 */
export function SetupPage(_p: { info: SetupInfo }) {
  return <div className="fs"><Loading what="页面" /></div>
}
