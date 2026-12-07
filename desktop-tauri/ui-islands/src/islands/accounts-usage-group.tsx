import * as React from 'react'
import { t } from '../i18n'
import { numberText, type AccountRecord } from './accounts-shared'
import { supportsCreditDetail } from './accounts-domain'
import { usageEntryOf, usageFailureOf } from './accounts-usage-cache'
import { usageWindows, type UsageWindowReading } from './accounts-usage-windows'
import {
  CREDIT_EXPIRY_WINDOW_MS,
  creditExpirySummaryOf, creditExpiryText, creditExpiryUnitOf, expiringCreditsOf,
  type CreditExpirySummary, type ExpiringCredit,
} from '../../../ui-shared/credit-expiry'
import { creditExpiryBatchOfUsage, usageHeadlineAmountOf, usageNumberOrNull, usageUnitLabel, usageWarningsOf } from '../../../ui-shared/usage-readings'

type GroupRatioReading = {
  label: string
  percent: number | null
  unlimited: boolean
}

type GroupRatioSummary = {
  percent: number
  hasShortWindow: boolean
  adjusted: boolean
  windows: GroupRatioReading[]
}

type GroupBalance = {
  counted: number
  total: number
  sum: number | null
  unlimited: number
  unit: string
  failed: number
  verificationRequired?: number
  uncountable: number
  pending: number
  partial: number
  scope: 'group' | 'filtered'
  additive: boolean
  ratio: GroupRatioSummary | null
  expiring: CreditExpirySummary
}

function isShortWindow(row: UsageWindowReading): boolean {
  return row.windowCode === 'daily' || row.windowCode === '5h'
}

function groupRatioOf(windows: UsageWindowReading[], rawValue: number | null): GroupRatioSummary | null {
  const measured = windows.filter(row => !row.aside)
  const exhaustedGroups = new Set(measured.filter(row =>
    (row.windowCode === 'weekly' || row.windowCode === 'monthly') && !row.unlimited
      && ((row.percent !== null && row.percent <= 0) || (row.remaining !== null && row.remaining <= 0)),
  ).map(row => row.group))
  let adjusted = false
  const readings = measured.map(row => {
    const shortWindow = isShortWindow(row)
    // 周/月限制只约束同一模型组；修正汇总副本，不改写账号明细的原始读数。
    const blocked = shortWindow && exhaustedGroups.has(row.group)
    if (blocked && (row.unlimited || row.percent !== 0)) adjusted = true
    return {
      label: row.group ? `${row.group} · ${row.window}` : row.window,
      percent: blocked ? 0 : row.percent,
      unlimited: !blocked && row.unlimited,
      shortWindow,
    }
  })
  const shortReadings = readings.filter(row => row.shortWindow && (row.percent !== null || row.unlimited))
  const exhaustedWithoutShort = [...exhaustedGroups].some(group =>
    !measured.some(row => row.group === group && isShortWindow(row) && (row.percent !== null || row.unlimited)),
  )
  const candidates = [
    ...(shortReadings.length ? shortReadings : readings)
      .flatMap(row => row.unlimited ? [100] : row.percent === null ? [] : [row.percent]),
    ...(shortReadings.length && exhaustedWithoutShort ? [0] : []),
  ]
  if (candidates.length) {
    return {
      percent: Math.min(...candidates),
      hasShortWindow: shortReadings.length > 0,
      adjusted,
      windows: readings,
    }
  }
  if (rawValue === null) return null
  const percent = Math.max(0, Math.min(100, rawValue))
  return { percent, hasShortWindow: false, adjusted: false, windows: [{ label: '', percent, unlimited: false }] }
}

