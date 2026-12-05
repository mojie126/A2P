//! ZCode 的模型清单：官方远程目录为主，静态表兜底（两地共用一份兜底）。
//!
//! ── 远程目录从哪来 ──────────────────────────────────────────
//! 国内版：`GET /api/v1/client/configs` 取 `data.configs.builtin_provider_config_json`，
//! 只接受固定官方 CDN `cdn-zcode.z.ai` 下的地址；国际版：官方公开配置
//! `zai-org/ZCode` 的 `zcode-builtin.json`。两份文档都按套餐通道筛模型，
//! 规则里的 `modelMatch` 是正则，解析时带大小限制。
//!
//! ── 静态表与进程内缓存 ──────────────────────────────────────
//! 未取得远程目录、网络失败或账号尚未刷新时回落到本文件的常量表，
//! 保证客户端 `/v1/models` 始终有内容；国内版 Start Plan 刷新时会追加
//! 当前账号账单里的模型范围。缓存按账号保留 10 分钟，
//! 落盘由宿主负责 —— 插件不维护第二份持久化真相。
//!
//! ── 两地静态清单为什么逐字相同 ──────────────────────────────
//! 参考实现的两处注记都写着 zai 与 bigmodel 的目录条目**完全一致**
//! （`models_catalog.json` 的 `zai` / `bigmodel` 两段同值）。差异在**账号能
//! 用到哪些**（套餐档位决定），由远程目录的 Provider 规则给出。
//!
//! ── 字段形状 ────────────────────────────────────────────────
//! 条目用的是**聚合目录认的键**（`id` / `name` / `maxInputTokens` /
//! `maxOutputTokens` / `supportsImages` / `supportsReasoning`），
//! 由 `models::shape::list_item` 翻成 OpenAI 形态 —— 与 raccoon 那家
//! 「上游原始形态 + 出口翻译」的做法不同，本文件直接把官方规则叠加到
//! 聚合层的输入契约上，少一层无谓映射。
//!
//! ── `glm-5.3-flash` 为什么要广告出来 ────────────────────────
//! 它是**体验套餐（周末套餐）**被领到之后实际可用的那一档 —— 参考实现为此
//! 专门加了一条注记：「start-plan gateway serves the -flash variant (used by
//! claimed trial plans like the weekend package); advertised so client-side
//! discovery lists it」。不广告它，用户领到套餐后在 `/v1/models` 里看不到
//! 能用的模型，会以为领取失败。

use std::collections::HashMap;
use std::sync::{OnceLock, RwLock};

use agent2api_provider_protocol as proto;
use agent2api_provider_protocol::WireProxy as ResolvedProxy;
use agent2api_provider_sdk::PluginCtx;
use regex::RegexBuilder;
use serde_json::{json, Value};

use crate::http::send_raw;
use crate::logging;

use super::region::Region;
use super::{claim, plan_of, PLAN_START};

/// 一个模型的静态规格。
///
/// ── 为什么只有三个字段（2026-10 收窄）─────────────────────────
/// 这里原来是「上下文 / 输出上限 / 是否思考 / 是否视觉」四列，全部转录自参考实现
/// 的常量表。它们既不来自上游接口、也没有逐条实测，而且已经能被证伪（models.dev
/// 的实验室自述：`glm-5.1` 的输出上限是 131K 而我们标 64K，`glm-5` 的窗口是
/// 204800 而我们标 200000）。**没有依据的声明比空着更糟** —— 下游会照它构造请求
/// （按虚高的窗口堆历史）或据此拒绝能力，而界面上看不出这是猜的。
///
/// 所以：能力位与上下限一律**不在这里声明**，由 `core::model_meta` 从 models.dev
/// 补齐（那份对本家每一支模型都有收录）；只有下面这两个字段是本模块真正要用的 ——
/// `max_output` 服务思考预算截顶（`zcode::reasoning`，内部安全上限），
/// `reasoning` 只给**目录明确写过**的两档视觉模型（见 `MODELS` 的注释）。
struct Spec {
    /// 上游模型 id（**原样转发**，不做任何改名）
    id: &'static str,
    /// 展示名
    name: &'static str,
    /// 最大输出（**内部**用：思考预算截顶的上限，不直接出口）
    max_output: i64,
    /// 是否把「支持思考」**声明给下游**。`None` = 不声明（交给 models.dev）。
    reasoning: Option<bool>,
}

/// 编码套餐的模型表（id / 展示名 / 内部输出上限，见 `Spec` 的说明）。
///
/// 顺序 = 展示顺序：能力由强到弱、同代相邻，便于管理页阅读。
const MODELS: &[Spec] = &[
    Spec { id: "glm-5.3", name: "GLM-5.3", max_output: 128_000, reasoning: None },
    // `glm-5.3-flash` 的视觉位由 models.dev 给出（目录 `agent/configs` 的
    // `capabilities.vision` 与实测一致：2026-09-30 发一张红色 4×4 PNG 它答「红色」；
    // 同一张图打 `glm-5.3` 被 400 拒掉，原文是「messages.content.type 参数非法，
    // 取值范围 ['text']」）。
    Spec { id: "glm-5.3-flash", name: "GLM-5.3 Flash", max_output: 128_000, reasoning: None },
    Spec { id: "glm-5.2", name: "GLM-5.2", max_output: 128_000, reasoning: None },
    Spec { id: "glm-5.1", name: "GLM-5.1", max_output: 64_000, reasoning: None },
    Spec { id: "glm-5", name: "GLM-5", max_output: 64_000, reasoning: None },
    Spec { id: "glm-5-turbo", name: "GLM-5 Turbo", max_output: 64_000, reasoning: None },
    Spec { id: "glm-4.7", name: "GLM-4.7", max_output: 131_072, reasoning: None },
    Spec { id: "glm-4.6", name: "GLM-4.6", max_output: 131_072, reasoning: None },
    Spec { id: "glm-4.5-air", name: "GLM-4.5 Air", max_output: 98_304, reasoning: None },
    // 视觉两档**反对**思考，这两行是本表唯一保留 `reasoning` 的地方：
    // 目录里明确写着它们不支持思考，且标错的方向是不对称的 —— 声明成 true 会让
    // 客户端按「支持思考」去发 `thinking`，上游直接拒（400）；声明成 false 只是
    // 让客户端不启用思考。models.dev 对这两支给的是 true（那是实验室 API 的口径，
    // 与本通道的目录不一致），按「上游声明 > models.dev」取本目录的 false。
    Spec { id: "glm-4.6v", name: "GLM-4.6V", max_output: 32_768, reasoning: Some(false) },
    Spec { id: "glm-5v-turbo", name: "GLM-5V Turbo", max_output: 131_072, reasoning: Some(false) },
];

