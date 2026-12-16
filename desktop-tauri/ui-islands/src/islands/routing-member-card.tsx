import * as React from 'react'
import { Button, Collapsible, CollapsibleContent, CollapsibleTrigger, Switch, cn } from '@ui'
import { t } from '../i18n'
import { displayNameOf, providerOf } from './accounts-domain'
import type { AccountRecord, AccountSorting } from './accounts-shared'
import { RoutingConsumptionOrder } from './routing-account-order'
import type { RoutingCanvasActivity } from './routing-canvas-activity'
import type { RouteAccountOrderMode, RouteMember } from './routing-types'
import type { useRoutingDrag } from './routing-drag'
import { RoutingAccountRow, RoutingActions, RoutingProviderMark, routingOrderKey } from './routing-canvas-controls'
import { RouteIcon } from './routing-ui'

const MEMBER_ACCOUNT_PAGE_SIZE = 50

export function RoutingMemberCard({ member, accounts, label, name, index, first, last, open, locked, canRemove, query, drag, sorting, now, activity,
  onOpen, onJoin, onMove, onAccounts, onToggleAccount, onMoveAccount, onOrderMode, onAccount, onSort, onRemove }: {
  member: RouteMember; accounts: AccountRecord[]; label: string; name: string; index: number; first: boolean; last: boolean; open: boolean; locked: boolean; canRemove: boolean; query: string
  drag: ReturnType<typeof useRoutingDrag>; onOpen(open: boolean): void; onJoin(on: boolean): void; onMove(direction: number): void
  onAccounts(): void; onToggleAccount(id: string): void; onMoveAccount(id: string, direction: number): void; onOrderMode(mode: RouteAccountOrderMode): void
  onAccount(id: string): void; sorting?: AccountSorting | null; now: number; activity: RoutingCanvasActivity; onSort(): void; onRemove(): void
}) {
  const [shown, setShown] = React.useState<{ joined: number; excluded: number }>({
    joined: MEMBER_ACCOUNT_PAGE_SIZE,
    excluded: MEMBER_ACCOUNT_PAGE_SIZE,
  })
  React.useEffect(() => {
    if (!open) setShown({ joined: MEMBER_ACCOUNT_PAGE_SIZE, excluded: MEMBER_ACCOUNT_PAGE_SIZE })
  }, [open])
  React.useEffect(() => {
    setShown({ joined: MEMBER_ACCOUNT_PAGE_SIZE, excluded: MEMBER_ACCOUNT_PAGE_SIZE })
  }, [query])

  const available = React.useMemo(
    () => accounts.filter(account => providerOf(account) === member.provider),
    [accounts, member.provider],
  )
  const availableById = React.useMemo(
    () => new Map(available.map(account => [account.id, account])),
    [available],
  )
  /* ── 「没勾过账号」= 自动使用该家全部可用账号（2026-12-09 修）──────────
     选路侧（`routing_groups.rs::auto_member_accounts`）早就这么做了：
     `accounts` 为空时回退到该提供商下全部启用且有凭证的账号。界面必须同口径，
     否则又会出现「后端明明在用它、界面却说它没账号」的自相矛盾 —— 上一版
     就是在这里标了个「未绑定账号」徽标，把「0 参与」当成事实展示出来。
     空数组只表示「还没挑过」，不表示「一个都不要」。 */
  const autoAccounts = React.useMemo(
    () => member.accounts.length ? [] : available.filter(account => account.enabled !== false && account.hasCredentials !== false).map(account => account.id),
    [member.accounts.length, available],
  )
  const effectiveAccounts = React.useMemo(
    () => member.accounts.length ? member.accounts : autoAccounts,
    [member.accounts, autoAccounts],
  )
  const memberAccountSet = React.useMemo(() => new Set(effectiveAccounts), [effectiveAccounts])
  const runningAccounts = activity.members[member.id] || {}
  const orderMode: RouteAccountOrderMode = member.accountOrderMode === 'manual' ? 'manual' : 'followGroup'
  const followGroup = orderMode === 'followGroup'
  const liveOrder = followGroup ? sorting?.accountOrder?.[member.provider] : undefined
  const joinedOrder = React.useMemo(() => {
    if (!liveOrder?.length) return effectiveAccounts
    const rank = new Map(liveOrder.map((id, i) => [id, i]))
    return [...effectiveAccounts].sort((a, b) => (rank.get(a) ?? Number.MAX_SAFE_INTEGER) - (rank.get(b) ?? Number.MAX_SAFE_INTEGER))
  }, [liveOrder, effectiveAccounts])
  const joinedRank = React.useMemo(() => new Map(joinedOrder.map((id, idx) => [id, idx])), [joinedOrder])
  const order = React.useMemo(
    () => [...new Set([...joinedOrder, ...(liveOrder || []), ...available.map(account => account.id), ...Object.keys(runningAccounts)])],
    [joinedOrder, liveOrder, available, runningAccounts],
  )
  const searchingMember = `${label} ${name} ${member.model}`.toLowerCase().includes(query)
  const orderLocked = locked || Boolean(query)
  const accountDrag = drag.state?.kind === 'account' && drag.state.provider === member.id ? drag.state : null
  const orderHint = followGroup ? t('当前跟随提供商组顺序，切为「本路由手动」后可单独调整') : undefined
  return <Collapsible render={<section />} open={open} onOpenChange={onOpen} data-route-sort={member.included ? member.id : undefined}
    data-route-node={member.id} data-route-connected={member.included ? '' : undefined} data-route-expanded={open ? '' : undefined}
    data-route-running={Object.values(runningAccounts).some(count => count > 0) ? '' : undefined} className={cn('routing-config-provider', !member.included && 'is-off',
      drag.state?.id === member.id && 'is-dragging', drag.state?.target === member.id && (drag.state.after ? 'drop-after' : 'drop-before'))}>
    <header>
      <Button variant='ghost' size='icon-sm' className='routing-grip' disabled={orderLocked || !member.included}
        title={t('拖动或按 Alt + 方向键调整顺序')} aria-label={t('调整模型顺序')}
        onPointerDown={event => drag.start(event, 'member', member.id, member.id)} onKeyDown={event => routingOrderKey(event, onMove)}><RouteIcon name='gripVertical' size={15} /></Button>
      <span className='routing-config-rank'>{member.included ? String(index + 1).padStart(2, '0') : '—'}</span>
      <RoutingProviderMark id={member.provider} label={label} />
      <CollapsibleTrigger className='routing-provider-toggle'><span className='routing-provider-name'><b title={name}>{name}</b>
        <small title={`${label} · ${member.model}`}>{label} · {member.model}</small></span><RouteIcon name='chevronDown' size={13} /></CollapsibleTrigger>
      {/* 「没勾账号」不再是异常状态 —— 它与选路侧同口径地自动使用全部可用
          账号，所以这里不再挂「未绑定账号」徽标（上一版挂过，等于把「0 参与」
          当成事实展示，掩盖了真正的选路 bug）。真要提示的是「该家一个可用账号
          都没有」，那种成员本来就落在「还没有账号」折叠区里。 */}
      <Switch checked={member.included} disabled={locked} onCheckedChange={onJoin} aria-label={t('{model} 参与本路由', { model: name })}
        title={member.included ? t('移出本路由') : t('加入路由')} />
      <Button variant='ghost' size='icon-sm' className='routing-settings-button' disabled={locked}
        title={t('分组设置')} aria-label={t('{name} · 分组设置', { name: label })} onClick={onSort}><RouteIcon name='settings' size={14} /></Button>
      <Button variant='ghost' size='icon-sm' className='routing-settings-button hover:text-destructive' disabled={locked || !canRemove}
        title={canRemove ? t('从路由组移除') : t('路由组至少保留 1 个成员模型')}
        aria-label={canRemove ? t('移除 {model}', { model: name }) : t('路由组至少保留 1 个成员模型')}
        onClick={onRemove}><RouteIcon name='trash' size={14} /></Button>
      <RoutingActions label={t('路由成员操作')} actions={[
        { label: t('提高优先级'), icon: 'arrowUp', disabled: orderLocked || !member.included || first, onClick: () => onMove(-1) },
        { label: t('降低优先级'), icon: 'arrowDown', disabled: orderLocked || !member.included || last, onClick: () => onMove(1) },
        { label: t('参与账号'), icon: 'accounts', disabled: locked, onClick: onAccounts },
        /* 「移除」与「移出本路由」不是一回事：开关只把 `included` 置 false，
           成员仍留在 `group.members` 里 —— 供应商下线后它的模型会永远躺在
           「账号全部禁用 / 还没有账号」折叠区，删不掉也点不动（2026-12-12 报障）。
           这一条才是把成员条目从组里真正摘掉。 */
        { label: t('从此路由移除'), icon: 'x', destructive: true, disabled: locked || !canRemove, onClick: onRemove },
      ]} />
    </header>
    <RoutingConsumptionOrder provider={member.provider} sorting={sorting} independent disabled={locked}
      orderMode={orderMode} onOrderModeChange={onOrderMode} onSettings={onSort} />
    <CollapsibleContent className='routing-config-accounts'>
      {/* 摘要要与选路侧同源：`member.accounts` 为空时实际参与的是全部可用账号，
          报 0 会让用户以为这个成员被排除了（2026-12-09 修）。 */}
      <div className='routing-member-summary'><span>{member.accounts.length
        ? t('{selected} / {total} 个账号参与', { selected: effectiveAccounts.length, total: available.length })
        : t('自动使用 {total} 个可用账号（未单独挑选）', { total: effectiveAccounts.length })}</span>
        <Button variant='link' size='sm' disabled={locked} onClick={onAccounts}>{t('选择账号')}</Button></div>
      {open ? [true, false].map(joined => {
        const bucket = joined ? 'joined' : 'excluded'
        const allInSection = order.filter(id => memberAccountSet.has(id) === joined)
        const matched = allInSection.filter(id => !query || searchingMember
          || displayNameOf(availableById.get(id)).toLowerCase().includes(query))
        const limit = shown[bucket]
        const visibleIds = matched.slice(0, limit)
        const remaining = matched.length - visibleIds.length
        return <div key={String(joined)} data-route-list>
          {!joined && allInSection.length > 0 ? <p className='routing-account-section'>{t('未参与本路由')}</p> : null}
          {visibleIds.map(id => {
            const account = availableById.get(id)
            const rank = joinedRank.get(id) ?? -1
            const state = !account ? 'missing' : account.enabled === false ? 'disabled' : account.hasCredentials === false ? 'no-credentials' : 'enabled'
            return <RoutingAccountRow key={id} id={id} account={account} rank={rank + 1} joined={joined} state={state}
              sorting={sorting} now={now} settingsDisabled={locked} running={(runningAccounts[id] || 0) > 0}
              note={[(runningAccounts[id] || 0) > 0 ? t('{n} 在途', { n: runningAccounts[id] }) : '', joined ? t('参与本路由') : t('未参与本路由')].filter(Boolean).join(' · ')}
              locked={locked || !member.included} orderLocked={orderLocked || followGroup || !member.included} orderHint={orderHint}
              first={rank === 0} last={rank === joinedOrder.length - 1} dragging={accountDrag?.id === id}
              drop={accountDrag?.target === id ? accountDrag.after ? 'after' : 'before' : undefined}
              onDrag={event => drag.start(event, 'account', member.id, id)} onMove={direction => onMoveAccount(id, direction)}
              onToggle={() => onToggleAccount(id)} onAccount={account ? () => onAccount(id) : undefined} />
          })}
          {remaining > 0 ? <div className='flex items-center justify-center gap-2 py-1.5'>
            <Button variant='ghost' size='sm' onClick={() => setShown(current => ({ ...current, [bucket]: current[bucket] + MEMBER_ACCOUNT_PAGE_SIZE }))}>
              {t('加载更多（已显示 {shown} / {total}）', { shown: visibleIds.length, total: matched.length })}
            </Button>
            {remaining > MEMBER_ACCOUNT_PAGE_SIZE ? <Button variant='link' size='sm' onClick={() => setShown(current => ({ ...current, [bucket]: matched.length }))}>
              {t('显示全部')}
            </Button> : null}
          </div> : null}
        </div>
      }) : null}
      {!order.length ? <p className='routing-config-note'>{t('该提供商没有账号，请先到账号页添加。')}</p> : null}
    </CollapsibleContent>
  </Collapsible>
}
