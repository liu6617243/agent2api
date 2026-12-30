use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::{files, ClientDef, CLIENTS};

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Preferences {
    paths: std::collections::BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    install_dirs: std::collections::BTreeMap<String, String>,
}

fn preferences_file() -> PathBuf {
    crate::paths::config_dir().join("agent-paths.json")
}

pub fn load_preferences() -> Result<Preferences, String> {
    let Some(bytes) = files::read(&preferences_file())? else {
        return Ok(Preferences::default());
    };
    serde_json::from_slice(&bytes)
        .map_err(|error| format!("配置路径偏好无法读取，拒绝覆盖: {error}"))
}

#[allow(dead_code)]
pub fn path_override(id: &str) -> Option<String> {
    load_preferences().ok()?.paths.remove(id)
}

pub fn install_dir_override(id: &str) -> Option<String> {
    load_preferences().ok()?.install_dirs.remove(id)
}

pub fn save_override(def: &ClientDef, raw: &str) -> Result<(), String> {
    save_override_with_install_dir(def, raw, None)
}

pub fn save_override_with_install_dir(
    def: &ClientDef,
    raw: &str,
    raw_install_dir: Option<&str>,
) -> Result<(), String> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = LOCK.lock().map_err(|_| "配置路径锁不可用")?;
    let mut preferences = load_preferences()?;
    let raw = raw.trim();
    if raw.is_empty() {
        preferences.paths.remove(def.id);
    } else {
        let path = expand(raw)?;
        if !path.is_absolute() || path.is_dir() {
            return Err("配置路径必须是绝对文件路径，不能是目录".into());
        }
        let valid_name = match def.id {
            "codex" | "kimi-code" => path.file_name().is_some_and(|name| name == "config.toml"),
            "workbuddy" => path.file_name().is_some_and(|name| name == "models.json"),
            "cline" => path
                .file_name()
                .is_some_and(|name| name == "providers.json"),
            "zcode" => path
                .file_name()
                .is_some_and(|name| name == "provider_config.json"),
            "crush" => path.file_name().is_some_and(|name| name == "crush.json"),
            "dsh" => super::dsh_paths::validate_path(&path),
            "hermes" => super::hermes_paths::validate_path(&path),
            "cursor-cli" => path
                .file_name()
                .is_some_and(|name| name == "cli-config.json"),
            "opencode" => path.file_name().is_some_and(|name| {
                name == "opencode.json" || name == "opencode.jsonc" || name == "config.json"
            }),
            "vscode-copilot" => path
                .file_name()
                .is_some_and(|name| name == "chatLanguageModels.json"),
            "antigravity" => path.file_name().is_some_and(|name| {
                name == "config.json" || name == "mcp_config.json" || name == "settings.json"
            }),
            "claude-desktop" => super::claude_desktop_paths::validate_override_path(&path),
            _ => path.file_name().is_some_and(|name| name == "settings.json"),
        };
        if !valid_name {
            if def.id == "dsh"
                && path.file_name().and_then(|name| name.to_str()).is_some_and(
                    |name| {
                        matches!(
                            name,
                            "desktop-next.cordis.patch.json" | "desktop-next.runtime.patch.json"
                        )
                    },
                )
            {
                return Err(
                    "DSH NEXT 的 desktop-next.*.patch.json 会在启动时自动重写，请选择同目录的 cordis.patch.yml"
                        .into(),
                );
            }
            return Err("文件名与这个客户端的配置文件不匹配".into());
        }
        preferences
            .paths
            .insert(def.id.into(), path.display().to_string());
    }
    if def.id == "dsh" {
        if let Some(raw_dir) = raw_install_dir {
            let trimmed = raw_dir.trim();
            if trimmed.is_empty() {
                preferences.install_dirs.remove(def.id);
            } else {
                let dir = expand(trimmed)?;
                if !dir.is_absolute() || !dir.exists() {
                    return Err("DSH 安装目录必须是存在的绝对路径".into());
                }
                if super::dsh_installation::desktop_at(&dir).is_none() {
                    return Err(
                        "所选目录中未找到 DeepSeek Harness 安装文件，请选择 DSH 安装目录（包含 resources 文件夹）"
                            .into(),
                    );
                }
                preferences
                    .install_dirs
                    .insert(def.id.into(), dir.display().to_string());
            }
        }
    }
    let text =
        serde_json::to_vec_pretty(&preferences).map_err(|e| format!("保存配置路径失败: {e}"))?;
    files::write_atomic(&preferences_file(), &text)?;
    // 路径偏好变了，三个缓存都过期了：
    //   · detect_cache / shallow_cache —— 探测结论与浅路径（`forget_detection`）
    //   · binary_index —— PATH 上的可执行文件索引（`invalidate_caches`）
    // 只清其中一个，用户改完路径回来仍会看到旧目录。
    forget_detection();
    invalidate_caches();
    super::dsh_installation::invalidate_cache();
    Ok(())
}