/// 一个模型的**目录补充信息**（`agent/configs` 的 `builtinModels[]`）
struct Extra {
    /// 上游模型 id（与本表的 `Spec::id` 同一口径：小写）
    id: &'static str,
    /// 视频输入。`None` = 未声明（出口不出这个键，管理页显示「未声明」）
    video: Option<bool>,
    /// 可配的思考档位（出口为 `reasoningLevels`；空 = 未声明）
    levels: &'static [&'static str],
    /// 默认思考档位（出口为 `reasoningDefaultLevel`）
    default_level: &'static str,
}

/// 目录补充信息表。
///
/// ── 为什么与 [`MODELS`] 分开放 ───────────────────────────────
/// 这两项只有**有依据的家族**才在表里：5.3 是目录 + 实测，5.2 是智谱开放文档
/// 给出的档位兼容映射（见下）。塞进 `Spec` 会让其它几行各拖一串「没有」的
/// 占位值，反而看不出「谁真有数据」；分表之后，没有依据的模型就是**不在表里**，
/// 出口也如实不出这些键（管理页显示「未声明」，见 `ui-islands` 的
/// `model-capability.ts` 三态说明）。
///
/// ── 档位值的来源 ────────────────────────────────────────────
/// 写的是**上游语义上的目标档位**（与本家 `reasoning.rs` 归一后的发出口径
/// 逐字对应）：
///   · 5.3：目录给每个档位写「往 `output_config.effort` 塞什么值」，三个档位
///     各一条（`low` / `high` / `max`），`defaultLevel` 是 `max`；
///   · 5.2：智谱开放文档的兼容映射（`none` / `minimal` 放弃思考、`low` /
///     `medium` → `high`、`xhigh` → `max`、默认 `max`）——「能落到哪一档」的
///     集合是 `minimal` / `high` / `max`，与 `reasoning.rs` 的
///     `normalize_glm52` 一致。
const CATALOG_EXTRAS: &[Extra] = &[
    Extra {
        id: "glm-5.3",
        video: Some(false),
        levels: &["low", "high", "max"],
        default_level: "max",
    },
    Extra {
        id: "glm-5.3-flash",
        video: Some(true),
        levels: &["low", "high", "max"],
        default_level: "max",
    },
    // 5.2 的视频输入能力没有依据（目录里没有它的条目），如实不出 supportsVideo
    Extra {
        id: "glm-5.2",
        video: None,
        levels: &["minimal", "high", "max"],
        default_level: "max",
    },
];

/// 本家的模型清单（聚合目录认的形态）。
///
/// ── 只声明**有据可依**的键（2026-10 起）────────────────────────
/// 出口只留两类：
///   · **协议级事实**：`supportsToolCall`（编码套餐的客户端本身就是靠工具调用跑
///     agent 循环）；两档视觉模型的 `supportsReasoning: false`（目录明确写过，
///     见 `MODELS` 的注释）；
///   · `CATALOG_EXTRAS` 里**有注记**的项（5.3 家族的档位来自官方目录、5.2 来自
///     智谱公开文档、视频位逐条注明是否有依据）。
/// 其余（上下文 / 输出上限 / 图片 / 思考）由 `core::model_meta` 从 models.dev
/// 补齐 —— 那一份对本家的每一支模型都收录（见同步脚本产出的快照），
/// 而原先转录自参考实现的那些值已被证伪（理由见 `Spec` 的说明）。
///
/// **规格表本身保留**：`models::max_output` 仍是本家思考预算截顶的内部上限
/// （见 `zcode::reasoning`）—— 那是「别让 max_tokens 超过上游能返的量」的安全
/// 兜底，与对下游声明什么无关；保守值的代价只是截顶更早，方向安全。
///
/// `region` 当前**不影响**返回值（两地清单相同，见模块头），参数保留是为了
/// 让调用点写成 `models::list(region)` —— 将来若真出现地区差异（例如某地上了
/// 独家模型），改这一处即可，不必回头改所有调用点。
pub fn list(_region: Region) -> Vec<Value> {
    MODELS
        .iter()
        .map(|spec| {
            let mut item = json!({
                "id": spec.id,
                "name": spec.name,
                "supportsToolCall": true,
            });
            if let Some(reasoning) = spec.reasoning {
                item["supportsReasoning"] = Value::Bool(reasoning);
            }
            if let Some(extra) = CATALOG_EXTRAS.iter().find(|extra| extra.id == spec.id) {
                append_catalog_extras(&mut item, extra);
            }
            item
        })
        .collect()
}

