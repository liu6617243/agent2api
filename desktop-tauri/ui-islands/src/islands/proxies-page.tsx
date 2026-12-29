/** 网络代理页（代理池）：手动 HTTP / SOCKS5 地址、代理客户端同步端点与订阅节点（内核镜像）。 */

import * as React from 'react'
import { mountOnPage } from '../island-lazy'
import { IslandErrorBoundary } from '../island-error-boundary'
import { createRoot } from 'react-dom/client'
import {
  Badge, Button, Card, CardHeader, Checkbox, Popover, PopoverContent, PopoverHeader, PopoverTitle, PopoverTrigger,
  ResponsiveSheet, SearchInput, SegmentedControl, Select, SelectContent,
  SelectItem, SelectTrigger, SelectValue, Spinner, StatusDot, Switch, Table, TableBody, TableCell,
  TableHead, TableHeader, TableRow, cn,
} from '@ui'
import { isPortlessSubscription, poolItemAddress } from './accounts-shared'
import {
  batchTest, canRemoveItem, clearSelection, durationText, enableHint, executeBatchRemove,
  executeRemoveItem, formatTime, getSnapshot, isClashItem, isOrphanSubscriptionItem, isPicked,
  isReadonlyPoolItem, items, loadPanel, prepareBatchRemove, prepareRemoveItems, readonlyHint,
  restoreHidden, setAllPicked,
  speedInfo, subscribe, syncClash, testAll, testItem, testPassed, toggleItem, togglePick, wb, type ProxyPoolItem,
} from './proxies-state'
import { ProxyDeleteDialog, ProxyModal, ProxySettingsModal, type ProxyDeleteTarget } from './proxies-dialogs'
import {
  getSnapshot as getSubSnapshot, loadSection, subscribe as subscribeSubs,
} from './proxies-sub-state'
import { KernelBar, SubscriptionManagerDialog } from './proxies-sub-view'
import { COL_CLASS, closeColumnPanel, headerAlign as proxyHeaderAlign, repaintColumnWidths, setupColumns, visibleColumns } from './proxies-columns'
import { TableFooter, useClientPaging } from './table-shell'
import { t } from '../i18n'
import { formatProxyUsageAccount, proxyServiceLabels } from '../../../ui-shared/proxy-usage'
import { clashProviderLabel } from '../../../ui-shared/clash-proxy'
import { shouldShowProxyRetirement } from '../../../ui-shared/proxy-retirement'
import { ProxyRetirementDialog } from '../../../ui-shared/proxy-retirement-dialog'

let noticeRevision = 0
const noticeListeners = new Set<() => void>()
function enteredPage(): void {
  if (!shouldShowProxyRetirement()) return
  noticeRevision += 1
  noticeListeners.forEach(listener => listener())
}

