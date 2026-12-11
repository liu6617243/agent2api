import * as React from 'react'
import { Button, Dialog, DialogBody, DialogContent, DialogFooter, DialogHeader, DialogTitle, Spinner } from '@ui'
import { bridgeApi, errorMessage, loadCenter } from './checkin-store'
import { openExternal } from './update-shared'
import { t } from '../i18n'

/**
 * 领取验证弹窗：把上游要求的「人机验证」搬进签到中心。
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
 * ── 三步链路（与官方顺序一致）─────────────────────────────
 *   poll     → 插件调 `daily-claim/prepare` 拿 `claim_token`，连同
 *              `sceneId` / `prefix` / `region` 一起下发（`claim.verification.poll`）
 *   滑块     → 复用 `ui/aliyun-captcha.js` 的 `requestToken`：它会等 SDK 的
 *              `getInstance` 回调、预热后再点绑定按钮，避免「SDK 还没挂好
 *              就点」拿到空验证串（实测会回 `captcha_invalid`）
 *   complete → 带着 `claimToken` + `captchaParam` 回插件兑奖
 *              （`claim.verification.complete` → `POST points/v2/daily-claim`）
 *
 * 令牌由本组件暂存在内存里、随 complete 原样带回：插件侧不落盘，
 * 也就不存在「令牌早过期了界面还以为有效」的状态残留。
 */

/** 兜底：阿里云组件初始化失败时，给用户一条明确的出路（官方页面自己签）。 */
const FALLBACK_URL = 'https://xiaohuanxiong.com/work/home'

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

type CaptchaHelper = {
  requestToken?: (
    config: { sceneId?: string; prefix?: string; region?: string; protocol?: string },
    signal: AbortSignal,
    options?: { protocol?: string; onPhase?: (phase: string) => void },
  ) => Promise<{ param?: string } | null | undefined>
  cancel?: () => void
}

type CaptchaWindow = Window & {
  wbAliyunCaptcha?: CaptchaHelper
}

/**
 * 只加载一次 `ui/aliyun-captcha.js`。正常桌面壳的 `index.html` 已经带了
 * 这个脚本；这里兜底处理它尚未就绪的时序，避免弹窗刚好赶在脚本之前打开。
 */
let helperPromise: Promise<CaptchaHelper> | null = null

