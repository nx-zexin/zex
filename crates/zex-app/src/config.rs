//! 配置加载。
//!
//! 优先级（后者覆盖前者）：
//! 1. 内置默认
//! 2. `~/.zex/config.json`
//! 3. 环境变量（`ZEX_*`）
//!
//! 密钥**只存环境变量名**，不存密钥本身 —— 配置可以被打印、被提交，
//! 而密钥永不进入模型上下文（`docs/SECURITY.md` §5.3）。

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use zex_core::{Error, Result};
use zex_llm::{ProviderConfig, ProviderKind};

/// 单个模型的采样参数。
///
/// 只收"换了会让输出明显不同"的那几个。全部透传反而危险：
/// 不同 provider 支持的字段不一样，写错了会被服务端直接拒掉。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelParams {
    /// 采样温度，0–2。越低越确定。留空用服务端默认。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    /// 单次输出 token 上限。留空用程序默认（8192）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
}

/// 一个 provider 的 JSON 表示。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProviderEntry {
    /// `openai-compat` 或 `anthropic`。
    pub kind: String,
    /// 基础 URL。
    pub base_url: String,
    /// 密钥所在的环境变量名。
    #[serde(default)]
    pub api_key_env: Option<String>,
    /// 额外请求头。
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// 这个 provider 下可选的模型名。
    ///
    /// 留空时按 provider 名回退到内置清单（见 [`builtin_models`]）。
    /// 不在这里硬编码全部：模型上下线比程序发版快，用户能自己写才跟得上。
    #[serde(default)]
    pub models: Vec<String>,
    /// 按模型名索引的采样参数。
    ///
    /// 单开一个映射而不是把 `models` 改成对象数组：老配置里
    /// `models` 是字符串数组，改结构会让所有现存配置失效。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, ModelParams>,
}

/// 工作台布局。
///
/// `cards` 里的顺序就是屏幕上的顺序。空列表等于"用默认布局" ——
/// 这样老配置（没有这个字段）和新装的环境行为一致。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DashboardLayout {
    /// 卡片列表。顺序即屏幕顺序。
    #[serde(default)]
    pub cards: Vec<CardSlot>,
    /// 卡片高度（px）。`None` 用 [`DEFAULT_ROW_HEIGHT`]。
    ///
    /// 网格每行等高，所以这是"所有卡片"的高度，不是某一张的。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row_height: Option<u16>,
}

impl Default for DashboardLayout {
    fn default() -> Self {
        Self {
            cards: default_cards(),
            row_height: None,
        }
    }
}

impl DashboardLayout {
    /// 可见的卡片，按布局顺序。
    pub fn visible(&self) -> impl Iterator<Item = &CardSlot> {
        self.cards.iter().filter(|c| c.visible)
    }

    /// 把配置里的列表补全成完整的一份。
    ///
    /// 两件事都要做：
    /// - 丢掉不认识的 id（旧版本删掉的卡片、扩展卸载后的残留）
    /// - 补上缺的默认卡片（配置文件更旧，或用户手改漏了一项）
    ///
    /// 不做这一步的话，少一项就等于那张卡片凭空消失，用户会以为坏了。
    pub fn normalized(&self) -> DashboardLayout {
        let defaults = default_cards();
        let known: Vec<&str> = defaults.iter().map(|c| c.id.as_str()).collect();
        // `ext:` 开头的一律保留：扩展卡片是不是真的存在，这里判断不了
        // （要扫扩展目录，而这是每帧都会走的路）。渲染时找不到就跳过，
        // 工具那边写入前已经校验过存在性 —— 分工是"渲染宽容、写入严格"。
        let mut out: Vec<CardSlot> = self
            .cards
            .iter()
            .filter(|c| {
                known.contains(&c.id.as_str())
                    || c.id.starts_with("ext:")
                    || c.id.starts_with("app:")
            })
            .cloned()
            .collect();
        for d in defaults {
            if !out.iter().any(|c| c.id == d.id) {
                out.push(d);
            }
        }
        DashboardLayout {
            cards: out,
            row_height: self.row_height,
        }
    }
}

/// 布局里的一张卡片。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CardSlot {
    /// 卡片 id。内置卡片是固定几个名字；扩展卡片是 `ext:<应用id>`。
    pub id: String,
    /// 是否显示。默认显示：新加的卡片不该一上来就是隐藏状态。
    #[serde(default = "yes")]
    pub visible: bool,
    /// 列表类卡片最多显示几条。`None` 用卡片自己的默认值。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    /// 占几列（1..=6）。`None` 用卡片类型的默认宽度。
    ///
    /// 存列数而不是百分比：列数是用户能理解的单位（"我要它占一半"= 3），
    /// 也能在约束不变的前提下调整总列数而不破坏已存的配置。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u8>,
}

/// 工作台网格的列数。卡片宽度以"列"为单位，取值 1..=6。
pub const GRID_COLUMNS: u8 = 6;

/// 没配 `row_height` 时的卡片高度（px）。
pub const DEFAULT_ROW_HEIGHT: u16 = 200;

/// 一张卡片默认占几列。
///
/// 内置卡片和扩展应用默认整行：前者内容宽，后者本来就是一整屏的界面。
/// 扩展卡片（`ext:`）默认半行（3 列）：小部件本来就该能并排。
pub fn default_columns(id: &str) -> u8 {
    if id.starts_with("ext:") {
        3
    } else {
        GRID_COLUMNS
    }
}

impl CardSlot {
    /// 实际占的列数，已夹到 `1..=GRID_COLUMNS`。
    ///
    /// 手改配置写成 9 或 0 不该让整块布局崩掉：夹一下，行为可预测。
    pub fn columns(&self) -> u8 {
        self.width
            .unwrap_or_else(|| default_columns(&self.id))
            .clamp(1, GRID_COLUMNS)
    }
}

fn yes() -> bool {
    true
}

/// 内置卡片的出厂顺序。
fn default_cards() -> Vec<CardSlot> {
    ["composer", "failed", "running", "done", "tips"]
        .into_iter()
        .map(|id| CardSlot {
            id: id.to_string(),
            visible: true,
            limit: None,
            width: None,
        })
        .collect()
}

/// `config.json` 的结构。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FileConfig {
    /// 所有 provider。
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderEntry>,
    /// 默认模型，形如 `anthropic/claude-sonnet-4-6`。
    #[serde(default)]
    pub default_model: Option<String>,
    /// MCP 服务端，键是服务名。
    ///
    /// 留空即不启用 MCP。每个服务是独立子进程，启动时会尝试连接 ——
    /// 连不上的只是不挂工具，不影响应用启动。
    #[serde(default)]
    pub mcp_servers: BTreeMap<String, zex_mcp::ServerConfig>,
    /// 固定到侧边栏的扩展 id，按固定顺序排列。
    ///
    /// 存的是 id 而不是完整清单：扩展装在哪、叫什么，都以目录扫描为准。
    /// 这里只是「用户希望它在侧边栏露头」这一条意见，
    /// 所以扩展被卸掉之后，这里残留的 id 会被安静地忽略。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pinned_extensions: Vec<String>,
    /// 用户已批准其能力申请的扩展 id。
    ///
    /// 只记"用户看过并同意了"，**不等于能力已生效**：当前是进程级单一能力集，
    /// 按应用授予会串味。这一栏留给 per-app 策略落地后直接使用，
    /// 现在的作用是留痕 + 界面区分"未审阅"与"已批准"。
    /// 早期"这个应用的申请我审阅过"的痕迹，**只读不再写**。
    ///
    /// 网络改由 `network_grants` 判定（批准一个布尔值等于把清单当授权）。
    /// 保留字段是为了老配置照常解析：读出来不带任何权限。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub approved_extensions: Vec<String>,
    /// 用户对每个应用的**网络授权**：应用 id → 允许访问的主机。
    ///
    /// 清单里的 `capabilities.network.hosts` 只是**申请**（模型也能写清单，
    /// 所以它不能自己生效）；真正放行的是这里，由用户在加载应用时确认。
    ///
    /// 三种状态靠"键在不在"区分：
    /// - 键不存在 —— 还没问过，加载应用时要弹确认；
    /// - `[]` —— 用户明确拒绝过，不再反复打扰；
    /// - 非空 —— 允许这些主机（会与清单申请取交集，清单改大了也不会自动扩权）。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub network_grants: BTreeMap<String, Vec<String>>,
    /// 用户对每个应用的**剪贴板授权**：应用 id → 准不准碰。
    ///
    /// 与 `network_grants` 同一套道理、独立一张表：清单里的
    /// `capabilities.clipboard` 只是申请（模型也能写清单），这里才是放行。
    /// 键在不在区分「还没问过」（挂载时弹确认）与「问过了」；
    /// 值是用户那次点的结果 —— 拒绝也要记下来，不然每次打开都追问。
    ///
    /// 一个布尔而不是"读/写"两栏：清单已经写清楚申请了哪几样，
    /// 用户这一下回答的是"准不准这个应用碰剪贴板"，没道理拆两次问。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub clipboard_grants: BTreeMap<String, bool>,
    /// 外观：明暗跟着谁走、用哪套主题。
    #[serde(default)]
    pub theme: ThemePrefs,
    /// IM 渠道：键是实例名（用户可改，用来区分多个实例）。
    ///
    /// 空表 = 没接任何聊天平台。配置在这里而不是单独的配置文件：
    /// 用户备份 `config.json` 就该带走全部设置，漏一个文件会让人困惑。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub im_channels: BTreeMap<String, zex_im::ChannelConfig>,
    /// 应用界面的位置偏好：应用 id → `panel` / `main`。
    ///
    /// 默认（不在表里）是右侧面板。位置是**每个应用**的属性：用户对计算器
    /// 可能希望常驻侧栏，对数据看板可能希望占满主区域，不该全局一个开关。
    ///
    /// 存字符串而不是枚举：这份文件是给人手改的，写错一个词应该是
    /// "忽略这一项、退回默认位置"，而不是整个配置解析失败。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub ext_placements: BTreeMap<String, String>,

    /// 工作台布局：哪些卡片、什么顺序、显不显示。
    ///
    /// 存整个列表而不是只存"隐藏了哪些"：顺序也是用户会改的东西，
    /// 而缺省列表随版本变化 —— 只记差异的话，旧配置遇到新卡片会漏掉它。
    #[serde(default)]
    pub dashboard: DashboardLayout,

    /// 侧栏「应用」那一栏是否折叠。
    ///
    /// 存进配置而不是只记在内存里：用户收起来过一次，就是想让它一直收着，
    /// 每次启动又自动撑开等于没记住。
    #[serde(default)]
    pub apps_collapsed: bool,

    /// 用户给助理设定的人格。
    ///
    /// `None` = 没设过，用默认的语气。空内容（名字和说明都空）在读取时
    /// 也会被当成没设 —— 用户把字删干净了，界面上就该回到"未设置"。
    ///
    /// 只影响提示词里的称呼和语气，不碰权限：能力边界由系统在人格段之后
    /// 另行声明，写什么进 `instruction` 都改不了。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persona: Option<zex_agent::Persona>,

    /// 用户对自己的介绍：职业、技术栈、称呼偏好、忌讳。
    ///
    /// 一段自由文本而不是结构化字段：这种东西的维度因人而异 ——
    /// 有人想写"我是后端工程师，Rust 和 Go"，有人只想说"叫我老王"。
    /// 强制分栏只会逼用户把话切碎。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_profile: Option<String>,
}

