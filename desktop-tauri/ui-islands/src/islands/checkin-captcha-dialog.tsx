import * as React from 'react'
import { Button, Spinner } from '@ui'
import { bridgeApi, errorMessage, loadCenter } from './checkin-store'
import { openExternal } from './update-shared'
import { t } from '../i18n'

/**
 * 领取验证浮层：把上游要求的「人机验证」搬进签到中心。
 *
 * ── 这是什么，不是什么 ──────────────────────────────────────
 * 这里**不识别验证码、不模拟滑动轨迹、不做任何绕过**。它只是把阿里云官方
 * 验证组件加载起来，让用户自己滑那一下 —— 行为风控对抗的正是「机器假装
 * 人手滑」，绕它等于拿账号冒险。用户明确要求过：只手动签到，要考虑风控。
 *
 * ── 为什么不是「打开官网让用户去签」 ────────────────────────
 * 小浣熊 2026-12-10 起把每日积分改成「主动领取 + 阿里云滑块」，
 * 官方前端 `initAliyunCaptcha` 的参数里**没有任何 origin / 域名限制**
 * （只有 `SceneId` / `prefix` / `region` 三个公开常量，见
 * `raccoon/balance.rs` 模块头的抓包记录），所以这套组件在非官方页面
 * 也能正常初始化。把它嵌进签到中心，用户就不用为了滑一下跳出去。
 *
 * ── 为什么这里是浮层，不是 `Dialog` ─────────────────────────
 * 两个原因，都踩过：
 *   · `ui-kit` 的 Dialog 是 Base UI 的 **modal**，它会把弹窗外的一切设为
 *     inert、焦点锁在弹窗里。而阿里云滑块是 SDK 自己 append 到 `document.body`
 *     的浮层（`#aliyunCaptcha-window-popup`），落在弹窗之外 —— 表现就是
 *     「弹窗有了、滑块看不见/点不动」。
 *   · 项目里已经跑通的 `ui/zcode-claim-verification.js` 在 `canVerify()` 里
 *     明确写了「有任何 dialog / alert-dialog / sheet 打开时不做验证」，
 *     就是同一条约束的反面证据。
 * 所以这里只画一个不拦截交互的角落卡片，真正的「弹窗」由 SDK 自己给。
 *
 * ── 三步链路（与官方顺序一致）─────────────────────────────
 *   poll     → 插件调 `daily-claim/prepare` 拿 `claim_token`，连同
 *              `sceneId` / `prefix` / `region` 一起下发（`claim.verification.poll`）
 *   滑块     → 复用 `ui/aliyun-captcha.js` 的 `solve()`，并且传**真实业务回调**：
 *              每拿到一个验证串就交给上游兑一次；被上游判 `captcha_invalid`
 *              就回 `captchaResult: false`，SDK 才会把「无痕校验」升级成
 *              真滑块让人滑（`requestToken` 把回调写死成永远接受，永远不升级 ——
 *              那就是「有弹窗、没滑块」的成因）
 *   complete → 带着 `claimToken` + `captchaParam` 回插件兑奖
 *              （`claim.verification.complete` → `POST points/v2/daily-claim`）
 *
 * 令牌由本组件暂存在内存里、随 complete 原样带回：插件侧不落盘，
 * 也就不存在「令牌早过期了界面还以为有效」的状态残留。验证串被拒后
 * `claim_token` 仍可复用（抓包 `#12-5` 失败、`#12-7` 用同一 token 成功）。
 */

/** 兜底：阿里云组件初始化失败时，给用户一条明确的出路（官方页面自己签）。 */
const FALLBACK_URL = 'https://xiaohuanxiong.com/work/home'

/** 无痕串被上游连拒这么多次就收手，避免把「反复滑」变成死循环 */
const MAX_ROUNDS = 3

/** 插件 `claim.verification.poll` 返回的任务描述 */
type CaptchaTask = {
  kind?: string
  sceneId?: string
  prefix?: string
  region?: string
  claimToken?: string
  points?: number
  accountId?: string
  provider?: string
}

export type CaptchaRequest = {
  accountId: string
  provider: string
  /** 账号显示名，只用于标题 */
  name?: string
}

/** `solve()` 的业务回执：false 就是「请弹滑块」，这是 SDK 的升级开关 */
type CaptchaVerifyResult = {
  captchaResult?: boolean
  bizResult?: boolean
  continueVerification?: boolean
}

type CaptchaHelper = {
  solve?: (
    config: { sceneId?: string; prefix?: string; region?: string; protocol?: string },
    request: (param: string) => Promise<CaptchaVerifyResult> | CaptchaVerifyResult,
    signal: AbortSignal,
    options?: { protocol?: string; onPhase?: (phase: string) => void },
  ) => Promise<unknown>
  cancel?: () => void
}

type CaptchaWindow = Window & {
  wbAliyunCaptcha?: CaptchaHelper
}

