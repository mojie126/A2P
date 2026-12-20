//! AutoClaw 2.6 连续签到卡片（`/asset-operation/api/v1/checkin/{card,claim}`）。
//!
//! ── 移植来源与改造 ──────────────────────────────────────────
//! 对齐上游 WASM（`3afa98d`，2026-12-01）的 `checkin_card.rs`：读卡校验服务端
//! `biz_date` 与可见性，提交领取前持久保存幂等 `client_request_id`，领取后回读
//! 卡片确认生效。WASM 侧用同步 `client::card_request`，本原生实现改为 `async`
//! （`send_raw` 是异步），其余状态机语义逐条照搬。
//!
//! ── 卡片与旧版 daily_signin 是两条并行奖励 ───────────────────
//! 2.6 连续签到卡片给的是「连续天数 × 每日奖励」，与旧版 `autoclaw-task-complete`
//! 的 `daily_signin` 是**两笔独立奖励**，两者都领（见 `checkin.rs` 的双链路编排）。
//! 卡片端点用 `zwork/<ver>` 的 Electron 客户端画像与独立签名头（`checkin_card_headers`），
//! 与 userapi 的常规签名头不同，不能混用。
//!
//! ── 硬约束 ──────────────────────────────────────────────────
//! release 是 `panic=abort`：本文件零 unwrap/expect/panic。

use std::time::Duration;

use serde_json::{json, Value};

use agent2api_provider_sdk::PluginCtx;

use crate::errors::GatewayError;
use crate::http::send_raw;
use crate::logging;

use md5::{Digest as _, Md5};

use super::credentials::{AutoClawCredentials, userapi_base_url};

/// 读卡与领取路径（`zcode_origin` 的 zcode 平面在 AutoClaw 里就是 userapi 域）。
const CARD_PATH: &str = "/asset-operation/api/v1/checkin/card";
const CLAIM_PATH: &str = "/asset-operation/api/v1/checkin/claim";

/// 卡片请求申报的客户端版本与 UA 片段（对齐上游 `CARD_VERSION` 与抓包值）。
const CARD_VERSION: &str = "2.6.0";
const CHECKIN_CHROME: &str = "152.0.7977.130";
const CHECKIN_ELECTRON: &str = "44.7.0";

/// 卡片业务码。
const CODE_NOT_ELIGIBLE: i64 = 650_301;
const CODE_PROCESSING: i64 = 650_302;
const CODE_IDENTITY_UNAVAILABLE: i64 = 650_303;
const CODE_ALREADY_CLAIMED: i64 = 650_304;

/// 卡片请求超时。
const CARD_TIMEOUT_MS: u64 = 20_000;

/// 领取后回读前的等待（与上游 `sdk::sleep(800)` 同口径）。
const VERIFY_SLEEP_MS: u64 = 800;

/// 一个卡片维度的领取结果（与旧版 `TaskPart` 同构，便于 `merge_parts` 统一折算）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum CardPart {
    Claimed {
        credit: Option<i64>,
        streak: Option<u32>,
        server_verified: bool,
    },
    Done {
        credit: Option<i64>,
        streak: Option<u32>,
    },
    Ineligible {
        message: String,
    },
    Inactive,
    Pending {
        message: String,
    },
    DayNotTurned {
        biz_date: String,
    },
    Failed {
        message: String,
    },
}

impl CardPart {
    pub(super) fn is_claimed(&self) -> bool {
        matches!(self, Self::Claimed { .. })
    }

    pub(super) fn is_done(&self) -> bool {
        matches!(self, Self::Done { .. })
    }

    pub(super) fn credit(&self) -> Option<i64> {
        match self {
            Self::Claimed { credit, .. } | Self::Done { credit, .. } => *credit,
            _ => None,
        }
    }

    pub(super) fn streak(&self) -> Option<u32> {
        match self {
            Self::Claimed { streak, .. } | Self::Done { streak, .. } => *streak,
            _ => None,
        }
    }