/// 外观偏好。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ThemePrefs {
    /// 明暗从哪来：`system`（默认，跟系统）、`light`、`dark`。
    ///
    /// 用字符串而不是枚举：配置是给人手改的，写错一个词应该是
    /// "忽略这一项、退回跟系统"，而不是整个配置文件解析失败。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// 用哪套主题（按 `name` 匹配 `~/.zex/themes/*.json`）。
    ///
    /// 不填或找不到就用内置那两套。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl ThemePrefs {
    /// 明暗模式。认不出来的值当"跟系统"处理。
    pub fn mode(&self) -> ThemeModePref {
        match self.mode.as_deref() {
            Some("light") => ThemeModePref::Light,
            Some("dark") => ThemeModePref::Dark,
            _ => ThemeModePref::System,
        }
    }
}

/// 明暗来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemeModePref {
    /// 跟随系统外观（默认）。
    #[default]
    System,
    /// 固定浅色。
    Light,
    /// 固定深色。
    Dark,
}

/// 解析后的运行时配置。
#[derive(Debug, Clone)]
pub struct ResolvedConfig {
    /// provider 连接配置。
    pub provider: ProviderConfig,
    /// 模型名。
    pub model: String,
    /// 默认模型所属的 provider 名。
    pub provider_name: String,
    /// 配置文件里声明的全部 provider（按名字索引）。
    ///
    /// 界面上的模型切换要能列出可选项，光有默认那一个不够。
    pub all_providers: BTreeMap<String, ProviderConfig>,
    /// 每个 provider 下可选的模型（provider → 模型名列表）。
    ///
    /// 供模型菜单做二级展示：一级机构，二级模型。
    pub models: BTreeMap<String, Vec<String>>,
    /// 用户设定的人格（已滤掉空内容）。
    pub persona: Option<zex_agent::Persona>,
    /// 用户的自我介绍（已滤掉空内容）。
    pub user_profile: Option<String>,
    /// 当前默认模型的采样参数。
    ///
    /// 只有默认那个模型带参数：切换模型走的是请求级覆盖，
    /// 那时由 `params_for` 现查，不必让 ResolvedConfig 背着全部。
    pub model_params: ModelParams,
}

impl ResolvedConfig {
    /// 查某个模型配置的参数（`provider/model` 或裸模型名）。
    pub fn params_for(&self, full: &str) -> Option<ModelParams> {
        let file = read_file_config()?;
        let (p, m) = match full.split_once('/') {
            Some((p, m)) => (p.to_string(), m.to_string()),
            None => (self.provider_name.clone(), full.to_string()),
        };
        file.providers.get(&p)?.params.get(&m).cloned()
    }
}

/// Zex 的配置目录 `~/.zex`。
pub fn config_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("ZEX_CONFIG_DIR") {
        return PathBuf::from(dir);
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join(".zex")
}

/// 加载并合并配置。
pub fn load() -> Result<ResolvedConfig> {
    let file = read_file_config().unwrap_or_default();

    // ─── 环境变量覆盖 ───
    let env_kind = std::env::var("ZEX_PROVIDER").ok();
    let env_base = std::env::var("ZEX_BASE_URL").ok();
    let env_model = std::env::var("ZEX_MODEL").ok();
    let env_key_env = std::env::var("ZEX_API_KEY_ENV").ok();

    if env_kind.is_some() || env_base.is_some() {
        let kind_str = env_kind.unwrap_or_else(|| "anthropic".to_string());
        let kind = parse_kind(&kind_str)?;
        let base_url = env_base.unwrap_or_else(|| default_base_url(kind).to_string());
        let api_key_env = env_key_env.or_else(|| default_key_env(kind).map(str::to_string));
        let model = env_model.or(file.default_model.clone()).ok_or_else(|| {
            Error::Config(
                "通过环境变量配置时，还需要 ZEX_MODEL（例如 ZEX_MODEL=claude-sonnet-4-6）".into(),
            )
        })?;
        let provider = ProviderConfig {
            kind,
            base_url,
            api_key_env,
            headers: BTreeMap::new(),
        };
        let mut all = BTreeMap::new();
        all.insert(kind_str.clone(), provider.clone());
        let mut models = BTreeMap::new();
        models.insert(
            kind_str.clone(),
            model_list(&ProviderEntry::default(), &kind_str, Some(&model)),
        );
        return Ok(ResolvedConfig {
            provider,
            model,
            provider_name: kind_str,
            all_providers: all,
            models,
            // 走环境变量配置时没有 provider 条目可查，用默认参数
            model_params: ModelParams::default(),
            // 环境变量路径没有配置文件可读，也没有人格
            persona: None,
            user_profile: None,
        });
    }

    // ─── 走配置文件 ───
    let default_model = file.default_model.clone().ok_or_else(|| {
        Error::Config(format!(
            "还没有配置模型。\n\
             方式一：创建 {}，内容形如\n{}",
            config_dir().join("config.json").display(),
            example_config()
        ))
    })?;

    // default_model 形如 "provider/model"，也允许不带动前缀
    let (provider_name, model) = match default_model.split_once('/') {
        Some((p, m)) => (p.to_string(), m.to_string()),
        None => {
            // 只有一个 provider 时允许省略前缀
            if file.providers.len() == 1 {
                (
                    file.providers.keys().next().cloned().unwrap_or_default(),
                    default_model,
                )
            } else {
                return Err(Error::Config(format!(
                    "default_model `{default_model}` 缺少 provider 前缀，应为 `provider/model`"
                )));
            }
        }
    };

    let entry = file.providers.get(&provider_name).ok_or_else(|| {
        Error::Config(format!(
            "配置里找不到 provider `{provider_name}`，已定义的有：{}",
            file.providers
                .keys()
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        ))
    })?;

    let kind = parse_kind(&entry.kind)?;
    // 收集全部 provider 供界面列出
    let mut all_providers = BTreeMap::new();
    for (name, e) in &file.providers {
        if let Ok(k) = parse_kind(&e.kind) {
            all_providers.insert(
                name.clone(),
                ProviderConfig {
                    kind: k,
                    base_url: e.base_url.clone(),
                    api_key_env: e.api_key_env.clone(),
                    headers: e.headers.clone(),
                },
            );
        }
    }

    // 每个 provider 的模型清单：默认模型的 provider 要把当前模型排进去，
    // 否则菜单里选不中正在用的那个
    let mut models = BTreeMap::new();
    for (name, e) in &file.providers {
        let cur = (name == &provider_name).then_some(model.as_str());
        models.insert(name.clone(), model_list(e, name, cur));
    }

    let model_params = entry.params.get(&model).cloned().unwrap_or_default();

    Ok(ResolvedConfig {
        provider: ProviderConfig {
            kind,
            base_url: entry.base_url.clone(),
            api_key_env: entry.api_key_env.clone(),
            headers: entry.headers.clone(),
        },
        model,
        provider_name,
        all_providers,
        models,
        model_params,
        // 空内容当没设：用户把字删干净了，就该回到默认语气
        persona: file.persona.filter(|p| !p.is_empty()),
        user_profile: file.user_profile.filter(|p| !p.trim().is_empty()),
    })
}

/// 内置的 provider → 常见模型清单。
///
/// 只是**起点**：配置里写了 `models` 就以配置为准。模型上下线比程序发版快，
/// 这里列的东西用户随时能覆盖。
fn builtin_models(provider: &str) -> &'static [&'static str] {
    // 直接查预置档案，而不是另抄一份清单。
    // 抄一份的后果是两边漂移：向导里加了通义千问，设置页的模型下拉里没有，
    // 用户会以为这个 provider 没被支持。
    let key = provider.to_ascii_lowercase();
    let name = ALIASES
        .iter()
        .find(|(alias, _)| *alias == key)
        .map(|(_, canonical)| *canonical)
        .unwrap_or(key.as_str());

    presets()
        .iter()
        .find(|p| p.name == name)
        .map(|p| p.models)
        .unwrap_or(&[])
}