/** 默认统计整组，筛选口径由调用方决定；禁用账号仍保有额度，分页不改变统计范围。 */
export function groupBalanceOf(members: AccountRecord[], scope: 'group' | 'filtered' = 'group', now = Date.now()): GroupBalance {
  const out: GroupBalance = {
    counted: 0, total: members.length, sum: null, unlimited: 0, unit: '',
    failed: 0, verificationRequired: 0, uncountable: 0, pending: 0, partial: 0, scope,
    additive: true, ratio: null, expiring: creditExpirySummaryOf([], now),
  }
  const expiring: ExpiringCredit[] = []
  let sum = 0
  let mode: 'additive' | 'ratio' | null = null
  for (const account of members) {
    const entry = usageEntryOf(account)
    if (entry === undefined || entry === null) { out.pending++; continue }
    const failure = usageFailureOf(entry)
    if (failure) {
      if (failure.verificationRequired) out.verificationRequired = (out.verificationRequired ?? 0) + 1
      else if (!failure.notice) out.failed++
      else out.uncountable++
      continue
    }
    if (typeof entry !== 'object' || Array.isArray(entry)) { out.uncountable++; continue }
    if (entry.statisticsError || usageWarningsOf(entry).length > 0) out.partial++
    if (supportsCreditDetail(account)) expiring.push(...expiringCreditsOf(entry, now))
    if (entry.unlimited === true) { out.unlimited++; continue }
    const headline = usageHeadlineAmountOf(entry)
    if (headline?.unlimited) { out.unlimited++; continue }
    const rawValue = headline ? headline.value : null
    const ratio = groupRatioOf(usageWindows(entry, now), rawValue)
    const unit = String(headline?.unit || entry.unit || t('积分')).trim()
    const entryMode: 'additive' | 'ratio' | null =
      rawValue === null && ratio === null ? null : unit === '%' || rawValue === null ? 'ratio' : 'additive'
    if (entryMode === null) { out.uncountable++; continue }
    if (mode === null) mode = entryMode
    // 绝对值与百分比、不同单位的余额不能混加。
    if (mode !== entryMode) { out.uncountable++; continue }
    if (entryMode === 'additive' && out.unit && unit !== out.unit) { out.uncountable++; continue }
    if (!out.unit) out.unit = unit
    out.counted++
    if (entryMode === 'additive') {
      if (rawValue !== null) sum += rawValue
    } else if (ratio && (!out.ratio || ratio.percent < out.ratio.percent)) {
      out.ratio = ratio
    }
  }
  out.additive = mode !== 'ratio'
  out.expiring = creditExpirySummaryOf(expiring, now)
  if (out.additive && out.counted) out.sum = Number(sum.toFixed(2))
  return out
}

/**
 * 分组带上的「最先到期」读数：整组里**时间最短**的那一批积分。
 *
 * ── 为什么是「最短」而不是「合计」────────────────────────────
 * 折叠时用户要判断的是「这个家我还能不能等」—— 等的问题由**最先作废的那一笔**
 * 回答，把各家最早到期时刻相加没有意义。所以多账号时取最小 `expireAt`，
 * 与「有效期」列单账号的口径（`creditExpiryBatchOfUsage`）同一套判据，
 * 只是这里要跨账号选最小。
 *
 * ── 为什么不做 7 天窗口 ────────────────────────────────────
 * `creditExpirySummaryOf` 是「本周要作废多少」的口径（`CREDIT_EXPIRY_WINDOW_MS`），
 * 它回答的是另一个问题：15 / 18 / 28 天后到期的批次会被它整个滤掉。
 * 分组带要是也套那个窗口，账号明细里明明写着「28 天后」的组在折叠时却显示没事。
 *
 * ── 没有到期信息的账号不参与 ────────────────────────────────
 * 读不到余额（没查过 / 查失败 / 这家根本不申报 `creditExpiry`）一律跳过：
 * 拿「不知道」去占「最先到期」的位置，会让一个没查过余额的组看起来最紧急。
 * 全组都没有 → 返回 `null`，调用方不渲染这枚徽章（用户要求的「不显示」）。
 *
 * ── 7 天门外整组返回 `null`（2026-12-05）─────────────────────
 * 分组带是横幅不是读数区。超过 7 天的批次挂在上面只是在抢注意力 ——
 * 用户明确要「只有当小于 7 天时才显示，大于 7 天时不用显示」。
 * 所以「不该显示」与「没有」在这里**合并成同一个返回值**：调用方只判断
 * `firstExpiry` 有没有值，不必再拿一次阈值。
 */