pub fn home() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn expand(raw: &str) -> Result<PathBuf, String> {
    if raw == "~" {
        return Ok(home());
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        return Ok(home().join(rest));
    }
    Ok(PathBuf::from(raw))
}

fn env_dir(key: &str) -> Option<PathBuf> {
    std::env::var_os(key)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

pub fn candidates(def: &ClientDef) -> Vec<PathBuf> {
    let home = home();
    let xdg = env_dir("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config"));
    let dir = |env: &str, fallback: &str| env_dir(env).unwrap_or_else(|| home.join(fallback));
    match def.id {
        "claude-code" => vec![dir("CLAUDE_CONFIG_DIR", ".claude").join("settings.json")],
        "claude-desktop" => vec![super::claude_desktop_paths::default_paths().normal_config_path],
        "codex" => vec![dir("CODEX_HOME", ".codex").join("config.toml")],
        "gemini-cli" => vec![env_dir("GEMINI_CLI_HOME")
            .unwrap_or_else(|| home.clone())
            .join(".gemini/settings.json")],
        "zcode" => vec![home.join(".zcode/v2/provider_config.json")],
        "dsh" => vec![dir("DSH_HOME", ".dsh").join("settings.yaml")],
        "hermes" => vec![super::hermes_paths::default_config_path()],
        "workbuddy" => vec![
            dir("WORKBUDDY_CONFIG_DIR", ".workbuddy").join("models.json"),
            home.join(".codebuddy/models.json"),
        ],
        "qoder" => vec![
            dir("QODER_CONFIG_DIR", ".qoder").join("settings.json"),
            dir("QODERCN_CONFIG_DIR", ".qoder-cn").join("settings.json"),
        ],
        "cline" => vec![env_dir("CLINE_DATA_DIR")
            .unwrap_or_else(|| dir("CLINE_DIR", ".cline").join("data"))
            .join("settings/providers.json")],
        "opencode" => {
            if let Some(path) = env_dir("OPENCODE_CONFIG") {
                return vec![path];
            }
            let dir = env_dir("OPENCODE_CONFIG_DIR").unwrap_or_else(|| xdg.join("opencode"));
            vec![
                dir.join("opencode.jsonc"),
                dir.join("opencode.json"),
                dir.join("config.json"),
            ]
        }
        "kimi-code" => {
            if let Some(dir) = env_dir("KIMI_CODE_HOME") {
                return vec![dir.join("config.toml")];
            }
            if let Some(dir) = env_dir("KIMI_SHARE_DIR") {
                return vec![dir.join("config.toml")];
            }
            vec![
                home.join(".kimi-code/config.toml"),
                home.join(".kimi/config.toml"),
            ]
        }
        "cursor-cli" => vec![env_dir("CURSOR_CONFIG_DIR")
            .unwrap_or_else(|| {
                if cfg!(target_os = "linux") {
                    xdg.join("cursor")
                } else {
                    home.join(".cursor")
                }
            })
            .join("cli-config.json")],
        "zed" => vec![if cfg!(windows) {
            env_dir("APPDATA")
                .unwrap_or_else(|| home.join("AppData/Roaming"))
                .join("Zed/settings.json")
        } else {
            xdg.join("zed/settings.json")
        }],
        "crush" => vec![env_dir("CRUSH_GLOBAL_CONFIG")
            .unwrap_or_else(|| {
                if cfg!(windows) {
                    env_dir("LOCALAPPDATA")
                        .unwrap_or_else(|| home.join("AppData/Local"))
                        .join("crush")
                } else {
                    xdg.join("crush")
                }
            })
            .join("crush.json")],
        "vscode-copilot" => {
            let root = if cfg!(windows) {
                env_dir("APPDATA").unwrap_or_else(|| home.join("AppData").join("Roaming"))
            } else if cfg!(target_os = "macos") {
                home.join("Library").join("Application Support")
            } else {
                xdg
            };
            vec![
                root.join("Code").join("User").join("chatLanguageModels.json"),
                root.join("Code - Insiders").join("User").join("chatLanguageModels.json"),
            ]
        }
        "antigravity" => {
            let gemini = home.join(".gemini");
            vec![
                gemini.join("config/config.json"),
                gemini.join("config/mcp_config.json"),
                gemini.join("antigravity-cli/settings.json"),
                gemini.join("antigravity/mcp_config.json"),
                gemini.join("antigravity-ide/mcp_config.json"),
            ]
        }
        _ => Vec::new(),
    }
}