/// provider 的别名 → 预置档案里的正式名。
///
/// 用户手写配置时常写 `claude`、`kimi` 这类习惯叫法，认不出来就退化成
/// "没有模型清单"，下拉框空着，看起来像坏了。
const ALIASES: &[(&str, &str)] = &[
    ("claude", "anthropic"),
    ("gpt", "openai"),
    ("kimi", "moonshot"),
    ("moonshotai", "moonshot"),
    ("glm", "zhipu"),
    ("bigmodel", "zhipu"),
    ("qwen", "qwen"),
    ("dashscope", "qwen"),
    ("tongyi", "qwen"),
    ("ernie", "qianfan"),
    ("wenxin", "qianfan"),
    ("baidu", "qianfan"),
    ("volc", "doubao"),
    ("ark", "doubao"),
    ("tencent", "hunyuan"),
    ("xunfei", "spark"),
    ("iflytek", "spark"),
    ("step", "stepfun"),
    ("silicon", "siliconflow"),
    ("siliconcloud", "siliconflow"),
    ("lingyiwanwu", "yi"),
    ("01ai", "yi"),
    ("ollama", "local"),
];

/// 一个 provider 的可选模型清单。
///
/// 顺序：配置显式声明 > 内置清单 > 当前模型兜底。
/// 当前模型永远排在第一位 —— 它是"正在用的"，不该藏在列表深处。
fn model_list(entry: &ProviderEntry, name: &str, current: Option<&str>) -> Vec<String> {
    let mut list: Vec<String> = if !entry.models.is_empty() {
        entry.models.clone()
    } else {
        builtin_models(name)
            .iter()
            .map(|s| (*s).to_string())
            .collect()
    };
    if let Some(cur) = current {
        list.retain(|m| m != cur);
        list.insert(0, cur.to_string());
    }
    list
}

/// 读取 `~/.zex/config.json`（解析失败按空配置处理）。
pub fn read_file_config() -> Option<FileConfig> {
    let path = config_dir().join("config.json");
    let text = std::fs::read_to_string(&path).ok()?;
    match serde_json::from_str(&text) {
        Ok(c) => Some(c),
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "配置文件解析失败，已忽略");
            None
        }
    }
}

// ─── 配置变更（纯数据操作，便于测试）───
//
// 这些函数只动 `FileConfig`，不碰磁盘也不碰界面。
// 放这里而不是塞在 UI 里，是因为它们最容易出错的地方是「改名之后
// 默认模型指向谁」这类边界，那正是单测该覆盖的。

/// 新增或修改一个 provider。
///
/// `editing` 非空表示这是一次改名：旧名下的模型列表和默认模型指针
/// 会一起搬到新名下 —— 不搬的话，改个名字就把整组模型弄丢了。
pub fn upsert_provider(
    cfg: &mut FileConfig,
    name: &str,
    entry: ProviderEntry,
    editing: Option<&str>,
) -> Result<()> {
    if name.trim().is_empty() {
        return Err(Error::Config("provider 名不能为空".into()));
    }
    if editing != Some(name) && cfg.providers.contains_key(name) {
        return Err(Error::Config(format!("已存在名为 `{name}` 的 provider")));
    }

    let mut entry = entry;
    if let Some(old) = editing {
        if let Some(prev) = cfg.providers.remove(old) {
            // 调用方没显式给模型时，继承旧的
            if entry.models.is_empty() {
                entry.models = prev.models;
            }
        }
        // 默认模型跟着改名走
        if let Some(dm) = &cfg.default_model {
            if let Some(rest) = dm.strip_prefix(format!("{old}/").as_str()) {
                cfg.default_model = Some(format!("{name}/{rest}"));
            }
        }
    }
    cfg.providers.insert(name.to_string(), entry);
    Ok(())
}

/// 把某个扩展 id 加进/移出固定列表，返回**操作后**是否固定。
///
/// 抽成纯函数是为了能单独测：固定列表是"用户偏好"，它出错的表现是
/// 侧边栏莫名其妙多一行或少一行，光看界面很难判断是扫描的问题还是配置的问题。
pub fn toggle_pinned(pinned: &mut Vec<String>, id: &str) -> bool {
    match pinned.iter().position(|x| x == id) {
        Some(i) => {
            pinned.remove(i);
            false
        }
        None => {
            pinned.push(id.to_string());
            true
        }
    }
}

/// 删除一个 provider，并在必要时挪走默认模型指针。
pub fn remove_provider(cfg: &mut FileConfig, name: &str) {
    cfg.providers.remove(name);
    let points_here = cfg
        .default_model
        .as_deref()
        .map(|d| d.starts_with(&format!("{name}/")))
        .unwrap_or(false);
    if points_here {
        cfg.default_model = cfg
            .providers
            .iter()
            .find_map(|(p, e)| e.models.first().map(|m| format!("{p}/{m}")));
    }
}

/// 给某个 provider 增加一个模型。
///
/// 返回 false 表示已经存在（调用方据此提示用户，而不是静默跳过）。
pub fn add_model(cfg: &mut FileConfig, provider: &str, model: &str) -> bool {
    let Some(entry) = cfg.providers.get_mut(provider) else {
        return false;
    };
    if entry.models.iter().any(|m| m == model) {
        return false;
    }
    entry.models.push(model.to_string());
    true
}

/// 移除一个模型，并在必要时改掉默认模型。
pub fn remove_model(cfg: &mut FileConfig, provider: &str, model: &str) {
    if let Some(entry) = cfg.providers.get_mut(provider) {
        entry.models.retain(|m| m != model);
    }
    let full = format!("{provider}/{model}");
    if cfg.default_model.as_deref() == Some(full.as_str()) {
        cfg.default_model = cfg
            .providers
            .get(provider)
            .and_then(|e| e.models.first())
            .map(|m| format!("{provider}/{m}"));
    }
}

/// 把配置写回 `~/.zex/config.json`。
///
/// 先写临时文件再改名：写到一半崩溃会留下半截 JSON，
/// 下次启动就读不到配置了。
pub fn save_file_config(cfg: &FileConfig) -> Result<()> {
    let dir = config_dir();
    std::fs::create_dir_all(&dir).map_err(|e| Error::Config(format!("创建配置目录失败: {e}")))?;
    let path = dir.join("config.json");
    let tmp = dir.join("config.json.tmp");
    let text = serde_json::to_string_pretty(cfg)
        .map_err(|e| Error::Config(format!("序列化配置失败: {e}")))?;
    std::fs::write(&tmp, text).map_err(|e| Error::Config(format!("写配置失败: {e}")))?;
    std::fs::rename(&tmp, &path).map_err(|e| Error::Config(format!("保存配置失败: {e}")))?;
    Ok(())
}

fn parse_kind(s: &str) -> Result<ProviderKind> {
    match s.trim().to_ascii_lowercase().as_str() {
        "anthropic" => Ok(ProviderKind::Anthropic),
        "openai" | "openai-compat" | "openai_compatible" => Ok(ProviderKind::OpenAiCompat),
        other => Err(Error::Config(format!(
            "未知的 provider 类型 `{other}`，支持：anthropic / openai-compat"
        ))),
    }
}

fn default_base_url(kind: ProviderKind) -> &'static str {
    match kind {
        ProviderKind::Anthropic => "https://api.anthropic.com",
        ProviderKind::OpenAiCompat => "https://api.openai.com",
    }
}

fn default_key_env(kind: ProviderKind) -> Option<&'static str> {
    match kind {
        ProviderKind::Anthropic => Some("ANTHROPIC_API_KEY"),
        ProviderKind::OpenAiCompat => Some("OPENAI_API_KEY"),
    }
}

/// 示例配置，用于错误提示。
pub fn example_config() -> String {
    r#"{
  "providers": {
    "anthropic": {
      "kind": "anthropic",
      "base_url": "https://api.anthropic.com",
      "api_key_env": "ANTHROPIC_API_KEY"
    },
    "local": {
      "kind": "openai-compat",
      "base_url": "http://127.0.0.1:11434/v1"
    }
  },
  "default_model": "anthropic/claude-sonnet-4-6"
}"#
    .to_string()
}

// ─── 首次运行：预置档案与启动状态 ───
//
// 这一段解决的是"装完打不开"：没有配置文件时过去直接 exit(1)，
// 而 Windows 的 GUI 进程没有控制台，那行错误提示谁也看不到 ——
// 用户看到的是双击之后窗口闪都不闪。
//
// 现在把"没有配置"当成一种正常初始状态：进向导，选一份预置档案，
// 填密钥，保存完就能用。预置档案只是把 kind / base_url / 密钥变量名
// 这些"用户不该被要求知道"的东西填好，服务商仍由用户自己选。

/// 首次配置时预置的一份服务商档案。
///
/// 只填"用户不该被要求知道"的部分：协议类型、接口地址、密钥变量名、
/// 起步模型。服务商本身仍由用户选 —— 预置不等于替用户决定。
///
/// 模型名一定会过时（厂商上下线比程序发版快），所以向导里允许改。
/// 这里给的是"大概率还能用"的起点，不是权威清单。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderPreset {
    /// 写进配置的 provider 名，同时是配置里的键。
    pub name: &'static str,
    /// 界面上显示的名字。
    pub label: &'static str,
    /// 分组：界面按这个分节显示。
    pub group: PresetGroup,
    /// `openai-compat` 或 `anthropic`。
    pub kind: &'static str,
    /// 接口地址。不带版本段时由 [`zex_llm::ProviderConfig::endpoint`] 补 `/v1`。
    pub base_url: &'static str,
    /// 密钥所在的环境变量名。`None` 表示不需要密钥（本地模型、自定义由用户填）。
    pub api_key_env: Option<&'static str>,
    /// 起步模型清单，第一个是默认选中项。
    pub models: &'static [&'static str],
    /// 一句话说明，写在卡片上。
    pub note: &'static str,
    /// 需要用户自己填接口地址（自定义服务商）。
    pub custom: bool,
}

