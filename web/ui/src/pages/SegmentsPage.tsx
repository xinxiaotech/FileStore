import { getSegments } from '../api/locations'
import { useApp } from '../app'
import { useLoad } from '../hooks'
import { navigate } from '../route'
import { Card, LoadFailed, Loading, Note, PageHead } from '../views/parts'
import { SegmentsView } from '../views/SegmentsView'

/** 一个存储位置的段文件页。 */
export function SegmentsPage({ id }: { id: string }) {
  const { locations } = useApp()
  const l = locations.find((x) => x.id === id)
  if (!l) {
    return (
      <div className="fs">
        <PageHead title="段文件" lead=""><button type="button" className="btn" onClick={() => navigate('locations')}>回到存储位置</button></PageHead>
        <Card><p style={{ margin: 0 }}>没有这个存储位置，可能已经移除了。</p></Card>
      </div>
    )
  }
  return <Segments key={l.name} id={l.id} name={l.name} />
}

function Segments({ id, name }: { id: string; name: string }) {
  const { data, error, reload } = useLoad(() => getSegments(name), [name], 5000)
  const back = () => navigate('locations', [id])
  if (!data) {
    return (
      <div className="fs">
        <PageHead title={`“${name}”的段文件`} lead=""><button type="button" className="btn" onClick={back}>回到存储位置</button></PageHead>
        {error ? <LoadFailed what="段文件" error={error} onRetry={() => void reload()} /> : <Loading what="段文件" />}
      </div>
    )
  }
  return (
    <>
      {error && <Note kind="warn">{`现在读不到，下面是上一次读到的：${error}`}</Note>}
      <SegmentsView location={name} segments={data} onBack={back} />
    </>
  )
}