function ProxiesPage() {
  const snapshot = React.useSyncExternalStore(subscribe, getSnapshot)
  // 订阅清单：条数给「订阅管理」按钮带读数，id / 名字给「提供方」下拉认家
  //（下拉的档位不靠节点名猜，就是这份清单 + 池里的 providerId）
  const subs = React.useSyncExternalStore(subscribeSubs, getSubSnapshot).data?.items ?? []
  const notice = React.useSyncExternalStore(listener => {
    noticeListeners.add(listener)
    return () => { noticeListeners.delete(listener) }
  }, () => noticeRevision)
  const [noticeOpen, setNoticeOpen] = React.useState(false)
  const [modal, setModal] = React.useState<{ item: ProxyPoolItem | null } | null>(null)
  const [deleteTarget, setDeleteTarget] = React.useState<ProxyDeleteTarget | null>(null)
  const [settingsOpen, setSettingsOpen] = React.useState(false)
  const [subsOpen, setSubsOpen] = React.useState(false)
  const [filterOpen, setFilterOpen] = React.useState(false)
  const [keyword, setKeyword] = React.useState('')
  const [protocol, setProtocol] = React.useState('all')
  const [vendor, setVendor] = React.useState('all')
  const [status, setStatus] = React.useState('all')
  const [colRetry, setColRetry] = React.useState(0)
  const [copiedId, setCopiedId] = React.useState<string | null>(null)
  const copyTimer = React.useRef<number | null>(null)
  const [, forceTick] = React.useReducer((tick: number) => tick + 1, 0)
  const rows = items()
  const activeCount = rows.filter(item => item.enabled !== false && (isPortlessSubscription(item) || !item.resolveError)).length
  const invalidCount = rows.filter(item => item.enabled !== false && !isPortlessSubscription(item) && Boolean(item.resolveError)).length
  /**
   * 「清理失败节点」的目标集合：**与筛选档「失败」同一个判据**（`stateOf`），
   * 按钮上的读数因此必然等于分段控件上「失败 n」那个数字 —— 两个数字必须同源，
   * 否则用户会看到「按钮说 12、筛选说 13」。
   */
  const failedRows = rows.filter(item => stateOf(item) === 'fail')
  /** 其中真正能删的：Clash 同步来的镜像名称/端口跟着客户端走，只能去客户端删 */
  const failedRemovable = failedRows.filter(canRemoveItem)
  const ready = snapshot.data !== null
  const selectedCount = snapshot.selected.size
  const progress = snapshot.batchProgress
  /** 写操作的互斥闸：批量删除 / 批量测试 / 同步 / 在途单条动作期间，一切会改池的
      动作都停 —— 删除是逐条整份重写池，并发写会互相覆盖（丢更新）。 */
  const locked = snapshot.syncing || snapshot.batchBusy || snapshot.testing !== null || snapshot.pending.size > 0
  /** 只读动作（勾选 / 取消选择 / 刷新）的闸：**不含** `batchBusy`。
      批量删除要跑几十秒，这期间用户仍然应该能勾、能取消、能刷新看进度 ——
      它们不写池，放行不会破坏任何一致性（2026-12-05 报「删除过程中什么都
      做不了」）。`syncing` 仍锁：同步会把列表整份换掉，勾选会错位。 */
  const browseLocked = snapshot.syncing || snapshot.testing !== null || snapshot.pending.size > 0
  const columns = visibleColumns()
  /** 当前探测到的代理客户端名（Clash Verge / EasyClash）：页面上所有念牌子的地方都读它 */
  const provider = clashProviderLabel(snapshot.data?.clash)
  const query = keyword.trim().toLowerCase()
  const vendors = vendorOptions(rows, subs, provider)
  const shown = rows.filter(item => (protocol === 'all' || (item.resolved?.protocol || item.protocol) === protocol)
    && vendorHit(item, vendor)
    && (status === 'all' || stateOf(item) === status)
    && (!query || [item.name, poolItemAddress(item), item.host, item.protocol, item.port, item.resolveError].join(' ').toLowerCase().includes(query)))
  const shownIds = shown.map(item => item.id)
  const allPicked = shownIds.length > 0 && shownIds.every(id => snapshot.selected.has(id))
  const somePicked = shownIds.some(id => snapshot.selected.has(id)) && !allPicked
  const paging = useClientPaging(shown.length, 'proxies')
  /**
   * 命中行的**渲染顺序**：组序（手动 → 代理客户端 → 订阅）→ 组内保持后端给的顺序。
   * 分组带与分页切片都按它 —— 不先排好，第 2 页可能又冒出一条「手动」的带。
   */
  const ordered: ProxyPoolItem[] = []
  for (const group of proxyGroups(provider)) ordered.push(...shown.filter(item => groupOf(item) === group.key))
  const pageRows = paging.paged ? paging.slice(ordered) : ordered
  /** 各组在**整个命中集**里的条数：分组带报的是这一组有多少条，不是这一页有多少条 */
  const groupCounts = new Map<string, number>()
  for (const item of shown) groupCounts.set(groupOf(item), (groupCounts.get(groupOf(item)) ?? 0) + 1)

  React.useEffect(() => { if (notice > 0) setNoticeOpen(true) }, [notice])
  React.useEffect(() => { void loadSection() }, [])
  React.useEffect(() => { paging.goto(1) }, [query, protocol, vendor, status])
  React.useLayoutEffect(() => {
    if (!setupColumns(() => forceTick())) {
      const timer = window.setTimeout(() => setColRetry(tick => tick + 1), 50)
      return () => window.clearTimeout(timer)
    }
    forceTick()
    return undefined
  }, [colRetry])
  React.useLayoutEffect(() => { repaintColumnWidths() })
  React.useEffect(() => () => {
    closeColumnPanel()
    if (copyTimer.current !== null) window.clearTimeout(copyTimer.current)
  }, [])

  function clearFilters(): void { setKeyword(''); setProtocol('all'); setVendor('all'); setStatus('all') }
  function markCopied(id: string): void {
    setCopiedId(id)
    if (copyTimer.current !== null) window.clearTimeout(copyTimer.current)
    copyTimer.current = window.setTimeout(() => {
      setCopiedId(current => (current === id ? null : current))
    }, 1400)
  }

  function cell(column: string, item: ProxyPoolItem): React.ReactNode {
    switch (column) {
      case 'pick':
        return <Checkbox checked={isPicked(item.id)} disabled={browseLocked}
          aria-label={t('勾选「{name}」', { name: item.name || t('未命名') })}
          onCheckedChange={next => togglePick(item.id, next)} />
      case 'name': {
        /* 名称一行、说明一行：说明不套彩色标签，只用一档灰字 ——
           标签盒子一多，整张表就从「列表」变成「仪表盘」 */
        const protocolText = (item.resolved?.protocol || item.protocol || '').toUpperCase()
        const clashSynced = item.source === 'clash' && !canRemoveItem(item)
        /* 订阅节点的来源标注：所属订阅名（找不到就写「订阅」），孤儿单独说 ——
           这条说明是用户判断「这节点哪儿来的、要改去哪个弹窗」的唯一入口 */
        const subName = item.providerId ? subs.find(sub => sub.id === item.providerId)?.name : ''
        return <div className='proxy-cell-stack flex min-w-0 flex-col gap-0.5'>
          <span className='truncate text-[12.5px] font-medium' title={item.name || t('未命名')}>{item.name || t('未命名')}</span>
          <span className='proxy-cell-line flex min-w-0 items-center gap-1.5 text-[10.5px] text-muted-foreground'>
            {protocolText ? <>
              <span className='shrink-0 font-mono'>{protocolText}</span>
              <span className='opacity-45' aria-hidden='true'>·</span>
            </> : null}
            {item.source === 'clash'
              ? clashSynced
                ? <span className='inline-flex min-w-0 items-center gap-1' title={t('只读：在 {provider} 里改', { provider })}>
                  <LockIcon />
                  <span className='truncate'>{provider}</span>
                </span>
                : <span className='inline-flex min-w-0 items-center gap-1' title={item.resolveError || undefined}>
                  <span className='truncate'>{provider}</span>
                  <span className='opacity-45' aria-hidden='true'>·</span>
                  <span className='shrink-0 text-destructive'>{t('已失效')}</span>
                </span>
              : item.source === 'subscription'
                ? <span className='inline-flex min-w-0 items-center gap-1' title={isOrphanSubscriptionItem(item) ? t('所属订阅已删除，可手动删除清理') : t('只读：在「订阅管理」里改')}>
                  <LockIcon />
                  <span className='truncate'>{isOrphanSubscriptionItem(item) ? t('已移除的订阅') : (subName || t('订阅'))}</span>
                </span>
                : <span className='truncate'>{t('手动添加')}</span>}
            {item.nonDirect ? <>
              <span className='opacity-45' aria-hidden='true'>·</span>
              <span className='shrink-0' title={t('先经过系统代理，再连接到此代理')}>{t('非直连')}</span>
            </> : null}
            {item.enabled === false ? <>
              <span className='opacity-45' aria-hidden='true'>·</span>
              <span className='shrink-0'>{t('已禁用')}</span>
            </> : null}
          </span>
        </div>
      }
      case 'addr': {
        /* 没有端口的订阅节点是 lazy listeners 的正常状态，不是解析失败：
           `poolItemAddress` 已经按引用状态给出说明（内核未安装 / 未被使用 /
           端口准备中），这里原样显示、不摆复制按钮（那串字不是地址） */
        if (isPortlessSubscription(item)) {
          return <span className='min-w-0 truncate text-xs leading-[1.5] text-subtle'
            title={t('端口在账号或服务线路引用后由内核分配')}>{poolItemAddress(item)}</span>
        }
        const address = poolItemAddress(item)
        if (!address && item.resolveError) {
          return <div className='proxy-cell-inline flex min-w-0 items-center gap-1.5'>
            <span className='min-w-0 truncate text-xs leading-[1.5] text-destructive' title={item.resolveError}>
              {item.resolveError}
            </span>
          </div>
        }
        /* 协议前缀压淡、主机端口保持正常色：一列地址扫起来先认端口。
           另：原写法用的 text-text-2 从未定义过（等于没上色），换成真令牌 text-subtle。
           只有真拆出前缀时才上灰色，'http://' 这种只有前缀的残缺值原样显示 */
        const scheme = /^[a-z0-9]+:\/\//i.exec(address)?.[0] ?? ''
        const rest = scheme && address.length > scheme.length ? address.slice(scheme.length) : address
        const copied = copiedId === item.id
        return <div className='proxy-cell-inline flex min-w-0 items-center gap-1.5'>
          <span className='min-w-0 truncate font-mono text-xs leading-[1.5] text-subtle'
            title={item.resolveError || address}>
            {rest !== address ? <span className='text-muted-foreground'>{scheme}</span> : null}
            {rest || t('地址不完整')}
          </span>
          {address ? <Button variant='ghost' size='icon-xs'
            className={cn(
              'shrink-0 border border-transparent hover:border-control-border hover:bg-control',
              copied ? 'text-success hover:text-success' : 'text-muted-foreground hover:text-foreground',
            )}
            data-copy={address}
            onClick={() => markCopied(item.id)}
            title={t('复制地址')} aria-label={t('复制地址')}>
            {copied ? <CheckIcon /> : <CopyIcon />}
          </Button> : null}
        </div>
      }
      case 'usage': {
        const services = proxyServiceLabels(item, t)
        const usedBy = item.usedBy || []
        const accountLine = usedBy.length
          ? t('{n} 个账号在用', { n: usedBy.length })
          : ''
        const accountSummary = usedBy.map(formatProxyUsageAccount).filter(Boolean).join(t('、'))
        return <div className='proxy-cell-stack flex min-w-0 flex-col gap-0.5'>
          {accountLine ? <Popover>
            <PopoverTrigger
              type='button'
              className='w-fit max-w-full cursor-pointer truncate border-0 bg-transparent p-0 text-left text-[11.5px] text-subtle underline decoration-dashed underline-offset-2 hover:text-foreground'
              title={accountSummary}>
              {accountLine}
            </PopoverTrigger>
            <PopoverContent align='start' className='w-72 p-0'>
              <PopoverHeader className='border-b border-border px-3 py-2'>
                <PopoverTitle className='text-[12px] font-medium'>{accountLine}</PopoverTitle>
              </PopoverHeader>
              <div className='max-h-60 overflow-y-auto px-3 py-2'>
                <ul className='m-0 flex list-none flex-col gap-1.5 p-0'>
                  {usedBy.map((entry, idx) => {
                    const provider = entry.providerLabel || entry.provider || ''
                    const accountName = entry.name || entry.id || t('未命名')
                    return <li key={entry.id || `${provider}-${accountName}-${idx}`}
                      className='flex items-center justify-between gap-2 text-[12px] leading-snug'>
                      <div className='flex min-w-0 items-center gap-1.5'>
                        {provider ? <Badge variant='secondary' className='shrink-0 px-1.5 py-0 text-[10.5px] font-normal'>{provider}</Badge> : null}
                        <span className='truncate text-foreground' title={accountName}>{accountName}</span>
                      </div>
                      {entry.enabled === false ? <span className='shrink-0 text-[10.5px] text-muted-foreground'>{t('已禁用')}</span> : null}
                    </li>
                  })}
                </ul>
              </div>
            </PopoverContent>
          </Popover> : null}
          {services.length ? <span className='truncate text-[10.5px] text-muted-foreground'
            title={services.join(t('、'))}>{services.join(' · ')}</span> : null}
          {!accountLine && !services.length ? <span className='text-[11.5px] text-muted-foreground'>{t('暂未使用')}</span> : null}
        </div>
      }
      case 'state': {
        const clashBroken = item.source === 'clash' && canRemoveItem(item)
        /* 来源侧本身就关着的镜像条目（Clash 里那条监听器停用）：本地开关改不了它，
           禁用并指路 —— 否则点一下弹回原位，像界面坏了。订阅节点没有节点级来源
           开关（本页禁用写 localDisabled），不适用 —— 2026-12-29 前这里把订阅
           旧数据的 enabled:false 当来源侧关着，开关被锁死、还错指去「订阅管理」 */
        const sourceOff = isClashItem(item) && item.sourceEnabled === false
        return <Switch checked={item.enabled !== false} disabled={locked || sourceOff}
          title={sourceOff
            ? t('这条在 {provider} 里是停用的，本页启用不生效 —— 到 {provider} 里打开它', { provider })
            : clashBroken
              ? t('未检测到对应的 {provider} 端口；可关闭开关或直接删除清理', { provider })
              : enableHint(item, provider)}
          aria-label={t('启用「{name}」', { name: item.name || t('未命名') })}
          onCheckedChange={next => void toggleItem(item, next)} />
      }
      case 'speed': {
        /* 延迟（列名 2026-12-05 由「连接速度」改来）：只把一次测试的耗时压成
           「一个数字 + 一档颜色」，与代理客户端节点面板同款 —— 一眼扫谁快谁慢，
           不必逐行点开。单位是 ms/s，测的是往返耗时，不是带宽。
           测试中给转圈；数据来自 lastTest（与「最近检测」列同源）。 */
        if (snapshot.testing === item.id) return <span className='inline-flex w-full justify-center text-muted-foreground'><Spinner /></span>
        const speed = speedInfo(item)
        return <span className={cn('inline-flex min-w-0 items-center justify-center gap-1 font-mono text-[12px] tabular-nums',
          speed.tone === 'success' && 'text-success',
          speed.tone === 'warning' && 'text-warning',
          speed.tone === 'destructive' && 'text-destructive',
          speed.tone === 'muted' && 'text-muted-foreground')}
          title={speed.title}>
          {speed.tone !== 'muted' ? <StatusDot variant={speed.tone} className='translate-y-[-1px]' /> : null}
          {speed.text}
        </span>
      }
      case 'test': {
        if (snapshot.testing === item.id) return <span className='proxy-cell-inline flex items-center gap-1.5 text-[11.5px] text-muted-foreground'><Spinner />{t('测试中…')}</span>
        const last = item.lastTest
        /* 没有端口的订阅节点不是「不可用」：端口是懒分配的（被账号引用才开），
           而测试走内核的统一测试口、不依赖专用端口 —— 照 resolveError 画红会让
           整列看着像出了事故，用户还会去查节点 / 订阅 */
        if (isPortlessSubscription(item) && item.resolveError) {
          return <div className='flex min-w-0 flex-col gap-0.5'>
            <span className='flex items-baseline gap-1.5'>
              <StatusDot variant='muted' className='translate-y-[-1px]' />
              <span className='text-[12px] text-muted-foreground'>{t('未分配端口')}</span>
            </span>
            <span className='min-w-0 truncate text-[10.5px] text-subtle' title={poolItemAddress(item)}>{poolItemAddress(item)}</span>
          </div>
        }
        if (item.resolveError) {
          return <div className='proxy-cell-stack flex min-w-0 flex-col gap-0.5'>
            <span className='proxy-cell-line flex items-baseline gap-1.5'>
              <StatusDot variant='destructive' className='translate-y-[-1px]' />
              <span className='text-[12px] text-destructive'>{t('不可用')}</span>
            </span>
            {last?.at ? <span className='proxy-cell-line flex min-w-0 items-baseline gap-1 text-[10.5px] text-muted-foreground'>
              <span className='shrink-0 font-mono'>{formatTime(last.at)}</span>
              {testPassed(last) && last.ip ? <>
                <span className='opacity-45' aria-hidden='true'>·</span>
                <span className='truncate font-mono' title={last.ip}>{last.ip}</span>
              </> : null}
            </span> : null}
          </div>
        }
        if (!last?.at) return <span className='proxy-cell-inline flex items-center gap-1.5 text-[11.5px] text-muted-foreground'>
          <StatusDot variant='muted' />{t('未检测')}</span>
        /* 颜色只落在状态点上、文字是常规色：结果一眼能扫，整列却不吵。
           时间在前、出口 IP 或失败原因在后 —— 时间永远不会被长文案挤掉。
           结论统一走 `testPassed`（与「延迟」列同一个判据）：原来这里写
           `last.success ? '可用' : '失败'`、延迟列写 `success === false`，
           对没有 `success` 字段的历史记录两列会给出相反结论。 */
        const ok = testPassed(last)
        /* 第二段：成功显示出口 IP、失败显示原因。批量测速（走内核 delay 接口）
           拿不到 IP，这时 detail 是空串 —— 分隔点跟着一起省掉 */
        const detail = ok ? (last.ip || '') : (last.error || t('连接失败'))
        return <div className='proxy-cell-stack flex min-w-0 flex-col gap-0.5'>
          <span className='proxy-cell-line flex items-baseline gap-1.5'>
            <StatusDot variant={ok ? 'success' : 'destructive'} className='translate-y-[-1px]' />
            <span className='text-[12px]'>{ok ? t('可用') : t('失败')}</span>
            <span className='font-mono text-[10.5px] text-muted-foreground'>{durationText(last.durationMs)}</span>
          </span>
          <span className='proxy-cell-line flex min-w-0 items-baseline gap-1 text-[10.5px]'>
            <span className='shrink-0 font-mono text-muted-foreground'>{formatTime(last.at)}</span>
            {detail ? <>
              <span className='opacity-45' aria-hidden='true'>·</span>
              <span className={cn('truncate font-mono', ok ? 'text-muted-foreground' : 'text-destructive')}
                title={detail}>
                {detail}
              </span>
            </> : null}
          </span>
        </div>
      }
      case 'act':
        /* 「测试」压在最右边：整列右对齐，于是它永远贴着表格右缘 ——
           编辑 / 删除留在它左边，统一等高带框，默认清晰可辨。
           只读镜像（Clash / 订阅）不给编辑入口：改去来源侧（见 readonlyHint） */
        return <div className='row-actions'>
          {!isReadonlyPoolItem(item) ? (
            <Button size='icon-sm' variant='outline' className='size-7 rounded-sm' disabled={locked}
              title={t('编辑')} aria-label={t('编辑')} onClick={() => setModal({ item })}><EditIcon /></Button>
          ) : null}
          {canRemoveItem(item) ? (
            <Button size='icon-sm' variant='outline'
              className='size-7 rounded-sm hover:border-destructive-bd hover:bg-destructive-soft hover:text-destructive'
              disabled={locked}
              title={canRemoveItem(item)
                ? isClashItem(item)
                  ? t('从本地列表移除（不影响 {provider} 客户端）', { provider })
                  : t('删除')
                : readonlyHint(item, provider)}
              aria-label={t('删除')}
              onClick={() => setDeleteTarget({ mode: 'single', items: [item], skipped: 0 })}><TrashIcon /></Button>
          ) : null}
          <Button size='sm' variant='outline' className='h-7 gap-1.5 rounded-sm px-2.5' disabled={locked}
            onClick={() => void testItem(item)}><PlayIcon />{t('测试')}</Button>
        </div>
      default: return null
    }
  }

  /** 一条数据行：与分组带分开成函数，表体才能按「组序 → 组内序」拼出 blocks */
  function row(item: ProxyPoolItem): React.ReactNode {
    return <TableRow key={item.id} data-id={item.id}
      className={cn(item.enabled === false && 'off', isPicked(item.id) && 'bg-primary-soft')}>
      {columns.map(column => <TableCell key={column.key} className={`ta-${column.align}`}>{cell(column.key, item)}</TableCell>)}
    </TableRow>
  }

  /**
   * 表体：数据行按来源分组，每组前面插一条分组带（`.tr-group` / `.prov-tag`，
   * 与模型页共用样式）。
   *
   * 分组带是「这一组的读写口径」唯一会被逐组读一行文字的地方 —— 手动可写、
   * 两族镜像是只读，全靠这行字说清。分页按整份命中列表切，组序在切片之前
   * 已排好（见 `ordered`），所以页内不会出现重复或错序的带。
   */
  function groupRows(): React.ReactNode {
    const blocks: React.ReactNode[] = []
    let current = ''
    for (const item of pageRows) {
      const key = groupOf(item)
      if (key !== current) {
        current = key
        const group = proxyGroups(provider).find(entry => entry.key === key)
        blocks.push(
          <TableRow className='tr-group' key={`group:${key}:${blocks.length}`}>
            <TableCell colSpan={columns.length}>
              <span className='prov-tag'>{group?.label ?? key}</span>
              {t('{n} 个', { n: groupCounts.get(key) ?? 0 })}
              {group?.note ? <span className='font-normal'>　·　{group.note}</span> : null}
            </TableCell>
          </TableRow>,
        )
      }
      blocks.push(row(item))
    }
    return <>{blocks}</>
  }

  return <>
    <Card render={<section />} className='panel'>
      <CardHeader className='panel-head'>
        <h2>{t('代理列表')}</h2><Badge variant='secondary' shape='tag'>{rows.length}</Badge>
        <span className='panel-sub'>
          {!ready ? t('加载中…')
            : invalidCount > 0 ? t('已启用 {n} 个 · {invalid} 个失效', { n: activeCount, invalid: invalidCount })
              : t('已启用 {n} 个', { n: activeCount })}
        </span>
        {/* 来源说明：本表的条目不止手动添加的 —— 订阅与代理客户端的出口自动
            镜像进来（只读），放在面板头让「源 → 消费」的关系一眼可见 */}
        <span className='text-[11px] text-subtle'>{t('订阅与 {provider} 的出口自动镜像进来', { provider })}</span>
        <div className='head-actions'>
          {/* 全部实感化，与列设置同一套边框与高度；主操作与工具动作间在宽屏留出轻分隔 */}
          <Button disabled={locked} onClick={() => setModal({ item: null })}><PlusIcon />{t('新增代理')}</Button>
          <Button variant='outline' className='hidden max-[767px]:inline-flex' onClick={() => setFilterOpen(true)}>{t('筛选')}</Button>
          {/* 订阅管理：订阅表的唯一入口（页面上没有第二个面板）。带订阅条数 ——
              0 条时只写按钮名，免得出现「订阅管理（0）」这种读数。
              「同步 {provider}」也在这个弹窗里（两者同属「把外面的出口集合整份
              镜像进池」），工具条上保留一颗快捷入口，弹窗里那颗是正式入口 */}
          <Button variant='outline' disabled={locked} onClick={() => setSubsOpen(true)}>
            {subs.length ? t('订阅管理（{n}）', { n: subs.length }) : t('订阅管理')}
          </Button>
          <Button variant='outline' disabled={locked} onClick={() => void syncClash()}>
            <SyncIcon spinning={snapshot.syncing} />{snapshot.syncing ? t('同步中…') : t('同步 {provider}', { provider })}
          </Button>
          <span className='mx-0.5 hidden h-4 w-px bg-border min-[1024px]:block' aria-hidden='true' />
          {/* 本地隐藏的订阅节点只在本机墓碑里，列表看不到；有墓碑时给一个
              明确的找回入口，避免「删了就再也找不到」 */}
          {snapshot.hiddenCount ? <Button variant='outline' disabled={locked}
            title={t('恢复用本页删除的订阅节点与客户端同步条目（不改订阅内容与客户端配置）')}
            onClick={() => void restoreHidden()}>
            <RestoreIcon />{t('恢复隐藏节点（{n}）', { n: snapshot.hiddenCount })}
          </Button> : null}
          <span className='mx-0.5 hidden h-4 w-px bg-border min-[1024px]:block' aria-hidden='true' />
          {/* 一键测速：不用先勾选、也不用逐行点「测试」——把当前筛选出的条目一次测完。
              与「批量测试」共用并发 + 进度 + 汇总，进度直接显示在按钮上。 */}
          <Button variant='outline' disabled={locked || !shownIds.length} title={t('测速当前筛选出的全部节点（含未勾选）')}
            onClick={() => void testAll(shownIds)}>
            <PlayIcon />{snapshot.batchKind === 'test' && progress ? t('测速中 {done}/{total}', { done: progress.done, total: progress.total }) : t('一键测速')}
          </Button>
          <Button variant='outline' disabled={locked} onClick={() => setSettingsOpen(true)}>
            <SlidersIcon />{t('测试设置')}
          </Button>
          <Button variant='outline' disabled={snapshot.loading || browseLocked} onClick={() => { void loadPanel(); void loadSection(true) }}>
            <RefreshIcon spinning={snapshot.loading} />{snapshot.loading ? t('刷新中…') : t('刷新')}
          </Button>
        </div>
      </CardHeader>
      {/* 内核状态条：本机内核与节点端口是全局的事（端口用尽也报在这里），
          不跟着订阅表一起收进弹窗 */}
      <div className='px-3 pt-3'>
        <KernelBar showPortRange />
      </div>
      {/* 后台删除进度条（2026-12-05）：确认后弹窗立刻关掉、删除在后台逐条跑，
          这条是用户唯一的「它还在动」凭据。
          刻意**不**挂在「清理失败节点」按钮上：那颗按钮依赖 `failedRows`，
          用户一切筛选档（比如切到「全部」）它就消失，进度跟着一起没了。
          删除期间写操作仍然互斥（`locked`）—— 并发写会互相覆盖，这是必要的；
          但浏览、筛选、翻页、切到别的页面都不受影响，删除本身也不会因为
          离开本页而中断（它跑在模块级状态里，不依赖组件挂载）。 */}
      {snapshot.batchKind === 'remove' && progress ? <div className='proxy-task-bar' role='status' aria-live='polite'>
        <span className='proxy-task-text'>
          {t('正在后台删除 {done} / {total}', { done: progress.done, total: progress.total })}
        </span>
        <span className='proxy-task-track' aria-hidden='true'>
          <span className='proxy-task-fill'
            style={{ width: `${Math.max(2, Math.round((progress.done / Math.max(1, progress.total)) * 100))}%` }} />
        </span>
        <span className='proxy-task-hint'>{t('可以继续筛选、翻页或切到其他页面，删完会提示')}</span>
      </div> : null}
      {selectedCount ? <div className='batch-bar active'>
        <span className='batch-count'>{t('已选')} <b>{selectedCount}</b> {t('个')}</span>
        <div className='batch-actions'>
          <Button variant='outline' disabled={locked} onClick={() => void batchTest()}>{snapshot.batchKind === 'test' && progress ? t('测试中 {done}/{total}', { done: progress.done, total: progress.total }) : t('批量测试')}</Button>
          <Button variant='destructive' disabled={locked} onClick={() => {
            const prepared = prepareBatchRemove()
            if (prepared) setDeleteTarget({ mode: 'batch', items: prepared.deletable, skipped: prepared.skipped })
          }}>{t('批量删除')}</Button>
          <Button variant='outline' disabled={browseLocked} onClick={clearSelection}>{t('取消选择')}</Button>
        </div>
      </div> : <ResponsiveSheet open={filterOpen} onOpenChange={setFilterOpen} title={t('筛选')}
        inlineClassName='flex flex-wrap items-center gap-2.5 border-b border-border px-4 py-3'
        bodyClassName='proxy-filter-body'
        actions={<Button variant='ghost' size='sm' onClick={clearFilters}>{t('清空')}</Button>}>
        <SearchInput
          className='w-[clamp(150px,22vw,240px)]'
          value={keyword}
          aria-label={t('搜索代理')}
          placeholder={t('搜索名称 / 地址 / 端口')}
          onValueChange={setKeyword}
        />
        {/* 提供方下拉排在协议之前：它比协议更「粗」，先认哪家再看什么协议。
            SelectValue 显式给当前档的文案 —— 组件库的 Select 不靠 value 反查
            展示文本（见 AGENTS 的 SelectValue 约定） */}
        <Select value={vendor} onValueChange={value => setVendor(value || 'all')}>
          <SelectTrigger className='w-[clamp(150px,18vw,210px)]' aria-label={t('按提供方筛选')}>
            <SelectValue>{vendors.find(option => option.value === vendor)?.label ?? t('全部提供方')}</SelectValue>
          </SelectTrigger>
          <SelectContent>
            {vendors.map(option => (
              <SelectItem key={option.value} value={option.value}>
                {/* 0 条的档弱化显示但**留着**：订阅还在、节点还没落地时，档位凭空
                    消失会让人以为是没订阅上 */}
                <span className='flex w-full items-center gap-2'>
                  <span className={'min-w-0 flex-1 truncate' + (option.count ? '' : ' text-subtle')}>
                    {option.label}
                  </span>
                  <span className='flex-none text-[11px] text-subtle'>{option.count}</span>
                </span>
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
        <Select value={protocol} onValueChange={value => setProtocol(value || 'all')}>
          <SelectTrigger className='w-[120px]' aria-label={t('按协议筛选')}><SelectValue>{protocol === 'all' ? t('全部协议') : protocol.toUpperCase()}</SelectValue></SelectTrigger>
          <SelectContent><SelectItem value='all'>{t('全部协议')}</SelectItem><SelectItem value='http'>HTTP</SelectItem><SelectItem value='socks5'>SOCKS5</SelectItem></SelectContent>
        </Select>
        {/* 清理失败节点：紧挨「失败 n」这一档 —— 看到多少条失败，顺手就能清掉，
            不用回表里逐个勾选。判据与分段控件同源（都用 `stateOf`），读数必然一致。
            三种来源都能清（Clash / 订阅只删本地显示，写墓碑防重建）。
            有失败才出现。 */}
        <div className='ml-auto flex flex-wrap items-center gap-2'>
          {failedRows.length ? <Button variant='outline' size='sm' disabled={locked || !failedRemovable.length}
            title={t('删除最近一次检测失败的节点（超时 / 连接失败 / 地址解析失败），不用逐个勾选')}
            onClick={() => {
              const plan = prepareRemoveItems(failedRows)
              if (plan) setDeleteTarget({ mode: 'batch', items: plan.deletable, skipped: plan.skipped, reason: 'failed' })
            }}>
            <TrashIcon />{snapshot.batchKind === 'remove' && progress
              ? t('清理中 {done}/{total}', { done: progress.done, total: progress.total })
              : t('清理失败节点（{n}）', { n: failedRows.length })}
          </Button> : null}
          <SegmentedControl options={statusOptions(rows)} value={status} onValueChange={setStatus} aria-label={t('按状态筛选')} />
        </div>
      </ResponsiveSheet>}
      <div className='models-table-wrap'>
        <Table container={false} className='models-table proxies-table'>
          <colgroup>{columns.map(column => <col key={column.key} data-col={column.key} className={COL_CLASS[column.key] || undefined} />)}</colgroup>
          <TableHeader><TableRow>{columns.map(column => <TableHead key={column.key} data-col={column.key}
            className={`ta-${column.key === 'pick' ? column.align : proxyHeaderAlign()}`}>
            {column.key === 'pick' ? <Checkbox checked={allPicked} indeterminate={somePicked} disabled={!shownIds.length || browseLocked}
              aria-label={t('全选当前筛选出的出口')} onCheckedChange={next => setAllPicked(shownIds, next)} /> : column.label}
          </TableHead>)}</TableRow></TableHeader>
          <TableBody>{pageRows.length ? groupRows() : <TableRow><TableCell colSpan={columns.length} className='empty'>
            {!ready ? snapshot.error || t('加载中…') : !rows.length ? <div className='flex flex-col items-center gap-3 py-8'>
              <b className='text-sm text-foreground'>{t('还没有保存的代理')}</b>
              <p className='text-xs text-subtle'>{t('添加手动 HTTP / SOCKS5 地址，或同步 {provider} 的端点，供账号与服务线路使用。', { provider })}</p>
              <Button onClick={() => setModal({ item: null })}>{t('添加第一个代理')}</Button>
            </div> : <div className='flex flex-col items-center gap-3 py-5'>
              <span>{t('没有匹配当前筛选的出口')}</span><Button variant='outline' size='sm' onClick={clearFilters}>{t('清空筛选')}</Button>
            </div>}
          </TableCell></TableRow>}</TableBody>
        </Table>
      </div>
      <TableFooter leading={snapshot.error ? <span className='text-destructive'>{t('读取失败：{reason}', { reason: snapshot.error })}</span> : undefined}
        total={shown.length} page={paging.page} pageCount={paging.pageCount} size={paging.size}
        onSizeChange={paging.setSize} onPageChange={paging.goto}
        range={paging.paged ? { start: paging.rangeStart, end: paging.rangeEnd } : null} />
    </Card>
    {modal ? <ProxyModal item={modal.item} onClose={() => setModal(null)} /> : null}
    {settingsOpen ? <ProxySettingsModal onClose={() => setSettingsOpen(false)} /> : null}
    {subsOpen ? <SubscriptionManagerDialog onClose={() => setSubsOpen(false)} /> : null}
    {deleteTarget ? <ProxyDeleteDialog target={deleteTarget}
      onClose={() => setDeleteTarget(null)}
      onConfirm={async options => {
        if (deleteTarget.mode === 'single' && deleteTarget.items.length === 1) {
          await executeRemoveItem(deleteTarget.items[0], options)
        } else {
          await executeBatchRemove(deleteTarget.items, deleteTarget.skipped, options)
        }
      }} /> : null}
    <ProxyRetirementDialog open={noticeOpen} onClose={() => setNoticeOpen(false)} t={t} />
  </>
}

function stateOf(item: ProxyPoolItem): string {
  if (item.enabled === false) return 'off'
  /* 没有端口的订阅节点不是失效：端口是懒分配的（见 accounts-shared 的
     isPortlessSubscription），后端给它带的 resolveError 是「还没有监听端口」 */
  if (!isPortlessSubscription(item) && item.resolveError) return 'fail'
  if (!item.lastTest?.at) return 'none'
  return item.lastTest.success ? 'ok' : 'fail'
}

/* ─── 提供方（订阅）筛选 ─────────────────────── */

/** 「已移除的订阅」这一档的值（不是订阅 id，用一个不可能撞上的前缀） */
const ORPHAN_VENDOR = '__orphan__'

/**
 * 一条条目属于哪个来源组（顺序与表格分组一致：手动 / Clash / 订阅）。
 *
 * 只认 `source`，不看名字或 providerId —— 订阅节点在机场清单里的节点名不受
 * 我们控制，拿名字猜来源必错。
 */
function groupOf(item: ProxyPoolItem): string {
  if (item.source === 'clash') return 'clash'
  if (item.source === 'subscription') return 'subscription'
  return 'manual'
}

/**
 * 三个来源组（顺序固定：可写的在最上，镜像来的按「配置成本」排在后面）。
 * `note` 就是这一组的读写口径 —— 分组带是用户唯一会逐组读一行文字的地方，
 * 所以两组镜像都要说明「名字与端口去来源侧改、启用在本页关」。
 *
 * 客户端名走 `provider` 参数（Clash Verge / EasyClash 由后端探测决定），
 * 不写死 —— 分组带的牌子必须与页头「同步」按钮念的是同一个。
 */
function proxyGroups(provider: string): Array<{ key: string; label: string; note: string }> {
  return [
    { key: 'manual', label: t('手动'), note: t('本页可编辑、可删除') },
    { key: 'clash', label: provider, note: t('名字与端口在 {provider} 里改；启用可在本页关闭', { provider }) },
    { key: 'subscription', label: t('订阅'), note: t('名字与端口跟随订阅与内核；启用可在本页关闭') },
  ]
}

/**
 * 提供方是否命中。档位有三种形态：
 *   · `all` —— 不筛；
 *   · 粗档（manual / clash / subscription）—— 按来源组比；
 *   · 细档 —— 订阅 id（比 `providerId`）或「已移除的订阅」（比后端标的 `orphan`）。
 */
function vendorHit(item: ProxyPoolItem, vendor: string): boolean {
  if (vendor === 'all') return true
  if (vendor === 'manual' || vendor === 'clash' || vendor === 'subscription') {
    return groupOf(item) === vendor
  }
  if (vendor === ORPHAN_VENDOR) return Boolean(item.orphan)
  return item.source === 'subscription' && !item.orphan && item.providerId === vendor
}

/**
 * 提供方下拉的档位：粗档在前，各家订阅按池里条数从多到少排。
 *
 * 档位只从**订阅清单**（真身）与**池里条目**（镜像）来，不靠节点名猜 ——
 * 订阅还在但节点还没落地时也要留着那一档（count 为 0），否则用户会以为
 * 「这家没订阅上」。
 */
function vendorOptions(
  rows: ProxyPoolItem[],
  subs: Array<{ id: string; name?: string }>,
  provider: string,
): Array<{ value: string; label: string; count: number }> {
  const subscription = rows.filter(item => groupOf(item) === 'subscription')
  const named = subs
    .map(sub => ({
      value: sub.id,
      label: sub.name || sub.id,
      count: subscription.filter(item => !item.orphan && item.providerId === sub.id).length,
    }))
    .sort((a, b) => b.count - a.count || a.label.localeCompare(b.label))
  const orphanCount = subscription.filter(item => item.orphan).length
  return [
    { value: 'all', label: t('全部提供方'), count: rows.length },
    { value: 'manual', label: t('手动'), count: rows.filter(item => groupOf(item) === 'manual').length },
    { value: 'clash', label: provider, count: rows.filter(item => groupOf(item) === 'clash').length },
    { value: 'subscription', label: t('全部订阅'), count: subscription.length },
    ...named,
    ...(orphanCount ? [{ value: ORPHAN_VENDOR, label: t('已移除的订阅'), count: orphanCount }] : []),
  ]
}

function statusOptions(rows: ProxyPoolItem[]): Array<{ value: string; label: string; count: number }> {
  return [
    { value: 'all', label: t('全部'), count: rows.length },
    { value: 'ok', label: t('可用'), count: rows.filter(item => stateOf(item) === 'ok').length },
    { value: 'fail', label: t('失败'), count: rows.filter(item => stateOf(item) === 'fail').length },
    { value: 'none', label: t('未检测'), count: rows.filter(item => stateOf(item) === 'none').length },
    { value: 'off', label: t('已禁用'), count: rows.filter(item => stateOf(item) === 'off').length },
  ]
}

function SearchIcon() {
  return <svg width='14' height='14' viewBox='0 0 24 24' fill='none' stroke='currentColor' strokeWidth='2' strokeLinecap='round' aria-hidden='true'><circle cx='11' cy='11' r='8' /><path d='m21 21-4.3-4.3' /></svg>
}

function PlusIcon() {
  return <svg viewBox='0 0 24 24' className='size-3.5' fill='none' stroke='currentColor' strokeWidth='2.1' strokeLinecap='round' aria-hidden='true'>
    <path d='M12 5v14M5 12h14' />
  </svg>
}

function SyncIcon({ spinning = false }: { spinning?: boolean }) {
  return <svg viewBox='0 0 24 24' className={cn('size-3.5', spinning && 'animate-spin')} fill='none' stroke='currentColor' strokeWidth='1.75' strokeLinecap='round' strokeLinejoin='round' aria-hidden='true'>
    <path d='M21 12a9 9 0 0 0-9-9 9.75 9.75 0 0 0-6.74 2.74L3 8' />
    <path d='M3 3v5h5' />
    <path d='M3 12a9 9 0 0 0 9 9 9.75 9.75 0 0 0 6.74-2.74L21 16' />
    <path d='M16 16h5v5' />
  </svg>
}

function SlidersIcon() {
  return <svg viewBox='0 0 24 24' className='size-3.5' fill='none' stroke='currentColor' strokeWidth='1.75' strokeLinecap='round' strokeLinejoin='round' aria-hidden='true'>
    <path d='M4 21v-7M4 10V3M12 21v-9M12 8V3M20 21v-5M20 12V3' />
    <path d='M2 14h4M10 8h4M18 16h4' />
  </svg>
}

function RefreshIcon({ spinning = false }: { spinning?: boolean }) {
  return <svg viewBox='0 0 24 24' className={cn('size-3.5', spinning && 'animate-spin')} fill='none' stroke='currentColor' strokeWidth='1.75' strokeLinecap='round' strokeLinejoin='round' aria-hidden='true'>
    <path d='M3 12a9 9 0 1 0 3-6.7L3 8' />
    <path d='M3 3v5h5' />
  </svg>
}

function LockIcon() {
  return <svg viewBox='0 0 24 24' className='size-3 shrink-0' fill='none' stroke='currentColor' strokeWidth='1.8' strokeLinecap='round' strokeLinejoin='round' aria-hidden='true'>
    <rect width='14' height='10' x='5' y='11' rx='2' />
    <path d='M8 11V7a4 4 0 0 1 8 0v4' />
  </svg>
}

function PlayIcon() {
  return <svg viewBox='0 0 24 24' className='size-3' fill='none' stroke='currentColor' strokeWidth='2' strokeLinecap='round' strokeLinejoin='round' aria-hidden='true'>
    <polygon points='6 4 20 12 6 20 6 4' />
  </svg>
}

function CheckIcon() {
  return <svg viewBox='0 0 24 24' className='size-3.5' fill='none' stroke='currentColor' strokeWidth='2.1' strokeLinecap='round' strokeLinejoin='round' aria-hidden='true'>
    <path d='M20 6 9 17l-5-5' />
  </svg>
}

/* 行内图标：线条、14-15px、只吃 currentColor —— 与上方搜索图标同一口径。
   原来是文字符号（行内 ⧉）与纯文字按钮，换成图形后三颗按钮的宽度与
   对齐都稳定了，也不再依赖系统字体里有没有那个符号。 */
function CopyIcon() {
  return <svg viewBox='0 0 24 24' className='size-3.5' fill='none' stroke='currentColor' strokeWidth='1.65' strokeLinecap='round' strokeLinejoin='round' aria-hidden='true'>
    <path d='M9 9V6.5A1.5 1.5 0 0 1 10.5 5h7A1.5 1.5 0 0 1 19 6.5v7a1.5 1.5 0 0 1-1.5 1.5H15' />
    <path d='M5.5 9h7A1.5 1.5 0 0 1 14 10.5v7A1.5 1.5 0 0 1 12.5 19h-7A1.5 1.5 0 0 1 4 17.5v-7A1.5 1.5 0 0 1 5.5 9Z' />
  </svg>
}

function EditIcon() {
  return <svg viewBox='0 0 24 24' className='size-[15px]' fill='none' stroke='currentColor' strokeWidth='1.7' strokeLinecap='round' strokeLinejoin='round' aria-hidden='true'>
    <path d='M4.5 19.5h3l9-9a2.1 2.1 0 0 0-3-3l-9 9v3Z' />
    <path d='m14.5 6.5 3 3' />
  </svg>
}

function RestoreIcon() {
  return <svg viewBox='0 0 24 24' className='size-3.5' fill='none' stroke='currentColor' strokeWidth='1.7' strokeLinecap='round' strokeLinejoin='round' aria-hidden='true'>
    <path d='M4 11a8 8 0 1 1 2.3 6.7' />
    <path d='M4 5v6h6' />
  </svg>
}

function TrashIcon() {
  return <svg viewBox='0 0 24 24' className='size-[15px]' fill='none' stroke='currentColor' strokeWidth='1.7' strokeLinecap='round' strokeLinejoin='round' aria-hidden='true'>
    <path d='M5 7h14' />
    <path d='M9 7V5.5A1.5 1.5 0 0 1 10.5 4h3A1.5 1.5 0 0 1 15 5.5V7' />
    <path d='M7 7l.8 11a1.5 1.5 0 0 0 1.5 1.4h5.4A1.5 1.5 0 0 0 16.2 18L17 7' />
  </svg>
}

declare global {
  interface Window {
    wbProxiesPanel?: {
      load: () => Promise<void>
      activate: () => void
      visibleColumns: () => Array<{ key: string }>
    }
  }
}

window.wbProxiesPanel = {
  load: () => loadPanel(),
  activate: enteredPage,
  visibleColumns: () => visibleColumns().map(column => ({ key: column.key })),
}
const PAGE_SELECTOR = '.page[data-page="proxies"]'
function mount(): void {
  const section = document.querySelector<HTMLElement>(PAGE_SELECTOR)
  if (!section || section.dataset.mounted === '1') return
  section.dataset.mounted = '1'
  section.replaceChildren()
  createRoot(section).render(
    <IslandErrorBoundary mode='page' scope='ProxiesPage'>
      <ProxiesPage />
    </IslandErrorBoundary>,
  )
  if (wb().wbApp?.currentPage === 'proxies') { enteredPage(); void loadPanel() }
}
mountOnPage('proxies', PAGE_SELECTOR, mount)