#[derive(Clone)]
pub struct Detection {
    pub path: PathBuf,
    pub override_path: String,
    pub install_dir_override: String,
    pub detected: bool,
    pub evidence: Vec<String>,
    pub version: String,
    pub unsupported: bool,
    pub note: Option<String>,
    pub config_targets: Vec<super::dsh_paths::ConfigTarget>,
    pub resource_path: Option<PathBuf>,
}

/// 探测结果的短命缓存（**进程级**一份，不是每线程一份）。
///
/// ── 为什么必须有 ────────────────────────────────────────────
/// `detect()` 里最贵的是 `find_binary`：它把 PATH 上**每个目录 × 每个可执行名
/// × 每个 PATHEXT 后缀**都 stat 一遍。本机实测 PATH 58 个目录、11 个后缀，
/// 13 个客户端扫一遍是 **4.4 万次 stat / 约 2.9 秒**（Windows 上还要过一遍
/// 实时防护）。而接入页一次 `list()` 会对**同一个客户端**调四次 `detect` ——
/// 自己一次，`for_client` 里再来三次（`mcp_config_path`、提示词路径、MCP 快照
/// 各一次）。四次里三次纯属重复，页面就卡在那句「正在读取…」上。
///
/// ── 2026-11-21：这层缓存原来是 `thread_local`，等于没有 ────────
/// 记忆中枢首屏仍然要转好几秒，查下来根因就在这里：`thread_local!` 是**每线程
/// 一份**，而 axum 是多线程运行时 —— 同一个页面连发的 `/config`、`/projects`、
/// `/status` 大概率落在三个不同的 worker 线程上，每条线程都各自冷启动，
/// 缓存命中率接近 0。于是「5 秒 TTL」形同虚设：13 个客户端 × 4.4 万次 stat
/// 在**每个请求、每条线程**上重付一遍，一次 `connectivity()` 就是 2~3 秒。
///
/// 改成进程级 `Mutex<HashMap>`：一次探测的结果所有 worker 共享，命中率从
/// 「同线程连续调用」变成「所有请求共享 5 秒窗口」，这才是 TTL 本来想做的事。
/// 代价是跨线程的一把短锁（读一次 clone 一个 `Detection`，微秒级）。
///
/// ── 为什么 TTL 只给 5 秒 ────────────────────────────────────
/// 要盖住的是「同一次请求里的四次调用」，它们相隔微秒；顺手把「切走再切回来」
/// 也盖成瞬开。5 秒又短到用户去装个客户端、回来时不会看到过期的「未检出」。
/// 缓存只存**探测结果**（装没装、版本、路径），配置文件内容每次照读 ——
/// 「已接入」这类会当场变的事实完全不受影响。
const DETECT_TTL: std::time::Duration = std::time::Duration::from_secs(5);

/// 探测结论依赖的环境变量。
///
/// 这张表是「缓存认不认自己过期」的依据：其中任何一个的值变了，缓存里的
/// 结论立刻作废。少列一个 = 那个客户端的路径变更读不到（测试里表现为
/// 「明明改了 HERMES_HOME，探测还指着上一个目录」）。
///
/// 来源：`candidates()` 逐客户端读的目录变量，加上 `home()` 依赖的
/// HOME / USERPROFILE、APPDATA / LOCALAPPDATA / XDG_*，以及
/// `dsh_paths` / `hermes_paths` / `claude_desktop_paths` 自己读的那几个。
///
/// PATH / PATHEXT **不在表里**：可执行文件索引（`binary_index`）自己按
/// PATH 做过一层缓存，PATH 中途变了由那层负责；这里要管的是「路径结论」。
const DETECT_ENV_KEYS: &[&str] = &[
    "HOME",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "CLAUDE_CONFIG_DIR",
    "CLINE_DIR",
    "CLINE_DATA_DIR",
    "CLINE_MCP_SETTINGS_PATH",
    "CODEBUDDY_CONFIG_DIR",
    "CODEX_HOME",
    "CRUSH_GLOBAL_CONFIG",
    "CRUSH_GLOBAL_DATA",
    "CRUSH_SKILLS_DIR",
    "CURSOR_CLI_DIR",
    "DSH_AGENTS_HOME",
    "DSH_DESKTOP_NEXT_HOME",
    "DSH_HOME",
    "GEMINI_CLI_HOME",
    "HERMES_DATA_DIR_SUFFIX",
    "HERMES_HOME",
    "KIMI_CODE_HOME",
    "KIMI_SHARE_DIR",
    "OPENCODE_CONFIG",
    "OPENCODE_CONFIG_DIR",
    "QODERCN_CONFIG_DIR",
    "QODER_CONFIG_DIR",
    "WORKBUDDY_CONFIG_DIR",
    "ZCODE_HOME",
];

