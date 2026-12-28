//! 小浣熊的余额 / 积分与订阅查询（移植来源 `account-balance.mjs` 的
//! `queryPoints` / `querySubscription`）。
//!
//! ── 上游长什么样（逐条对照源实现）─────────────────────────────
//!   - 余额：`GET {mainOrigin}/api/web/points/v1/balance`
//!     头 `Authorization: Bearer <token>`，响应 `{code, message?, data}`
//!     （`code` 非 0 视为失败，与源实现 `requestJson` 的判定一致）；
//!     `data.available_points` 是可用总量，另有四个钱包字段
//!     （`daily_points` / `monthly_points` / `reward_points` / `topup_points`）。
//!   - 订阅：`GET {mainOrigin}/api/web/auth/v1/entitlement_info`
//!     `data.office` / `data.code` 两套权益，各带 `pro_enable` / `active_plan`
//!     / `pro_expired_time`。
//!
//! ── 域名与 `RACCOON_MAIN_SITE_URL`（别和 `RACCOON_AUTH_API_BASE` 搞混）──
//! 源实现读的是 **`RACCOON_MAIN_SITE_URL`**（默认 `https://xiaohuanxiong.com`），
//! 而本项目既有的 `RACCOON_AUTH_API_BASE`（见 `raccoon/mod.rs`）是**鉴权接口**
//! 的完整前缀（`{origin}/api/web/auth/v1`）。两者默认指向同一个站点，但覆盖语义
//! 不同：本文件只复用主站 origin（`RACCOON_MAIN_SITE_URL`），**不从
//! `RACCOON_AUTH_API_BASE` 反推 origin** —— 那样会在用户只改了鉴权域（指向
//! 内网镜像）时把余额请求也一起改道，而这两条链路在源实现里是两个独立配置点。
//!
//! ── 出网代理（核对结论）──────────────────────────────────────
//! 余额、订阅与转发共用当前账号操作的出口；主站域与 LLM 域不同不改变代理选择。
//!
//! ── 超时 ────────────────────────────────────────────────────
//! 20 秒（源实现 `REQUEST_TIMEOUT_MS = 20_000`）。必须显式设：`egress` 的默认
//! read_timeout 是 600 秒（给 SSE 长连接留的），不设总超时的话一个挂住的余额
//! 请求能让前端的批量查询转圈十分钟。
//!
//! ── 硬约束 ──────────────────────────────────────────────────
//! release 是 `panic=abort`：零 unwrap/expect/panic，取值一律走 Option 链。

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use agent2api_provider_sdk::PluginCtx;

use crate::beijing;
use crate::errors::GatewayError;
use crate::http::{send_raw, ApiResponse};
use crate::logging;

use super::credentials;

/// 余额 / 订阅接口的请求超时（源实现 `REQUEST_TIMEOUT_MS`）。
/// 新手任务的首次登录奖励探测（`onboarding.rs`）沿用同一超时。
pub(super) const REQUEST_TIMEOUT_MS: u64 = 20_000;

/// 余额接口受限后的冷却窗口（上游 `points-balance:cooldown` 的 180 秒）
const BALANCE_FALLBACK_COOLDOWN_MS: i64 = 180_000;

/// 账号 → 冷却解禁时刻；进程内状态，重启即清空
static BALANCE_COOLDOWN: OnceLock<Mutex<HashMap<String, i64>>> = OnceLock::new();

fn cooldown_guard() -> std::sync::MutexGuard<'static, HashMap<String, i64>> {
    match BALANCE_COOLDOWN
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
    {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn cooling_down(account: &str, now: i64) -> bool {
    cooldown_guard()
        .get(account)
        .is_some_and(|until| *until > now)
}

fn hold_cooldown(account: &str, now: i64) {
    cooldown_guard().insert(
        account.to_string(),
        now.saturating_add(BALANCE_FALLBACK_COOLDOWN_MS),
    );
}

fn clear_cooldown(account: &str) {
    cooldown_guard().remove(account);
}

/// 可用积分：`total_chargeable_points` 优先，缺失退 `available_points`
fn available_of(value: &Value) -> Option<i64> {
    to_int(value.get("total_chargeable_points")).or_else(|| to_int(value.get("available_points")))
}

/// 设置接口路径：有组织码走组织域，与每日签到的 `setting_info` 同一约定
fn settings_path(org: &str) -> &'static str {
    if org.is_empty() {
        "/api/web/office/v3/setting_info"
    } else {
        "/api/web/org/user/office/v1/setting_info"
    }
}

/// 默认主站 origin（源实现 `apiOrigin()` 的兜底值）
const DEFAULT_MAIN_SITE_URL: &str = "https://xiaohuanxiong.com";

/// 钱包字段 → 展示名（逐字照抄源实现 `WALLET_LABELS`）。
///
/// 顺序即展示顺序：源实现用 `Object.entries(WALLET_LABELS)` 遍历，JS 对象的
/// 字符串键按插入序枚举，所以这里的数组顺序必须与源实现的对象字面量一致。
const WALLET_LABELS: &[(&str, &str)] = &[
    ("daily_points", "每日积分"),
    ("monthly_points", "每月会员积分"),
    ("reward_points", "奖励积分"),
    ("topup_points", "充值积分"),
    ("enterprise_topup_points", "企业加油包积分"),
];

/// 主站 origin（`RACCOON_MAIN_SITE_URL` 可覆盖；去空白与末尾斜杠）。
pub(super) fn main_site_url() -> String {
    std::env::var("RACCOON_MAIN_SITE_URL")
        .ok()
        .map(|value| value.trim().trim_end_matches('/').to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_MAIN_SITE_URL.to_string())
}

