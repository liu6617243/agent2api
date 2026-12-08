#!/usr/bin/env node
// Rust 测试「时钟取两次」预检：拦住会随机红的时长断言。
//
// ── 为什么需要这道闸 ────────────────────────────────────────────
// 2026-11-29：`rust-tests` 的 windows job 红了
//
//   provider_loop::local_failure::
//     a_quota_refusal_reaches_the_client_as_429_with_the_wait_it_knows
//   assertion `left == right` failed
//     left: Some(90)
//    right: Some(89)
//
// 根因不是「Windows 环境不稳」，是**时钟取了两次**：
//
//   fn quota_refusal_error(..., reset_at: i64, is_quota: bool) -> GatewayError {
//       let seconds = (reset_at - logging::now_ms()) / 1000;   // ← 内部取一次
//   }
//
//   let now = logging::now_ms();                               // ← 测试又取一次
//   let error = quota_refusal_error("配额拒绝".to_string(), now + 90_000, true);
//   assert_eq!(Some(90), error.retry_after_secs);              // ← 精确到秒
//
// 两次采样之间跨 1ms，`(90_000 - 1) / 1000` 就是 89。快机器上同毫秒所以绿，
// 慢一点就红 —— 同一个提交，§86 那轮绿、§87 这轮红。
//
// ── 为什么不能靠重跑解决 ────────────────────────────────────────
// 重跑只是把「这次恰好跨了毫秒」换成「下次恰好没跨」。一个会随机红的闸门
// 等于没有闸门：它要么在关键时候红掉真实交付，要么被当噪声忽略。
// 唯一正确的处置是**把时刻变成可控入参**（生产函数加 `now_ms` 参数）。
//
// ── 判据（宁漏不误）────────────────────────────────────────────
// 只报这一种形态：**同一个测试函数里**
//   ① 取了时钟（`now_ms()` / `SystemTime::now()` / `Instant::now()`），
//   ② 断言的左/右是**字面量数字**（`Some(90)`、`90`、`Some(0)` 这类），
//   ③ 而被断言的对象名字里带时间单位（`secs` / `ms` / `_at` / `duration` /
//      `elapsed` / `expire` / `ttl`）。
//
// 三条同时成立 = 「这个数字是算出来的时长，而算它用到了时钟」→ 时钟取两次
// 就可能对不上 → 报。
//
// 明确放过：
//   * 断言右值是 `None` / `Some(None)` 之类**不含数字字面量**的 —— 那与
//     「秒数算得准不准」无关（有没有带 `Retry-After` 是另一回事）。
//   * 单调比较（`assert!(x > now_ms())`）—— 那本来就该随时间变化。
//   * 断言里不出现时间单位字样（`status_code`、`file_count` 之类）。
//
// ── 为什么这是「机制层」而不是「注释」──────────────────────────
// 按项目铁律：靠模型自觉的规矩都会退化成注释，写在 memory/ 里等于没写。
// 这道闸挂在 pre-commit 上 —— 不跑就交不上去，没有选择权。

import { readFileSync, readdirSync, statSync } from 'node:fs'
import path from 'node:path'
import process from 'node:process'
import { fileURLToPath } from 'node:url'

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..')
const scanRoots = [
  path.join(root, 'desktop-tauri', 'src-tauri', 'server', 'src'),
  path.join(root, 'desktop-tauri', 'src-tauri', 'src'),
]

// 取时钟的调用形态。
const CLOCK_RE = /\b(?:now_ms\s*\(\s*\)|SystemTime::now\s*\(\s*\)|Instant::now\s*\(\s*\))/

// 时间单位词：出现在被断言对象的标识符里，就说明这个数字是时长/时刻。
// ⚠ `ms` 必须有词首边界（`^` 或 `_`）—— 否则 `items.len()` 结尾的 "ms" 会被当成
//   毫秒单位，把「数组长度 == 1」误报成 flaky（2026-12-04 beta.3 合并实测）。
// ⚠ 不要放 `wait` —— `max_rpm_wait_seconds` 之类是**配置量**（读 `rpmWaitSeconds`），
//   与时钟无关；上游 v3.6.4 的 `rpm_limited_account_reports_earliest_release_and_wait_budget`
//   因 `wait` 被误报（2026-12-08 实测）。真正「时刻差」的单位是 secs/elapsed/_at/expire/ttl。
const UNIT_RE = /(?:secs|sec\b|(?:^|_)ms\b|_at\b|duration|elapsed|expire|ttl|millis)/i

// 含数字字面量的断言形态：
//   assert_eq!(Some(90), x)   assert_eq!(90, x)
//   assert_eq!(x, Some(90))   assert_eq!(x, 90)
//   assert!(x == Some(90))
// 只认「字面量数字」——None / true / 变量一律放过。
const LITERAL_NUM_RE = /^\s*(?:Some\s*\(\s*)?-?\d+(?:\.\d+)?\s*\)?\s*$/

function collectFiles(dir, acc) {
  let entries
  try {
    entries = readdirSync(dir)
  } catch {
    return acc
  }
  for (const name of entries) {
    const full = path.join(dir, name)
    let info
    try {
      info = statSync(full)
    } catch {
      continue
    }
    if (info.isDirectory()) {
      if (name === 'target' || name === 'node_modules') continue
      collectFiles(full, acc)
    } else if (name.endsWith('.rs')) {
      acc.push(full)
    }
  }
  return acc
}