    pub(super) fn summary(&self) -> Option<String> {
        match self {
            Self::Claimed { credit, streak, .. } => {
                let mut text = match credit {
                    Some(points) if *points > 0 => format!("连续签到 +{points}"),
                    _ => "连续签到已领取".to_string(),
                };
                if let Some(days) = streak.filter(|days| *days > 0) {
                    text.push_str(&format!(" · 连签 {days} 天"));
                }
                Some(text)
            }
            Self::Done { credit, streak } => {
                let mut text = match credit {
                    Some(points) if *points > 0 => format!("连续签到已领（+{points}）"),
                    _ => "连续签到今日已领".to_string(),
                };
                if let Some(days) = streak.filter(|days| *days > 0) {
                    text.push_str(&format!(" · 连签 {days} 天"));
                }
                Some(text)
            }
            Self::Ineligible { message }
            | Self::Pending { message }
            | Self::Failed { message } => Some(message.clone()),
            Self::DayNotTurned { biz_date } => {
                Some(format!("连续签到尚未跨日（服务端日期 {biz_date}）"))
            }
            Self::Inactive => None,
        }
    }

    pub(super) fn to_detail(&self) -> Value {
        match self {
            Self::Claimed {
                credit,
                streak,
                server_verified,
            } => json!({
                "outcome": "claimed",
                "credit": credit,
                "streak": streak,
                "serverVerified": server_verified,
            }),
            Self::Done { credit, streak } => json!({
                "outcome": "done",
                "credit": credit,
                "streak": streak,
            }),
            Self::Ineligible { message } => json!({ "outcome": "ineligible", "msg": message }),
            Self::Inactive => json!({ "outcome": "inactive" }),
            Self::Pending { message } => json!({ "outcome": "pending", "msg": message }),
            Self::DayNotTurned { biz_date } => {
                json!({ "outcome": "day_not_turned", "bizDate": biz_date })
            }
            Self::Failed { message } => json!({ "outcome": "failed", "msg": message }),
        }
    }
}

/// 卡片接口的响应信封。
enum Envelope {
    Ok(Value),
    Refused(i64, String),
    Invalid(String),
}

/// 一次卡片读取的语义化结果。
enum CardRead {
    Hidden,
    DayNotTurned(String),
    Claimed {
        credit: Option<i64>,
        streak: Option<u32>,
    },
    Processing,
    Unclaimed {
        biz_date: String,
        streak: Option<u32>,
        projected_streak: Option<u32>,
    },
    Ineligible(String),
    Failed(String),
}

/// 正数积分（整数优先，浮点四舍五入到整数，非正数一律 None）。
pub(super) fn positive_points(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .filter(|points| *points > 0)
        .or_else(|| {
            value
                .as_f64()
                .filter(|points| *points > 0.0 && *points <= i64::MAX as f64)
                .map(|points| points.round() as i64)
                .filter(|points| *points > 0)
        })
        .or_else(|| {
            value
                .as_str()
                .and_then(|text| text.trim().parse::<f64>().ok())
                .filter(|points| *points > 0.0 && *points <= i64::MAX as f64)
                .map(|points| points.round() as i64)
                .filter(|points| *points > 0)
        })
}

fn positive_u32(value: &Value) -> Option<u32> {
    value
        .as_i64()
        .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
        .and_then(|days| (days > 0).then(|| u32::try_from(days).ok()).flatten())
}

fn streak_days(streak: &Value) -> Option<u32> {
    positive_u32(&streak["current_streak_days"])
}

fn projected_streak_days(streak: &Value) -> Option<u32> {
    positive_u32(&streak["projected_current_streak_days"])
}

fn valid_iso_day(text: &str) -> bool {
    text.len() == 10
        && text.as_bytes().get(4) == Some(&b'-')
        && text.as_bytes().get(7) == Some(&b'-')
        && text
            .bytes()
            .enumerate()
            .all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit())
}