/// 查询某账号的余额 / 积分（归一化形状见 `ProviderAdapter::query_usage` 的文档）。
///
/// ── 订阅是「尽力而为」而不是必需 ──────────────────────────────
/// 源实现把余额与订阅拆成两个接口（`/api/accounts/balances` 与
/// `/api/accounts/subscriptions`），余额那条**只查积分**。这里合成一次调用，
/// 但订阅的失败**不影响余额结果**（`subscription` 给 null 并往 `raw` 里记一条
/// 原因）：订阅是附加信息，为了它把整个面板变成红色的「查询失败」得不偿失 ——
/// 与源实现给 AutoClaw 的 `points/expiring` 兜底同一取向。
pub(super) async fn query_usage(ctx: &PluginCtx, account_id: &str) -> Result<Value, GatewayError> {
    let credentials = credentials::snapshot(ctx, account_id).await?;
    if credentials.token.trim().is_empty() {
        return Err(GatewayError::with_status(
            401,
            "该账号没有可用凭证，无法查询积分",
        ));
    }
    let origin = main_site_url();
    let mut org_headers = Vec::new();
    super::headers::append_org(&mut org_headers, &credentials.org_code)
        .map_err(|message| GatewayError::with_status(400, message))?;
    // 余额接口受限（非 401/409/503）时回退设置接口的可用积分：与上游
    // `d0712c7` 的 `points-balance:cooldown` 同一口径，冷却期内直接走回退
    let now = logging::now_ms();
    let in_cooldown = cooling_down(account_id, now);
    let mut points_error: Option<String> = None;
    let mut points = Value::Null;
    let mut from_setting = false;
    if !in_cooldown {
        match request_json(
            &origin,
            "/api/web/points/v1/balance",
            &credentials.token,
            &org_headers,
        )
        .await
        {
            Ok(value) if value.is_object() && available_of(&value).is_some() => points = value,
            Ok(value) => {
                // 结构异常同样走回退：设置接口可能仍有可读积分
                points_error = Some(if value.is_object() {
                    "积分余额响应缺少可用积分".to_string()
                } else {
                    "积分余额响应结构异常（期望一个 JSON 对象）".to_string()
                });
            }
            Err(error) => {
                // 登录态、限频与维护态不回退：换接口同样不可用
                if matches!(error.status_code, 401 | 409 | 503) {
                    return Err(error);
                }
                if error.code.as_deref() == Some("raccoon_edge_403") {
                    hold_cooldown(account_id, now);
                }
                points_error = Some(error.message);
            }
        }
    }
    if points.is_null() {
        let mut settings_headers = super::headers::desktop_client_headers();
        settings_headers.extend(org_headers.iter().cloned());
        settings_headers.push(("X-Raccoon-Language".to_string(), "zh".to_string()));
        match request_json_ex(
            &origin,
            "GET",
            settings_path(&credentials.org_code),
            &credentials.token,
            &settings_headers,
            REQUEST_TIMEOUT_MS,
        )
        .await
        {
            Ok(value) if value.is_object() && available_of(&value).is_some() => {
                points = value;
                from_setting = true;
            }
            Ok(_) => {
                return Err(GatewayError::with_status(
                    502,
                    points_error.unwrap_or_else(|| "设置接口未返回可用积分".to_string()),
                ));
            }
            Err(error) => {
                if error.status_code == 401 {
                    return Err(error);
                }
                // 冷却期内设置接口也失败 = 上游确实不可用，清掉冷却让下一轮重试
                if in_cooldown {
                    clear_cooldown(account_id);
                }
                return Err(GatewayError::with_status(
                    error.status_code,
                    points_error.unwrap_or(error.message),
                ));
            }
        }
    }

    let available = available_of(&points);
    let wallets: Vec<Value> = WALLET_LABELS
        .iter()
        .filter_map(|(key, display_name)| {
            let balance = to_int(points.get(*key))?;
            Some(json!({
                "type": key,
                "displayName": display_name,
                "balance": balance,
            }))
        })
        .collect();

    // 逐份明细（账号页「积分明细」弹层的输入）：与上面 `wallets` 走**同一张
    // `WALLET_LABELS`、同一口径**（`to_int` 读不到数值就跳过这一行）—— 字段表只有
    // 一份，两处各抄一份迟早会漂。上游只给余额一个数（没有面额 / 已用 / 到期时刻），
    // 所以每行只有 `name` 与 `remain`：缺的键**不写**（写 0 会让界面把「没读到」
    // 画成「只剩 0」）。
    // 「每日积分」**不标 `daily`**：本文件与同目录其它文件里都没有「这份余额按天
    // 重置」的依据（每日积分走的是签到链路按天发放的那笔，不是余额清零）；缺一个
    // 标记只是少一句提示，编一个会让人以为余额明天回满。
    let credits: Vec<Value> = WALLET_LABELS
        .iter()
        .filter_map(|(key, display_name)| {
            let balance = to_int(points.get(*key))?;
            Some(json!({
                "name": display_name,
                "remain": balance,
            }))
        })
        .collect();

    // 订阅失败只记原因，不阻断余额展示（见上）
    let (subscription, subscription_error) = match request_json(
        &origin,
        "/api/web/auth/v1/entitlement_info",
        &credentials.token,
        &org_headers,
    )
    .await
    {
        Ok(data) => (normalize_subscription(&data), Value::Null),
        Err(error) => (Value::Null, Value::String(error.message)),
    };

    let mut raw = Map::new();
    if from_setting {
        raw.insert("pointsSource".to_string(), json!("setting_info"));
        raw.insert("settingInfo".to_string(), points);
    } else {
        raw.insert("points".to_string(), points);
    }
    if let Some(message) = points_error {
        raw.insert("pointsError".to_string(), json!(message));
    }
    if !subscription_error.is_null() {
        raw.insert("subscriptionError".to_string(), subscription_error);
    }
    let mut document = json!({
        "available": available,
        // 小浣熊的积分口径就是「积分」（源实现的中文标签与文案都用它）
        "unit": "积分",
        "wallets": wallets,
        "subscription": subscription,
        "raw": Value::Object(raw),
    });
    // `credits[]` 只在非空时挂：空数组**整个不写这个键** —— 界面按「键在不在 +
    // 长度」决定要不要给这一格挂「可点开」的交互，给一个空数组会点出一个空框
    if !credits.is_empty() {
        if let Some(object) = document.as_object_mut() {
            object.insert("credits".to_string(), Value::Array(credits));
        }
    }
    Ok(document)
}

