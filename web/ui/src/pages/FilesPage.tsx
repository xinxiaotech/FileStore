import { Loading } from '../views/parts'

/** 占位，等接线。 */
export function FilesPage(_p: { path: string[]; detail: boolean }) {
  return <div className="fs"><Loading what="页面" /></div>
}