export type GroupFirstExpiry = {
  expireAt: number
  remain: number | null
  unit: string
  /** 这一批属于哪个账号（多账号时说明「不是全组都这样」） */
  accountId: string
  accountName: string
  /** 组里有到期信息的账号数 / 组内账号总数 */
  withExpiry: number
  total: number
}

export function groupFirstExpiryOf(members: AccountRecord[], now = Date.now()): GroupFirstExpiry | null {
  let best: { expireAt: number; remain: number | null; unit: string; account: AccountRecord } | null = null
  let withExpiry = 0
  for (const account of members) {
    const entry = usageEntryOf(account)
    if (entry === undefined || entry === null) continue
    // 查失败（含"待验证"）的读数不可信：宁可当它没有到期信息，也不要拿一个
    // 可能是错的时刻去占「最先到期」这个最抢眼的位置。
    if (usageFailureOf(entry)) continue
    const batch = creditExpiryBatchOfUsage(entry, now)
    if (!batch) continue
    withExpiry++
    if (best !== null && batch.expireAt >= best.expireAt) continue
    best = {
      expireAt: batch.expireAt,
      remain: batch.remain,
      // 批次没给单位就用顶层归一（`totalLeft → 积分`），与「有效期」列同一口径
      unit: batch.unit || creditExpiryUnitOf(entry),
      account,
    }
  }
  // 计数在循环结束后才定型：循环中途的 `withExpiry` 只是"扫到第几个"，
  // 不是全组的值 —— 之前把它写进 `best` 再回填，读起来像 bug。
  if (!best) return null
  // 7 天门外整组都不显示（2026-12-05 用户定：「只有当小于 7 天时才显示」）。
  // 判断放在这里而不是只在徽章组件里，是为了让「取不取值」与「显不显示」
  // 只有一个出处 —— 两处各写一次阈值，改动时必漏一处。
  // `withExpiry` 仍按**全部**账号计：它说的是"有几个账号有到期信息"，
  // 与"这一批急不急"是两个问题，不能因为过滤而把分母改小。
  if (best.expireAt - now > CREDIT_EXPIRY_WINDOW_MS) return null
  return {
    expireAt: best.expireAt,
    remain: best.remain,
    unit: best.unit,
    accountId: best.account.id,
    accountName: best.account.name || best.account.email || best.account.id,
    withExpiry,
    total: members.length,
  }
}

/**
 * 分组带上的「最先到期」徽章。
 *
 * 文案结构与行内「有效期」格刻意保持一致（`n 天后 · 1,000 积分`）：折叠与展开
 * 时看到的是同一个形状，用户不必学两套读法。差别只有一处 —— 这里带 `title`
 * 说清「取自哪个账号」，因为组里有多个账号时这个读数只代表其中一个。
 *
 * ── 只在 7 天内显示，超过就整枚不渲染（2026-12-05 用户定）──
 * 分组带是一条**横幅**，不是读数区：凡是「还早」的信息挂在那里都只是在抢注意力。
 * 用户的原话是「只有当小于 7 天时才显示，大于 7 天时不用显示」—— 所以这里
 * 不只是「不标黄」，而是**整枚 `return null`**。想「知道全部批次」的话，
 * 展开后行内的「有效期」列一直写着。
 *
 * 阈值与「本周要作废」那个口径（`CREDIT_EXPIRY_WINDOW_MS` = 7 天）同一档：
 * 两处都回答「这一周该处理了吗」，阈值不同会让同一批积分在一处报警、在另一处安静。
 *
 * 因此这里**没有第二档颜色**：能进到这个函数的都是 7 天内的，统一用 warn 色。
 * （早先的 `soon ? warn : ok` 两档已删 —— 剩下的只有一档，留着分支等于留一个
 * 永远为真的判断。）
 */
