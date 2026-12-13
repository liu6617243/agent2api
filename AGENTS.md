# AGENTS.md

> **涉及分支、发版、版本号的操作，一律按 Skill `release-flow` 执行：**
> **`.agents/skills/release-flow/SKILL.md`** —— 动手前先读它，细则一律以该文件为准，本文件只作入口指路。
>
> 覆盖范围：切分支 / 给 PR 选 base / 合并 PR / 回复 Issue、PR / 改版本号 / 写更新日志 /
> 打 tag / 挂 GitHub Release / 发 beta 预发布版 / 发版验收 / 排查发版失败。
>
> **涉及推代码后的 CI / 出包 / 交付自检，按 Skill `delivery-pipeline` 执行：**
> **`.agents/skills/delivery-pipeline/SKILL.md`** —— 交付三件套、闸门、状态查询、排错都在那里。
> 覆盖范围：推完代码 CI 跑没跑 / 安装包出没出 / artifact id 怎么拿 / workflow 触发面对不对。

## 两条红线（先问人，不得自行推进）

1. **发版**：改版本号、推 `main` / `beta`、打 tag、挂 Release 之前，先把版本号与「这次要发什么」讲清楚，等用户确认；**未经确认不得推任何分支或 tag** —— tag 一旦推出去就会触发构建、产出公开的安装包与镜像，收不回来。
2. **更新日志**：写好的日志（= 发布提交信息 = Release 正文）必须先给用户逐条过目；按反馈改完**再确认一次**才能提交。
3. **版本号跟随上游基线（当前基于 `3.5.0-beta.1`），不得自行 bump。**
   **规则是「我们的版本 = 我们基于的上游版本」，不是永久钉死某一个数字。**
   基于上游 3.5.0 改的，我们的版本就是 3.5.0；合并到上游 3.6.0 之后，版本跟着变成 3.6.0。
   判断依据只有一个：**`main-patched` 相对哪个上游 tag 重放/合并**，就去查那个 tag 的版本号。
   合并上游时**必须同步更新六处版本号**（见下方「六处版本号」），这是合并动作的一部分，
   **不算 bump**；只有「上游没动、我们自己把版本往前推」才是 bump，那种一律禁止。
   这个 fork 跟上游用同一个版本号，用户手动装包；「不 bump 更新器就认不出新版」是上游发布链路的语义，
   不是这里的目标。2026-11-21 曾因**在上游没动的前提下**擅自 bump 到 beta.2 / beta.3 被制止 ——
   被制止的是「脱离上游自行前进」，不是「跟随上游基线」。

其余细则（分支落脚点、署名与 AI 落款、六处版本号、正式版 / beta 完整流程、验收清单、已知坑与排查）见上述 Skill。

## 提交与交付（硬性操作纪律）

这一节写在这里而不是 `memory/` 里，是因为 **`AGENTS.md` 每轮都会进上下文，`memory/` 不会** —— 放在
`memory/` 的规则等于没写（已因此重复踩坑三次）。凡「必须每次都生效」的规矩一律写进本文件。

1. **「提交」= 本地 commit + 推送 + **出 Windows 安装包**，一步做完。**
   不要在 commit 后反问「要推吗 / 推哪个分支 / 要出包吗」，
   也不要在只推完代码就收工 —— **推完没有包 = 没交付完**。
   入口只有一条：`node scripts/deliver.mjs`（推代码 → 跑测试 → 等绿 → 出安装包）。
   仍然受上面两条红线约束（版本号 / tag / Release 前必须确认）。
2. **推送后不下载构建产物。** CI 绿了就是交付完成：**不要** `curl` exe / zip / 安装包到 `.workbuddy/dist/`
   或任何临时目录，也不要为了「校验」「验证一下」去下载。报「CI 绿 + run / artifact id」即可。
   只有用户**明确要产物文件**时才下。