/// 把目录补充信息写进一条清单项（只写**有依据**的键）。
///
/// 没有依据的模型这几项在出口里**缺失**，管理页照三态显示成「未声明」——
/// 而不是被我们替上游答一个「不支持」（两者对用户是两件事，见
/// `ui-islands` 的 `model-capability.ts`）。
fn append_catalog_extras(item: &mut Value, extra: &Extra) {
    let Some(object) = item.as_object_mut() else {
        return;
    };
    if let Some(video) = extra.video {
        object.insert("supportsVideo".to_string(), Value::Bool(video));
    }
    if extra.levels.is_empty() {
        return;
    }
    object.insert(
        "reasoningLevels".to_string(),
        Value::Array(
            extra
                .levels
                .iter()
                .map(|level| Value::String((*level).to_string()))
                .collect(),
        ),
    );
    object.insert(
        "reasoningDefaultLevel".to_string(),
        Value::String(extra.default_level.to_string()),
    );
}

/// 这个模型名是不是本家认识的（**广告视图**的判据，见 `adapter` 的 `list_models`）。
///
/// 大小写不敏感：上游模型 id 是小写，而客户端偶尔会带上原始大小写
/// （`GLM-5.3`），若按严格相等判定会让「列表里明明有」的名字点不动。
#[allow(dead_code)]
// `is_known` 是网关侧「模型名认不认」的判据（模型管理页用），插件没有调用方。
// 保留：它是 `max_output` 那一族的公开入口，删了会让 `models` 只剩一张表。
pub fn is_known(model: &str) -> bool {
    find(model).is_some()
}

/// 模型的最大输出额度（思考预算相加后的**截顶**用，见 `zcode::reasoning`）。
///
/// 与 [`is_known`] 同源的查表（同一份大小写不敏感的比较），`None` = 不认识这个
/// 模型 —— 调用方据此放弃截顶而不是拿一个假上限去截。
pub(super) fn max_output(model: &str) -> Option<i64> {
    find(model).map(|spec| spec.max_output)
}

/// 按 id 找规格（大小写不敏感；`find` 是本文件唯一的比较口径，避免两处漂移）
fn find(model: &str) -> Option<&'static Spec> {
    let needle = model.trim().to_ascii_lowercase();
    MODELS.iter().find(|spec| spec.id == needle)
}

/// 远程目录缓存有效期（与上游 `TTL` 同一口径：10 分钟）。
const CATALOG_TTL_MS: i64 = 10 * 60_000;
/// 客户端配置与模型配置下载超时。
const CATALOG_TIMEOUT_MS: u64 = 15_000;
/// 国内版官方模型配置只允许来自这个固定 CDN。
const CDN_ORIGIN: &str = "https://cdn-zcode.z.ai";
/// 国际版官方公开客户端配置（与上游同源）。
const INTL_PUBLIC_CONFIG: &str =
    "https://raw.githubusercontent.com/zai-org/ZCode/main/config/provider/zcode-builtin.json";

/// 进程内远程目录：按账号分开缓存。
///
/// 目录内容由账号套餐决定（Start Plan 与 Coding Plan 的模型范围不同），
/// 切换套餐后同一账号的缓存会被下一次刷新覆盖。`models` 为空表示尚未
/// 成功拉取过远程目录。
#[derive(Clone, Default)]
struct CatalogState {
    models: Vec<Value>,
    refreshed_at: i64,
}

fn catalog() -> &'static RwLock<HashMap<String, CatalogState>> {
    static CATALOG: OnceLock<RwLock<HashMap<String, CatalogState>>> = OnceLock::new();
    CATALOG.get_or_init(|| RwLock::new(HashMap::new()))
}

fn cache_key(region: Region, account: &str) -> String {
    format!("{}:{account}", region.provider_id())
}

fn read_catalog(region: Region, account: &str) -> Option<CatalogState> {
    let guard = match catalog().read() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    guard
        .get(&cache_key(region, account))
        .filter(|state| !state.models.is_empty())
        .cloned()
}

fn store_catalog(region: Region, account: &str, models: Vec<Value>, refreshed_at: i64) {
    let next = CatalogState { models, refreshed_at };
    let key = cache_key(region, account);
    match catalog().write() {
        Ok(mut guard) => {
            guard.insert(key, next);
        }
        Err(poisoned) => {
            poisoned.into_inner().insert(key, next);
        }
    }
}

/// 尚未取得远程目录时的静态兜底（国际版 Start Plan 只广告实际可用的三档）。
pub fn snapshot(region: Region, plan: &str) -> proto::ModelList {
    let mut models = list(region);
    if region == Region::Intl && plan == PLAN_START {
        models.retain(|model| {
            matches!(
                model["id"].as_str(),
                Some("glm-5.3-flash" | "glm-5.2" | "glm-5-turbo")
            )
        });
    }
    proto::ModelList { models, meta: proto::CatalogMeta::default() }
}

/// 当前清单：有远程缓存时按地区合并全部计划通道，否则回静态兜底。
///
/// 宿主按提供商保存一份清单，账号的套餐通道可能不同（Coding / Start）；
/// 合并后与上游「按账号目录再聚合」的结果一致，避免最后刷新的那个计划
/// 覆盖掉其它计划已经拉到的模型。
pub fn aggregate(region: Region, fallback_plan: &str) -> proto::ModelList {
    let prefix = format!("{}:", region.provider_id());
    let guard = match catalog().read() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    let mut models: Vec<Value> = Vec::new();
    let mut refreshed_at = 0;
    let mut keys: Vec<&String> = guard
        .keys()
        .filter(|key| key.starts_with(&prefix) && !guard[*key].models.is_empty())
        .collect();
    keys.sort();
    for key in keys {
        let state = &guard[key];
        refreshed_at = refreshed_at.max(state.refreshed_at);
        for model in &state.models {
            let position = model["id"].as_str().and_then(|id| {
                models.iter().position(|existing| {
                    existing["id"]
                        .as_str()
                        .is_some_and(|known| known.eq_ignore_ascii_case(id))
                })
            });
            match position {
                Some(index) => merge_model(&mut models[index], model),
                None => models.push(model.clone()),
            }
        }
    }
    drop(guard);
    if models.is_empty() {
        return snapshot(region, fallback_plan);
    }
    proto::ModelList {
        models,
        meta: proto::CatalogMeta { remote: true, refreshed_at },
    }
}