/** 找出所有 `#[test]` 函数体（按大括号配平切出函数体文本）。 */
function testBodies(src) {
  const bodies = []
  const re = /#\[(?:test|cfg\(test\))\]/g
  let hit
  while ((hit = re.exec(src)) !== null) {
    // 从属性之后找 `fn` 声明，再找它的大括号
    const fnAt = src.indexOf('fn ', hit.index)
    if (fnAt === -1 || fnAt - hit.index > 400) continue
    const braceAt = src.indexOf('{', fnAt)
    if (braceAt === -1) continue
    let depth = 0
    let end = -1
    for (let i = braceAt; i < src.length; i += 1) {
      const c = src[i]
      if (c === '{') depth += 1
      else if (c === '}') {
        depth -= 1
        if (depth === 0) { end = i; break }
      }
    }
    if (end === -1) continue
    const nameMatch = /fn\s+([A-Za-z_]\w*)/.exec(src.slice(fnAt, fnAt + 200))
    bodies.push({
      name: nameMatch ? nameMatch[1] : '(匿名)',
      text: src.slice(braceAt, end + 1),
      at: hit.index,
    })
    re.lastIndex = end
  }
  return bodies
}

/** 在一段文本里找出所有断言及其两个操作数。 */
function assertions(text) {
  const out = []
  const patterns = [
    /assert_eq!\s*\(/g,
    /assert_ne!\s*\(/g,
    /assert!\s*\(/g,
  ]
  for (const re of patterns) {
    let hit
    while ((hit = re.exec(text)) !== null) {
      const open = hit.index + hit[0].length - 1
      let depth = 0
      let end = -1
      for (let i = open; i < text.length; i += 1) {
        const c = text[i]
        if (c === '(') depth += 1
        else if (c === ')') {
          depth -= 1
          if (depth === 0) { end = i; break }
        }
      }
      if (end === -1) continue
      const inner = text.slice(open + 1, end)
      out.push(inner)
      re.lastIndex = end
    }
  }
  return out
}

/** 按顶层逗号切分实参（忽略括号/泛型内部）。 */
function splitArgs(inner) {
  const parts = []
  let depth = 0
  let angle = 0
  let start = 0
  for (let i = 0; i < inner.length; i += 1) {
    const c = inner[i]
    if (c === '(' || c === '[' || c === '{') depth += 1
    else if (c === ')' || c === ']' || c === '}') depth -= 1
    else if (c === '<') angle += 1
    else if (c === '>' && angle > 0) angle -= 1
    else if (c === ',' && depth === 0 && angle === 0) {
      parts.push(inner.slice(start, i))
      start = i + 1
    }
  }
  if (start < inner.length) parts.push(inner.slice(start))
  return parts.map(s => s.trim()).filter(Boolean)
}

const files = scanRoots.flatMap(dir => collectFiles(dir, []))
if (!files.length) {
  console.error('precheck:flaky-clock 找不到 Rust 源码，检查脚本里的 scanRoots。')
  process.exit(1)
}

const problems = []
for (const file of files) {
  const src = readFileSync(file, 'utf8')
  const rel = path.relative(root, file).split(path.sep).join('/')
  for (const body of testBodies(src)) {
    // ① 这个测试函数里取过时钟吗？
    if (!CLOCK_RE.test(body.text)) continue
    for (const inner of assertions(body.text)) {
      const args = splitArgs(inner)
      if (args.length < 2) continue
      const [left, right] = args
      // ② 有一边是纯数字字面量（含 Some(90) / Some(-1) 这种包一层的）
      const leftIsNum = LITERAL_NUM_RE.test(left)
      const rightIsNum = LITERAL_NUM_RE.test(right)
      if (!leftIsNum && !rightIsNum) continue
      // ③ 另一边是「带时间单位的标识符」
      const other = leftIsNum ? right : left
      const identifiers = other.match(/[A-Za-z_]\w*/g) || []
      const unitHit = identifiers.find(id => UNIT_RE.test(id))
      if (!unitHit) continue
      // 被断言的那一侧还得真的像「字段/属性」而不是普通局部变量
      if (!/[._]/.test(other)) continue
      const line = src.slice(0, body.at).split('\n').length
      problems.push({
        file: rel,
        line,
        test: body.name,
        literal: leftIsNum ? left : right,
        target: other,
        unit: unitHit,
      })
    }
  }
}

if (!problems.length) {
  console.log(
    `precheck:flaky-clock OK — ${files.length} 个文件，没有「对时钟算出的时长做字面量等值断言」。`,
  )
  process.exit(0)
}

for (const p of problems) {
  console.error(
    `✗ ${p.file}:${p.line} — 测试 \`${p.test}\` 把 ${p.target}（${p.unit}）与字面量 ${p.literal} 做等值断言`,
  )
  console.error(
    `    该测试函数里取过时钟，而被断言的值是「时刻之差」—— 两次取样跨 1ms 就会对不上。`,
  )
  console.error(
    `    修法：把时刻变成可控入参（生产函数加 \`now_ms\` 参数，测试传常量），不要放宽断言成区间。`,
  )
}
console.error(
  `\nprecheck:flaky-clock 失败：${problems.length} 处「时钟取两次」形态的断言。`,
)
console.error(
  '这类用例会在快机器上绿、慢机器上红，表现为 CI 随机红 —— 重跑压不住，必须把时刻固定住。',
)
process.exit(1)