/// 预置档案的分组。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresetGroup {
    /// 国内服务商。
    Domestic,
    /// 国际服务商。
    Global,
    /// 本地推理服务。
    Local,
    /// 自定义端点。
    Custom,
}

impl PresetGroup {
    /// 分组标题。
    pub fn title(self) -> &'static str {
        match self {
            Self::Domestic => "国内服务商",
            Self::Global => "国际服务商",
            Self::Local => "本地模型",
            Self::Custom => "其它",
        }
    }
}

/// 预置档案清单。
///
/// 顺序即界面顺序。国内服务商排在前面：这是个中文项目，
/// 大多数用户会从这些里选，而它们过去都不在列表里。
///
/// 接口地址在 2026-12 核对过。厂商改端点的成本很低，所以向导里
/// 允许用户自行修改地址与模型名 —— 写死一个过时的值不该导致配不通。
pub fn presets() -> &'static [ProviderPreset] {
    &[
        // ── 国内 ──
        ProviderPreset {
            name: "deepseek",
            label: "DeepSeek",
            group: PresetGroup::Domestic,
            kind: "openai-compat",
            base_url: "https://api.deepseek.com",
            api_key_env: Some("DEEPSEEK_API_KEY"),
            models: &["deepseek-flash", "deepseek-v4-pro"],
            note: "价格低，国内直连稳定。",
            custom: false,
        },
        ProviderPreset {
            name: "qwen",
            label: "通义千问",
            group: PresetGroup::Domestic,
            kind: "openai-compat",
            base_url: "https://dashscope.aliyuncs.com/compatible-mode/v1",
            api_key_env: Some("DASHSCOPE_API_KEY"),
            models: &["qwen-max", "qwen-plus", "qwen-turbo"],
            note: "阿里云百炼平台，兼容模式接入。",
            custom: false,
        },
        ProviderPreset {
            name: "moonshot",
            label: "月之暗面 Kimi",
            group: PresetGroup::Domestic,
            kind: "openai-compat",
            base_url: "https://api.moonshot.cn",
            api_key_env: Some("MOONSHOT_API_KEY"),
            models: &["kimi-k2", "kimi-k2-turbo"],
            note: "长文本处理见长。",
            custom: false,
        },
        ProviderPreset {
            name: "zhipu",
            label: "智谱 GLM",
            group: PresetGroup::Domestic,
            kind: "openai-compat",
            base_url: "https://open.bigmodel.cn/api/paas/v4",
            api_key_env: Some("ZHIPU_API_KEY"),
            models: &["glm-4.6", "glm-4-plus", "glm-4-flash"],
            note: "智谱开放平台，原生兼容 OpenAI 协议。",
            custom: false,
        },
        ProviderPreset {
            name: "doubao",
            label: "豆包（火山方舟）",
            group: PresetGroup::Domestic,
            kind: "openai-compat",
            base_url: "https://ark.cn-beijing.volces.com/api/v3",
            api_key_env: Some("ARK_API_KEY"),
            models: &["doubao-pro-32k", "doubao-lite-32k"],
            note: "字节跳动，需在方舟控制台创建推理接入点。",
            custom: false,
        },
        ProviderPreset {
            name: "hunyuan",
            label: "腾讯混元",
            group: PresetGroup::Domestic,
            kind: "openai-compat",
            base_url: "https://api.hunyuan.cloud.tencent.com",
            api_key_env: Some("HUNYUAN_API_KEY"),
            models: &["hunyuan-turbo", "hunyuan-lite"],
            note: "腾讯云大模型平台。",
            custom: false,
        },
        ProviderPreset {
            name: "qianfan",
            label: "文心一言（百度千帆）",
            group: PresetGroup::Domestic,
            kind: "openai-compat",
            base_url: "https://qianfan.baidubce.com/v2",
            api_key_env: Some("QIANFAN_API_KEY"),
            models: &["ernie-4.5-turbo-128k", "ernie-speed-128k"],
            note: "百度智能云千帆平台的兼容端点。",
            custom: false,
        },
        ProviderPreset {
            name: "spark",
            label: "讯飞星火",
            group: PresetGroup::Domestic,
            kind: "openai-compat",
            base_url: "https://spark-api-open.xf-yun.com",
            api_key_env: Some("SPARK_API_KEY"),
            models: &["4.0Ultra", "generalv3.5"],
            note: "讯飞开放平台，HTTP 兼容接口。",
            custom: false,
        },
        ProviderPreset {
            name: "stepfun",
            label: "阶跃星辰",
            group: PresetGroup::Domestic,
            kind: "openai-compat",
            base_url: "https://api.stepfun.com",
            api_key_env: Some("STEP_API_KEY"),
            models: &["step-2-16k", "step-1-32k"],
            note: "Step 系列，多模态推理。",
            custom: false,
        },
        ProviderPreset {
            name: "siliconflow",
            label: "硅基流动",
            group: PresetGroup::Domestic,
            kind: "openai-compat",
            base_url: "https://api.siliconflow.cn",
            api_key_env: Some("SILICONFLOW_API_KEY"),
            models: &["deepseek-ai/DeepSeek-V3", "Qwen/Qwen2.5-72B-Instruct"],
            note: "聚合平台：一把密钥调用多家开源模型。",
            custom: false,
        },
        ProviderPreset {
            name: "yi",
            label: "零一万物",
            group: PresetGroup::Domestic,
            kind: "openai-compat",
            base_url: "https://api.lingyiwanwu.com",
            api_key_env: Some("YI_API_KEY"),
            models: &["yi-lightning", "yi-large"],
            note: "Yi 系列模型。",
            custom: false,
        },
        // ── 国际 ──
        ProviderPreset {
            name: "anthropic",
            label: "Anthropic",
            group: PresetGroup::Global,
            kind: "anthropic",
            base_url: "https://api.anthropic.com",
            api_key_env: Some("ANTHROPIC_API_KEY"),
            models: &["claude-sonnet-4-6", "claude-opus-4-6", "claude-haiku-4-5"],
            note: "Claude 系列，长上下文与工具调用稳定。",
            custom: false,
        },
        ProviderPreset {
            name: "openai",
            label: "OpenAI",
            group: PresetGroup::Global,
            kind: "openai-compat",
            base_url: "https://api.openai.com",
            api_key_env: Some("OPENAI_API_KEY"),
            models: &["gpt-5", "gpt-5-mini", "o4"],
            note: "GPT 系列。",
            custom: false,
        },
        // ── 本地 ──
        ProviderPreset {
            name: "local",
            label: "本地模型（Ollama 等）",
            group: PresetGroup::Local,
            kind: "openai-compat",
            base_url: "http://127.0.0.1:11434",
            api_key_env: None,
            models: &["llama3.2", "qwen2.5", "deepseek-r1"],
            note: "本机推理，不需要密钥。需先拉取模型。",
            custom: false,
        },
        // ── 其它 ──
        ProviderPreset {
            name: "custom",
            label: "自定义服务商",
            group: PresetGroup::Custom,
            kind: "openai-compat",
            base_url: "",
            api_key_env: Some("CUSTOM_API_KEY"),
            models: &[""],
            note: "任何 OpenAI 兼容端点，地址与模型名自己填。",
            custom: true,
        },
    ]
}

/// 按一份预置档案生成配置。
///
/// 只生成一个 provider + 默认模型，不碰任何既有字段 ——
/// 调用方负责把它合并进现有配置（向导场景里是全新的）。
pub fn config_from_preset(p: &ProviderPreset) -> FileConfig {
    let models: Vec<String> = p
        .models
        .iter()
        .filter(|m| !m.is_empty())
        .map(|m| (*m).to_string())
        .collect();
    let first = models.first().cloned().unwrap_or_default();

    let mut providers = BTreeMap::new();
    providers.insert(
        p.name.to_string(),
        ProviderEntry {
            kind: p.kind.to_string(),
            base_url: p.base_url.to_string(),
            api_key_env: p.api_key_env.map(str::to_string),
            headers: BTreeMap::new(),
            models,
            params: BTreeMap::new(),
        },
    );
    FileConfig {
        providers,
        default_model: if first.is_empty() {
            None
        } else {
            Some(format!("{}/{}", p.name, first))
        },
        ..FileConfig::default()
    }
}

/// 把一份预置档案并进现有配置。
///
/// 向导保存时用这个，而不是整份覆盖：用户可能已经配了好几组 provider，
/// 只是缺 `default_model` —— 那种配置能被解析，会走到"需要配置"这条路上。
/// 覆盖等于把人家攒下的设置删了。
///
/// 同名的 provider 以预置档案为准（用户刚在向导里选的，意图更新）。
pub fn merge_preset(existing: FileConfig, p: &ProviderPreset) -> FileConfig {
    let mut out = existing;
    let add = config_from_preset(p);
    out.providers.extend(add.providers);
    out.default_model = add.default_model;
    out
}

/// 启动时为什么需要配置。
///
/// 分开记是因为处理方式不同：「没有文件」可以直接引导，
/// 「文件坏了」必须先保住现场，否则用户会在不知情的情况下丢掉原有设置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetupReason {
    /// 配置目录里没有 `config.json`。
    NoConfig,
    /// 有文件但解析失败，已备份原文件。
    BrokenConfig {
        /// 原文件的备份路径。备份失败时为 `None`。
        backup: Option<PathBuf>,
        /// serde 给出的解析错误。
        detail: String,
    },
    /// 文件存在，但没有 `default_model`。
    NoModel,
    /// `default_model` 指向的 provider 在配置里不存在。
    UnknownProvider {
        /// 配置里写的名字。
        want: String,
        /// 实际定义了的名字。
        have: Vec<String>,
    },
    /// 其它配置错误（例如环境变量缺了配套项）。
    Other(String),
}