/**
 * 只加载一次 `ui/aliyun-captcha.js`。正常桌面壳的 `index.html` 已经带了
 * 这个脚本；这里兜底处理它尚未就绪的时序，避免浮层刚好赶在脚本之前打开。
 */
let helperPromise: Promise<CaptchaHelper> | null = null

function loadHelper(): Promise<CaptchaHelper> {
  const existing = (window as CaptchaWindow).wbAliyunCaptcha
  if (existing?.solve) return Promise.resolve(existing)
  if (helperPromise) return helperPromise
  helperPromise = new Promise<CaptchaHelper>((resolve, reject) => {
    const script = document.createElement('script')
    script.src = new URL('aliyun-captcha.js', document.baseURI).href
    script.async = true
    script.addEventListener('load', () => {
      const api = (window as CaptchaWindow).wbAliyunCaptcha
      if (api?.solve) {
        resolve(api)
        return
      }
      helperPromise = null
      reject(new Error(t('验证组件未初始化，请稍后重试')))
    })
    script.addEventListener('error', () => {
      helperPromise = null
      reject(new Error(t('验证组件加载失败，请检查网络后重试')))
    })
    document.head.appendChild(script)
  })
  return helperPromise
}

/** 上游把「验证串不成立」回成 `captcha_invalid` / 1000201，这类才值得再弹一次滑块 */
function looksLikeCaptchaReject(message: string): boolean {
  return /captcha_invalid|captcha|验证码|验证/i.test(message)
}

type Phase = 'preparing' | 'ready' | 'submitting' | 'done' | 'error'