/// 同名模型跨套餐合并：能力位取并集、上限取较大值、思考档位取并集。
fn merge_model(target: &mut Value, source: &Value) {
    for key in ["supportsToolCall", "supportsImages", "supportsVideo", "supportsReasoning"] {
        if source[key] == true {
            target[key] = Value::Bool(true);
        }
    }
    for key in ["maxInputTokens", "maxOutputTokens"] {
        if let Some(value) = source[key].as_u64() {
            if value > target[key].as_u64().unwrap_or(0) {
                target[key] = json!(value);
            }
        }
    }
    if let Some(levels) = source["reasoningLevels"].as_array() {
        let mut combined = target["reasoningLevels"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        for level in levels {
            if !combined.contains(level) {
                combined.push(level.clone());
            }
        }
        target["reasoningLevels"] = json!(combined);
    }
}

/// 拉取并落地官方远程目录；失败保留现有缓存（或静态兜底）。
pub async fn refresh(
    ctx: &PluginCtx,
    region: Region,
    account: &str,
    force: bool,
) -> proto::RefreshOutcome {
    let record = match crate::store::record(ctx, region.provider_id(), account).await {
        Ok(value) if !value.is_null() => value,
        Ok(_) => return proto::RefreshOutcome::failed("找不到对应的 ZCode 账号"),
        Err(error) => return proto::RefreshOutcome::failed(error.message),
    };
    let plan = plan_of(&record);
    if !force {
        if let Some(state) = read_catalog(region, account) {
            if logging::now_ms().saturating_sub(state.refreshed_at) < CATALOG_TTL_MS {
                return proto::RefreshOutcome::unchanged();
            }
        }
    }
    let version = claim::app_version();
    let document = match fetch_document(region, &record, &version).await {
        Ok(value) => value,
        Err(message) => return proto::RefreshOutcome::failed(message),
    };
    let mut models = match region {
        Region::Cn => {
            let primary = if plan == PLAN_START {
                "account:bigmodel-start-plan"
            } else {
                "account:bigmodel-individual-coding-plan"
            };
            let primary_result = parse_cn(&document, primary);
            if plan == PLAN_START {
                match primary_result {
                    Ok(models) if !models.is_empty() => models,
                    _ => match parse_cn(&document, "account:zai-start-plan") {
                        Ok(models) => models,
                        Err(message) => return proto::RefreshOutcome::failed(message),
                    },
                }
            } else {
                match primary_result {
                    Ok(models) => models,
                    Err(message) => return proto::RefreshOutcome::failed(message),
                }
            }
        }
        Region::Intl => {
            let provider = if plan == PLAN_START {
                "account:zai-start-plan"
            } else {
                "account:zai-individual-coding-plan"
            };
            match parse_intl(&document, provider) {
                Ok(models) => models,
                Err(message) => return proto::RefreshOutcome::failed(message),
            }
        }
    };
    if models.is_empty() {
        return proto::RefreshOutcome::failed("ZCode 官方配置没有可用模型，已保留原目录");
    }
    if region == Region::Cn && plan == PLAN_START {
        match super::balance::billing_raw(ctx, region, account).await {
            Ok(data) => {
                if let Err(message) = billing_models(&mut models, &data) {
                    return proto::RefreshOutcome::failed(message);
                }
            }
            Err(error) => {
                return proto::RefreshOutcome::failed(format!(
                    "ZCode 当前套餐账单未读到模型范围：{}",
                    error.message
                ));
            }
        }
    }
    let size = match serde_json::to_vec(&models) {
        Ok(bytes) => bytes.len(),
        Err(_) => return proto::RefreshOutcome::failed("ZCode 目录不能序列化"),
    };
    if size > 240 * 1024 {
        return proto::RefreshOutcome::failed("ZCode 当前账号模型目录超过存储限制");
    }
    let now = logging::now_ms();
    store_catalog(region, account, models, now);
    let count = aggregate(region, plan).models.len();
    logging::log(
        "[Models]",
        &format!("{} ZCode 模型目录已更新（{count} 个）", region.label()),
    );
    proto::RefreshOutcome::refreshed(count)
}

/// 取官方配置文档：国内版经客户端配置下发的固定 CDN，国际版读公开配置。
async fn fetch_document(region: Region, record: &Value, version: &str) -> Result<Value, String> {
    let proxy = account_proxy(record);
    match region {
        Region::Cn => {
            let url = format!(
                "{}/api/v1/client/configs?app_version={}&platform={}",
                region.zcode_origin(),
                claim::urlencode(version),
                claim::urlencode(claim::platform())
            );
            let headers = super::identity_headers(None);
            let response = send_raw(
                "GET",
                &url,
                None,
                &headers,
                proxy.as_ref(),
                Some(CATALOG_TIMEOUT_MS),
            )
            .await
            .map_err(|error| format!("ZCode 客户端配置请求失败：{}", crate::http::describe(&error)))?;
            if !response.ok {
                return Err(format!("ZCode 客户端配置返回 HTTP {}", response.status));
            }
            let payload = response.payload.unwrap_or(Value::Null);
            let raw = payload
                .pointer("/data/configs/builtin_provider_config_json")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| "ZCode 未返回官方模型配置地址".to_string())?;
            let url = url::Url::parse(raw)
                .map_err(|_| "ZCode 模型配置地址无效".to_string())?;
            if url.scheme() != "https"
                || !url.username().is_empty()
                || url.password().is_some()
                || url.origin().ascii_serialization() != CDN_ORIGIN
                || url.fragment().is_some()
            {
                return Err("ZCode 模型配置超出固定官方 CDN".to_string());
            }
            let response = send_raw(
                "GET",
                url.as_str(),
                None,
                &[],
                proxy.as_ref(),
                Some(CATALOG_TIMEOUT_MS),
            )
            .await
            .map_err(|error| {
                format!("ZCode 官方模型配置下载失败：{}", crate::http::describe(&error))
            })?;
            if !response.ok {
                return Err(format!("ZCode 官方模型配置下载失败（HTTP {}）", response.status));
            }
            let value = response.payload.unwrap_or(Value::Null);
            value
                .is_object()
                .then_some(value)
                .ok_or_else(|| "ZCode 官方模型配置不是有效 JSON".to_string())
        }
        Region::Intl => {
            let response = send_raw(
                "GET",
                INTL_PUBLIC_CONFIG,
                None,
                &[],
                proxy.as_ref(),
                Some(CATALOG_TIMEOUT_MS),
            )
            .await
            .map_err(|error| {
                format!("ZCode 国际版官方模型配置读取失败：{}", crate::http::describe(&error))
            })?;
            if !response.ok {
                return Err(format!(
                    "ZCode 国际版官方模型配置读取失败（HTTP {}）",
                    response.status
                ));
            }
            let value = response.payload.unwrap_or(Value::Null);
            value
                .is_object()
                .then_some(value)
                .ok_or_else(|| "ZCode 国际版官方模型配置不是有效 JSON".to_string())
        }
    }
}