/// 发一次 GET 并解包 `{code, message, data}`（源实现 `requestJson` 的判定链）。
///
/// 判定顺序逐条照抄：
///   ① 传输失败 → 超时给 504「积分查询超时」，其余给 502（源实现把两者压成
///      同一个 `BalanceError` 的 502，这里沿用本项目计费接口的分档口径）；
///   ② HTTP 401 → 401「登录态已过期」（调用方据此走刷新重试）；
///   ③ 非 2xx → 502 带上游状态码；
///   ④ `code` 存在且非 0 → 502 取 `message`；
///   ⑤ 取 `data ?? payload`（源实现 `payload?.data ?? payload`）。
async fn request_json(
    origin: &str,
    path: &str,
    token: &str,
    headers: &[(String, String)],
) -> Result<Value, GatewayError> {
    request_json_ex(origin, "GET", path, token, headers, REQUEST_TIMEOUT_MS).await
}

/// `request_json` 的通用形态：方法与附加头可指定（每日签到与新手任务的
/// 桌面端链路需要 `X-Client-Platform` / `X-Client-Version` 头，
/// 账单核对需要更长的超时 —— 见 `claim_daily` 的说明）。
///
/// 其余判定链与 `request_json` 完全一致；`method` 目前只有 GET / POST 两种用法
/// （上游的积分域没有其它方法）。
pub(super) async fn request_json_ex(
    origin: &str,
    method: &str,
    path: &str,
    token: &str,
    extra_headers: &[(String, String)],
    timeout_ms: u64,
) -> Result<Value, GatewayError> {
    let url = format!("{origin}{path}");
    let mut headers: Vec<(String, String)> = vec![
        ("Accept".to_string(), "application/json".to_string()),
        // 源实现 `token.replace(/^Bearer\s+/i, '')` 后再拼 Bearer：
        // 用户粘贴的 token 可能自带前缀，重复拼会得到 `Bearer Bearer xxx`。
        // 复用 `jwt::strip_bearer`（同目录、同一套「按字节前缀比较」的安全实现）——
        // 自己再写一份 `trimmed[..7]` 会在 token 以多字节字符开头时 panic
        (
            "Authorization".to_string(),
            format!("Bearer {}", super::jwt::strip_bearer(token)),
        ),
    ];
    headers.extend(extra_headers.iter().cloned());
    let request = || async {
        send_raw(method, &url, None, &headers, None, Some(timeout_ms))
            .await
            .map_err(|error| {
                if error.is_timeout() {
                    GatewayError::with_status(504, "积分查询超时")
                } else {
                    GatewayError::with_status(502, format!("积分查询失败: {error}"))
                }
            })
    };
    let mut response = request().await?;
    // IAM 首次迁移：业务码 200901 时确认一次后重试同一请求
    if !token.is_empty()
        && response
            .payload
            .as_ref()
            .and_then(super::upstream_errors::business_code)
            == Some(200_901)
    {
        super::iam::confirm(token).await?;
        response = request().await?;
    }
    if response.edge_system_error {
        return Err(GatewayError::with_status(403, "小浣熊上游边缘节点拒绝（x-tt-system-error）")
            .with_code("raccoon_edge_403"));
    }
    let payload = response.payload.unwrap_or(Value::Null);
    if response.status == 401 || super::upstream_errors::token_expired(&payload) {
        return Err(GatewayError::with_status(401, "登录态已过期，无法查询积分"));
    }
    if !response.ok {
        // 保留上游状态码：余额回退按 401/409/503 与其它受限区分处理，
        // 统一压成 502 会让那三条分支失效
        return Err(GatewayError::with_status(
            i32::from(response.status),
            format!("积分查询返回 HTTP {}", response.status),
        ));
    }
    if let Some(code) = super::upstream_errors::business_code(&payload) {
        if code != 0 {
            let message = payload
                .get("message")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("积分查询返回异常 code={code}"));
            return Err(GatewayError::with_status(502, message));
        }
    }
    // `payload?.data ?? payload`：data 为 null（显式给了 null）时源实现的 `??`
    // 会落到 payload 本身，所以这里只在 data **缺失或为 null** 时回落
    let data = payload.get("data").cloned().unwrap_or(Value::Null);
    Ok(if data.is_null() { payload } else { data })
}