export function CheckinCaptchaDialog({ request, onClose }: {
  request: CaptchaRequest | null
  onClose: () => void
}): React.ReactElement | null {
  const [phase, setPhase] = React.useState<Phase>('preparing')
  const [task, setTask] = React.useState<CaptchaTask | null>(null)
  const [message, setMessage] = React.useState('')
  const [attempt, setAttempt] = React.useState(0)
  // 成功提示只留 2.4 秒就自己收起：领到了不需要用户再点一次「完成」，
  // 拖着不走反而挡住下一家账号的滑块。
  const closeRef = React.useRef(onClose)
  closeRef.current = onClose

  // 每次打开 / 重试都从 poll 开始：claim_token 可复用，验证串必须重新生成。
  React.useEffect(() => {
    if (!request) return
    let alive = true
    let dismiss = 0
    const controller = new AbortController()
    const scheduleDismiss = () => {
      window.clearTimeout(dismiss)
      dismiss = window.setTimeout(() => { if (alive) closeRef.current() }, 2400)
    }
    setPhase('preparing')
    setTask(null)
    setMessage('')
    void (async () => {
      try {
        // ① poll：向插件要一次领取登记
        const result = await bridgeApi().zcodeClaimVerification?.({
          action: 'poll',
          provider: request.provider,
          accountId: request.accountId,
        })
        if (!alive) return
        const payload = (result ?? {}) as { task?: CaptchaTask | null; alreadyClaimed?: boolean; message?: string }
        if (payload.alreadyClaimed) {
          setPhase('done')
          setMessage(payload.message || t('今日积分已入账，无需再验证'))
          void loadCenter(true)
          scheduleDismiss()
          return
        }
        const next = payload.task ?? null
        if (!next?.claimToken) {
          // 插件答「没有任务」= 这家还没接入这条通道，或今天确实不用验证
          setPhase('error')
          setMessage(t('该账号当前不需要验证，或暂不支持在此验证'))
          return
        }
        setTask(next)
        setPhase('ready')

        // ② 滑块：交给项目里已验证过的 AliyunCaptcha 流程
        const helper = await loadHelper()
        if (!alive) return
        if (!helper.solve) throw new Error(t('验证组件不可用，请稍后重试'))

        let rounds = 0
        let claimed = false
        let failure = ''

        /**
         * 业务回调：SDK 每解出一个验证串就调一次。
         *
         * 关键在返回值 —— `captchaResult: true` 等于告诉 SDK「这串能用，别再弹了」；
         * 上游判 `captcha_invalid` 时必须回 `false`，SDK 才会把无痕校验升级成
         * 真滑块。这正是官方客户端与 `zcode-claim-verification.js` 的做法。
         */
        const submitParam = async (param: string): Promise<CaptchaVerifyResult> => {
          rounds += 1
          if (alive) setPhase('submitting')
          try {
            const completed = await bridgeApi().zcodeClaimVerification?.({
              action: 'complete',
              provider: next.provider || request.provider,
              accountId: next.accountId || request.accountId,
              claimToken: next.claimToken,
              // SDK 给的就是 JSON 字符串，原样透传（上游要的正是字符串）
              captchaParam: param,
            }) as { result?: { success?: boolean; msg?: string; credit?: string }; message?: string } | null
            if (!alive) return { captchaResult: true, bizResult: true }
            const claim = completed?.result ?? {}
            if (claim.success) {
              claimed = true
              setPhase('done')
              setMessage(claim.msg || t('已领取'))
              void loadCenter(true)
              scheduleDismiss()
              return { captchaResult: true, bizResult: true }
            }
            failure = claim.msg || completed?.message || t('领取未完成')
          } catch (error) {
            if (!alive) return { captchaResult: true, bizResult: true }
            failure = errorMessage(error)
          }
          // 不是「串不成立」就没必要再滑：直接抛，让浮层显示真实原因
          if (rounds >= MAX_ROUNDS || !looksLikeCaptchaReject(failure)) throw new Error(failure || t('领取未完成'))
          if (alive) {
            setPhase('ready')
            setMessage(t('上游未通过自动校验，请手动完成滑块验证'))
          }
          return { captchaResult: false, bizResult: false, continueVerification: true }
        }

        await helper.solve(
          { sceneId: next.sceneId, prefix: next.prefix, region: next.region },
          submitParam,
          controller.signal,
          {
            protocol: 'v2',
            onPhase: value => {
              if (alive && value === 'verifying') setPhase('ready')
            },
          },
        )
        if (!alive) return
        // solve 正常返回但没有一单成功 = 用户把滑块关掉了（SDK 侧按取消收尾）
        if (!claimed) {
          setPhase('error')
          setMessage(failure || t('未完成验证，请重试'))
        }
      } catch (error) {
        if (!alive || controller.signal.aborted) return
        // 用户主动关掉滑块不算失败，允许直接再滑一次
        if ((error as { name?: string } | null)?.name === 'CaptchaCancelledError') {
          setPhase('ready')
          setMessage(t('已取消验证，可重新验证'))
          return
        }
        setPhase('error')
        setMessage(errorMessage(error))
      }
    })()
    return () => {
      alive = false
      window.clearTimeout(dismiss)
      controller.abort()
      ;(window as CaptchaWindow).wbAliyunCaptcha?.cancel?.()
    }
  }, [request, attempt])

  if (!request) return null

  const busy = phase === 'preparing' || phase === 'submitting'
  const title = request.name
    ? t('{name} · 领取验证', { name: request.name })
    : t('领取验证')

  return <div
    role='status'
    aria-live='polite'
    className='fixed right-4 bottom-4 z-40 flex w-[min(360px,calc(100vw-32px))] flex-col gap-2.5 rounded-lg border border-border bg-surface p-3.5 shadow-3'
  >
    <div className='flex items-center gap-2'>
      <span className='min-w-0 flex-1 truncate text-[13px] font-semibold'>{title}</span>
      {busy ? <Spinner className='size-3.5 shrink-0 text-muted-foreground' /> : null}
    </div>
    {task?.points
      ? <p className='text-[12.5px] text-muted-foreground'>{t('本次可领取 {points} 积分', { points: String(task.points) })}</p>
      : null}
    {phase === 'preparing'
      ? <p className='text-[12.5px] text-muted-foreground'>{t('正在向上游登记本次领取…')}</p>
      : null}
    {phase === 'ready' || phase === 'submitting'
      ? <p className='text-[12.5px] text-muted-foreground'>{t('请手动完成滑块验证，验证由上游服务端核验')}</p>
      : null}
    {message
      ? <p className={`break-words text-[12.5px] ${phase === 'error' ? 'text-destructive' : 'text-muted-foreground'}`}>{message}</p>
      : null}
    <div className='flex items-center justify-end gap-2'>
      {/* 组件加载不出来时给一条明确的出路：官方页面自己签，结果一样进账 */}
      {phase === 'error'
        ? <Button size='sm' variant='ghost' type='button' onClick={() => { void openExternal(FALLBACK_URL) }}>
            {t('去官网领取')}
          </Button>
        : null}
      {phase === 'ready' || phase === 'error'
        ? <Button size='sm' variant='ghost' type='button' onClick={() => setAttempt(value => value + 1)}>
            {t('重新验证')}
          </Button>
        : null}
      <Button size='sm' variant='outline' type='button' disabled={busy} onClick={onClose}>
        {phase === 'done' ? t('完成') : t('取消')}
      </Button>
    </div>
  </div>
}

/** 供签到结果调起的入口：插件报 `captcha` 时由 store 直接打开，无需用户点按钮。 */
export function useCaptchaDialog(): {
  request: CaptchaRequest | null
  open: (request: CaptchaRequest) => void
  close: () => void
} {
  const [request, setRequest] = React.useState<CaptchaRequest | null>(null)
  return {
    request,
    open: (next: CaptchaRequest) => setRequest(next),
    close: () => {
      setRequest(null)
      // 关掉浮层后刷新一次，让「需人工处理」按最新账单变成「已签」
      void loadCenter(true)
    },
  }
}