export function GroupFirstExpiryBadge({ expiry, now = Date.now() }: { expiry: GroupFirstExpiry; now?: number }) {
  const left = expiry.expireAt - now
  // 7 天外的过滤在 `groupFirstExpiryOf` 里（单一出处）；这里只剩「算完到渲染
  // 之间恰好跨过到期点」的一线兜底 —— 与行内有效期格的 `left <= 0` 同义。
  if (left <= 0) return null
  const text = left < 3600e3 ? t('{n} 分钟后', { n: Math.max(1, Math.round(left / 60e3)) })
    : left < 48 * 3600e3 ? t('{n} 小时后', { n: (left / 3600e3).toFixed(1) })
      : t('{n} 天后', { n: Math.floor(left / 24 / 3600e3) })
  const points = expiry.remain === null ? '' : numberText(expiry.remain)
  const unitLabel = expiry.unit ? usageUnitLabel(expiry.unit, t) : ''
  const pointsText = points ? (unitLabel ? `${points} ${unitLabel}` : points) : ''
  const single = expiry.total <= 1
  const title = [
    single
      ? t('本组最先到期的积分批次：{text}作废', { text })
      : t('本组 {total} 个账号里最先到期的：{name} 的这一批 {text}作废', {
        total: expiry.total, name: expiry.accountName, text,
      }),
    single
      ? ''
      : t('其余 {n} 个账号的批次都晚于它；{withExpiry} 个账号有到期信息', {
        n: Math.max(0, expiry.withExpiry - 1), withExpiry: expiry.withExpiry,
      }),
    pointsText ? t('该批剩余 {points}', { points: pointsText }) : '',
    t('每一批积分独立计时'),
  ].filter(Boolean).join('；')
  return (
    <span className='grp-balance grp-expiry warn' title={title}>
      <span className='k'>{t('最先到期')}</span>
      <b className='v'>{text}</b>
      {pointsText ? <span className='u'>{pointsText}</span> : null}
    </span>
  )
}

type UnitsBridge = {
  formatTokens?: (value: unknown) => string
  formatInt?: (value: unknown) => string
}

function balanceAmountText(value: number): string {
  const api = (window as unknown as { wbUnits?: UnitsBridge }).wbUnits
  if (value < 10_000) {
    return Number.isInteger(value) && api?.formatInt ? api.formatInt(value) : numberText(value)
  }
  return api?.formatTokens ? api.formatTokens(value) : numberText(value)
}

function ratioText(row: GroupRatioReading): string {
  return row.unlimited ? '∞' : row.percent === null ? '—' : `${numberText(row.percent)}%`
}

