import { useState } from 'react'
import { changed, disabled, driverUsers, driversChanged, driversFresh, driversNone, driversTrouble, driversUnreadable, driversWorking, rclone } from '../../fixtures/drivers'
import type { DriversData } from '../../model/driver'
import { DisableDriverDialog, DriversView, EnableDriverDialog } from '../../views/DriversView'
import { Framed } from '../Framed'
import type { StoryGroup } from '../groups'
import { noop } from '../shared'

function DriversStory({ data }: { data: DriversData }) {
  const [last, setLast] = useState('')
  return (
    <Framed active="drivers" last={last}>
      <DriversView data={data} locations={driverUsers} onRefresh={() => setLast('刷新')} onEnable={(d) => setLast(`启用：${d.name}`)} onDisable={(d) => setLast(`停用：${d.name}`)} onOpenLocation={(n) => setLast(`到存储位置 ${n}`)} />
    </Framed>
  )
}

const ELSEWHERE = '这个网页不是在这台机器上直接打开的'

export default {
  id: 'drivers',
  title: '驱动',
  order: 175,
  stories: [
    { id: 'drv-none', title: '没有装外部驱动', desc: '说明放到哪里；内置的列在最后。', el: <DriversStory data={driversNone} /> },
    { id: 'drv-fresh', title: '刚装上，没有启用', desc: '列出的内容都来自说明文件，还没有运行过它。', el: <DriversStory data={driversFresh} /> },
    { id: 'drv-working', title: '启用着，在用', desc: '', el: <DriversStory data={driversWorking} /> },
    { id: 'drv-changed', title: '程序变了', desc: '说明变了哪些文件，和用它的存储位置各会怎样：在线的还在用启用时的程序；离线的重新启用之后自动恢复；自己下线的要再上线。', el: <DriversStory data={driversChanged} /> },
    { id: 'drv-trouble', title: '出过错、用不了、没有装', desc: '驱动自己退出过；说明文件不对；存储位置在用、这台机器上却没有。', el: <DriversStory data={driversTrouble} /> },
    { id: 'drv-unreadable', title: '读不了驱动目录', desc: '内置的照样能用。', el: <DriversStory data={driversUnreadable} /> },
    { id: 'dlg-drv-enable', title: '启用前的说明', desc: '先说清楚它能做什么，再给出将要运行的命令和文件的指纹。', bare: true, el: <EnableDriverDialog d={disabled} host="nas-home" cannotEnable={null} onCancel={noop} onConfirm={noop} /> },
    { id: 'dlg-drv-again', title: '重新启用', desc: '说明变了哪些文件；不是自己改的不要启用。', bare: true, el: <EnableDriverDialog d={changed} host="nas-home" cannotEnable={null} onCancel={noop} onConfirm={noop} /> },
    { id: 'dlg-drv-elsewhere', title: '在别的机器上打开网页', desc: '不能启用，给出要在那台机器上运行的命令。', bare: true, el: <EnableDriverDialog d={disabled} host="nas-home" cannotEnable={ELSEWHERE} onCancel={noop} onConfirm={noop} /> },
    { id: 'dlg-drv-enable-failed', title: '启用没有成功', desc: '原因留在对话框里。', bare: true, el: <EnableDriverDialog d={disabled} host="nas-home" cannotEnable={null} error="驱动 rclone 的程序刚刚又变了，没有启用；请重新查看" onCancel={noop} onConfirm={noop} /> },
    { id: 'dlg-drv-disable', title: '停用', desc: '已经下线的存储位置要再上线，得先启用它。', bare: true, el: <DisableDriverDialog d={rclone} inUse={[]} onCancel={noop} onConfirm={noop} onOpenLocation={noop} /> },
    { id: 'dlg-drv-disable-in-use', title: '停用：还有存储位置在用', desc: '不能停用，说明先做什么。', bare: true, el: <DisableDriverDialog d={rclone} inUse={['网盘']} onCancel={noop} onConfirm={noop} onOpenLocation={noop} /> },
  ],
} satisfies StoryGroup