/// 致命错误（登录态失效 / 封禁）：向上抛出，不当作「卡片读取失败」吞掉。
fn is_fatal_error(error: &GatewayError) -> bool {
    error.code.as_deref() == Some("forbidden")
        || error.status_code == 401
        || error.status_code == 403
        || error.upstream_code.is_some_and(super::balance::is_auth_expired_code)
}

/// 卡片请求的签名头（对齐上游 `headers::checkin_card`：
/// `zwork/<ver>` 的 Electron UA + 独立签名字段，与 userapi 常规头不同的独立集合）。
fn checkin_card_headers(token: &str) -> Vec<(String, String)> {
    let timestamp = (logging::now_ms() / 1000).max(0).to_string();
    let mut hasher = Md5::new();
    hasher.update(
        format!(
            "{}&{}&{}",
            super::refresh::AUTH_APP_ID,
            timestamp,
            super::refresh::AUTH_APP_KEY
        )
        .as_bytes(),
    );
    let sign = format!("{:x}", hasher.finalize());
    let user_agent = format!(
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) zwork/{CARD_VERSION} Chrome/{CHECKIN_CHROME} Electron/{CHECKIN_ELECTRON} Safari/537.36"
    );
    let token = crate::crypto::strip_bearer(token);
    vec![
        ("Content-Type".to_string(), "application/json".to_string()),
        ("Accept".to_string(), "application/json".to_string()),
        ("User-Agent".to_string(), user_agent),
        ("X-Version".to_string(), CARD_VERSION.to_string()),
        ("X-Tm".to_string(), "win".to_string()),
        ("X-Product".to_string(), "autoclaw".to_string()),
        ("X-Auth-Appid".to_string(), super::refresh::AUTH_APP_ID.to_string()),
        ("X-Auth-TimeStamp".to_string(), timestamp),
        ("X-Auth-Sign".to_string(), sign),
        ("X-Lang".to_string(), "zh-CN".to_string()),
        ("X-Channel".to_string(), "official".to_string()),
        ("X-Request-ID".to_string(), crate::ids::uuid_v4()),
        ("x-trace-id".to_string(), crate::ids::uuid_v4()),
        ("Authorization".to_string(), format!("Bearer {token}")),
    ]
}

/// 发一次卡片请求；返回 HTTP 状态与解析出的 JSON 体（非 JSON 给 Null）。
///
/// 传输失败：仅「不可重试的致命错误」向上抛（登录态/封禁），其余返回 `None`
/// 让调用方走「不确定 → 回读核对」分支（与上游同一取向）。
async fn card_request(
    credentials: &AutoClawCredentials,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> Result<Option<(u16, Value)>, GatewayError> {
    let url = format!("{}{path}", userapi_base_url(credentials.region));
    let headers = checkin_card_headers(&credentials.token);
    let response = match send_raw(method, &url, body, &headers, None, Some(CARD_TIMEOUT_MS)).await {
        Ok(response) => response,
        Err(error) => {
            if error.is_timeout() {
                return Ok(None);
            }
            return Ok(None);
        }
    };
    Ok(Some((
        response.status,
        response.payload.unwrap_or(Value::Null),
    )))
}

/// 业务码（可能落在 `code` / `error.code` 等处）。
fn business_code(body: &Value) -> Option<i64> {
    [
        body.get("upstream_code"),
        body.get("upstreamCode"),
        body.get("code"),
        body.pointer("/error/code"),
        body.pointer("/error/upstreamCode"),
        body.pointer("/error/upstream_code"),
    ]
    .into_iter()
    .flatten()
    .find_map(|value| {
        value
            .as_i64()
            .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
    })
}

/// 错误体里的人类可读文案。
fn raw_detail(body: &Value) -> String {
    for candidate in [body, &body["error"], &body["data"]] {
        for key in ["msg", "message", "detail", "error_msg", "error_description", "reason"] {
            if let Some(text) = candidate.get(key).and_then(Value::as_str) {
                let text = text.trim();
                if !text.is_empty() {
                    return text.chars().take(4096).collect();
                }
            }
        }
        if let Some(text) = candidate.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            return text.chars().take(4096).collect();
        }
    }
    if body.is_null() {
        String::new()
    } else {
        body.to_string().chars().take(4096).collect()
    }
}

