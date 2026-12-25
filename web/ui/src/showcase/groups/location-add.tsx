import { fresh } from '../../fixtures/locations'
import { exampleKinds, localDir, localSegments, rclone } from '../../fixtures/drivers'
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
    { id: 'dlg-add', title: '添加存储位置', desc: '内置的本地目录驱动。', bare: true, el: <AddLocationDialog drivers={[localDir, rclone]} initialConfig={{ path: '/mnt/new-disk' }} systemDisk onCancel={noop} onNext={noop} onBrowse={noop} /> },
    { id: 'dlg-add-segments', title: '添加存储位置：合成大文件', desc: '另一个内置驱动，多两项可以不填的。先说坏一个文件丢得更多；两种存法怎么选列成一张表，点开看。', bare: true, el: <AddLocationDialog drivers={[localDir, localSegments, rclone]} initialDriver="local-segments" initialConfig={{ path: '/mnt/new-disk' }} onCancel={noop} onNext={noop} onBrowse={noop} /> },
    { id: 'dlg-add-external', title: '添加存储位置：外部驱动', desc: '表单按驱动的说明文件生成；经过网络的默认加密；说明占流量。', bare: true, el: <AddLocationDialog drivers={[localDir, rclone]} initialDriver="rclone" initialConfig={{ remote: '网盘', path: 'filestore' }} onCancel={noop} onNext={noop} onBrowse={noop} /> },
    { id: 'dlg-add-external-plain', title: '添加存储位置：外部驱动，不加密', desc: '经过网络的默认勾上加密；去掉时说明驱动看得到全部数据。', bare: true, el: <AddLocationDialog drivers={[localDir, rclone]} initialDriver="rclone" initialEncrypt={false} initialConfig={{ remote: '网盘', path: 'filestore' }} onCancel={noop} onNext={noop} onBrowse={noop} /> },
    { id: 'dlg-add-encrypt-first', title: '添加存储位置：第一次用加密', desc: '说明下一步先备份主密钥。', bare: true, el: <AddLocationDialog drivers={[localDir]} initialEncrypt needsBackup initialConfig={{ path: '/mnt/new-disk' }} onCancel={noop} onNext={noop} onBrowse={noop} /> },
    { id: 'dlg-add-kinds', title: '添加存储位置：各种配置项', desc: '文字、数字、选择、密钥（不显示）、路径，必填和可以不填的，有默认值的；必填的没有填时留在这一步。', bare: true, el: <AddLocationDialog drivers={[localDir, exampleKinds]} initialDriver={exampleKinds.name} error="先填服务器。" onCancel={noop} onNext={noop} onBrowse={noop} /> },
    { id: 'dlg-add-not-enabled', title: '添加存储位置：有驱动还没有启用', desc: '装着、还没有启用的不能选，指到驱动页。', bare: true, el: <AddLocationDialog drivers={[localDir]} notEnabled={[rclone.title]} initialConfig={{ path: '' }} onOpenDrivers={noop} onCancel={noop} onNext={noop} onBrowse={noop} /> },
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
    { id: 'dlg-enable-failed', title: '启用：没算出来、也没启用成', desc: '两件事分开说。', bare: true, el: <EnablePreviewDialog name={fresh.name} error="连不上服务" preview={failed} onAgain={noop} onStop={noop} onCancel={noop} onConfirm={noop} /> },
  ],
} satisfies StoryGroup