fn account_proxy(record: &Value) -> Option<ResolvedProxy> {
    crate::store::pick(record, &["proxy"])
        .is_empty()
        .then_some(record.get("proxy"))
        .flatten()
        .and_then(|value| serde_json::from_value::<ResolvedProxy>(value.clone()).ok())
}

fn text(value: &Value, keys: &[&str]) -> String {
    keys.iter()
        .find_map(|key| {
            value[*key]
                .as_str()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_default()
}

fn limited<'a>(
    value: &'a Value,
    required: bool,
    max: usize,
) -> Result<&'a [Value], String> {
    if value.is_null() && !required {
        return Ok(&[]);
    }
    value
        .as_array()
        .filter(|items| items.len() <= max)
        .map(Vec::as_slice)
        .ok_or_else(|| "ZCode 官方模型规则格式或数量无效".to_string())
}

fn model_id(value: &Value) -> Result<&str, String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|id| !id.is_empty() && id.len() <= 128 && !id.chars().any(char::is_control))
        .ok_or_else(|| "ZCode 官方模型标识无效".to_string())
}

fn intl_model_id(value: &Value) -> Result<&str, String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|id| !id.is_empty() && id.len() <= 512 && !id.chars().any(char::is_control))
        .ok_or_else(|| "ZCode 官方模型标识格式无效".to_string())
}

fn add_id(ids: &mut Vec<String>, name: &str) {
    if !ids.iter().any(|id| id.eq_ignore_ascii_case(name)) {
        ids.push(name.to_string());
    }
}

/// 国内版目录解析：Provider 规则给出模型 id，属性规则负责能力位。
fn parse_cn(document: &Value, provider: &str) -> Result<Vec<Value>, String> {
    let config = &document["config"];
    if !config.is_object() {
        return Err("ZCode 模型配置缺少 config".to_string());
    }
    let rules = limited(&config["providerConfigRules"]["providerRules"], true, 4096)?;
    let model_rules = &config["modelConfigRules"];
    let per_model = limited(&model_rules["builtinProviderModelRules"], true, 4096)?;
    let mut ids = Vec::new();
    let mut found = false;
    for rule in rules.iter().filter(|rule| rule["providerId"] == provider) {
        found = true;
        let values = rule
            .get("builtinModelIds")
            .unwrap_or(&rule["config"]["builtinModelIds"]);
        for value in limited(values, false, 4096)? {
            add_id(&mut ids, model_id(value)?);
        }
    }
    let mut disabled = Vec::new();
    for rule in per_model.iter().filter(|rule| rule["providerId"] == provider) {
        found = true;
        let name = model_id(&rule["modelId"])?;
        if rule["config"]["enabled"] == false {
            add_id(&mut disabled, name);
        } else {
            add_id(&mut ids, name);
        }
    }
    if !found {
        return Err("ZCode 官方配置未包含当前套餐通道".to_string());
    }
    ids.retain(|name| !disabled.iter().any(|id| id.eq_ignore_ascii_case(name)));
    if ids.len() > 1024 {
        return Err("ZCode 当前套餐模型数量过多".to_string());
    }
    let global_rules = limited(&model_rules["modelRules"], false, 256)?;
    let mut parsed = Vec::new();
    let mut pattern_bytes = 0usize;
    for rule in global_rules {
        let pattern = rule["modelMatch"]
            .as_str()
            .filter(|pattern| pattern.len() <= 2048)
            .ok_or_else(|| "ZCode 官方模型匹配规则无效".to_string())?;
        pattern_bytes = pattern_bytes.saturating_add(pattern.len());
        if pattern_bytes > 64 * 1024 {
            return Err("ZCode 官方模型匹配规则超过总量限制".to_string());
        }
        let matcher = RegexBuilder::new(&format!("^(?:{pattern})$"))
            .case_insensitive(true)
            .size_limit(256 * 1024)
            .dfa_size_limit(256 * 1024)
            .build()
            .map_err(|_| "ZCode 官方模型匹配规则无法安全解析".to_string())?;
        parsed.push((matcher, &rule["config"]));
    }
    Ok(ids
        .into_iter()
        .map(|name| {
            let mut model = list(Region::Cn)
                .into_iter()
                .find(|model| {
                    model["id"]
                        .as_str()
                        .is_some_and(|id| id.eq_ignore_ascii_case(&name))
                })
                .unwrap_or_else(|| json!({ "supportsToolCall": true }));
            model["id"] = json!(name.to_ascii_lowercase());
            model["name"] = json!(name);
            for (matcher, config) in &parsed {
                if matcher.is_match(&name) {
                    apply_cn(&mut model, config);
                }
            }
            for rule in per_model.iter().filter(|rule| {
                rule["providerId"] == provider
                    && rule["modelId"]
                        .as_str()
                        .is_some_and(|id| id.eq_ignore_ascii_case(&name))
            }) {
                apply_cn(&mut model, &rule["config"]);
            }
            model
        })
        .collect())
}