3. **验证靠代码与数据库，不靠下载产物。** 要确认改动生效，读源码 / 读 `~/.agent2api/agent2api.db`
   里的实际数据，不要去拉构建出来的二进制。
4. **编译与构建的唯一权威是 GitHub Actions，本机不装 Rust 工具链。** 2026-11-21 起本机的
   Rust 工具链（`D:/rust-toolchain`、`~/.cargo`）与 cargo 缓存已全部卸载 —— 装它要下 700MB+、
   在沙箱里连 crate 都解不开（os error 5），装完照样跑不通 check，纯属浪费。
   **不要**再在本机装 cargo/rustc 来"提前验证编译"；借用检查（E0507 / E0382 / 生命周期）
   由 CI 的 `rust-tests` 兜底。`node scripts/deliver.mjs` 默认**不跑**本机编译闸；
   确实需要时显式加 `--local-rust-check`（前提是本机已有工具链）。

### 交付一条命令：`node scripts/deliver.mjs`

推 `main-patched` **不要裸 `git push`**（`.githooks/pre-push` 会拦下来并报错）。交付入口只有一条：

```bash
node scripts/deliver.mjs          # 推代码 + 跑测试 + 等绿 + 出安装包（= npm run deliver）
node scripts/deliver.mjs --no-push    # 已推过，只补跑链路
node scripts/deliver.mjs --no-build   # 只跑测试与产物同源，不出包
```

它做的整条链：

```
推 HEAD:main-patched（git push 走不通时自动改走 GitHub API 直推）
   ├─ 派发 rust-tests          ┐ 并行
   └─ 派发 frontend-artifacts  ┘
          ↓ 两个都绿才继续（任一失败 → 不派发出包，退出码 1）
     派发 build-windows → 打印安装包 artifact 文件名 / 大小 / id
```

- **两条推送通道，闸门都挂着**：`git push` 走 `.githooks/pre-push` 钩子；
  GitHub API 直推走 `scripts/push-local-commit.mjs` 自带的同名闸门。
  放行词表统一：`A2A_DELIVER=1`（交付链路自己调）/ `A2A_SKIP_BUILD=1`（人明确说这次不出包）。
  **不要绕过这两条通道自己写推送脚本** —— 2026-11-26 就是靠一条躺在
  `.workbuddy/tmp/`（被 gitignore）里的脚本推的代码，绕过了全部闸门，
  结果 CI 没跑、安装包没出。凡「推完代码忘了出包」，先查这条推送路径有没有闸门。
- **为什么用派发而不是 push 触发**：三个工作流的 `push.branches` 写的是上游分支名
  `[main, beta]` / `[v3.3.0-beta.3]`，在本 fork（干活分支 `main-patched`）**从来不会因 push 自动跑**。
  治本是补触发面，但本机凭据是 classic PAT、scope 只有 `public_repo`，写 `.github/workflows/**`
  被 GitHub 拒（`without workflow scope`）。`public_repo` 够调 `workflow_dispatch`，所以走派发这条路 ——
  零新权限、当场可用。
- **触发面补丁已备好**：`.github/workflows/{rust-tests,frontend-artifacts,build-windows}.yml` 的改动在
  本地，等凭据补上 `workflow` scope 后跑 `node scripts/push-workflows.mjs --all` 写上去；
  那之后连派发这一步都不需要，本脚本仍可当闸门用。
- **闸门**：`build-windows` 的 `gate` job 跑 `scripts/ci-gate.mjs`，等前两道闸门对**同一个提交**都变绿
  才放行；任一失败则本条直接失败、**不产出 artifact**（该 job 随触发面补丁一起上线，派发路径的闸门由
  `deliver.mjs` 自己等）。
- **只看状态**：`node scripts/ci-watch.mjs`（`--wait` / `--artifact` / `--gate`）。