/// 探测输入的指纹：上面那批环境变量当前值的摘要。
///
/// ── 为什么缓存要比这个 ────────────────────────────────────────
/// TTL 只挡「同一次请求里连发几次 detect」这种**时间上的重复**；真正让
/// 缓存过期的不是时间，是**输入变了**。路径偏好改了有 `forget_detection()`
/// 这条通路，环境变量没有 —— 改完 `HERMES_HOME` 缓存照样把旧结论返回。
///
/// 上游 v3.7.3 的 hermes 测试就是这么撞上的：测试在进程中途
/// `set_var("HERMES_HOME", ...)`，5 秒内缓存里的旧探测结论把隔离目录顶掉，
/// skills 根落在真实 HOME 下面，windows + ubuntu 双双红。指纹让
/// 「输入变了」等价于「缓存没命中」，语义与上游（无缓存，每次现探测）一致。
fn env_fingerprint() -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for key in DETECT_ENV_KEYS {
        key.hash(&mut hasher);
        match std::env::var_os(key) {
            Some(value) => value.as_os_str().hash(&mut hasher),
            None => 0u8.hash(&mut hasher),
        }
    }
    hasher.finish()
}

type DetectCache = std::sync::Mutex<std::collections::HashMap<&'static str, (std::time::Instant, u64, Detection)>>;

fn detect_cache() -> &'static DetectCache {
    static CACHE: std::sync::OnceLock<DetectCache> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// 丢掉探测缓存。改了路径偏好 / 刚写完客户端配置之后要叫一声，
/// 否则界面会拿着 5 秒内的旧结论说「未检出」。
///
/// 浅路径缓存一起清：它比探测缓存更容易过期 —— 改的就是它缓存的那个值。
pub fn forget_detection() {
    if let Ok(mut cache) = detect_cache().lock() {
        cache.clear();
    }
    if let Ok(mut cache) = shallow_cache().lock() {
        cache.clear();
    }
}

pub fn detect(def: &ClientDef) -> Detection {
    let fingerprint = env_fingerprint();
    if let Ok(cache) = detect_cache().lock() {
        if let Some((_, _, hit)) = cache
            .get(def.id)
            .filter(|(at, cached, _)| at.elapsed() < DETECT_TTL && *cached == fingerprint)
        {
            return hit.clone();
        }
    }
    // 缓存未命中 → 走上游的探测实现（`BinaryIndex` + `detect_with_context`）。
    // 本地这层缓存解决的是另一件事：同一页面连发多个请求会对同一个客户端
    // 调四次 `detect`（自己一次 + `for_client` 三次），5 秒 TTL 把重复的
    // 那三次挡掉；上游的 `BinaryIndex` 缓存的是「PATH 上的可执行文件索引」，
    // 两者层次不同，可以并存。
    let preferences = load_preferences();
    let index = binary_index(true);
    let fresh = detect_with_context(def, &preferences, &index, true);
    if let Ok(mut cache) = detect_cache().lock() {
        // 客户端数量封顶 14 个，这条清理几乎不会触发；写在这里是为了让缓存
        // 在任何情况下都只占常数内存。
        if cache.len() > 64 {
            cache.clear();
        }
        cache.insert(def.id, (std::time::Instant::now(), fingerprint, fresh.clone()));
    }
    fresh
}

/// 只解出「配置文件路径」，不做任何探测。
///
/// ── 为什么需要一条浅通道 ────────────────────────────────────
/// `resources::for_client` 要的只是 `config` 这一个路径（再据此推 parent、
/// 拼 MCP / 提示词 / Skill 的位置）。它原来调 `detect(def)`，而 `detect` 里
/// 最贵的一段是 `find_binary`：PATH 上每个目录 × 每个可执行名 × 每个 PATHEXT
/// 后缀各 stat 一次（本机 58 × 11 ≈ 4.4 万次 / 约 2.9 秒）。为了拿一个路径
/// 去扫一遍全盘可执行文件，纯属白花 —— 而且这条路径在「仪表盘连通数」「MCP
/// 配置快照」「提示词路径」上每次首屏都要走 13 遍。
///
/// 语义与 `detect(def).path` **完全一致**（同样的 override 优先级、同样的
/// opencode 回退），差别只是不产出 evidence / version / unsupported。
/// 需要那三样（接入页卡片、版本徽标）的调用方仍然走 `detect`。
pub fn config_path(def: &ClientDef) -> PathBuf {
    // 浅通道也要缓存：`preferences()` 每次都会读一遍 `agent-paths.json`，而
    // `for_client` 一次请求就要走 13 个客户端、每张卡还调两次 —— 不缓存等于把
    // 「4.4 万次 stat」换成「几十次 JSON 解析」，只是换个贵法。
    //
    // 缓存键是客户端 id。`save_override` 会显式 `forget_detection()`（同时清
    // 这张表），所以「改完路径 5 秒内还是旧值」只可能发生在用户手编 json 时。
    let fingerprint = env_fingerprint();
    if let Ok(cache) = shallow_cache().lock() {
        if let Some((_, _, path)) = cache
            .get(def.id)
            .filter(|(at, cached, _)| at.elapsed() < DETECT_TTL && *cached == fingerprint)
        {
            return path.clone();
        }
    }
    let path = config_path_uncached(def);
    if let Ok(mut cache) = shallow_cache().lock() {
        if cache.len() > 64 {
            cache.clear();
        }
        cache.insert(def.id, (std::time::Instant::now(), fingerprint, path.clone()));
    }
    path
}