fn apply_cn(model: &mut Value, source: &Value) {
    let properties = &source["properties"];
    for (field, pointer) in [
        ("supportsImages", "/inputFormat/supportsImage"),
        ("supportsVideo", "/inputFormat/supportsVideo"),
        ("supportsToolCall", "/supportsToolCall"),
    ] {
        if let Some(value) = properties.pointer(pointer).and_then(Value::as_bool) {
            model[field] = json!(value);
        }
    }
    for (field, value) in [
        ("maxInputTokens", &properties["contextWindow"]),
        (
            "maxOutputTokens",
            &source["optionSpecs"]["maxOutputTokens"]["max"],
        ),
    ] {
        if let Some(value) = value
            .as_u64()
            .filter(|value| *value > 0 && *value <= 16_000_000)
        {
            model[field] = json!(value);
        }
    }
    if let Some(levels) = source["optionSpecs"]["reasoningLevel"]["values"]
        .as_array()
        .filter(|levels| levels.len() <= 16)
    {
        let mut known = Vec::new();
        for level in levels.iter().filter_map(Value::as_str) {
            let mapped = match level {
                "disabled" => "none",
                "enabled" => "high",
                other => other,
            };
            if ["none", "minimal", "low", "medium", "high", "xhigh", "max"]
                .contains(&mapped)
                && !known.contains(&mapped)
            {
                known.push(mapped);
            }
        }
        if !known.is_empty() {
            model["supportsReasoning"] = json!(known.iter().any(|level| *level != "none"));
            model["reasoningLevels"] = json!(known);
        }
    }
}

/// 国际版目录解析：公开配置只提供模型事实，启用状态与能力位由规则叠加。
fn parse_intl(document: &Value, provider: &str) -> Result<Vec<Value>, String> {
    let config = document.get("config").unwrap_or(document);
    let provider_rules = intl_rules(&config["providerConfigRules"], "providerRules")?;
    let model_config = &config["modelConfigRules"];
    let specific = intl_rules(model_config, "builtinProviderModelRules")?;
    let global = intl_rules(model_config, "modelRules")?;
    if global.len() > 256 {
        return Err("ZCode 官方模型属性规则过多".to_string());
    }
    let mut ids = Vec::new();
    let mut recognized = false;
    for rule in provider_rules
        .iter()
        .filter(|rule| rule["providerId"] == provider)
    {
        recognized = true;
        let values = rule
            .get("builtinModelIds")
            .or_else(|| rule["config"].get("builtinModelIds"))
            .ok_or_else(|| "国际版模型规则缺少本通道清单".to_string())?;
        let values = values
            .as_array()
            .filter(|values| values.len() <= 256)
            .ok_or_else(|| "国际版模型规则清单格式无效".to_string())?;
        for value in values {
            let id = intl_model_id(value)?;
            add_id(&mut ids, id);
            if ids.len() > 256 {
                return Err("ZCode 国际版模型清单超过数量限制".to_string());
            }
        }
    }
    let specific = specific
        .iter()
        .filter(|rule| rule["providerId"] == provider)
        .collect::<Vec<_>>();
    for rule in &specific {
        recognized = true;
        let id = intl_model_id(&rule["modelId"])?;
        add_id(&mut ids, id);
        if ids.len() > 256 {
            return Err("ZCode 国际版模型清单超过数量限制".to_string());
        }
    }
    if !recognized {
        return Err("官方配置未包含国际版本通道，保留原目录".to_string());
    }
    let mut compiled = Vec::new();
    for rule in global {
        let pattern = rule["modelMatch"]
            .as_str()
            .filter(|text| !text.is_empty() && text.len() <= 1024)
            .ok_or_else(|| "ZCode 官方模型匹配规则无效".to_string())?;
        let regex = RegexBuilder::new(&format!("^(?:{pattern})$"))
            .case_insensitive(true)
            .size_limit(1024 * 1024)
            .dfa_size_limit(1024 * 1024)
            .build()
            .map_err(|_| "ZCode 官方模型匹配规则不可解析".to_string())?;
        compiled.push((regex, &rule["config"]));
    }
    let mut models = Vec::new();
    for model_id in ids {
        let mut model = json!({ "id": model_id.to_ascii_lowercase(), "name": model_id });
        let mut enabled = true;
        for (pattern, options) in &compiled {
            if pattern.is_match(&model_id) {
                apply_intl(&mut model, &mut enabled, options)?;
            }
        }
        for rule in specific.iter().filter(|rule| {
            rule["modelId"]
                .as_str()
                .is_some_and(|id| id.eq_ignore_ascii_case(&model_id))
        }) {
            apply_intl(&mut model, &mut enabled, &rule["config"])?;
        }
        if enabled {
            models.push(model);
        }
    }
    if json!(models).to_string().len() > 220 * 1024 {
        return Err("国际模型清单超过大小限制".to_string());
    }
    Ok(models)
}