function loadHelper(): Promise<CaptchaHelper> {
  const existing = (window as CaptchaWindow).wbAliyunCaptcha
  if (existing?.requestToken) return Promise.resolve(existing)
  if (helperPromise) return helperPromise
  helperPromise = new Promise<CaptchaHelper>((resolve, reject) => {
    const script = document.createElement('script')
    script.src = new URL('aliyun-captcha.js', document.baseURI).href
    script.async = true
    script.addEventListener('load', () => {
      const api = (window as CaptchaWindow).wbAliyunCaptcha
      if (api?.requestToken) {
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

type Phase = 'preparing' | 'ready' | 'submitting' | 'done' | 'error'

export function CheckinCaptchaDialog({ request, onClose }: {
  request: CaptchaRequest | null
  onClose: () => void
}): React.ReactElement | null {
  const [phase, setPhase] = React.useState<Phase>('preparing')
  const [task, setTask] = React.useState<CaptchaTask | null>(null)
  const [message, setMessage] = React.useState('')
  const [attempt, setAttempt] = React.useState(0)

  // 每次打开 / 重试都从 poll 开始：claim_token 可复用，验证串必须重新生成。
  React.useEffect(() => {
    if (!request) return
    let alive = true
    const controller = new AbortController()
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

        // ② 滑块：交给项目里已验证过的 AliyunCaptcha 流程。
        // 它会等 `getInstance` 回调 + 预热 2.1 秒再点触发按钮；直接初始化后
        // 立刻 click 会在 SDK 尚未绑定按钮时拿到空串，complete 必回 captcha_invalid。
        const helper = await loadHelper()
        if (!alive) return
        if (!helper.requestToken) throw new Error(t('验证组件不可用，请稍后重试'))
        const token = await helper.requestToken(
          {
            sceneId: next.sceneId,
            prefix: next.prefix,
            region: next.region,
            protocol: 'v2',
          },
          controller.signal,
          {
            protocol: 'v2',
            onPhase: value => {
              if (alive && value === 'verifying') setPhase('ready')
            },
          },
        )
        if (!alive) return
        const param = token?.param
        if (!param) throw new Error(t('未拿到验证结果，请重试'))

        // ③ complete：把 SDK 给的验证串原样交给插件兑奖
        setPhase('submitting')
        const completed = await bridgeApi().zcodeClaimVerification?.({
          action: 'complete',
          provider: next.provider || request.provider,
          accountId: next.accountId || request.accountId,
          claimToken: next.claimToken,
          // SDK 给的就是 JSON 字符串，原样透传（上游要的正是字符串）
          captchaParam: param,
        }) as { result?: { success?: boolean; msg?: string; credit?: string }; message?: string } | null
        if (!alive) return
        const claim = completed?.result ?? {}
        if (claim.success) {
          setPhase('done')
          setMessage(claim.msg || t('已领取'))
          void loadCenter(true)
          return
        }
        setPhase('error')
        setMessage(claim.msg || completed?.message || t('领取未完成'))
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
      controller.abort()
      ;(window as CaptchaWindow).wbAliyunCaptcha?.cancel?.()
    }
  }, [request, attempt])

  if (!request) return null

  const busy = phase === 'preparing' || phase === 'submitting'
  const title = request.name
    ? t('{name} · 领取验证', { name: request.name })
    : t('领取验证')

  return <Dialog open onOpenChange={open => { if (!open) onClose() }}>
    <DialogContent className='w-[min(420px,calc(100vw-40px))]'>
      <DialogHeader>
        <DialogTitle>{title}</DialogTitle>
      </DialogHeader>
      <DialogBody className='space-y-3'>
        {phase === 'preparing'
          ? <div className='flex items-center gap-2 text-[12.5px] text-muted-foreground'>
              <Spinner className='size-4 shrink-0' />{t('正在向上游登记本次领取…')}
            </div>
          : null}
        {task?.points
          ? <p className='text-[12.5px] text-muted-foreground'>{t('本次可领取 {points} 积分', { points: String(task.points) })}</p>
          : null}
        {phase === 'ready' || phase === 'submitting'
          ? <p className='text-[12.5px] text-muted-foreground'>{t('请手动完成滑块验证，验证由上游服务端核验')}</p>
          : null}
        {message
          ? <p className={`break-words text-[12.5px] ${phase === 'error' ? 'text-destructive' : 'text-muted-foreground'}`}>{message}</p>
          : null}
        {phase === 'submitting'
          ? <div className='flex items-center gap-2 text-[12.5px] text-muted-foreground'>
              <Spinner className='size-4 shrink-0' />{t('正在提交验证结果…')}
            </div>
          : null}
      </DialogBody>
      <DialogFooter>
        {phase === 'ready' || phase === 'error'
          ? <Button size='sm' variant='ghost' type='button' onClick={() => setAttempt(value => value + 1)}>
              {t('重新验证')}
            </Button>
          : null}
        {/* 组件加载不出来时给一条明确的出路：官方页面自己签，结果一样进账 */}
        {phase === 'error'
          ? <Button size='sm' variant='ghost' type='button' onClick={() => { void openExternal(FALLBACK_URL) }}>
              {t('去官网领取')}
            </Button>
          : null}
        <Button size='sm' variant='outline' type='button' disabled={busy} onClick={onClose}>
          {phase === 'done' ? t('完成') : t('取消')}
        </Button>
      </DialogFooter>
    </DialogContent>
  </Dialog>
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
      // 关掉弹窗后刷新一次，让「需人工处理」按最新账单变成「已签」
      void loadCenter(true)
    },
  }
}