/// 订阅权益 → 统一形状的 `subscription`（源实现 `querySubscription` 的字段）。
///
/// 小浣熊有两套权益（办公端 `office` 与代码端 `code`），源实现两个都返回。
/// 统一形状里只留一组「套餐 / 状态 / 到期时间」，因此**优先取办公端的**
/// （那是小浣熊桌面端的主入口），办公端没有时回落代码端；两套都保留在
/// `raw` 里供排障。
///
/// `expireAt` 是上游给的字符串形态时间（源实现直接透出，不做解析），
/// 这里同样原样保留 —— 前端按字符串展示，转换成时间戳会让「上游给的是
/// 本地时间串还是 ISO」这个不确定性冒到界面上。
fn normalize_subscription(data: &Value) -> Value {
    let office = data.get("office").filter(|value| value.is_object());
    let code = data.get("code").filter(|value| value.is_object());
    let pick = |key: &str| -> Option<Value> {
        office
            .and_then(|value| value.get(key))
            .or_else(|| code.and_then(|value| value.get(key)))
            .filter(|value| !value.is_null())
            .cloned()
    };
    let pro_enabled = office
        .and_then(|value| value.get("pro_enable"))
        .and_then(Value::as_bool)
        .or_else(|| {
            code.and_then(|value| value.get("pro_enable"))
                .and_then(Value::as_bool)
        })
        .unwrap_or(false);
    if office.is_none() && code.is_none() {
        return Value::Null;
    }
    let plan_type = pick("active_plan")
        .and_then(|plan| plan.get("type").cloned())
        .or_else(|| pick("plan_type"))
        .unwrap_or(Value::Null);
    let expired_at = pick("pro_expired_time")
        .or_else(|| {
            pick("active_plan").and_then(|plan| plan.get("subscription_expired_at").cloned())
        })
        .unwrap_or(Value::Null);
    json!({
        "planName": plan_type.as_str().unwrap_or(""),
        // 状态沿用上游语义：开了 pro 是 active，没开是 none
        // （源实现只给布尔 pro_enable，没有更细的状态机）
        "status": if pro_enabled { "active" } else { "none" },
        "expireAt": expired_at,
        "remainQuota": Value::Null,
        "totalQuota": Value::Null,
    })
}