fn intl_rules<'a>(value: &'a Value, key: &str) -> Result<&'a [Value], String> {
    let Some(value) = value.get(key) else {
        return Ok(&[]);
    };
    value
        .as_array()
        .filter(|items| items.len() <= 1024)
        .map(Vec::as_slice)
        .ok_or_else(|| "ZCode 官方模型规则不是有限数组".to_string())
}

fn apply_intl(model: &mut Value, enabled: &mut bool, options: &Value) -> Result<(), String> {
    if let Some(value) = options["enabled"].as_bool() {
        *enabled = value;
    }
    let properties = &options["properties"];
    for (output, input) in [
        ("supportsToolCall", &properties["supportsToolCall"]),
        ("supportsImages", &properties["inputFormat"]["supportsImage"]),
        ("supportsVideo", &properties["inputFormat"]["supportsVideo"]),
    ] {
        if let Some(value) = input.as_bool() {
            model[output] = json!(value);
        }
    }
    for (output, input) in [
        ("maxInputTokens", &properties["contextWindow"]),
        (
            "maxOutputTokens",
            &options["optionSpecs"]["maxOutputTokens"]["max"],
        ),
    ] {
        if let Some(value) = input
            .as_u64()
            .filter(|value| *value > 0 && *value <= 2_000_000)
        {
            model[output] = json!(value);
        }
    }
    if let Some(levels) = options["optionSpecs"]["reasoningLevel"].get("values") {
        let levels = levels
            .as_array()
            .filter(|levels| levels.len() <= 32)
            .ok_or_else(|| "ZCode 官方思考档位格式无效".to_string())?;
        let mut names = Vec::new();
        for level in levels {
            let level = level
                .as_str()
                .filter(|value| {
                    !value.is_empty() && value.len() <= 64 && !value.chars().any(char::is_control)
                })
                .ok_or_else(|| "ZCode 官方思考档位无效".to_string())?;
            let name = match level {
                "disabled" => "none",
                "enabled" => "high",
                _ => level,
            };
            if !names.contains(&name) {
                names.push(name);
            }
        }
        model["supportsReasoning"] = json!(names.iter().any(|name| *name != "none"));
        model["reasoningLevels"] = json!(names);
    }
    Ok(())
}