/// 浅路径缓存：只存 `id → PathBuf`，与 `DETECT_CACHE` 分开。
///
/// 合成一个 `Detection` 塞进探测缓存看起来能省一张表，但那会让 `detect()`
/// 拿到的是一条「没有 evidence、没有 version」的假记录 —— 接入页卡片会因此
/// 显示空版本号。两张表各管各的，语义干净。
type ShallowCache = std::sync::Mutex<std::collections::HashMap<&'static str, (std::time::Instant, u64, PathBuf)>>;

fn shallow_cache() -> &'static ShallowCache {
    static CACHE: std::sync::OnceLock<ShallowCache> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn config_path_uncached(def: &ClientDef) -> PathBuf {
    let override_path = load_preferences().ok().and_then(|mut items| items.paths.remove(def.id));
    // DSH 的路径不来自 `candidates()`：它要扫 `~/.dsh/profiles/*` 才能定出
    // 当前 profile 的补丁文件。走 [`dsh_shallow`]，语义与 `detect(def).path`
    // 完全一致，省掉的是 `find_binary` 那 4.4 万次 stat。
    if def.id == "dsh" {
        // `resource_path` 就是「该写哪个补丁文件」；没有时退回 `path`
        // （旧版 DSH 只有 `settings.yaml`，`resource_path` 为空）。
        // 两者在 modern 布局下是同一个值，所以这里与老 `dsh::config_path()`
        // 的返回值逐字一致。
        let found = dsh_shallow();
        return found.resource_path.unwrap_or(found.path);
    }
    let paths = candidates(def);
    override_path
        .as_ref()
        .map(PathBuf::from)
        .or_else(|| paths.iter().find(|path| path.is_file()).cloned())
        .or_else(|| {
            if def.id == "opencode" {
                paths.get(1).cloned()
            } else {
                paths.first().cloned()
            }
        })
        .unwrap_or_default()
}

/// DSH 的浅探测：只定路径，不扫 PATH。
///
/// 传 `None` 当 binary —— `installation::cli(None)` 立刻返回默认值（版本空、
/// 来源空），正好是「只要路径」想要的语义。桌面端探测有 10 秒缓存，代价可控。
///
/// 调用方要区分「路径能定」与「用户还没选定运行方式」时看 `.error`：
/// `Some` 说明 DSH 自己都说不清该写哪个文件，此时不该把它当成可写目标。
pub fn dsh_shallow() -> super::dsh_paths::Detection {
    super::dsh_paths::detect(None, path_override("dsh").as_deref().map(Path::new))
}

#[derive(Clone, Default)]
pub struct BinaryIndex {
    matches: HashMap<&'static str, Vec<(usize, PathBuf)>>,
}

impl BinaryIndex {
    pub fn find(&self, def: &ClientDef) -> Option<PathBuf> {
        for name in def.binaries {
            if let Some(candidates) = self.matches.get(*name) {
                if let Some((_, path)) = candidates.iter().find(|(_, path)| {
                    *name != "agent"
                        || path
                            .to_string_lossy()
                            .to_ascii_lowercase()
                            .contains("cursor")
                }) {
                    return Some(path.clone());
                }
            }
        }
        None
    }
}

#[derive(PartialEq, Eq)]
struct BinaryCacheKey {
    path: OsString,
    pathext: OsString,
    home: PathBuf,
    appdata: Option<PathBuf>,
    localappdata: Option<PathBuf>,
}

static BINARY_INDEX_CACHE: OnceLock<Mutex<Option<(Instant, BinaryCacheKey, BinaryIndex)>>> = OnceLock::new();

pub fn invalidate_caches() {
    if let Some(cache) = BINARY_INDEX_CACHE.get() {
        if let Ok(mut guard) = cache.lock() {
            *guard = None;
        }
    }
}

pub fn binary_index(use_cache: bool) -> BinaryIndex {
    let key = BinaryCacheKey {
        path: std::env::var_os("PATH").unwrap_or_default(),
        pathext: std::env::var_os("PATHEXT").unwrap_or_default(),
        home: home(),
        appdata: env_dir("APPDATA"),
        localappdata: env_dir("LOCALAPPDATA"),
    };
    let cache = BINARY_INDEX_CACHE.get_or_init(Default::default);
    if use_cache {
        if let Ok(guard) = cache.lock() {
            if let Some((built_at, cached_key, index)) = guard.as_ref() {
                if *cached_key == key && built_at.elapsed() < Duration::from_secs(60) {
                    return index.clone();
                }
            }
        }
    }
    let index = build_binary_index(&key);
    if let Ok(mut guard) = cache.lock() {
        *guard = Some((Instant::now(), key, index.clone()));
    }
    index
}