impl SetupReason {
    /// 给用户看的一句话。
    pub fn summary(&self) -> String {
        match self {
            Self::NoConfig => "还没有配置模型服务".to_string(),
            Self::BrokenConfig { backup, .. } => match backup {
                Some(p) => format!("原有配置文件无法解析，已备份为 {}，请重新配置", p.display()),
                None => "原有配置文件无法解析，且备份失败——请先手动备份再继续".to_string(),
            },
            Self::NoModel => "配置文件里没有指定默认模型".to_string(),
            Self::UnknownProvider { want, have } => format!(
                "默认模型指向 `{want}`，但配置里只定义了：{}",
                if have.is_empty() {
                    "（无）".to_string()
                } else {
                    have.join("、")
                }
            ),
            Self::Other(e) => e.clone(),
        }
    }
}

/// 启动结论：要么可以正常跑，要么需要用户先配一下。
#[derive(Debug, Clone)]
pub enum Startup {
    /// 配置齐备。
    Ready(Box<ResolvedConfig>),
    /// 需要配置，附带原因。
    NeedsSetup(SetupReason),
}

/// 判断当前能否启动。
///
/// 与 [`load`] 的区别只在于"失败了怎么办"：`load` 返回错误让调用方
/// 自己决定，这里把错误翻译成"要不要进向导"。GUI 用这个，
/// CLI 仍然用 `load` —— 终端里报错是合适的，弹窗口不合适。
pub fn startup_state() -> Startup {
    match load() {
        Ok(cfg) => return Startup::Ready(Box::new(cfg)),
        Err(e) => {
            // 环境变量配置失败时，问题不在文件上，原样把错误交出去
            if std::env::var("ZEX_PROVIDER").is_ok() || std::env::var("ZEX_BASE_URL").is_ok() {
                return Startup::NeedsSetup(SetupReason::Other(e.to_string()));
            }
        }
    }

    classify_config_at(&config_dir().join("config.json"))
}

/// 只看文件本身判断启动状态（不含环境变量覆盖）。
///
/// 与 [`startup_state`] 分开是为了可测：测试要能指定任意路径，
/// 而不是去改全局的 `ZEX_CONFIG_DIR`（测试并发时会互相踩）。
fn classify_config_at(path: &std::path::Path) -> Startup {
    match std::fs::read_to_string(path) {
        Ok(text) => match serde_json::from_str::<FileConfig>(&text) {
            Err(e) => {
                // 先备份再让用户重配：不备份的话，向导保存会直接覆盖，
                // 用户几个月攒下的设置就没了
                let backup = backup_broken_config(path).ok();
                Startup::NeedsSetup(SetupReason::BrokenConfig {
                    backup,
                    detail: e.to_string(),
                })
            }
            Ok(file) => match &file.default_model {
                None => Startup::NeedsSetup(SetupReason::NoModel),
                Some(dm) => {
                    let provider = dm.split_once('/').map(|(p, _)| p.to_string());
                    match provider {
                        Some(name) if !file.providers.contains_key(&name) => {
                            Startup::NeedsSetup(SetupReason::UnknownProvider {
                                want: name,
                                have: file.providers.keys().cloned().collect(),
                            })
                        }
                        _ => Startup::NeedsSetup(SetupReason::Other(
                            "配置已读取，但合并后的结果不可用".to_string(),
                        )),
                    }
                }
            },
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Startup::NeedsSetup(SetupReason::NoConfig)
        }
        Err(e) => Startup::NeedsSetup(SetupReason::Other(format!(
            "无法读取 {}：{e}",
            path.display()
        ))),
    }
}

/// 把无法解析的配置挪到一边，返回备份路径。
///
/// 用时间戳而不是固定后缀：同一秒内连续启动两次不能互相覆盖。
/// 时间戳仍可能撞（两次都落在同一秒），所以撞了就加序号。
pub fn backup_broken_config(path: &std::path::Path) -> Result<PathBuf> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    for n in 0..100 {
        let name = if n == 0 {
            format!("config.json.broken-{stamp}")
        } else {
            format!("config.json.broken-{stamp}-{n}")
        };
        let dst = path.with_file_name(name);
        if dst.exists() {
            continue;
        }
        std::fs::rename(path, &dst)
            .map_err(|e| Error::Config(format!("备份损坏的配置失败: {e}")))?;
        return Ok(dst);
    }
    Err(Error::Config("备份损坏的配置失败：重名次数过多".into()))
}

/// 把密钥写进 `~/.zex/.env`。
///
/// 密钥不进 `config.json`：那个文件常被打印、贴进 issue、纳入版本控制。
/// `.env` 单独存、单独限权，配置里只留变量名（见模块文档）。
///
/// 已有同名行则替换，没有则追加 —— 不能整份覆盖，用户可能还配了别的服务商。
pub fn save_api_key(var: &str, value: &str) -> Result<()> {
    save_api_key_at(&config_dir(), var, value)?;
    // 当前进程立刻生效，不必等重启
    set_env(var, value);
    Ok(())
}

/// [`save_api_key`] 的可测版本：目录由调用方给，不碰全局环境变量。
fn save_api_key_at(dir: &std::path::Path, var: &str, value: &str) -> Result<()> {
    std::fs::create_dir_all(dir).map_err(|e| Error::Config(format!("创建配置目录失败: {e}")))?;
    let path = dir.join(".env");

    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    let mut out = String::new();
    let mut replaced = false;
    for line in existing.lines() {
        let key = line.split_once('=').map(|(k, _)| k.trim()).unwrap_or("");
        if key == var {
            out.push_str(&format!("{var}={value}\n"));
            replaced = true;
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    if !replaced {
        out.push_str(&format!("{var}={value}\n"));
    }

    let tmp = dir.join(".env.tmp");
    std::fs::write(&tmp, &out).map_err(|e| Error::Config(format!("写密钥失败: {e}")))?;
    // 只给本人读写。Windows 上这个权限位不生效，忽略错误即可
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, &path).map_err(|e| Error::Config(format!("保存密钥失败: {e}")))?;
    Ok(())
}

/// 读 `~/.zex/.env` 并注入环境变量。
///
/// 过去这一步是缺的：文档教用户把密钥写进 `.env`，却没有代码去读它，
/// 于是只有那些自己在 shell 里 export 过的人才配得通。向导写完密钥
/// 必须立即生效，所以启动时要先加载这个文件。
///
/// 已存在的环境变量优先 —— 用户在 shell 里显式指定的值不该被文件覆盖。
pub fn load_env_file() {
    load_env_file_from(&config_dir().join(".env"));
}

/// [`load_env_file`] 的可测版本：路径由调用方给。
///
/// 返回值是"实际设置了几个变量"，只用于测试与日志。
fn load_env_file_from(path: &std::path::Path) -> usize {
    let Ok(text) = std::fs::read_to_string(path) else {
        return 0;
    };
    let mut applied = 0;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let k = k.trim();
        // `export KEY=v` 是 .env 里常见的写法（照抄 shell 脚本来的）。
        // 不摘掉 `export ` 就会建出一个名叫 `export KEY` 的变量，
        // 真正要的那个仍然是空的 —— 而且很难看出来。
        let k = k.strip_prefix("export ").unwrap_or(k).trim();
        let v = v.trim();
        if k.is_empty() || std::env::var_os(k).is_some() {
            continue;
        }
        set_env(k, v.trim_matches('"').trim_matches('\''));
        applied += 1;
    }
    applied
}