async fn daily_bills(
    origin: &str,
    token: &str,
    headers: &[(String, String)],
    today: &str,
) -> Result<Vec<Value>, GatewayError> {
    let mut cursor = String::new();
    let mut seen = std::collections::HashSet::new();
    let mut items = Vec::new();
    for _ in 0..5 {
        let query = {
            let mut params = url::form_urlencoded::Serializer::new(String::new());
            params.append_pair("paging.limit", &GRANT_CHECK_LIMIT.to_string());
            params.append_pair("type", "all");
            if !cursor.is_empty() {
                params.append_pair("cursor", &cursor);
            }
            params.finish()
        };
        let path = format!("/api/web/points/v2/bills?{query}");
        let data =
            request_json_ex(origin, "GET", &path, token, headers, GRANT_CHECK_TIMEOUT_MS).await?;
        let page = data
            .get("items")
            .and_then(Value::as_array)
            .ok_or_else(|| GatewayError::with_status(502, "积分账单响应缺少 items"))?;
        let reached_previous_day = page
            .iter()
            .any(|item| bill_date(item).is_some_and(|date| date.as_str() < today));
        items.extend(page.iter().cloned());
        if reached_previous_day || page.is_empty() {
            break;
        }
        let next = data
            .get("next_cursor")
            .or_else(|| data.get("cursor"))
            .or_else(|| data.pointer("/paging/next_cursor"))
            .or_else(|| data.pointer("/paging/cursor"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let has_more = data
            .get("has_more")
            .or_else(|| data.pointer("/paging/has_more"))
            .and_then(Value::as_bool)
            .unwrap_or(!next.is_empty());
        if !has_more || next.is_empty() || !seen.insert(next.to_string()) {
            break;
        }
        cursor = next.to_string();
    }
    Ok(items)
}

fn bill_date(item: &Value) -> Option<String> {
    let at = item
        .get("grant_at")
        .or_else(|| item.get("created_at"))?
        .as_str()?;
    if let Ok(date) = chrono::DateTime::parse_from_rfc3339(at) {
        return Some(beijing::date_key(date.with_timezone(&beijing::offset())));
    }
    at.get(..10).map(str::to_string)
}

fn daily_grant(item: &Value, today: &str) -> Option<Value> {
    let kind = item.get("biz_type").and_then(Value::as_str);
    let name = item.get("event_name").and_then(Value::as_str).unwrap_or("");
    let daily = kind == Some("daily_grant") || kind.is_none() && name == "每日积分发放";
    let points = to_int(item.get("points"))?;
    if !daily || points <= 0 || bill_date(item).as_deref() != Some(today) {
        return None;
    }
    let at = item.get("created_at").and_then(Value::as_str).unwrap_or("");
    Some(json!({
        "name": name,
        "points": points,
        "at": at.get(11..19).unwrap_or(""),
        "expireAt": item.get("expire_at"),
    }))
}

/// 数值取整（源实现 `toInt`：非有限值给 None，有限值取 floor）。
///
/// 返回 `Option<i64>` 而不是 f64：积分是整数口径，源实现也做 `Math.floor`。
fn to_int(value: Option<&Value>) -> Option<i64> {
    let number = match value? {
        Value::Number(number) => number.as_f64()?,
        // 上游偶尔把数字写成字符串（源实现的 `Number(value)` 两种都认）
        Value::String(text) => text.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    if !number.is_finite() {
        return None;
    }
    Some(number.floor() as i64)
}

// ─── 每日「签到」（桌面登录积分发放）─────────────────────────
//
// 小浣熊没有 WorkBuddy 那种「每日签到」接口；它的每日奖励走的是**桌面端
// 登录积分**链路：官方桌面客户端每次启动会打两个接口，服务端据此按天发放
// 每日积分（1.x 源实现 account-balance.mjs / account-routes.mjs 的
// desktop-grant 已验证）。这里复刻同一条链路作为「签到」：
//   ① GET  /api/web/office/v3/setting_info —— **每日积分的发放触发器**
//      （按天幂等），发放通知在响应的 point_grant_popups / point_grant_toast；
//   ② GET  /api/web/points/v1/bills —— 核对今日实际入账，作为权威结果
//      （账单接口慢，limit=20 实测约 9 秒，用独立超时兜底；失败降级，
//      不影响 ① 的领取本身）。
//
// 同一条 grant 接口里的**首次**桌面登录奖励（一次性 3000，新手福利）原先是
// 本函数的第①步，已拆到新手任务分组（`onboarding.rs`，与 Loomy 同一入口），
// 不再随每日签到执行 —— 一次性动作混进每日调度，之后每一轮都会白打一次。

/// 账单核对的拉取条数与超时（源实现 GRANT_CHECK_LIMIT / GRANT_CHECK_TIMEOUT_MS）
const GRANT_CHECK_LIMIT: usize = 20;
const GRANT_CHECK_TIMEOUT_MS: u64 = 25_000;

/// 客户端身份头：官方桌面端启动时带的两个头（源实现 grantDesktopLoginPoints）。
/// 每日签到（setting_info）与新手任务的首次登录奖励（`onboarding.rs`）共用。
pub(super) fn desktop_client_headers() -> Vec<(String, String)> {
    super::headers::desktop_client_headers()
}

/// 客户端身份头：官方手机端（Capacitor App）请求登录积分接口带的两个头。
///
/// 平台值是 App 壳的 `getPlatform()` 加 `app-` 前缀（`app-android` / `app-ios`，
/// 依据安卓包确认），版本头带 `v` 前缀（App 把自身版本号剥掉 `v` 再补回去）。
/// 这里固定报安卓 `v1.0.3`（实测样本）；上游只按账号结算一次性奖励，报哪端
/// 只影响走哪条端点，不影响凭证 —— 手机端接口认的也是桌面端登录签发的
/// 同一把 Bearer token（实测 + JWT claims 无平台字段双重确认）。
/// 只服务新手任务的手机端首登奖励（`onboarding.rs`）。
pub(super) fn mobile_client_headers() -> Vec<(String, String)> {
    vec![
        ("X-Client-Platform".to_string(), "app-android".to_string()),
        ("X-Client-Version".to_string(), "v1.0.3".to_string()),
    ]
}

/// 小浣熊账号的每日签到（新版人机验证领取优先，旧版 `setting_info` 触发兜底）。
///
/// `success` 的口径是「**今日积分确有入账**」（账单核对），而不是某一步的
/// HTTP 成败：发放是服务端按天幂等完成的，重复执行不会重复入账，账单里
/// 看得到就是领到了。
///
/// 首次桌面登录奖励（一次性新手福利）**不在**本函数里 —— 它已拆到
/// `onboarding.rs` 挂新手任务分组，见那里的模块头说明。
pub async fn claim_daily(
    ctx: &PluginCtx,
    account_id: &str,
    manual: bool,
) -> Result<Value, GatewayError> {
    let deadline = Instant::now() + Duration::from_millis(CHECKIN_BUDGET_MS as u64);
    let credentials = credentials::snapshot(ctx, account_id).await?;
    if credentials.token.trim().is_empty() {
        return Err(GatewayError::with_status(
            401,
            "该账号没有可用凭证，无法签到",
        ));
    }
    let origin = main_site_url();
    let today = beijing::today_key();
    let mut org_headers = Vec::new();
    super::headers::append_org(&mut org_headers, &credentials.org_code)
        .map_err(|message| GatewayError::with_status(400, message))?;

    let (claim_token, expected_points, settings) =
        match preflight_daily(&origin, &credentials, &org_headers, account_id, &today).await? {
            Preflight::Done(report) => return Ok(report),
            Preflight::Ready {
                claim_token,
                expected_points,
                settings,
            } => (claim_token, expected_points, settings),
        };

    // 阶段 2 & 3：阿里云 V2 无痕验证首次可能返回 1000201（要求二次滑块/拼图），
    // 此时 claim_token 仍有效，须开新一轮验证让前端在同一 SDK 实例里弹出二次挑战。
    let plan_id = format!("daily_claim:{today}");
    let plan_name = expected_points
        .map(|points| format!("每日积分（+{points} 积分）"))
        .unwrap_or_else(|| "每日积分领取".to_string());

    for attempt in 0..MAX_CAPTCHA_ATTEMPTS {
        let wait_for_client = manual || attempt > 0;
        let captcha_param = match super::verification::prepare(
            account_id,
            &credentials.token,
            &plan_id,
            &plan_name,
            wait_for_client,
            deadline,
        )
        .await
        {
            Ok(param) => param,
            Err(message) => {
                let report = build_report(
                    "captcha",
                    0,
                    false,
                    message,
                    Vec::new(),
                    &settings,
                    None,
                );
                return Ok(report);
            }
        };
        match submit_daily_claim(
            &origin,
            &credentials,
            &org_headers,
            account_id,
            &today,
            &claim_token,
            &captcha_param,
            &settings,
        )
        .await?
        {
            ClaimSubmit::Done(report) => return Ok(report),
            ClaimSubmit::CaptchaRetry => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if attempt + 1 < MAX_CAPTCHA_ATTEMPTS && remaining >= Duration::from_secs(20) {
                    continue;
                }
                let report = build_report(
                    "captcha",
                    0,
                    false,
                    "人机验证未通过，请重新签到并完成验证".to_string(),
                    Vec::new(),
                    &settings,
                    None,
                );
                return Ok(report);
            }
        }
    }

    Err(GatewayError::with_status(
        428,
        "人机验证未通过，请重新签到并完成验证",
    ))
}

/// 签到单轮总预算（毫秒，对齐上游 `CHECKIN_BUDGET_MS`）
const CHECKIN_BUDGET_MS: i64 = 110_000;

/// 单轮人机验证最大提交尝试次数（对齐上游 `MAX_CAPTCHA_ATTEMPTS`）
const MAX_CAPTCHA_ATTEMPTS: usize = 3;

/// 领取结果未确认的保护窗口（对齐上游 `UNCONFIRMED_TTL_MS`）
const UNCONFIRMED_TTL_MS: i64 = 120_000;

/// 账号 →（记录时刻, 所属日期）；进程内状态，重启即清空
static UNCONFIRMED: OnceLock<Mutex<HashMap<String, (i64, String)>>> = OnceLock::new();

fn unconfirmed_guard() -> std::sync::MutexGuard<'static, HashMap<String, (i64, String)>> {
    match UNCONFIRMED
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
    {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn unconfirmed_active(account: &str, today: &str, now: i64) -> bool {
    unconfirmed_guard().get(account).is_some_and(|(at, day)| {
        day == today && *at > 0 && *at <= now && now.saturating_sub(*at) < UNCONFIRMED_TTL_MS
    })
}

fn set_unconfirmed(account: &str, today: &str, active: bool, now: i64) {
    let mut guard = unconfirmed_guard();
    if active {
        guard.insert(account.to_string(), (now, today.to_string()));
    } else {
        guard.remove(account);
    }
}

enum Preflight {
    Done(Value),
    Ready {
        claim_token: String,
        expected_points: Option<i64>,
        settings: Value,
    },
}

enum ClaimSubmit {
    Done(Value),
    CaptchaRetry,
}

/// 构造领取报告：字段与上游 `build_report` 对齐，网关只消费其中的成功与原因。
fn build_report(
    outcome: &str,
    points: i64,
    already: bool,
    message: String,
    grants: Vec<Value>,
    settings: &Value,
    grants_error: Option<String>,
) -> Value {
    let completed = matches!(outcome, "claimed" | "done");
    json!({
        "outcome": outcome,
        "credit": (points > 0).then(|| format!("{points} 积分")),
        "streak": null,
        "message": message,
        "success": completed && !already,
        "alreadyCompleted": already,
        "msg": message,
        "grantsToday": grants,
        "settings": {
            "popups": settings.get("point_grant_popups").cloned().unwrap_or(Value::Null),
            "toast": settings.get("point_grant_toast").cloned().unwrap_or(Value::Null),
            "dailyPointClaim": settings.get("daily_point_claim").cloned().unwrap_or(Value::Null),
        },
        "grantsError": grants_error,
    })
}

/// 账单核对今日入账；401 原样上抛，其余失败降级为 `grantsError`。
async fn bills_after(
    origin: &str,
    token: &str,
    org_headers: &[(String, String)],
    today: &str,
) -> Result<(Vec<Value>, Option<String>), GatewayError> {
    match today_grants(origin, token, org_headers, today).await {
        Ok(values) => Ok((values, None)),
        Err(error) if error.status_code == 401 => Err(error),
        Err(error) => Ok((Vec::new(), Some(error.message))),
    }
}

async fn today_grants(
    origin: &str,
    token: &str,
    org_headers: &[(String, String)],
    today: &str,
) -> Result<Vec<Value>, GatewayError> {
    Ok(daily_bills(origin, token, org_headers, today)
        .await?
        .iter()
        .filter_map(|item| daily_grant(item, today))
        .collect())
}

fn sum_points(grants: &[Value]) -> i64 {
    grants
        .iter()
        .filter_map(|grant| to_int(grant.get("points")))
        .fold(0i64, i64::saturating_add)
}

/// 签到/领取请求的控制面请求头（桌面客户端身份 + 组织码 + 语言）
fn checkin_headers(org_headers: &[(String, String)]) -> Vec<(String, String)> {
    let mut headers = desktop_client_headers();
    headers.extend(org_headers.iter().cloned());
    headers.push(("X-Raccoon-Language".to_string(), "zh".to_string()));
    headers
}

/// 发一次不判业务码的控制面请求，并在业务码 200901 时确认 IAM 迁移后重试一次
/// （对齐上游 `raw_with_iam`）。
async fn send_control(
    origin: &str,
    method: &str,
    path: &str,
    token: &str,
    extra_headers: &[(String, String)],
    body: Option<&Value>,
    timeout_ms: u64,
) -> Result<ApiResponse, GatewayError> {
    let url = format!("{origin}{path}");
    let mut headers: Vec<(String, String)> = vec![(
        "Authorization".to_string(),
        format!("Bearer {}", super::jwt::strip_bearer(token)),
    )];
    headers.extend(extra_headers.iter().cloned());
    let request = || async {
        send_raw(method, &url, body, &headers, None, Some(timeout_ms))
            .await
            .map_err(|error| {
                if error.is_timeout() {
                    GatewayError::with_status(504, "小浣熊请求超时")
                } else {
                    GatewayError::with_status(502, format!("小浣熊请求失败: {error}"))
                }
            })
    };
    let mut response = request().await?;
    if !token.is_empty()
        && response
            .payload
            .as_ref()
            .and_then(super::upstream_errors::business_code)
            == Some(200_901)
    {
        super::iam::confirm(token).await?;
        response = request().await?;
    }
    Ok(response)
}

fn response_code(reply: &ApiResponse) -> Option<i64> {
    reply
        .payload
        .as_ref()
        .and_then(super::upstream_errors::business_code)
}

fn is_auth_reply(reply: &ApiResponse) -> bool {
    let payload = reply.payload.as_ref().unwrap_or(&Value::Null);
    reply.status == 401 || super::upstream_errors::token_expired(payload)
}

fn auth_error_of(reply: &ApiResponse) -> GatewayError {
    let payload = reply.payload.clone().unwrap_or(Value::Null);
    GatewayError::with_status(401, super::upstream_errors::message(&payload))
        .with_optional_code(super::upstream_errors::business_code(&payload))
}

/// 解包 `{code: 0, data}` 信封（对齐上游 `network::data(..., require_code=true)`）。
fn envelope_data(reply: &ApiResponse) -> Result<Value, String> {
    let payload = reply.payload.clone().unwrap_or(Value::Null);
    let failed = !(200..300).contains(&reply.status)
        || super::upstream_errors::business_code(&payload) != Some(0)
        || payload.get("error").is_some_and(|value| !value.is_null());
    if failed {
        return Err(super::upstream_errors::message(&payload));
    }
    let data = payload.get("data").cloned().unwrap_or(Value::Null);
    Ok(if data.is_object() { data } else { payload })
}

/// 预检：本地账单 → 条款 → setting_info → 新版领取凭证；旧版直接走触发链路。
async fn preflight_daily(
    origin: &str,
    credentials: &credentials::RaccoonCredentials,
    org_headers: &[(String, String)],
    account_id: &str,
    today: &str,
) -> Result<Preflight, GatewayError> {
    match today_grants(origin, &credentials.token, org_headers, today).await {
        Ok(rows) => {
            let points = sum_points(&rows);
            if points > 0 {
                let report = build_report(
                    "done",
                    points,
                    true,
                    format!("今日积分 +{points}"),
                    rows,
                    &Value::Null,
                    None,
                );
                return Ok(Preflight::Done(report));
            }
        }
        Err(error) if error.status_code == 401 => return Err(error),
        Err(_) => {
            // 账单接口失败不阻断预检，后面的核对会给出 grantsError
        }
    }

    super::iam::ensure_work_agreement(&credentials.token).await?;

    let settings = request_json_ex(
        origin,
        "GET",
        settings_path(&credentials.org_code),
        &credentials.token,
        &checkin_headers(org_headers),
        REQUEST_TIMEOUT_MS,
    )
    .await?;

    let daily_claim = settings.get("daily_point_claim").cloned().unwrap_or(Value::Null);
    if daily_claim.get("enabled").and_then(Value::as_bool) == Some(true) {
        let status = daily_claim
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("");
        if status != "claimable" {
            let (grants, grants_error) =
                bills_after(origin, &credentials.token, org_headers, today).await?;
            let points = sum_points(&grants);
            if points > 0 {
                let report = build_report(
                    "done",
                    points,
                    true,
                    format!("今日积分 +{points}"),
                    grants,
                    &settings,
                    grants_error,
                );
                return Ok(Preflight::Done(report));
            }
            if status == "claimed" {
                let report = build_report(
                    "done",
                    0,
                    true,
                    "今日每日积分已领取".to_string(),
                    grants,
                    &settings,
                    grants_error,
                );
                return Ok(Preflight::Done(report));
            }
            let message = if status.is_empty() {
                "今日当前不可领取每日积分".to_string()
            } else {
                format!("今日当前不可领取每日积分（状态：{status}）")
            };
            let report = build_report("inactive", 0, false, message, grants, &settings, grants_error);
            return Ok(Preflight::Done(report));
        }

        if unconfirmed_active(account_id, today, logging::now_ms()) {
            let report = build_report(
                "inactive",
                0,
                false,
                "上次每日积分领取结果仍在确认中，请稍后重新查询（未重复提交）".to_string(),
                Vec::new(),
                &settings,
                None,
            );
            return Ok(Preflight::Done(report));
        }

        let prep_reply = send_control(
            origin,
            "POST",
            "/api/web/points/v2/daily-claim/prepare",
            &credentials.token,
            &checkin_headers(org_headers),
            Some(&json!({})),
            20_000,
        )
        .await?;
        if is_auth_reply(&prep_reply) {
            return Err(auth_error_of(&prep_reply));
        }
        if response_code(&prep_reply) == Some(1_000_204) {
            let (grants, grants_error) =
                bills_after(origin, &credentials.token, org_headers, today).await?;
            let points = sum_points(&grants);
            let message = if points > 0 {
                format!("今日积分 +{points}")
            } else {
                "今日每日积分已领取".to_string()
            };
            let report = build_report(
                "done",
                points,
                true,
                message,
                grants,
                &settings,
                grants_error,
            );
            return Ok(Preflight::Done(report));
        }
        let prep_data = match envelope_data(&prep_reply) {
            Ok(data) => data,
            Err(message) => {
                let report = build_report(
                    "failed",
                    0,
                    false,
                    format!("获取每日积分领取凭证失败：{message}"),
                    Vec::new(),
                    &settings,
                    None,
                );
                return Ok(Preflight::Done(report));
            }
        };
        let claim_token = prep_data
            .get("claim_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        if claim_token.is_empty() {
            let report = build_report(
                "failed",
                0,
                false,
                "小浣熊未返回有效的每日积分领取凭证".to_string(),
                Vec::new(),
                &settings,
                None,
            );
            return Ok(Preflight::Done(report));
        }
        let expected_points = to_int(prep_data.get("points"))
            .or_else(|| to_int(daily_claim.get("points")))
            .filter(|points| *points > 0);
        return Ok(Preflight::Ready {
            claim_token,
            expected_points,
            settings,
        });
    }

    // 兼容未切换新版弹窗领取的账号（沿用 setting_info 触发 + 账单核对）
    let (grants, grants_error) =
        bills_after(origin, &credentials.token, org_headers, today).await?;
    let points = sum_points(&grants);
    let (outcome, message) = if points > 0 {
        ("claimed", format!("今日积分 +{points}"))
    } else if grants_error.is_some() {
        ("failed", "未能核对今日入账".to_string())
    } else {
        ("inactive", "今日未见积分入账，尚未确认领取".to_string())
    };
    let report = build_report(
        outcome,
        points,
        false,
        message,
        grants,
        &settings,
        grants_error,
    );
    Ok(Preflight::Done(report))
}

#[allow(clippy::too_many_arguments)]
async fn submit_daily_claim(
    origin: &str,
    credentials: &credentials::RaccoonCredentials,
    org_headers: &[(String, String)],
    account_id: &str,
    today: &str,
    claim_token: &str,
    captcha_param: &str,
    settings: &Value,
) -> Result<ClaimSubmit, GatewayError> {
    let body = json!({
        "claim_token": claim_token,
        "captcha_param": captcha_param
    });
    let reply = match send_control(
        origin,
        "POST",
        "/api/web/points/v2/daily-claim",
        &credentials.token,
        &checkin_headers(org_headers),
        Some(&body),
        20_000,
    )
    .await
    {
        Ok(reply) => reply,
        Err(_) => {
            let (grants, grants_error) =
                bills_after(origin, &credentials.token, org_headers, today).await?;
            let points = sum_points(&grants);
            if points > 0 {
                set_unconfirmed(account_id, today, false, logging::now_ms());
                let report = build_report(
                    "claimed",
                    points,
                    false,
                    format!("今日积分 +{points}"),
                    grants,
                    settings,
                    grants_error,
                );
                return Ok(ClaimSubmit::Done(report));
            }
            set_unconfirmed(account_id, today, true, logging::now_ms());
            let report = build_report(
                "inactive",
                0,
                false,
                "每日积分领取请求未取得确认结果，请稍后重新查询确认（未重复提交）".to_string(),
                grants,
                settings,
                grants_error,
            );
            return Ok(ClaimSubmit::Done(report));
        }
    };

    if is_auth_reply(&reply) {
        return Err(auth_error_of(&reply));
    }
    let payload = reply.payload.clone().unwrap_or(Value::Null);
    let code = super::upstream_errors::business_code(&payload);
    if (200..300).contains(&reply.status) && code == Some(0) {
        let data = payload
            .get("data")
            .filter(|value| value.is_object())
            .unwrap_or(&payload);
        let status = data.get("status").and_then(Value::as_str).unwrap_or("");
        let granted = to_int(data.get("granted_points")).filter(|points| *points > 0);
        if status == "claimed" {
            if let Some(points) = granted {
                set_unconfirmed(account_id, today, false, logging::now_ms());
                let report = build_report(
                    "claimed",
                    points,
                    false,
                    format!("今日积分 +{points}"),
                    Vec::new(),
                    settings,
                    None,
                );
                return Ok(ClaimSubmit::Done(report));
            }
        }
        // 响应结构不完整时回查账单，不凭空谎报成功
        let (grants, grants_error) =
            bills_after(origin, &credentials.token, org_headers, today).await?;
        let points = sum_points(&grants);
        if points > 0 {
            set_unconfirmed(account_id, today, false, logging::now_ms());
            let report = build_report(
                "claimed",
                points,
                false,
                format!("今日积分 +{points}"),
                grants,
                settings,
                grants_error,
            );
            return Ok(ClaimSubmit::Done(report));
        }
        set_unconfirmed(account_id, today, true, logging::now_ms());
        let report = build_report(
            "inactive",
            0,
            false,
            "每日积分领取结果未确认，请稍后重新查询确认".to_string(),
            grants,
            settings,
            grants_error,
        );
        return Ok(ClaimSubmit::Done(report));
    }

    match code {
        Some(1_000_204) => {
            set_unconfirmed(account_id, today, false, logging::now_ms());
            let (grants, grants_error) =
                bills_after(origin, &credentials.token, org_headers, today).await?;
            let points = sum_points(&grants);
            let message = if points > 0 {
                format!("今日积分 +{points}")
            } else {
                "今日每日积分已领取".to_string()
            };
            let report = build_report(
                "done",
                points,
                true,
                message,
                grants,
                settings,
                grants_error,
            );
            Ok(ClaimSubmit::Done(report))
        }
        Some(1_000_201) => Ok(ClaimSubmit::CaptchaRetry),
        Some(1_000_202) => {
            let report = build_report(
                "captcha",
                0,
                false,
                "小浣熊验证服务暂不可用，请稍后重试".to_string(),
                Vec::new(),
                settings,
                None,
            );
            Ok(ClaimSubmit::Done(report))
        }
        Some(1_000_203 | 1_000_207) => {
            let report = build_report(
                "captcha",
                0,
                false,
                "本次领取凭证已失效，请重新签到".to_string(),
                Vec::new(),
                settings,
                None,
            );
            Ok(ClaimSubmit::Done(report))
        }
        Some(1_000_205) => {
            let (grants, grants_error) =
                bills_after(origin, &credentials.token, org_headers, today).await?;
            let points = sum_points(&grants);
            if points > 0 {
                set_unconfirmed(account_id, today, false, logging::now_ms());
                let report = build_report(
                    "claimed",
                    points,
                    false,
                    format!("今日积分 +{points}"),
                    grants,
                    settings,
                    grants_error,
                );
                return Ok(ClaimSubmit::Done(report));
            }
            set_unconfirmed(account_id, today, true, logging::now_ms());
            let report = build_report(
                "inactive",
                0,
                false,
                "每日积分领取处理中，请稍后重新查询确认".to_string(),
                grants,
                settings,
                grants_error,
            );
            Ok(ClaimSubmit::Done(report))
        }
        _ => {
            let message = super::upstream_errors::message(&payload);
            let report = build_report(
                "failed",
                0,
                false,
                format!("每日积分领取失败：{message}"),
                Vec::new(),
                settings,
                None,
            );
            Ok(ClaimSubmit::Done(report))
        }
    }
}