⚠️ **不要再出现「代码改完了但没出安装包」**。2026-11-20 之前，本 fork 的工作流 push 触发面写的是
`[main, beta]`（上游分支名），而实际干活的分支是 `main-patched` —— 于是三个流水线**从来不会因为 push 自动跑**，
历史上每个 run 都是手动 `workflow_dispatch`，每次都要用户提醒才想起出包。现在这条路已经堵死：
裸推会被钩子拦下，唯一入口会顺手把包出完。

## 读文件纪律：禁止整篇重读（2026-11-27 因「跑三分钟就断」立此条）

**症状**：一个下午内会话被压缩十几次，每次都是「改到一半就断」，用户反复问「怎么又停了」。

**根因不是服务端掐断，是我自己的读法把上下文撑爆了。** 实测本仓这批文件并不大：

| 文件 | 行数 | 体积 | 整篇读一次的 token |
|---|---:|---:|---:|
| `skills-hub-tab-dashboard.tsx` | 613 | 27 KB | ≈ 8 K |
| `page-skills-hub.css` | 1550 | 44 KB | ≈ 13 K |
| `skills-hub-tab-dedup.tsx` | 410 | 19 KB | ≈ 6 K |
| `skills-hub-api.ts` | 420 | 14 KB | ≈ 4 K |

一轮里把 `dashboard.tsx` 整篇读 10 次 = 80 K token，加上别的文件就过线了。**同一份内容读第二遍，收益是零，成本是满额。**

### 硬性做法（违反即为返工）

1. **一个文件在一轮任务里，整篇 `Read` 最多一次。** 之后一律 `grep -n` 定位行号 → `sed -n 'A,Bp'` 只读那 20~40 行。
2. **改之前先把「所有要改的锚点」一次 grep 出来**，一次性读完所有片段，再开始编辑；不要「读一段 → 改一处 → 再读一段」。
3. **编辑后用 `grep -c` / `sed -n` 做定点验证**，不要为了「确认改对了」把整篇再读一遍。
4. **大文件（>500 行）禁止整篇读**，`page-skills-hub.css` 这种一律按类名 grep。
5. **同一信息不重复求证**：接口签名、类型定义、组件 props 读一次就记住，不要每次改动前都重新确认一遍。
6. 上下文已经很长时，**先写文件再继续**（`Edit` 落盘即生效），不要把「等全部想清楚再写」拖到被压缩之后。

> 判据：如果这一轮我 `Read` 同一个文件的次数 > 1，或 `Read` 了 >500 行的文件，就是违反本条。

## 排障纪律：先看真机，再读代码（2026-11-21 因浪费用户 5 小时立此条）

**用户报「页面打不开 / 按钮没反应 / 界面不对」时，第一动作是看真机，不是读代码。**

本机软件就在跑，进程和窗口都能直接拿到：

```bash
# 1) 找到正在运行的软件主窗口（不要猜进程名）
powershell -NoProfile -Command "Get-Process | Where-Object { \$_.MainWindowHandle -ne 0 } | Select-Object Id, ProcessName, MainWindowTitle"
# 2) 截这个窗口的真实画面（Python + PIL，本机已验证可用）
python - <<'PY'
import ctypes, ctypes.wintypes as wt, time
from PIL import ImageGrab
u = ctypes.windll.user32
CB = ctypes.WINFUNCTYPE(ctypes.c_bool, wt.HWND, wt.LPARAM)
found = []
def cb(h, _):
    n = u.GetWindowTextLengthW(h)
    if n:
        b = ctypes.create_unicode_buffer(n + 1); u.GetWindowTextW(h, b, n + 1)
        if "Agent2API" in b.value: found.append(h)
    return True
u.EnumWindows(CB(cb), 0)
h = found[0]; u.ShowWindow(h, 9); u.SetForegroundWindow(h); time.sleep(0.8)
r = wt.RECT(); u.GetWindowRect(h, ctypes.byref(r))
ImageGrab.grab(bbox=(r.left, r.top, r.right, r.bottom), all_screens=True).save(r".workbuddy/tmp/live.png")
PY
```