fn build_binary_index(key: &BinaryCacheKey) -> BinaryIndex {
    let mut dirs: Vec<PathBuf> = std::env::split_paths(&key.path)
        .filter(|dir| !dir.as_os_str().is_empty())
        .collect();
    dirs.extend([
        key.home.join(".local/bin"),
        key.home.join(".npm-global/bin"),
        key.home.join(".bun/bin"),
        key.home.join(".gemini/bin"),
    ]);
    if cfg!(not(windows)) {
        dirs.push(key.home.join(".local/share/magpie-agy-cli"));
    }
    if let Some(ref appdata) = key.appdata {
        dirs.push(appdata.join("npm"));
    }
    if let Some(ref local) = key.localappdata {
        dirs.push(local.join("Microsoft/WinGet/Links"));
        dirs.push(local.join("agy/bin"));
        dirs.push(local.join("Programs/Antigravity/bin"));
        dirs.push(local.join("magpie-agy-cli"));
    }
    let mut seen_dirs = HashSet::new();
    dirs.retain(|dir| seen_dirs.insert(dir.clone()));

    let extensions: Vec<String> = if cfg!(windows) {
        key.pathext
            .to_string_lossy()
            .split(';')
            .map(|ext| ext.trim().to_ascii_lowercase())
            .filter(|ext| !ext.is_empty())
            .collect()
    } else {
        Vec::new()
    };

    let mut expected: HashMap<String, (&'static str, usize)> = HashMap::new();
    for client in CLIENTS {
        for &stem in client.binaries {
            let norm = if cfg!(windows) {
                stem.to_ascii_lowercase()
            } else {
                stem.to_string()
            };
            expected.entry(norm.clone()).or_insert((stem, 0));
            for (ext_idx, ext) in extensions.iter().enumerate() {
                expected
                    .entry(format!("{norm}{ext}"))
                    .or_insert((stem, ext_idx + 1));
            }
        }
    }

    let stride = 1 + extensions.len();
    let mut matches: HashMap<&'static str, Vec<(usize, PathBuf)>> = HashMap::new();
    for (dir_idx, dir) in dirs.iter().enumerate() {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let raw_name = file_name.to_string_lossy();
            let lookup = if cfg!(windows) {
                raw_name.to_ascii_lowercase()
            } else {
                raw_name.into_owned()
            };
            let Some(&(stem, ext_rank)) = expected.get(&lookup) else {
                continue;
            };
            let path = entry.path();
            if path.is_file() {
                matches
                    .entry(stem)
                    .or_default()
                    .push((dir_idx * stride + ext_rank, path));
            }
        }
    }
    for list in matches.values_mut() {
        list.sort_by_key(|(rank, _)| *rank);
    }
    BinaryIndex { matches }
}