/// 把一次 HTTP 响应判定成信封（Ok / 业务拒绝 / 无效）。
fn inspect_reply(status: u16, body: &Value, what: &str) -> Result<Envelope, GatewayError> {
    let biz = business_code(body);
    if biz == Some(410_004) {
        return Err(GatewayError::with_status(403, format!("AutoClaw 账号被上游停用或封禁：{what}"))
            .with_code("forbidden")
            .upstream_code(410_004));
    }
    if status == 401 || biz.is_some_and(super::balance::is_auth_expired_code) {
        return Err(GatewayError::with_status(401, format!("登录态已失效，无法{what}"))
            .with_optional_code(biz));
    }
    if status >= 500 {
        return Ok(Envelope::Invalid(format!(
            "连续签到{what}服务暂时不可用（HTTP {status}）"
        )));
    }
    if !body.is_object() {
        return Ok(Envelope::Invalid(format!(
            "连续签到{what}返回格式无法解析（HTTP {status}）"
        )));
    }
    let Some(code) = biz else {
        return Ok(Envelope::Invalid(format!(
            "连续签到{what}缺少业务状态码（HTTP {status}）"
        )));
    };
    if code == 0 {
        return Ok(Envelope::Ok(body["data"].clone()));
    }
    Ok(Envelope::Refused(code, raw_detail(body)))
}

/// 业务码 → 卡片结果（拒绝码的语义映射）。
fn map_refusal(code: i64, detail: &str, what: &str) -> CardPart {
    match code {
        CODE_NOT_ELIGIBLE => CardPart::Ineligible {
            message: if detail.is_empty() {
                "连续签到不可领".into()
            } else {
                format!("连续签到不可领（{detail}）")
            },
        },
        CODE_PROCESSING => CardPart::Pending {
            message: "连续签到奖励发放中，稍后再查".into(),
        },
        CODE_IDENTITY_UNAVAILABLE => CardPart::Failed {
            message: if detail.is_empty() {
                "连续签到身份暂不可用，稍后再试".into()
            } else {
                format!("连续签到身份暂不可用（{detail}）")
            },
        },
        CODE_ALREADY_CLAIMED => CardPart::Done {
            credit: None,
            streak: None,
        },
        _ => CardPart::Failed {
            message: if detail.is_empty() {
                format!("连续签到{what}失败（业务码 {code}）")
            } else {
                format!("连续签到{what}失败：{detail}（{code}）")
            },
        },
    }
}