**禁止的做法（已犯过的错）**：自己 `python -m http.server` 起静态页、用浏览器直连
`127.0.0.1:3065` 测接口 —— 那既不是用户看到的界面（没有面板会话、没有桌面壳的 60 秒超时），
还会因为 401/404 把排查方向带偏。**用户说的「打不开」发生在桌面壳里，就必须在桌面壳里复现。**

**顺序固定为**：真机截图 / 真机日志 → 定位到具体文案或请求 → 再回代码找那一条字符串的出处。
反过来的顺序（先读代码猜、猜完编个场景验证）已经浪费过用户一整个上午，代价是 5 小时。

## 反代提供商问题排查

收到反代提供商相关的问题反馈时，**优先使用网络搜索查找已有解决方案**，重点参考同类项目的 Issue、PR、修复记录和适配实现，了解其他项目是否遇到过相同问题、如何解决。**不要默认从零自行排查**：先核对已有方案与本项目的适用性，优先借鉴可靠的解决思路；未找到可靠方案、现有方案不适用或仍有未解决的问题时，再开展针对性的本地排查。

## 本地开发与冒烟测试隔离

在本机拉起 `agent2api-server`、桌面端开发实例或任何需要启动网关的冒烟测试时，**严禁直接使用默认数据目录（`~/.agent2api`）和默认端口（`3065`）**，必须通过环境变量完全隔离：

- **`AGENT2API_PROXY_HOME`**：必须指向本次测试专用的空临时目录（用完即删），**绝不可**指向或默认落到 `~/.agent2api`。
- **`AGENT2API_PROXY_PORT`**：必须指定未占用的临时端口（如 `13065`），避开正式版默认的 `3065`。
- **`AGENT2API_HOST`**：拉起 `agent2api-server` 时显式设为 `127.0.0.1`，避免默认监听 `0.0.0.0` 对外暴露；纯本机临时接口验证若需跳过鉴权，仅在已隔离临时目录且绑定 `127.0.0.1` 时再配合 `AGENT2API_ALLOW_NO_KEY=1`。

**原因**：开发机通常会常驻运行正式版 Agent2API 桌面客户端（占用 `~/.agent2api` 与 `3065` 端口）。若不隔离直接启动调试版网关，不仅会与正式版并发读写同一份 `agent2api.db` 和插件注册表文件，还会在启动阶段先拉起插件、紧接着因端口冲突退出并强行中止加载中的插件，把大量 `Wasm 插件已关闭` / `插件启动失败` 等假报错直接写进正式版日志库，污染正式环境并误导排查。

测试结束后务必停止临时拉起的进程并清理临时目录，不要遗留后台进程或临时文件。

## 提交与推送前检查

每次向 `beta` 提交并推送代码前，必须执行以下轻量检查，防止测试编译失败、旧测试回归或前端产物失配流入 CI：

1. **后端改动必过测试编译与相关单测**：
   - 只要改动了 `desktop-tauri/src-tauri/server/` 下的代码，提交前必须先运行测试编译检查（`cargo test --manifest-path desktop-tauri/src-tauri/Cargo.toml -p agent2api-server --no-run`），确保所有测试代码无字段缺失或签名不匹配；
   - 运行本次改动涉及模块的单元测试；若修改了公共结构体、数据库表结构、SQL 列顺序或接口字段，必须同步更新并验证对应的旧测试。
2. **工作区隔离，禁止混装打包**：
   - 提交前先运行 `git status --short` 清点工作区。若存在不属于本次任务的未提交改动（尤其是前端源码），**不得直接带入前端产物重建与提交**，应先与用户确认拆分或先独立处理，避免未提交代码被 `pre-commit` 编入 `desktop-tauri/ui/` 导致 CI 的 `frontend-artifacts` 校验失败。
3. **推送后核对 CI 状态**：
   - 推上 `beta` 后及时确认 `rust-tests` 与 `frontend-artifacts` 结果，发现失败优先就地修复，避免红灯累积到后续提交。

## 文档落点