/// 设置环境变量。
///
/// `std::env::set_var` 在 2024 edition 里是 unsafe：多线程环境下改环境
/// 是数据竞争。这里的调用点只在启动早期（工作线程还没起来）和保存
/// 密钥时（写完之后立刻重新加载）发生，不并发。
#[allow(unsafe_code)]
fn set_env(k: &str, v: &str) {
    // SAFETY: 调用点都在工作线程创建之前，或由 UI 线程串行调用。
    unsafe {
        std::env::set_var(k, v);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_list_falls_back_to_builtin() {
        // 配置里没写 models 时按 provider 名给一份起点
        let e = ProviderEntry::default();
        let list = model_list(&e, "deepseek", Some("deepseek-flash"));
        // 正在用的模型永远排第一
        assert_eq!(list[0], "deepseek-flash");
        assert!(list.iter().any(|m| m == "deepseek-v4-pro"));
        // 内置清单里也有它，但不能出现两次
        assert_eq!(list.iter().filter(|m| *m == "deepseek-flash").count(), 1);
    }

    #[test]
    fn model_list_prefers_configured() {
        let e = ProviderEntry {
            models: vec!["a".into(), "b".into()],
            ..Default::default()
        };
        let list = model_list(&e, "deepseek", Some("b"));
        assert_eq!(list, vec!["b".to_string(), "a".to_string()]);
    }

    #[test]
    fn unknown_provider_still_lists_current_model() {
        // 没见过的 provider 名不该让菜单变空
        let e = ProviderEntry::default();
        let list = model_list(&e, "my-local-llama", Some("llama-3"));
        assert_eq!(list, vec!["llama-3".to_string()]);
    }

    #[test]
    fn parses_both_kinds() {
        assert!(matches!(
            parse_kind("anthropic"),
            Ok(ProviderKind::Anthropic)
        ));
        assert!(matches!(
            parse_kind("openai"),
            Ok(ProviderKind::OpenAiCompat)
        ));
        assert!(matches!(
            parse_kind("openai-compat"),
            Ok(ProviderKind::OpenAiCompat)
        ));
        assert!(matches!(
            parse_kind("ANTHROPIC"),
            Ok(ProviderKind::Anthropic)
        ));
    }

    #[test]
    fn rejects_unknown_kind() {
        assert!(parse_kind("gemini").is_err());
    }

    #[test]
    fn every_preset_yields_a_usable_config() {
        // 预置档案写错一个字，用户第一次启动就卡住。这里逐个验：
        // 生成的配置能序列化、能解析、默认模型指向存在的 provider
        for p in presets() {
            let cfg = config_from_preset(p);
            let text = serde_json::to_string(&cfg).unwrap();
            let back: FileConfig = serde_json::from_str(&text).unwrap();
            let entry = back
                .providers
                .get(p.name)
                .unwrap_or_else(|| panic!("预置 `{}` 没生成 provider", p.label));

            assert_eq!(entry.kind, p.kind);
            assert_eq!(entry.base_url, p.base_url);
            assert!(
                !p.base_url.ends_with('/'),
                "预置 `{}` 的地址带尾斜杠",
                p.label
            );

            // 自定义档案的地址与模型由用户填，生成结果里为空是预期的
            if p.custom {
                assert!(p.base_url.is_empty());
                assert!(back.default_model.is_none(), "自定义档案不该预置默认模型");
                continue;
            }

            let first = p.models.first().expect("每个预置至少要有一个模型");
            assert!(!first.is_empty(), "预置 `{}` 的模型名是空的", p.label);
            let dm = back
                .default_model
                .as_deref()
                .unwrap_or_else(|| panic!("预置 `{}` 没有默认模型", p.label));
            assert_eq!(dm, format!("{}/{}", p.name, first));
            assert_eq!(entry.models, p.models.to_vec());

            // 地址要么是裸域（`endpoint()` 补 /v1 正好对），
            // 要么路径本身以版本段结尾（不再补）。
            // 危险的是第三种：带了路径却不以版本段结尾 —— 会被补成
            // `/api/paas/v1/chat/...` 这种 404，而用户看不出原因。
            let after_scheme = p.base_url.split("://").nth(1).unwrap_or(p.base_url);
            if after_scheme.contains('/') {
                let last = p.base_url.rsplit('/').next().unwrap_or("");
                let versioned = last.len() > 1
                    && last.starts_with('v')
                    && last[1..].chars().all(|c| c.is_ascii_digit());
                assert!(
                    versioned,
                    "预置 `{}` 的地址 `{}` 带路径但不以版本段结尾，endpoint() 会再补 /v1 拼出 404",
                    p.label, p.base_url
                );
            }
        }
    }

    #[test]
    fn preset_without_key_env_is_local() {
        let local = presets()
            .iter()
            .find(|p| p.api_key_env.is_none())
            .expect("必须有一个免密钥的预置，否则没密钥的用户无法启动");
        assert!(local.base_url.contains("127.0.0.1") || local.base_url.contains("localhost"));
    }

    #[test]
    fn classify_reports_missing_config() {
        let dir = tempfile::tempdir().unwrap();
        match classify_config_at(&dir.path().join("config.json")) {
            Startup::NeedsSetup(SetupReason::NoConfig) => {}
            other => panic!("应判为缺配置，实际 {other:?}"),
        }
    }

    #[test]
    fn classify_backs_up_broken_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, "{ 这不是 JSON").unwrap();

        match classify_config_at(&path) {
            Startup::NeedsSetup(SetupReason::BrokenConfig { backup, .. }) => {
                let backup = backup.expect("必须备份原文件");
                assert!(backup.exists(), "备份文件不存在");
                assert!(
                    backup
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with("config.json.broken-"),
                    "备份名不对: {}",
                    backup.display()
                );
                // 原文件已被移走，向导保存时就不会覆盖它
                assert!(!path.exists(), "原文件应已移走");
                // 备份内容必须与原文件一致，否则等于销毁证据
                let kept = std::fs::read_to_string(&backup).unwrap();
                assert_eq!(kept, "{ 这不是 JSON");
            }
            other => panic!("应判为损坏，实际 {other:?}"),
        }
    }

    #[test]
    fn backups_never_overwrite_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut made = Vec::new();
        for _ in 0..3 {
            std::fs::write(&path, "坏").unwrap();
            made.push(backup_broken_config(&path).unwrap());
        }
        let uniq: std::collections::BTreeSet<_> = made.iter().collect();
        assert_eq!(uniq.len(), 3, "备份路径必须互不相同: {made:?}");
        for p in &made {
            assert!(p.exists());
        }
    }

    #[test]
    fn classify_reports_missing_model() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, r#"{"providers":{}}"#).unwrap();
        match classify_config_at(&path) {
            Startup::NeedsSetup(SetupReason::NoModel) => {}
            other => panic!("应判为缺默认模型，实际 {other:?}"),
        }
    }

    #[test]
    fn classify_reports_unknown_provider() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            r#"{"providers":{"anthropic":{"kind":"anthropic","base_url":"https://api.anthropic.com"}},
                "default_model":"deepseek/deepseek-flash"}"#,
        )
        .unwrap();
        match classify_config_at(&path) {
            Startup::NeedsSetup(SetupReason::UnknownProvider { want, have }) => {
                assert_eq!(want, "deepseek");
                assert_eq!(have, vec!["anthropic".to_string()]);
            }
            other => panic!("应判为 provider 不存在，实际 {other:?}"),
        }
    }

    #[test]
    fn reason_summaries_are_readable() {
        // 这些文案会直接显示在向导首屏，不能是 Debug 输出
        let cases = [
            SetupReason::NoConfig,
            SetupReason::NoModel,
            SetupReason::BrokenConfig {
                backup: Some(PathBuf::from("/tmp/config.json.broken-1")),
                detail: "expected value".into(),
            },
            SetupReason::UnknownProvider {
                want: "x".into(),
                have: vec!["y".into()],
            },
        ];
        for c in cases {
            let s = c.summary();
            assert!(!s.is_empty());
            assert!(!s.contains("SetupReason"), "文案里漏了内部名字: {s}");
        }
    }

    #[test]
    fn api_key_replaces_existing_line_and_keeps_others() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(".env"),
            "ANTHROPIC_API_KEY=old\nOTHER=keep\n",
        )
        .unwrap();

        save_api_key_at(dir.path(), "ANTHROPIC_API_KEY", "new").unwrap();
        let text = std::fs::read_to_string(dir.path().join(".env")).unwrap();
        assert!(text.contains("ANTHROPIC_API_KEY=new"));
        assert!(!text.contains("ANTHROPIC_API_KEY=old"));
        assert!(text.contains("OTHER=keep"), "别的密钥被冲掉了: {text}");
        assert_eq!(
            text.lines()
                .filter(|l| l.starts_with("ANTHROPIC_API_KEY="))
                .count(),
            1,
            "出现了重复行: {text}"
        );
    }

    #[test]
    fn api_key_appends_when_absent() {
        let dir = tempfile::tempdir().unwrap();
        save_api_key_at(dir.path(), "DEEPSEEK_API_KEY", "sk-x").unwrap();
        let text = std::fs::read_to_string(dir.path().join(".env")).unwrap();
        assert_eq!(text.trim(), "DEEPSEEK_API_KEY=sk-x");
    }

    #[test]
    fn env_file_is_parsed_and_quotes_stripped() {
        // 这个功能此前完全缺失：文档教用户把密钥写进 `.env`，
        // 却没有代码读它 —— 只有自己在 shell 里 export 过的人才配得通。
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".env");
        std::fs::write(
            &path,
            "# 注释行\nZEX_TEST_ENV_A=plain\nZEX_TEST_ENV_B=\"quoted\"\nexport ZEX_TEST_ENV_C=has_export\n",
        )
        .unwrap();

        let n = load_env_file_from(&path);
        assert_eq!(std::env::var("ZEX_TEST_ENV_A").unwrap(), "plain");
        assert_eq!(std::env::var("ZEX_TEST_ENV_B").unwrap(), "quoted");
        // `export KEY=v` 也要认：这是 .env 里很常见的写法
        assert_eq!(std::env::var("ZEX_TEST_ENV_C").unwrap(), "has_export");
        assert_eq!(n, 3);
    }

    #[test]
    fn env_file_does_not_override_existing() {
        // 用户在 shell 里显式给的优先级更高：文件不该盖掉它
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".env");
        // SAFETY: 测试进程里没有其它线程在读写这个变量
        #[allow(unsafe_code)]
        unsafe {
            std::env::set_var("ZEX_TEST_ENV_EXIST", "from-shell");
        }
        std::fs::write(&path, "ZEX_TEST_ENV_EXIST=from-file\n").unwrap();
        load_env_file_from(&path);
        assert_eq!(std::env::var("ZEX_TEST_ENV_EXIST").unwrap(), "from-shell");
    }

    #[test]
    fn env_file_missing_is_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load_env_file_from(&dir.path().join(".env")), 0);
    }

    #[test]
    fn merge_preset_keeps_other_providers() {
        // 用户已经有 anthropic 和 openai，只是没设 default_model。
        // 向导选 deepseek 之后，前面两个必须还在。
        let mut existing = FileConfig::default();
        existing.providers.insert(
            "anthropic".into(),
            ProviderEntry {
                kind: "anthropic".into(),
                base_url: "https://api.anthropic.com".into(),
                ..ProviderEntry::default()
            },
        );
        existing.providers.insert(
            "openai".into(),
            ProviderEntry {
                kind: "openai-compat".into(),
                base_url: "https://api.openai.com".into(),
                ..ProviderEntry::default()
            },
        );
        assert!(existing.default_model.is_none());

        let preset = presets().iter().find(|p| p.name == "deepseek").unwrap();
        let merged = merge_preset(existing, preset);

        assert_eq!(merged.providers.len(), 3);
        assert!(merged.providers.contains_key("anthropic"));
        assert!(merged.providers.contains_key("openai"));
        assert!(merged.providers.contains_key("deepseek"));
        assert_eq!(
            merged.default_model.as_deref(),
            Some("deepseek/deepseek-flash")
        );
    }

    #[test]
    fn merge_preset_overrides_same_name() {
        // 同名时以这次选的为准：用户刚在向导里点过它
        let mut existing = FileConfig::default();
        existing.providers.insert(
            "deepseek".into(),
            ProviderEntry {
                kind: "openai-compat".into(),
                base_url: "https://old.example.com".into(),
                ..ProviderEntry::default()
            },
        );
        let preset = presets().iter().find(|p| p.name == "deepseek").unwrap();
        let merged = merge_preset(existing, preset);
        assert_eq!(
            merged.providers["deepseek"].base_url, preset.base_url,
            "同名 provider 应该被这次选择覆盖"
        );
    }

    #[test]
    fn merge_preset_from_empty_equals_fresh() {
        let preset = &presets()[0];
        let merged = merge_preset(FileConfig::default(), preset);
        let fresh = config_from_preset(preset);
        assert_eq!(merged.providers.len(), fresh.providers.len());
        assert_eq!(merged.default_model, fresh.default_model);
    }

    #[test]
    fn aliases_point_at_real_presets() {
        // 别名写错一个字母，用户的习惯叫法就认不出来，
        // 模型下拉空着，看起来像这个 provider 坏了
        for (alias, canonical) in ALIASES {
            assert!(
                presets().iter().any(|p| p.name == *canonical),
                "别名 `{alias}` 指向的 `{canonical}` 不在预置清单里"
            );
        }
    }

    #[test]
    fn alias_actually_resolves() {
        // 走一遍真实查询路径，而不是只看表
        let claude = builtin_models("claude");
        assert!(
            claude.iter().any(|m| m.contains("claude")),
            "claude 别名没解析到模型"
        );
        let kimi = builtin_models("kimi");
        assert!(!kimi.is_empty(), "kimi 别名没解析到模型");
        // 大小写不敏感
        assert_eq!(builtin_models("KIMI"), builtin_models("kimi"));
        // 不认识的 provider 给空清单（而不是 panic 或乱猜）
        assert!(builtin_models("no-such-provider").is_empty());
    }

    #[test]
    fn domestic_major_providers_are_present() {
        // 国内主流厂商漏一个，用户就得自己手写配置（很多人到这一步就放弃了）。
        // 这里钉住清单，删掉任何一个都会让测试红
        let want = [
            "deepseek",
            "qwen",
            "moonshot",
            "zhipu",
            "doubao",
            "hunyuan",
            "qianfan",
            "spark",
            "stepfun",
            "siliconflow",
            "yi",
        ];
        let names: Vec<&str> = presets().iter().map(|p| p.name).collect();
        for w in want {
            assert!(names.contains(&w), "缺少国内预置：{w}（现有：{names:?}）");
        }
    }

    #[test]
    fn every_group_has_at_least_one_preset() {
        for group in [
            PresetGroup::Domestic,
            PresetGroup::Global,
            PresetGroup::Local,
            PresetGroup::Custom,
        ] {
            assert!(
                presets().iter().any(|p| p.group == group),
                "分组 `{}` 是空的，界面上会渲染出一个空标题",
                group.title()
            );
        }
    }

    #[test]
    fn provider_names_are_unique() {
        let mut seen = std::collections::BTreeSet::new();
        for p in presets() {
            assert!(seen.insert(p.name), "预置名重复: {}", p.name);
            assert!(
                zex_extension::store_db::valid_app_id(p.name),
                "预置名 `{}` 不能直接做配置键",
                p.name
            );
        }
    }

    /// 出厂布局：五张卡片、都可见、顺序固定。
    #[test]
    fn default_dashboard_has_five_visible_cards() {
        let d = DashboardLayout::default();
        let ids: Vec<&str> = d.cards.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["composer", "failed", "running", "done", "tips"]);
        assert!(d.cards.iter().all(|c| c.visible));
    }

    /// 老配置没有这个字段 → 用默认布局，不能解析失败。
    #[test]
    fn missing_dashboard_is_fine() {
        let text = r#"{"providers":{},"mcp_servers":{}}"#;
        let cfg: FileConfig = serde_json::from_str(text).unwrap();
        assert_eq!(cfg.dashboard.cards.len(), 5);
    }

    /// 用户只写了部分卡片：缺的要补回来，否则那张卡片凭空消失。
    #[test]
    fn normalized_restores_missing_cards() {
        let layout = DashboardLayout {
            cards: vec![CardSlot {
                id: "composer".into(),
                visible: true,
                limit: None,
                width: None,
            }],
            row_height: None,
        };
        let n = layout.normalized();
        assert_eq!(n.cards.len(), 5, "其余四张应被补上");
        assert_eq!(n.cards[0].id, "composer", "用户给的顺序要保留");
    }

    /// 不认识的 id 要丢掉，不能让它占着位置。
    ///
    /// 注意用**不带 `ext:` 前缀**的名字：那个前缀被视为"可能存在的扩展卡片"，
    /// 一律保留（见 `normalized_keeps_extension_cards`）。
    #[test]
    fn normalized_drops_unknown_cards() {
        let layout = DashboardLayout {
            cards: vec![
                CardSlot {
                    id: "legacy-thing".into(),
                    visible: true,
                    limit: None,
                    width: None,
                },
                CardSlot {
                    id: "done".into(),
                    visible: true,
                    limit: None,
                    width: None,
                },
            ],
            row_height: None,
        };
        let n = layout.normalized();
        assert!(n.cards.iter().all(|c| c.id != "legacy-thing"));
        assert_eq!(n.cards.len(), 5);
    }

    /// 扩展卡片不能在内置卡片的过滤里被误伤。
    ///
    /// `normalized` 判断不了 `ext:` 后面那个 id 是否真的装过（要扫目录），
    /// 所以一律保留 —— 渲染时找不到自然跳过，写入时工具会校验。
    #[test]
    fn normalized_keeps_extension_cards() {
        let layout = DashboardLayout {
            cards: vec![
                CardSlot {
                    id: "ext:weather".into(),
                    visible: true,
                    limit: None,
                    width: None,
                },
                CardSlot {
                    id: "composer".into(),
                    visible: true,
                    limit: None,
                    width: None,
                },
            ],
            row_height: None,
        };
        let n = layout.normalized();
        assert!(
            n.cards.iter().any(|c| c.id == "ext:weather"),
            "扩展卡片要保留"
        );
        assert_eq!(n.cards[0].id, "ext:weather", "顺序也不能变");
        assert_eq!(n.cards.len(), 6, "内置 5 张 + 扩展 1 张");
    }

    /// 宽度默认值：内置卡片整行、扩展卡片半行，手改越界要夹住。
    ///
    /// 夹而不是报错：手改配置写成 9 列不该让整块工作台打不开，
    /// 行为可预测（当 6 列用）比"崩掉"好。
    #[test]
    fn card_columns_default_and_clamp() {
        let slot = |id: &str, width: Option<u8>| CardSlot {
            id: id.into(),
            visible: true,
            limit: None,
            width,
        };
        assert_eq!(
            slot("composer", None).columns(),
            GRID_COLUMNS,
            "内置默认整行"
        );
        assert_eq!(slot("ext:weather", None).columns(), 3, "扩展默认半行");
        assert_eq!(slot("ext:weather", Some(1)).columns(), 1);
        assert_eq!(slot("ext:weather", Some(6)).columns(), 6);
        assert_eq!(
            slot("ext:weather", Some(9)).columns(),
            GRID_COLUMNS,
            "越界夹到上界"
        );
        assert_eq!(slot("ext:weather", Some(0)).columns(), 1, "0 列夹到 1");
    }

    /// 布局要能往返：顺序和显隐都被记住。
    #[test]
    fn dashboard_survives_round_trip() {
        let mut cfg = FileConfig::default();
        cfg.dashboard.cards.reverse();
        cfg.dashboard.cards[0].visible = false;
        cfg.dashboard.cards[0].limit = Some(3);
        let text = serde_json::to_string(&cfg).unwrap();
        let back: FileConfig = serde_json::from_str(&text).unwrap();
        assert_eq!(back.dashboard.cards[0].id, "tips");
        assert!(!back.dashboard.cards[0].visible);
        assert_eq!(back.dashboard.cards[0].limit, Some(3));
    }

    #[test]
    fn ext_placements_survive_round_trip() {
        // 位置偏好是"记住用户的选择"，读写必须无损
        let mut cfg = FileConfig::default();
        cfg.ext_placements.insert("dashboard".into(), "main".into());
        let text = serde_json::to_string(&cfg).unwrap();
        let back: FileConfig = serde_json::from_str(&text).unwrap();
        assert_eq!(
            back.ext_placements.get("dashboard").map(String::as_str),
            Some("main")
        );
    }

    #[test]
    fn missing_ext_placements_is_fine() {
        // 老配置里没有这个键：不能因此解析失败
        let cfg: FileConfig = serde_json::from_str(r#"{"providers":{}}"#).unwrap();
        assert!(cfg.ext_placements.is_empty());
    }

    /// 人格要能在配置文件里往返：用户手改 json 加一段，程序得认。
    #[test]
    fn persona_round_trips_through_config() {
        let cfg = FileConfig {
            persona: Some(zex_agent::Persona {
                name: "小助".into(),
                instruction: "温和耐心。".into(),
            }),
            ..Default::default()
        };
        let text = serde_json::to_string(&cfg).unwrap();
        assert!(text.contains("小助"), "应该真的写进 json");

        let back: FileConfig = serde_json::from_str(&text).unwrap();
        let p = back.persona.expect("要能读回来");
        assert_eq!(p.name, "小助");
        assert_eq!(p.instruction, "温和耐心。");
    }

    /// 用户介绍要能在配置文件里往返。
    #[test]
    fn user_profile_round_trips() {
        let cfg = FileConfig {
            user_profile: Some("后端工程师，叫我老王。".into()),
            ..Default::default()
        };
        let text = serde_json::to_string(&cfg).unwrap();
        let back: FileConfig = serde_json::from_str(&text).unwrap();
        assert_eq!(back.user_profile.as_deref(), Some("后端工程师，叫我老王。"));
    }

    /// 老配置里没有这个键：不能因此解析失败。
    #[test]
    fn missing_persona_is_fine() {
        let cfg: FileConfig = serde_json::from_str(r#"{"providers":{}}"#).unwrap();
        assert!(cfg.persona.is_none());
    }

    /// 没设人格时不该往 json 里写空键 —— 配置文件越干净越好。
    #[test]
    fn no_persona_means_no_key() {
        let cfg = FileConfig::default();
        let text = serde_json::to_string(&cfg).unwrap();
        assert!(!text.contains("persona"), "没设就不该有这一项：{text}");
    }

    #[test]
    fn config_dir_is_under_home() {
        let d = config_dir();
        assert!(d.ends_with(".zex") || std::env::var("ZEX_CONFIG_DIR").is_ok());
    }

    #[test]
    fn file_config_roundtrip() {
        let json = example_config();
        let c: FileConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(c.providers.len(), 2);
        assert_eq!(
            c.default_model.as_deref(),
            Some("anthropic/claude-sonnet-4-6")
        );
        assert_eq!(c.providers["local"].api_key_env, None);
    }

    #[test]
    fn provider_without_key_env_is_allowed() {
        // 本地 Ollama 不需要鉴权
        let c: FileConfig = serde_json::from_str(
            r#"{"providers":{"o":{"kind":"openai-compat","base_url":"http://localhost:11434/v1"}}}"#,
        )
        .unwrap();
        assert!(c.providers["o"].api_key_env.is_none());
    }

    fn entry(models: &[&str]) -> ProviderEntry {
        ProviderEntry {
            kind: "openai-compat".into(),
            base_url: "https://example.com/v1".into(),
            api_key_env: Some("KEY".into()),
            headers: Default::default(),
            models: models.iter().map(|s| s.to_string()).collect(),
            params: Default::default(),
        }
    }

    fn cfg_with() -> FileConfig {
        let mut c = FileConfig::default();
        c.providers.insert("a".into(), entry(&["m1", "m2"]));
        c.default_model = Some("a/m1".into());
        c
    }

    #[test]
    fn add_provider_then_read_back() {
        let mut c = FileConfig::default();
        upsert_provider(&mut c, "p", entry(&["x"]), None).unwrap();
        assert_eq!(c.providers["p"].models, vec!["x"]);
    }

    #[test]
    fn rejects_duplicate_name_on_create() {
        let mut c = cfg_with();
        let e = upsert_provider(&mut c, "a", entry(&["n"]), None);
        assert!(e.is_err(), "同名新增应当被拒绝");
    }

    #[test]
    fn rename_keeps_models_and_default() {
        let mut c = cfg_with();
        // 改名时调用方不给模型，应当继承旧的
        let mut e = entry(&[]);
        e.base_url = "https://new/v1".into();
        upsert_provider(&mut c, "b", e, Some("a")).unwrap();

        assert!(!c.providers.contains_key("a"), "旧名应当消失");
        assert_eq!(
            c.providers["b"].models,
            vec!["m1", "m2"],
            "模型列表要跟过来"
        );
        assert_eq!(
            c.default_model.as_deref(),
            Some("b/m1"),
            "默认模型要跟着改名"
        );
        assert_eq!(c.providers["b"].base_url, "https://new/v1");
    }

    #[test]
    fn remove_provider_moves_default_pointer() {
        let mut c = cfg_with();
        c.providers.insert("b".into(), entry(&["n1"]));
        remove_provider(&mut c, "a");

        assert!(!c.providers.contains_key("a"));
        // 默认原来指向 a/m1，a 没了要挪到一个还活着的
        assert_eq!(c.default_model.as_deref(), Some("b/n1"));
    }

    #[test]
    fn remove_last_provider_clears_default() {
        let mut c = cfg_with();
        remove_provider(&mut c, "a");
        assert!(c.default_model.is_none(), "没有 provider 时默认模型应为空");
    }

    #[test]
    fn add_model_dedups() {
        let mut c = cfg_with();
        assert!(!add_model(&mut c, "a", "m1"), "已存在的模型不该重复加入");
        assert!(add_model(&mut c, "a", "m3"));
        assert_eq!(c.providers["a"].models, vec!["m1", "m2", "m3"]);
    }

    #[test]
    fn remove_default_model_falls_back() {
        let mut c = cfg_with();
        remove_model(&mut c, "a", "m1");
        assert_eq!(c.providers["a"].models, vec!["m2"]);
        assert_eq!(
            c.default_model.as_deref(),
            Some("a/m2"),
            "默认要换成剩下的第一个"
        );
    }

    #[test]
    fn remove_non_default_model_keeps_default() {
        let mut c = cfg_with();
        remove_model(&mut c, "a", "m2");
        assert_eq!(c.default_model.as_deref(), Some("a/m1"));
    }

    #[test]
    fn model_params_round_trip_json() {
        let json = r#"{
            "kind": "openai-compat",
            "base_url": "https://x/v1",
            "models": ["m1"],
            "params": { "m1": { "temperature": 0.3, "max_tokens": 2048 } }
        }"#;
        let e: ProviderEntry = serde_json::from_str(json).expect("应能解析");
        let p = e.params.get("m1").expect("参数应存在");
        assert_eq!(p.temperature, Some(0.3));
        assert_eq!(p.max_tokens, Some(2048));
    }

    #[test]
    fn old_config_without_params_still_loads() {
        // 加 params 字段之前写下的配置：没有该键也要能读
        let json = r#"{"kind":"anthropic","base_url":"https://x","models":["m"]}"#;
        let e: ProviderEntry = serde_json::from_str(json).expect("老配置应能解析");
        assert!(e.params.is_empty());
    }

    #[test]
    fn empty_params_are_not_serialized() {
        // 没配参数的 provider 不该在文件里多出一个 "params": {}
        let e = ProviderEntry {
            kind: "openai-compat".into(),
            base_url: "https://x".into(),
            ..Default::default()
        };
        let s = serde_json::to_string(&e).unwrap();
        assert!(!s.contains("params"), "空参数表不应写进文件：{s}");
    }

    #[test]
    fn params_only_hold_given_fields() {
        let json = r#"{ "temperature": 0.7 }"#;
        let p: ModelParams = serde_json::from_str(json).expect("应能解析");
        assert_eq!(p.temperature, Some(0.7));
        assert_eq!(p.max_tokens, None, "没写的字段应保持 None，而不是 0");
    }

    #[test]
    fn pinning_toggles_and_reports_new_state() {
        let mut pinned: Vec<String> = Vec::new();
        assert!(toggle_pinned(&mut pinned, "demo"), "第一次是固定");
        assert_eq!(pinned, ["demo"]);
        assert!(!toggle_pinned(&mut pinned, "demo"), "第二次是取消");
        assert!(pinned.is_empty());
    }

    #[test]
    fn pinning_keeps_order_and_ignores_duplicates() {
        let mut pinned = vec!["a".to_string(), "b".to_string()];
        // 已固定过的再 toggle 一次是取消，不会插出第二份
        assert!(!toggle_pinned(&mut pinned, "a"));
        assert_eq!(pinned, ["b"]);
        assert!(toggle_pinned(&mut pinned, "c"));
        // 顺序按固定先后，不排序 —— 用户摆的顺序就是他要的顺序
        assert_eq!(pinned, ["b", "c"]);
    }

    #[test]
    fn empty_pin_list_is_not_serialized() {
        let cfg = FileConfig::default();
        let s = serde_json::to_string(&cfg).unwrap();
        assert!(!s.contains("pinned_extensions"), "空列表不该写进文件：{s}");
    }

    #[test]
    fn old_config_without_pin_field_still_loads() {
        // 老版本写的 config.json 里没有这个字段，必须能照常读
        let cfg: FileConfig = serde_json::from_str(r#"{"default_model":"a/b"}"#).unwrap();
        assert!(cfg.pinned_extensions.is_empty());
    }

    #[cfg(test)]
    mod tests_network_grants {
        use super::*;

        #[test]
        fn grants_roundtrip() {
            let mut c = FileConfig::default();
            c.network_grants
                .insert("weather".into(), vec!["api.example.com".into()]);
            // 空列表有明确含义（拒绝过），必须能原样存回去
            c.network_grants.insert("news".into(), Vec::new());
            let json = serde_json::to_string(&c).unwrap();
            let back: FileConfig = serde_json::from_str(&json).unwrap();
            assert_eq!(back.network_grants.get("weather").map(|v| v.len()), Some(1));
            assert_eq!(
                back.network_grants.get("news").map(|v| v.is_empty()),
                Some(true),
                "拒绝过（空列表）不能被读成\"没问过\""
            );
            assert!(!back.network_grants.contains_key("other"));
        }

        #[test]
        fn missing_field_means_never_asked() {
            let c: FileConfig = serde_json::from_str("{}").unwrap();
            assert!(c.network_grants.is_empty());
        }
    }
}