/// 解析一次读卡响应为 [`CardRead`]。
fn parse_card(status: u16, body: &Value, today: &str) -> Result<CardRead, GatewayError> {
    match inspect_reply(status, body, "卡片读取")? {
        Envelope::Ok(data) => {
            if !data.is_object() {
                return Ok(CardRead::Failed("连续签到卡片缺少有效数据".into()));
            }
            let biz_date = data
                .get("biz_date")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("")
                .to_string();
            if biz_date.is_empty() {
                return Ok(CardRead::Failed("连续签到卡片缺少业务日期".into()));
            }
            if valid_iso_day(&biz_date) && biz_date.as_str() < today {
                return Ok(CardRead::DayNotTurned(biz_date));
            }
            if data["card_visible"] != json!(true) {
                return Ok(CardRead::Hidden);
            }
            let status = data
                .get("claim_status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            let streak = streak_days(&data["daily"]["streak"]);
            let projected_streak = projected_streak_days(&data["daily"]["streak"]);
            match status.as_str() {
                "claimed" => Ok(CardRead::Claimed {
                    credit: positive_points(&data["claimed_amount"]),
                    streak,
                }),
                "processing" => Ok(CardRead::Processing),
                _ => Ok(CardRead::Unclaimed {
                    biz_date,
                    streak,
                    projected_streak,
                }),
            }
        }
        Envelope::Refused(code, detail) => Ok(match map_refusal(code, &detail, "卡片读取") {
            CardPart::Done { credit, streak } => CardRead::Claimed { credit, streak },
            CardPart::Ineligible { message } => CardRead::Ineligible(message),
            CardPart::Pending { .. } => CardRead::Processing,
            CardPart::Failed { message } => CardRead::Failed(message),
            _ => CardRead::Failed("连续签到卡片读取异常".into()),
        }),
        Envelope::Invalid(message) => Ok(CardRead::Failed(message)),
    }
}

/// 读一次卡片。
async fn fetch_card(
    credentials: &AutoClawCredentials,
    today: &str,
) -> Result<CardRead, GatewayError> {
    match card_request(credentials, "GET", CARD_PATH, None).await? {
        Some((status, body)) => parse_card(status, &body, today),
        None => Ok(CardRead::Failed("连续签到卡片无响应".into())),
    }
}

/// 写一次签到台账（失败不影响主流程，仅记录）。
async fn save_ledger(ctx: &PluginCtx, account: &str, kind: &str, ledger: &Value) {
    let _ = ctx.ledger_put(account, kind, ledger).await;
}

/// 卡片主流程：读卡 → 未领则提交（持久化幂等 request_id）→ 回读核对。
///
/// 与上游 `checkin_card::run` 逐条对齐。`ledger["card"]` 记录本次提交的
/// `bizDate` / `requestId` / `phase`，用于进程重启后仍能对同一笔做幂等重试。
pub(super) async fn run(
    ctx: &PluginCtx,
    account: &str,
    kind: &str,
    credentials: &AutoClawCredentials,
    today: &str,
    ledger: &mut Value,
) -> Result<CardPart, GatewayError> {
    let (biz_date, streak_before, projected_streak) = match fetch_card(credentials, today).await? {
        CardRead::Hidden => return Ok(CardPart::Inactive),
        CardRead::DayNotTurned(biz_date) => return Ok(CardPart::DayNotTurned { biz_date }),
        CardRead::Claimed { credit, streak } => return Ok(CardPart::Done { credit, streak }),
        CardRead::Processing => {
            return Ok(CardPart::Pending {
                message: "连续签到奖励发放中，稍后再查".into(),
            })
        }
        CardRead::Ineligible(message) => return Ok(CardPart::Ineligible { message }),
        CardRead::Failed(message) => return Ok(CardPart::Failed { message }),
        CardRead::Unclaimed {
            biz_date,
            streak,
            projected_streak,
        } => (biz_date, streak, projected_streak),
    };

    let existing_key = (ledger["card"]["bizDate"] == json!(biz_date))
        .then(|| {
            ledger["card"]
                .get("requestId")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .flatten()
        .filter(|id| !id.is_empty());
    let request_id = existing_key.unwrap_or_else(crate::ids::uuid_v4);
    ledger["card"] = json!({
        "bizDate": biz_date,
        "requestId": request_id,
        "phase": "submitting",
        "at": logging::now_ms(),
    });
    save_ledger(ctx, account, kind, ledger).await;

    let body = json!({ "client_request_id": request_id });
    let reply = match card_request(credentials, "POST", CLAIM_PATH, Some(&body)).await {
        Ok(reply) => reply,
        Err(error) if is_fatal_error(&error) => return Err(error),
        Err(_) => None,
    };

    let Some((status, reply_body)) = reply else {
        return reconcile_after_uncertain(credentials, today, streak_before, ledger, ctx, account, kind, "连续签到领取无响应")
            .await;
    };

    match inspect_reply(status, &reply_body, "领取")? {
        Envelope::Ok(data) => {
            if !data.is_object() {
                return reconcile_after_uncertain(
                    credentials,
                    today,
                    streak_before,
                    ledger,
                    ctx,
                    account,
                    kind,
                    "连续签到领取结果格式无效",
                )
                .await;
            }
            let result = data
                .get("result")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let amount = positive_points(&data["claimed_amount"]);
            let streak = streak_days(&data["streak"])
                .or(projected_streak)
                .or(streak_before);
            if result == "partial_success" {
                let msg = match amount {
                    Some(points) => format!("连续签到部分到账 +{points}，其余稍后重试"),
                    None => "连续签到部分到账，其余稍后重试".into(),
                };
                return Ok(CardPart::Failed { message: msg });
            }
            if result != "success" {
                return Ok(CardPart::Failed {
                    message: format!(
                        "连续签到领取未成功（{}）",
                        if result.is_empty() { "无结果" } else { &result }
                    ),
                });
            }
            let items = data["items"].as_array();
            let all_replayed = items.is_some_and(|list| {
                !list.is_empty() && list.iter().all(|x| x["replayed"] == json!(true))
            });
            verify_after_claim(
                credentials, today, amount, streak, all_replayed, ledger, ctx, account, kind,
            )
            .await
        }
        Envelope::Refused(CODE_ALREADY_CLAIMED, _) => {
            let (credit, streak) = match fetch_card(credentials, today).await? {
                CardRead::Claimed { credit, streak } => (credit, streak.or(streak_before)),
                _ => (None, streak_before),
            };
            ledger["card"]["phase"] = json!("done");
            save_ledger(ctx, account, kind, ledger).await;
            Ok(CardPart::Done { credit, streak })
        }
        Envelope::Refused(CODE_NOT_ELIGIBLE, detail) => {
            ledger["card"] = Value::Null;
            save_ledger(ctx, account, kind, ledger).await;
            Ok(map_refusal(CODE_NOT_ELIGIBLE, &detail, "领取"))
        }
        Envelope::Refused(CODE_PROCESSING, _) => Ok(CardPart::Pending {
            message: "连续签到奖励发放中，稍后再查".into(),
        }),
        Envelope::Refused(code, detail) => {
            let fallback = map_refusal(code, &detail, "领取");
            match fetch_card(credentials, today).await? {
                CardRead::Claimed { credit, streak } => {
                    ledger["card"]["phase"] = json!("claimed");
                    save_ledger(ctx, account, kind, ledger).await;
                    Ok(CardPart::Claimed {
                        credit,
                        streak: streak.or(streak_before),
                        server_verified: true,
                    })
                }
                CardRead::Processing => Ok(CardPart::Pending {
                    message: "连续签到奖励发放中，稍后再查".into(),
                }),
                _ => Ok(fallback),
            }
        }
        Envelope::Invalid(message) => {
            reconcile_after_uncertain(
                credentials, today, streak_before, ledger, ctx, account, kind, &message,
            )
            .await
        }
    }
}

/// 领取后回读卡片核对（与上游 `verify_after_claim` 对齐）。
#[allow(clippy::too_many_arguments)]
async fn verify_after_claim(
    credentials: &AutoClawCredentials,
    today: &str,
    amount: Option<i64>,
    streak: Option<u32>,
    all_replayed: bool,
    ledger: &mut Value,
    ctx: &PluginCtx,
    account: &str,
    kind: &str,
) -> Result<CardPart, GatewayError> {
    let mut after = fetch_card(credentials, today).await?;
    if matches!(after, CardRead::Unclaimed { .. }) {
        tokio::time::sleep(Duration::from_millis(VERIFY_SLEEP_MS)).await;
        after = fetch_card(credentials, today).await?;
    }
    match after {
        CardRead::Claimed {
            credit: after_credit,
            streak: after_streak,
        } => {
            ledger["card"]["phase"] = json!("claimed");
            save_ledger(ctx, account, kind, ledger).await;
            let final_credit = after_credit.or(amount);
            let final_streak = after_streak.or(streak);
            if all_replayed {
                Ok(CardPart::Done {
                    credit: final_credit,
                    streak: final_streak,
                })
            } else {
                Ok(CardPart::Claimed {
                    credit: final_credit,
                    streak: final_streak,
                    server_verified: true,
                })
            }
        }
        CardRead::Processing => Ok(CardPart::Pending {
            message: "连续签到已提交，奖励发放中，稍后再查".into(),
        }),
        CardRead::Unclaimed { .. } => Ok(CardPart::Failed {
            message: "连续签到提交后复核卡片仍为未领取，请稍后重试".into(),
        }),
        CardRead::Hidden
        | CardRead::DayNotTurned(_)
        | CardRead::Ineligible(_)
        | CardRead::Failed(_) => {
            if all_replayed {
                Ok(CardPart::Done { credit: amount, streak })
            } else {
                Ok(CardPart::Claimed {
                    credit: amount,
                    streak,
                    server_verified: false,
                })
            }
        }
    }
}

/// 领取结果不确定时回读卡片核对（与上游 `reconcile_after_uncertain` 对齐）。
#[allow(clippy::too_many_arguments)]
async fn reconcile_after_uncertain(
    credentials: &AutoClawCredentials,
    today: &str,
    streak_before: Option<u32>,
    ledger: &mut Value,
    ctx: &PluginCtx,
    account: &str,
    kind: &str,
    reason: &str,
) -> Result<CardPart, GatewayError> {
    match fetch_card(credentials, today).await? {
        CardRead::Claimed { credit, streak } => {
            ledger["card"]["phase"] = json!("claimed");
            save_ledger(ctx, account, kind, ledger).await;
            Ok(CardPart::Claimed {
                credit,
                streak: streak.or(streak_before),
                server_verified: true,
            })
        }
        CardRead::Processing => Ok(CardPart::Pending {
            message: "连续签到奖励发放中，稍后再查".into(),
        }),
        _ => Ok(CardPart::Failed {
            message: format!("{reason}，请稍后重试"),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(status: u16, value: Value) -> (u16, Value) {
        (status, value)
    }

    #[test]
    fn detects_hidden_day_not_turned_and_claimed_card() {
        let hidden = parse_card(
            200,
            &json!({ "code": 0, "data": { "card_visible": false, "biz_date": "2026-12-01" } }),
            "2026-12-01",
        )
        .unwrap();
        assert!(matches!(hidden, CardRead::Hidden));

        let yesterday = parse_card(
            200,
            &json!({ "code": 0, "data": { "card_visible": true, "biz_date": "2026-11-30", "claim_status": "claimed" } }),
            "2026-12-01",
        )
        .unwrap();
        assert!(matches!(yesterday, CardRead::DayNotTurned(d) if d == "2026-11-30"));

        let claimed = parse_card(
            200,
            &json!({ "code": 0, "data": { "card_visible": true, "biz_date": "2026-12-01", "claim_status": "claimed", "claimed_amount": 300, "daily": { "streak": { "current_streak_days": 3 } } } }),
            "2026-12-01",
        )
        .unwrap();
        assert!(matches!(
            claimed,
            CardRead::Claimed {
                credit: Some(300),
                streak: Some(3)
            }
        ));
        // 抑制未使用告警
        let _ = body;
    }

    #[test]
    fn propagates_auth_and_ban_errors() {
        let auth = parse_card(200, &json!({ "code": 410000, "msg": "用户未登录" }), "2026-12-01");
        assert!(auth.is_err());
        assert_eq!(auth.err().unwrap().status_code, 401);

        let banned = parse_card(200, &json!({ "code": 410004, "msg": "banned" }), "2026-12-01");
        assert!(banned.is_err());
        assert_eq!(banned.err().unwrap().status_code, 403);
    }
}