安装 / 部署 / 升级 / 排错说明只在 `docs/install.md`（另有 5 份译文 `docs/install.{en,zh-Hant,ja,ko,pt-BR}.md`，六份一一对应）里维护；各语言 README 只留「快速开始」速查表 + 一个指向安装文档的链接，**不要再把安装细节写回 README**。产物名、端口、环境变量、安装脚本参数有改动时，六份一起改。

**README 语言落点：根 `README.md` 是英文**（GitHub 默认展示），简体中文在 `docs/README.zh-CN.md`，其余四份为 `docs/README.{zh-Hant,ja,ko,pt-BR}.md`。中文仍是文案源语言，改支持矩阵等内容时六份同步，别把中文写回根目录。

## 插件协议变更联动更新

凡是对三类插件（**提供商插件（Agent / 网页）**、**定时任务插件**、**用量采集插件**）的协议、清单字段（`pack.json` / `wasm.json` / `@agent2api-task-plugin`）、宿主能力（`requires` / `origins` / `allowed_roots` / `ctx`）、SDK 契约、体积/资源上限或第三方分发收录规则（`#agent2api-plugin` / 自定义插件源 `schemaVersion`）做了调整，**必须同步更新以下四处，不得只改代码不改文档与 Skill**：

1. **软件内置「Agent2API插件制作」Skill**：同步更新 `desktop-tauri/src-tauri/server/src/server/core/tool_services/plugin_builder_assets/` 下的 `SKILL.md` 及对应 `references/{provider,task,collector}-plugin.md`，并递增 `plugin_builder_skill.rs` 中的 `PLUGIN_BUILDER_SKILL_VERSION`，方便用户在「MCP & Skills」中一键更新覆盖旧版 Skill。
2. **主项目 `docs/` 开发文档**：同步更新 `docs/plugin-development.md` 及对应类型的 `docs/{provider,task,collector}-plugins.md`。
3. **对应插件仓库 `docs/` 开发文档**：同步更新 `plugin/Agent2Providers/docs/`、`plugin/Agent2WebProviders/docs/`、`plugin/Agent2TaskPlugins/docs/`、`plugin/Agent2LocalCollectors/docs/` 下受影响的中英文文档。
4. **官网开发文档页（`Agent2API-Website`）**：同步更新 `/plugin-docs` 页面（`src/site/plugin-docs-content.ts` 模板与 `src/i18n/plugin-docs/` 六语内容）。

**必须写明变更内容与迁移影响**：每次协议调整，都要在对应文档与 Skill 中明确记录「**变更了什么**、**从哪个版本起生效**、**是否兼容旧插件以及旧插件需要如何修改**」，并在提交/发布说明中体现，避免第三方开发者继续按旧协议开发或已有插件无提示失效。

## 原型图必须使用项目组件库

制作界面原型图时，**必须直接使用本项目私有组件库 `@ui`（`desktop-tauri/ui-kit/src`）与既有样式令牌**（`desktop-tauri/ui-kit/styles/globals.css`、`aliases.css`、`shell.css` 及目标页面 CSS），严禁手写脱离项目风格的静态 HTML/CSS 另起炉灶或引入其他第三方组件库。

- **源码与产物落点**：原型源码放在 `desktop-tauri/ui-islands/prototype/`（不参与正式发版构建，不得混入 `desktop-tauri/ui/islands/`），通过独立构建脚本打包成单文件可离线打开的 HTML 预览稿输出至 `prototypes/<名称>-preview.html`（参考 `routing-priority-build.mjs`）。
- **保持真实软件一致性**：1:1 沿用目标页面的真实侧栏、画布结构和深浅色主题切换，图标优先复用 `desktop-tauri/ui/icons.js`；使用 `Select` 时需为 `SelectValue` 显式传入当前选项的展示文案。
- **纯前端隔离运行**：原型只使用模拟数据演示交互流程，不得连接或修改真实账号、数据库与生产配置。