pub fn detect_with_context(
    def: &ClientDef,
    preferences: &Result<Preferences, String>,
    binaries: &BinaryIndex,
    allow_spawn: bool,
) -> Detection {
    let preference_error = preferences.as_ref().err().cloned();
    let override_path = preferences
        .as_ref()
        .ok()
        .and_then(|prefs| prefs.paths.get(def.id).cloned());
    let override_str = override_path.clone().unwrap_or_default();
    let install_dir_override = preferences
        .as_ref()
        .ok()
        .and_then(|prefs| prefs.install_dirs.get(def.id).cloned())
        .unwrap_or_default();
    let binary = binaries.find(def);
    if def.id == "dsh" {
        let found = super::dsh_paths::detect_with_options(
            binary.as_deref(),
            override_path.as_deref().map(Path::new),
            allow_spawn,
        );
        let mut evidence = Vec::new();
        if found.path.is_file() { evidence.push(format!("发现配置文件: {}", found.path.display())); }
        if let Some(binary) = binary { evidence.push(format!("发现客户端程序: {}", binary.display())); }
        if !found.source.as_os_str().is_empty() { evidence.push(format!("版本信息来源: {}", found.source.display())); }
        if override_path.is_some() { evidence.push("使用手动指定的配置路径".into()); }
        if !install_dir_override.is_empty() { evidence.push(format!("使用手动指定的安装目录: {install_dir_override}")); }
        let note = preference_error.or(found.error);
        return Detection {
            path: found.path,
            override_path: override_str,
            install_dir_override,
            detected: found.detected,
            version: found.version,
            unsupported: note.is_some(),
            note,
            evidence,
            config_targets: found.targets,
            resource_path: found.resource_path,
        };
    }
    if def.id == "hermes" {
        let found = super::hermes_paths::detect(
            binary.as_deref(),
            override_path.as_deref().map(Path::new),
        );
        let note = preference_error;
        return Detection {
            path: found.path,
            override_path: override_str,
            install_dir_override: String::new(),
            detected: found.detected,
            version: String::new(),
            unsupported: note.is_some(),
            note,
            evidence: found.evidence,
            config_targets: found.targets,
            resource_path: None,
        };
    }
    let paths = candidates(def);
    let path = override_path
        .as_ref()
        .map(PathBuf::from)
        .or_else(|| paths.iter().find(|path| path.is_file()).cloned())
        .or_else(|| {
            if def.id == "opencode" {
                paths.get(1).cloned()
            } else {
                paths.first().cloned()
            }
        })
        .unwrap_or_default();
    let mut evidence = Vec::new();
    if path.is_file() {
        evidence.push(format!("发现配置文件: {}", path.display()));
    }
    if def.id == "gemini-cli" && path.with_file_name(".env").is_file() {
        evidence.push(format!(
            "发现环境配置文件: {}",
            path.with_file_name(".env").display()
        ));
    }
    if def.id == "vscode-copilot" && path.with_file_name("settings.json").is_file() {
        evidence.push(format!(
            "发现 VS Code 用户配置: {}",
            path.with_file_name("settings.json").display()
        ));
    }
    if def.id == "claude-desktop" {
        evidence.extend(super::claude_desktop_paths::extra_detection_evidence(&path));
    }
    if def.id == "antigravity" {
        let home = home();
        for (dir, label) in [
            (home.join(".gemini/antigravity"), "发现 Antigravity 数据目录"),
            (home.join(".gemini/antigravity-ide"), "发现 Antigravity IDE 数据目录"),
        ] {
            if dir.is_dir() {
                evidence.push(format!("{label}: {}", dir.display()));
            }
        }
    }
    if override_path.is_some() {
        evidence.push("使用手动指定的配置路径".into());
    }
    if let Some(ref binary) = binary {
        evidence.push(format!("发现客户端程序: {}", binary.display()));
    }
    let app = app_path(def);
    if let Some(app) = app {
        evidence.push(format!("发现桌面客户端: {}", app.display()));
    }
    let mut unsupported = preference_error.is_some();
    let mut note = preference_error;
    if def.id == "crush" {
        let dir = path.parent().unwrap_or(Path::new("."));
        if dir.join("crushrc").is_file() || dir.join(".crushrc").is_file() {
            unsupported = true;
            note = Some(
                "发现优先级更高的 crushrc；本页只管理 JSON，请在 Crush 中编辑实际配置。".into(),
            );
        }
    }
    let version = package_version(binary.as_deref(), def).unwrap_or_default();
    if def.id == "opencode"
        && version
            .split('.')
            .next()
            .and_then(|major| major.parse::<u32>().ok())
            .is_some_and(|major| major >= 2)
    {
        unsupported = true;
        note = Some("检测到 OpenCode v2；当前仅适配 v1 provider 格式，暂不开放写入。".into());
    }
    Detection {
        detected: !evidence.is_empty(),
        path,
        override_path: override_str,
        install_dir_override: String::new(),
        evidence,
        version,
        unsupported,
        note,
        config_targets: Vec::new(),
        resource_path: None,
    }
}

pub(super) fn find_binary(def: &ClientDef) -> Option<PathBuf> {
    binary_index(true).find(def)
}