/// 国内版 Start Plan 追加当前账号账单里的模型范围，并按可用来源收敛。
fn billing_models(models: &mut Vec<Value>, data: &Value) -> Result<(), String> {
    let balances = data["balances"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    let plans = data["plans"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    let mut matched = vec![false; balances.len()];
    let mut sources = Vec::new();
    for plan in plans {
        let instance = text(plan, &["user_plan_id", "plan_id"]);
        if instance.is_empty() {
            continue;
        }
        for entitlement in plan["entitlements"].as_array().into_iter().flatten() {
            let buckets = balances
                .iter()
                .enumerate()
                .filter(|(_, bucket)| owner(plan, bucket) && entitlement_owner(entitlement, bucket))
                .collect::<Vec<_>>();
            if buckets.is_empty() {
                push_billing_source(&mut sources, plan, entitlement, None);
            } else {
                for (index, bucket) in buckets {
                    matched[index] = true;
                    push_billing_source(&mut sources, plan, entitlement, Some(bucket));
                }
            }
        }
    }
    for (index, bucket) in balances.iter().enumerate() {
        if matched[index] {
            continue;
        }
        let plan = plans.iter().find(|plan| owner(plan, bucket)).unwrap_or(&Value::Null);
        push_billing_source(&mut sources, plan, &Value::Null, Some(bucket));
    }
    let now = logging::now_ms();
    let mut names = Vec::new();
    let mut active_missing = false;
    for (ends_at, source_models) in sources {
        if ends_at > 0 && ends_at <= now {
            continue;
        }
        if source_models.is_empty() {
            active_missing = true;
        }
        for name in source_models {
            if !names.iter().any(|known: &String| known.eq_ignore_ascii_case(&name)) {
                names.push(name);
            }
        }
    }
    if names.is_empty() {
        if (!plans.is_empty() || !balances.is_empty()) && active_missing {
            return Err("ZCode 当前套餐未返回模型范围，未用空清单覆盖旧目录".to_string());
        }
        return Ok(());
    }
    for name in &names {
        if !models.iter().any(|model| {
            model["id"]
                .as_str()
                .is_some_and(|id| id.eq_ignore_ascii_case(name))
        }) {
            let mut extra = list(Region::Cn)
                .into_iter()
                .find(|model| {
                    model["id"]
                        .as_str()
                        .is_some_and(|id| id.eq_ignore_ascii_case(name))
                })
                .unwrap_or_else(|| json!({ "supportsToolCall": true }));
            extra["id"] = json!(name.to_ascii_lowercase());
            extra["name"] = json!(name);
            models.push(extra);
        }
    }
    models.retain(|model| {
        model["id"]
            .as_str()
            .is_some_and(|id| names.iter().any(|name| name.eq_ignore_ascii_case(id)))
    });
    Ok(())
}

fn push_billing_source(
    sources: &mut Vec<(i64, Vec<String>)>,
    plan: &Value,
    entitlement: &Value,
    bucket: Option<&Value>,
) {
    let data = bucket.unwrap_or(entitlement);
    let mut label = text(data, &["show_name"]);
    if label.is_empty() {
        label = text(entitlement, &["show_name"]);
    }
    if label.is_empty() {
        return;
    }
    let models = billing_source_models(bucket, entitlement, &label);
    let mut ends_at = billing_bound(plan, &["ends_at", "end_at", "endsAt", "endAt", "expire_at", "expires_at"]);
    let expiry = billing_millis(&data["expires_at"]);
    ends_at = match (ends_at, expiry) {
        (0, expiry) => expiry,
        (ends_at, 0) => ends_at,
        (ends_at, expiry) => ends_at.min(expiry),
    };
    sources.push((ends_at, models));
}

fn billing_source_models(bucket: Option<&Value>, entitlement: &Value, label: &str) -> Vec<String> {
    let mut output = Vec::new();
    for value in bucket.into_iter().chain(std::iter::once(entitlement)) {
        for capability in value["capabilities"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            let capability = capability.trim();
            let model = if capability
                .get(..6)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("model:"))
            {
                capability[6..].trim()
            } else if !capability.contains(':') {
                capability
            } else {
                continue;
            };
            let model = model.to_ascii_lowercase();
            if !model.is_empty() && !output.contains(&model) {
                output.push(model);
            }
        }
    }
    if output.is_empty() {
        let model = label.trim().to_ascii_lowercase().replace(' ', "-");
        if model.starts_with("glm-") {
            output.push(model);
        }
    }
    output
}

fn owner(plan: &Value, bucket: &Value) -> bool {
    let plan_user = text(plan, &["user_plan_id"]);
    let bucket_user = text(bucket, &["user_plan_id"]);
    if !plan_user.is_empty() && !bucket_user.is_empty() {
        plan_user == bucket_user
    } else {
        !text(plan, &["plan_id"]).is_empty() && plan["plan_id"] == bucket["plan_id"]
    }
}

fn entitlement_owner(entitlement: &Value, bucket: &Value) -> bool {
    let left = text(entitlement, &["entitlement_id"]);
    let right = text(bucket, &["entitlement_id"]);
    if !left.is_empty() && !right.is_empty() {
        left == right
    } else {
        let name = text(entitlement, &["show_name"]);
        !name.is_empty() && entitlement["show_name"] == bucket["show_name"]
    }
}

fn billing_millis(value: &Value) -> i64 {
    super::balance::number_of(value)
        .filter(|value| *value > 0.0)
        .map(|value| if value > 1e11 { value as i64 } else { (value * 1000.0) as i64 })
        .unwrap_or(0)
}

fn billing_bound(value: &Value, fields: &[&str]) -> i64 {
    fields
        .iter()
        .map(|key| billing_millis(&value[*key]))
        .find(|value| *value > 0)
        .unwrap_or(0)
}

#[cfg(test)]
mod catalog_tests {
    use serde_json::{json, Value};

    use super::{parse_cn, parse_intl, snapshot, Region, PLAN_START};

    fn document(providers: Value) -> Value {
        json!({
            "config": {
                "providerConfigRules": { "providerRules": providers },
                "modelConfigRules": {
                    "builtinProviderModelRules": [],
                    "modelRules": [
                        { "modelMatch": ".*glm.*", "config": { "properties": { "contextWindow": 131072 } } }
                    ]
                }
            }
        })
    }

    #[test]
    fn domestic_catalog_uses_provider_rule_and_global_properties() {
        let models = parse_cn(
            &document(json!([
                { "providerId": "account:bigmodel-start-plan",
                  "config": { "builtinModelIds": ["GLM-5.4", "GLM-5.3-Flash"] } }
            ])),
            "account:bigmodel-start-plan",
        )
        .expect("规则完整时应解析出目录");
        assert_eq!(models.len(), 2);
        assert_eq!(models[0]["id"], json!("glm-5.4"));
        assert_eq!(models[0]["maxInputTokens"], json!(131072));
        assert_eq!(models[1]["name"], json!("GLM-5.3-Flash"));
    }

    #[test]
    fn international_catalog_drops_disabled_models() {
        let document = json!({
            "config": {
                "providerConfigRules": { "providerRules": [
                    { "providerId": "account:zai-start-plan",
                      "config": { "builtinModelIds": ["GLM-5.3-Flash", "GLM-5.2"] } }
                ] },
                "modelConfigRules": {
                    "builtinProviderModelRules": [
                        { "providerId": "account:zai-start-plan", "modelId": "GLM-5.2",
                          "config": { "enabled": false } }
                    ],
                    "modelRules": []
                }
            }
        });
        let models = parse_intl(&document, "account:zai-start-plan").expect("规则完整时应解析出目录");
        assert_eq!(models.len(), 1);
        assert_eq!(models[0]["id"], json!("glm-5.3-flash"));
    }

    #[test]
    fn international_start_plan_fallback_is_limited_to_served_models() {
        let list = snapshot(Region::Intl, PLAN_START);
        let ids: Vec<&str> = list
            .models
            .iter()
            .filter_map(|model| model["id"].as_str())
            .collect();
        assert_eq!(ids, ["glm-5.3-flash", "glm-5.2", "glm-5-turbo"]);
    }

    #[test]
    fn aggregate_merges_plan_catalogs_without_duplicates() {
        super::store_catalog(
            Region::Cn,
            "test-a",
            vec![json!({ "id": "glm-5.4", "supportsToolCall": true })],
            1,
        );
        super::store_catalog(
            Region::Cn,
            "test-b",
            vec![
                json!({ "id": "glm-5.4", "supportsReasoning": true, "maxInputTokens": 131072 }),
                json!({ "id": "glm-5.2" }),
            ],
            2,
        );
        let list = super::aggregate(Region::Cn, "test-a");
        assert_eq!(list.models.len(), 2);
        let merged = list
            .models
            .iter()
            .find(|model| model["id"] == json!("glm-5.4"))
            .expect("合并后的清单应包含 glm-5.4");
        assert_eq!(merged["supportsReasoning"], json!(true));
        assert_eq!(merged["maxInputTokens"], json!(131072));
        assert_eq!(list.meta.remote, true);
    }
}