function groupBalanceTitle(balance: GroupBalance): string {
  const parts = [
    balance.additive
      ? balance.scope === 'filtered'
        ? t('当前筛选下 {n} 个账号的可用余额之和（随筛选、搜索变化，不受分页影响）', { n: balance.total })
        : t('本组 {n} 个账号的可用余额之和，按整组统计（不受筛选、搜索影响）', { n: balance.total })
      : balance.scope === 'filtered'
        ? t('当前筛选下 {n} 个账号的额度概览（随筛选、搜索变化，不受分页影响）', { n: balance.total })
        : t('本组 {n} 个账号的额度概览（按整组统计，不受筛选、搜索影响）', { n: balance.total }),
  ]
  parts.push(t('{n} 个已计入', { n: balance.counted }))
  if (balance.unlimited) parts.push(t('含 {n} 个不限额度账号，合计记为 ∞', { n: balance.unlimited }))
  if (!balance.additive && balance.ratio) {
    parts.push(balance.ratio.hasShortWindow
      ? t('按每日或短周期实际可用额度最低的账号展示，所有周期均来自同一账号')
      : t('按最低剩余比例选择账号，所有周期均来自同一账号'))
    parts.push(t('所选账号的各周期：{list}', {
      list: balance.ratio.windows.map(row => [row.label, ratioText(row)].filter(Boolean).join(' ')).join(' · '),
    }))
    if (balance.ratio.adjusted) {
      parts.push(t('每周或每月额度已耗尽，短周期实际可用额度按 0% 计算；账号明细保留原始读数'))
    }
  }
  if (balance.pending) parts.push(t('{n} 个还没查到（未查询或正在查询）', { n: balance.pending }))
  if (balance.failed) parts.push(t('{n} 个查询失败', { n: balance.failed }))
  if (balance.verificationRequired) parts.push(t('{n} 个账号待验证，未计入', { n: balance.verificationRequired }))
  if (balance.uncountable) {
    parts.push(balance.additive
      ? t('{n} 个读数没有绝对数（只给比例或无额度），未计入', { n: balance.uncountable })
      : t('{n} 个读数里没有可用比例，未计入', { n: balance.uncountable }))
  }
  if (balance.partial) parts.push(t('{n} 个读数只读到一半（读数可信但不完整）', { n: balance.partial }))
  const expiryText = creditExpiryText(balance.expiring, t, balanceAmountText, balance.unit === t('积分') ? '积分' : balance.unit)
  if (expiryText.detail) parts.push(expiryText.detail)
  return parts.join('；')
}

export function GroupBalanceBadge({ balance }: { balance: GroupBalance }) {
  const expiryText = creditExpiryText(balance.expiring, t, balanceAmountText, balance.unit === t('积分') ? '积分' : balance.unit)
  const warned = balance.failed + balance.partial > 0
  const empty = balance.additive
    ? balance.sum === null && balance.unlimited === 0
    : balance.ratio === null && balance.unlimited === 0
  const low = !balance.additive && balance.ratio?.windows.some(row => !row.unlimited && row.percent !== null && row.percent < 20)
  const tone = warned || low ? 'warn' : empty ? 'muted' : 'ok'
  const amount = balance.unlimited > 0
    ? '∞'
    : balance.sum === null ? '—' : balanceAmountText(balance.sum)
  const unit = balance.additive && balance.unit && balance.unit !== '积分' && balance.unit !== t('积分')
    ? usageUnitLabel(balance.unit, t)
    : ''
  const note = balance.unlimited === 0 && balance.counted < balance.total
    ? t('计入 {counted}/{total}', { counted: balance.counted, total: balance.total })
    : ''
  return (
    <span className={`grp-balance ${tone}`} title={groupBalanceTitle(balance)}>
      <span className='k'>{balance.additive ? t('可用合计') : t('可用最低')}</span>
      {balance.additive ? (
        <>
          <b className='v'>{amount}</b>
          {unit ? <span className='u'>{unit}</span> : null}
        </>
      ) : balance.unlimited > 0 ? (
        <b className='v'>∞</b>
      ) : balance.ratio ? (
        balance.ratio.windows.map((row, index) => (
          <React.Fragment key={`${row.label}-${index}`}>
            {index > 0 ? <span className='k' aria-hidden='true'>·</span> : null}
            {row.label ? <span className='k'>{row.label}</span> : null}
            <b className={row.percent === null && !row.unlimited ? 'k' : 'v'}>{ratioText(row)}</b>
          </React.Fragment>
        ))
      ) : (
        <b className='v'>—</b>
      )}
      {note ? <span className='n'>{note}</span> : null}
      {expiryText.group ? <span className='n soon' title={expiryText.detail}>{expiryText.group}</span> : null}
      {warned ? <span className='warn-mark' aria-hidden>⚠</span> : null}
    </span>
  )
}