fn app_path(def: &ClientDef) -> Option<PathBuf> {
    let mut paths = Vec::new();
    if cfg!(target_os = "macos") {
        for name in match def.id {
            "claude-desktop" => vec!["Claude"],
            "zcode" => vec!["ZCode"],
            "workbuddy" => vec!["WorkBuddy", "CodeBuddy"],
            "codex" => vec!["Codex"],
            "zed" => vec!["Zed"],
            "vscode-copilot" => vec!["Visual Studio Code", "Visual Studio Code - Insiders"],
            "antigravity" => vec!["Antigravity", "Antigravity IDE"],
            _ => vec![],
        } {
            paths.push(PathBuf::from(format!("/Applications/{name}.app")));
            paths.push(home().join(format!("Applications/{name}.app")));
        }
    }
    if cfg!(target_os = "linux") && def.id == "antigravity" {
        paths.extend([
            PathBuf::from("/usr/share/antigravity/antigravity"),
            PathBuf::from("/opt/Antigravity/antigravity"),
            PathBuf::from("/opt/antigravity/antigravity"),
            PathBuf::from("/usr/lib/antigravity/antigravity"),
        ]);
    }
    if cfg!(target_os = "linux") && def.id == "claude-desktop" {
        paths.extend([
            PathBuf::from("/usr/bin/claude-desktop"),
            PathBuf::from("/opt/Claude/claude-desktop"),
        ]);
    }
    if cfg!(windows) {
        if let Some(local) = env_dir("LOCALAPPDATA") {
            for (folder, exe) in match def.id {
                "claude-desktop" => vec![
                    ("AnthropicClaude", "claude.exe"),
                    ("Claude", "Claude.exe"),
                    ("claude", "Claude.exe"),
                ],
                "zcode" => vec![("ZCode", "ZCode.exe")],
                "workbuddy" => vec![
                    ("WorkBuddy", "WorkBuddy.exe"),
                    ("CodeBuddy", "CodeBuddy.exe"),
                ],
                "zed" => vec![("Zed", "Zed.exe")],
                "vscode-copilot" => vec![
                    ("Microsoft VS Code", "Code.exe"),
                    ("Microsoft VS Code Insiders", "Code - Insiders.exe"),
                ],
                "antigravity" => vec![
                    ("Antigravity", "Antigravity.exe"),
                    ("Antigravity IDE", "Antigravity IDE.exe"),
                    ("Antigravity IDE", "Antigravity.exe"),
                ],
                _ => vec![],
            } {
                paths.push(local.join("Programs").join(folder).join(exe));
                paths.push(local.join(folder).join(exe));
            }
        }
        if def.id == "vscode-copilot" {
            if let Some(program_files) = env_dir("ProgramFiles") {
                paths.push(program_files.join("Microsoft VS Code").join("Code.exe"));
                paths.push(program_files.join("Microsoft VS Code Insiders").join("Code - Insiders.exe"));
            }
        }
        if def.id == "antigravity" {
            if let Some(program_files) = env_dir("ProgramFiles") {
                paths.push(program_files.join("Antigravity").join("Antigravity.exe"));
                paths.push(program_files.join("Antigravity IDE").join("Antigravity IDE.exe"));
                paths.push(program_files.join("Antigravity IDE").join("Antigravity.exe"));
            }
        }
    }
    paths.into_iter().find(|path| {
        path.is_file() || path.extension().is_some_and(|ext| ext == "app") && path.is_dir()
    })
}

fn package_version(binary: Option<&Path>, def: &ClientDef) -> Option<String> {
    let package = match def.id {
        "claude-code" => "@anthropic-ai/claude-code",
        "codex" => "@openai/codex",
        "gemini-cli" => "@google/gemini-cli",
        "qoder" => "@qoder-ai/qodercli",
        "cline" => "cline",
        "opencode" => "opencode-ai",
        "kimi-code" => "@moonshot-ai/kimi-code",
        "dsh" => "@deepseek-ai/dsh",
        _ => return None,
    };
    let parent = binary?.parent()?;
    for path in [
        parent
            .join("node_modules")
            .join(package)
            .join("package.json"),
        parent
            .join("../lib/node_modules")
            .join(package)
            .join("package.json"),
    ] {
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            continue;
        };
        if let Some(version) = value.get("version").and_then(serde_json::Value::as_str) {
            return Some(version.into());
        }
    }
    None
}

pub fn kimi_legacy(path: &Path) -> bool {
    path.parent()
        .and_then(Path::file_name)
        .is_some_and(|name| name == ".kimi")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support;

    /// 探测缓存必须认得出「输入变了」。
    ///
    /// ── 反例来自上游 v3.7.3 的 hermes 测试 ─────────────────────
    /// 那个测试在进程中途 `set_var("HERMES_HOME", ...)`，而本 fork 的
    /// 探测缓存只有 5 秒 TTL、**不认环境变量**：5 秒内的旧结论把隔离目录
    /// 顶掉，skills 根落在真实 HOME 下面，CI 上 windows + ubuntu 双红。
    ///
    /// 这条断言就是那道回归闸：改了 `HERMES_HOME` 之后必须重新探测。
    #[test]
    fn detection_cache_follows_environment_change() {
        test_support::isolated(
            concat!(module_path!(), "::detection_cache_follows_environment_change"),
            || {
                let def = crate::server::core::agents::registry::find("hermes").expect("hermes def");
                let home = crate::paths::config_dir().join("hermes-home-cache");
                std::fs::create_dir_all(&home).unwrap();

                std::env::remove_var("HERMES_HOME");
                let before = detect(def).path.clone();

                std::env::set_var("HERMES_HOME", &home);
                let after = detect(def).path.clone();

                assert_eq!(
                    after,
                    home.join("config.yaml"),
                    "改了 HERMES_HOME 必须重新探测，不能拿缓存里的旧结论"
                );
                assert_ne!(before, after, "两次探测的路径不应相同");
                std::env::remove_var("HERMES_HOME");
            },
        );
    }
}
