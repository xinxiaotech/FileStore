import { fresh } from '../../fixtures/locations'
import { computing, enableCannotWrite, enableCopies, enableManyRoutes, failed, previewNothing, ready } from '../../fixtures/locationPreview'
import { AddLocationDialog, EnablePreviewDialog, NameTagsDialog } from '../../views/LocationDialogs'
import { ServerDirDialog } from '../../views/ServerDirDialog'
import type { StoryGroup } from '../groups'
import { noop } from '../shared'

export default {
  id: 'location-add',
  title: '存储位置 · 添加与启用',
  order: 80,
  stories: [
    { id: 'dlg-add', title: '添加存储位置', desc: '', bare: true, el: <AddLocationDialog drivers={[{ value: 'local', label: '本地目录' }, { value: 'cloud', label: '网盘' }, { value: 'object', label: '对象存储' }]} initialDir="/mnt/new-disk" systemDisk onCancel={noop} onNext={noop} onBrowse={noop} /> },
    { id: 'dlg-pick-dir', title: '添加存储位置：选目录', desc: '点“浏览…”后由服务端列出运行服务的那台机器上的目录：点目录名进入，选的是当前所在的目录；可以顺手新建一个。', bare: true, el: <ServerDirDialog title="选择存储位置的目录" host="nas" path="/mnt" dirs={['new-disk', 'seagate4t', 'wd8t']} canUp onUp={noop} onOpen={noop} onHome={noop} onMkdir={noop} onChoose={noop} onCancel={noop} /> },
    { id: 'dlg-pick-dir-failed', title: '添加存储位置：目录列不出来', desc: '写明服务端给的原因，可以回到默认目录；也可以取消后自己填路径。', bare: true, el: <ServerDirDialog title="选择存储位置的目录" host="nas" path="/mnt/new-disk" error="/mnt/new-disk：权限不够" canUp={false} onUp={noop} onOpen={noop} onHome={noop} onMkdir={noop} onChoose={noop} onCancel={noop} /> },
    { id: 'dlg-add-tags', title: '添加存储位置：名称与标签', desc: '标签全由用户填；用例子说明 disk 和 media 两个常用的键。添加之后是待启用，再看启用会复制什么。', bare: true, el: <NameTagsDialog suggestedName="新盘" suggestedTags={[]} onCancel={noop} onBack={noop} onNext={noop} /> },
    { id: 'dlg-add-tags-first', title: '添加存储位置：名称与标签（文件系统里还没有数据）', desc: '没有什么可预览的，添加和启用一步做完。', bare: true, el: <NameTagsDialog suggestedName="新盘" suggestedTags={[]} firstData onCancel={noop} onBack={noop} onNext={noop} /> },
    { id: 'dlg-enable', title: '添加存储位置：启用前预览', desc: '这时已经添加好了；说清启用会往这里复制多少，也可以以后再启用。', bare: true, el: <EnablePreviewDialog name={fresh.name} adding preview={ready(enableCopies)} onAgain={noop} onStop={noop} onCancel={noop} onConfirm={noop} /> },
    { id: 'dlg-enable-nothing', title: '启用：没有要复制的', desc: '从详情里启用以前添加的：一句话，一个按钮。刚添加的没有要复制的就直接启用，不到这里。', bare: true, el: <EnablePreviewDialog name={fresh.name} preview={ready(previewNothing)} onAgain={noop} onStop={noop} onCancel={noop} onConfirm={noop} /> },
    { id: 'dlg-enable-computing', title: '添加存储位置：正在算', desc: '副本很多时要算几秒：没有要复制的，算完就直接启用；有的话留在这里问。', bare: true, el: <EnablePreviewDialog name={fresh.name} adding auto preview={computing} onAgain={noop} onStop={noop} onCancel={noop} onConfirm={noop} /> },
    { id: 'dlg-enable-tags-failed', title: '添加存储位置：标签没有设上', desc: '预览是按没有标签算的，建议先不启用。', bare: true, el: <EnablePreviewDialog name={fresh.name} adding warning="标签没有设上：元数据库正忙。最好先不启用，在它的详情里重新编辑标签。" preview={ready(previewNothing)} onAgain={noop} onStop={noop} onCancel={noop} onConfirm={noop} /> },
    { id: 'dlg-enable-later', title: '启用（待启用的存储位置）', desc: '从详情里点“启用”。来源很多时只列最大的几条。', bare: true, el: <EnablePreviewDialog name={fresh.name} preview={ready(enableManyRoutes)} onAgain={noop} onStop={noop} onCancel={noop} onConfirm={noop} /> },
    { id: 'dlg-enable-cannot-write', title: '启用：现在还放不了新副本', desc: '说明原因，仍可以启用。', bare: true, el: <EnablePreviewDialog name={fresh.name} preview={ready(enableCannotWrite)} onAgain={noop} onStop={noop} onCancel={noop} onConfirm={noop} /> },
    { id: 'dlg-enable-failed', title: '启用：没算出来、也没启用成', desc: '两件事分开说。', bare: true, el: <EnablePreviewDialog name={fresh.name} error="连不上常驻进程" preview={failed} onAgain={noop} onStop={noop} onCancel={noop} onConfirm={noop} /> },
  ],
} satisfies StoryGroup
