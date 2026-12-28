//! AutoClaw 的每日签到：**2.6 连续签到卡片 + 旧版 daily_signin 双链路并行领取**，
//! 领取后回查官方状态并核对钱包余额与积分收入流水，避免「接口报成功但没到账」
//! 被误报成签到成功，也避免凌晨服务端尚未跨日时误锁整天。
//!
//! ── 移植来源 ────────────────────────────────────────────────
//! 对齐上游 WASM `3afa98d`（2026-12-01）的 `checkin.rs`。WASM 用同步 `client`，
//! 本原生实现改为 `async`（`send_raw` / 台账都是异步），状态机语义逐条照搬。
//!
//! ── 两条链路 ────────────────────────────────────────────────
//!   * **2.6 连续签到卡片**（`checkin_card`）：`/asset-operation/api/v1/checkin/{card,claim}`，
//!     给「连续天数 × 每日奖励」，是 2.6 客户端新增的奖励；
//!   * **旧版 daily_signin**：`POST autoclaw-task-complete` 的 `daily_signin` 任务，
//!     老客户端与网页端的每日签到奖励。
//! 两者是**两笔独立奖励**，都领；任何一条报「已领」就做一次到账核对。
//!
//! ── 到账核对与幂等 ──────────────────────────────────────────
//! 领取结果不可全信：签到前先抓一次「余额 + 收入流水指纹」基线，领取后由
//! `checkin_observe` 做差确认积分真的进了账；不确定时把观察窗口写进台账（`creditWatch`），
//! 下一轮复核。`inFlightUntil` / `retryAt` 防止并发与频繁重试，`card.requestId`
//! 保证提交幂等（进程重启后对同一笔仍用同一个 client_request_id）。
//!
//! ── 活动福利（Weekly Perks / 登录奖励等「活跃即发」活动）──────
//! 这类活动没有领取接口、由服务端在账号登录活跃时自动入账（见 `promotion`
//! 模块头）。签到完成后读一次积分流水，今天还没到账就顺带打一次 `user-info`
//! （客户端启动同款「登录」动作）触发发放，复核后把状态放进 `promotionReward`。
//!
//! ── 硬约束 ──────────────────────────────────────────────────
//! release 是 `panic=abort`：零 unwrap/expect/panic。

use std::time::Duration;

use serde_json::{json, Value};

use agent2api_provider_sdk::PluginCtx;

use crate::beijing;
use crate::errors::GatewayError;
use crate::logging;

use super::balance::{self, userapi_get, userapi_post};
use super::checkin_card::{self, CardPart};
use super::checkin_observe::{
    check_watch_gain, observe_credit_arrival, snapshot_income, CreditObservation,
};
use super::credentials::{self, AutoClawCredentials};
use super::promotion;
use super::region::Region;

/// 签到台账的 kind（按账号存放，跨轮持久）。
const KIND: &str = "autoclawDailySignin";

/// 失败 / 未确认后的重试间隔与观察窗口上限。
const RETRY_DELAY_MS: i64 = 600_000;
const WATCH_TIMEOUT_MS: i64 = 1_800_000;

/// 提交任务前把 `inFlightUntil` 推到「现在 + 120 秒」，防并发重复提交。
const INFLIGHT_MS: i64 = 120_000;

/// 触发「登录活跃」后、复核活动福利到账前等的一拍（实测同秒内入账）。
const PROMOTION_SETTLE_MS: u64 = 1500;

/// 签到接口路径（源实现 `completeClientTask`）
const TASK_COMPLETE_PATH: &str = "/autoclaw-proxy/proxy/autoclaw-task-complete";

/// 任务列表路径（源实现 `getTaskList`；`?lang=` 可选，省略时上游给默认语言）
const TASK_LIST_PATH: &str = "/autoclaw-proxy/proxy/autoclaw-task-list";

/// 「登录」接口路径（客户端启动同款：`withWebInfo` 的 user-info）。
///
/// 活动福利的发放钩子挂在它上面（见模块头「活动福利」）。
pub(super) const USER_INFO_PATH: &str = "/userapi/v1/user-info";

/// 每日签到任务的 id（源实现 `DAILY_SIGNIN_TASK_ID`）
const DAILY_SIGNIN_TASK_ID: &str = "daily_signin";

/// 旧版任务维度的领取结果（与 [`CardPart`] 同构）。
#[derive(Clone, Debug, PartialEq, Eq)]
enum TaskPart {
    Claimed {
        credit: Option<i64>,
        streak: Option<u32>,
        server_verified: bool,
    },
    Done {
        credit: Option<i64>,
        streak: Option<u32>,
    },
    Inactive,
    Pending {
        message: String,
    },
    Failed {
        message: String,
    },
}

impl TaskPart {
    fn is_claimed(&self) -> bool {
        matches!(self, Self::Claimed { .. })
    }

    fn credit(&self) -> Option<i64> {
        match self {
            Self::Claimed { credit, .. } | Self::Done { credit, .. } => *credit,
            _ => None,
        }
    }

    fn streak(&self) -> Option<u32> {
        match self {
            Self::Claimed { streak, .. } | Self::Done { streak, .. } => *streak,
            _ => None,
        }
    }

    fn summary(&self) -> Option<String> {
        match self {
            Self::Claimed { credit, streak, .. } => {
                let mut text = match credit {
                    Some(points) if *points > 0 => format!("每日签到 +{points}"),
                    _ => "每日签到已领取".to_string(),
                };
                if let Some(days) = streak.filter(|days| *days > 0) {
                    text.push_str(&format!(" · 连续 {days} 天"));
                }
                Some(text)
            }
            Self::Done { credit, .. } => Some(match credit {
                Some(points) if *points > 0 => format!("每日签到已领（+{points}）"),
                _ => "每日签到今日已领".to_string(),
            }),
            Self::Inactive => None,
            Self::Pending { message } | Self::Failed { message } => Some(message.clone()),
        }
    }

    fn to_detail(&self) -> Value {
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
            Self::Inactive => json!({ "outcome": "inactive" }),
            Self::Pending { message } => json!({ "outcome": "pending", "msg": message }),
            Self::Failed { message } => json!({ "outcome": "failed", "msg": message }),
        }
    }
}

/// 两条链路折算后的统一报告。
struct MergedReport {
    outcome: &'static str,
    credit: Option<i64>,
    streak: Option<u32>,
    message: String,
    retry_at: Option<i64>,
    verified: bool,
}

/// AutoClaw 账号的每日签到（含 2.6 卡片、旧版任务、到账核对与活动福利）。
///
/// 返回 `{success, msg, rewardPoints, alreadyCompleted, streak, card, task, promotionReward}`，
/// 其中 `success` 的口径是「**本次真的领到了积分**」而不是 HTTP 通。
pub async fn claim_daily_signin(
    ctx: &PluginCtx,
    region: Region,
    account_id: &str,
) -> Result<Value, GatewayError> {
    let record = balance::record_for(region, ctx, account_id).await?;
    if !account_id.is_empty() && record.is_none() {
        return Err(GatewayError::with_status(
            404,
            format!(
                "AutoClaw {}账号 {account_id} 不存在或不属于该地区",
                region.label()
            ),
        ));
    }
    let credentials = credentials::snapshot_for(record.as_ref(), region)?;
    if credentials.token.trim().is_empty() {
        return Err(GatewayError::with_status(401, "该账号没有可用凭证，无法签到"));
    }
    let ledger_account = ledger_account_of(account_id, record.as_ref(), &credentials);

    // 首轮失败若是登录态被拒，强制续期一次再重试（对齐上游 claim 的 auth 重试）。
    match claim_attempt(ctx, region, &ledger_account, &credentials, false).await {
        Err(error) if error.status_code == 401 && credentials.can_refresh() => {
            let refreshed = super::refresh::refresh(&credentials, true).await?;
            claim_attempt(ctx, region, &ledger_account, &refreshed, false).await
        }
        other => other,
    }
}

/// 台账所用的账号键：优先显式 id，其次记录 id，最后凭证 id（保证非空且稳定）。
fn ledger_account_of(account_id: &str, record: Option<&Value>, credentials: &AutoClawCredentials) -> String {
    if !account_id.trim().is_empty() {
        return account_id.trim().to_string();
    }
    if let Some(id) = record
        .and_then(|record| record.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        return id.to_string();
    }
    credentials.id.clone()
}

fn identity(account: &str, credentials: &AutoClawCredentials) -> String {
    use sha2::{Digest, Sha256};
    let secret = if credentials.user_id.is_empty() {
        short_hash(&credentials.token)
    } else {
        credentials.user_id.clone()
    };
    let seed = format!("{}:{account}:{secret}", credentials.region.provider_id());
    format!("{:x}", Sha256::digest(seed.as_bytes()))[..32].to_string()
}

fn short_hash(value: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(value.as_bytes()))[..32].to_string()
}

async fn claim_attempt(
    ctx: &PluginCtx,
    _region: Region,
    account: &str,
    credentials: &AutoClawCredentials,
    manual: bool,
) -> Result<Value, GatewayError> {
    let day = beijing::today_key();
    let id = identity(account, credentials);
    let mut ledger = ctx.ledger_get(account, KIND).await.unwrap_or(Value::Null);
    if !ledger.is_null() && !ledger.is_object() {
        return Err(GatewayError::with_status(409, "AutoClaw 签到台账格式异常，未执行签到"));
    }
    if !ledger.is_object() || ledger["day"] != json!(day) || ledger["identity"] != json!(id) {
        ledger = json!({ "day": day, "identity": id, "completed": false, "verified": false });
    }
    let now = logging::now_ms();

    if !manual {
        if ledger["inFlightUntil"].as_i64().unwrap_or(0) > now {
            return Ok(build_output(
                &MergedReport {
                    outcome: "inactive",
                    credit: None,
                    streak: None,
                    message: "上一轮签到结果尚未确认，稍后会核对状态".into(),
                    retry_at: Some(ledger["inFlightUntil"].as_i64().unwrap_or(now + 60_000)),
                    verified: false,
                },
                json!({ "pending": true }),
            ));
        }
        if ledger["retryAt"].as_i64().unwrap_or(0) > now {
            return Ok(build_output(
                &MergedReport {
                    outcome: "inactive",
                    credit: None,
                    streak: None,
                    message: "本轮签到尚在冷却，稍后继续核对".into(),
                    retry_at: ledger["retryAt"].as_i64(),
                    verified: false,
                },
                json!({ "pending": true }),
            ));
        }
        if ledger["completed"] == json!(true)
            && ledger["verified"] == json!(true)
            && !ledger["creditWatch"].is_object()
        {
            let mut merged = MergedReport {
                outcome: "done",
                credit: None,
                streak: None,
                message: "今天已签到".into(),
                retry_at: None,
                verified: true,
            };
            let reward = run_promotion(ctx, account, credentials, &mut ledger).await?;
            attach_promotion(&mut merged, &reward);
            return Ok(build_output(
                &merged,
                json!({
                    "success": false,
                    "alreadyCompleted": true,
                    "cached": true,
                    "promotionReward": reward
                }),
            ));
        }
    }

    let before_balance = balance::read_total_balance(credentials).await.ok().flatten();
    let before_income = promotion::fetch_income_entries(credentials)
        .await
        .ok()
        .map(|entries| snapshot_income(&entries, &day));

    let mut card = checkin_card::run(ctx, account, &KIND, credentials, &day, &mut ledger).await?;

    let mut task = if matches!(card, CardPart::DayNotTurned { .. }) {
        TaskPart::Inactive
    } else {
        run_daily_task(ctx, account, credentials, &mut ledger).await?
    };

    let mut credit_note: Option<String> = None;
    let mut observed_credit: Option<i64> = None;
    let mut delayed_state: Option<MergedReport> = None;

    if card.is_claimed() || task.is_claimed() {
        let observation = observe_credit_arrival(
            credentials,
            &day,
            before_balance,
            before_income.as_ref(),
        )
        .await?;
        let expected_points = [
            card.is_claimed().then(|| card.credit()).flatten(),
            task.is_claimed().then(|| task.credit()).flatten(),
        ]
        .into_iter()
        .flatten()
        .fold(0_i64, i64::saturating_add);
        let card_verified = matches!(card, CardPart::Claimed { server_verified: true, .. });
        let task_verified = matches!(task, TaskPart::Claimed { server_verified: true, .. });
        let any_verified = card_verified || task_verified;
        let all_claimed_verified =
            (!card.is_claimed() || card_verified) && (!task.is_claimed() || task_verified);

        match observation {
            CreditObservation::Confirmed { observed_points: points } => {
                ledger["creditWatch"] = Value::Null;
                observed_credit = Some(points);
                credit_note = Some(format!("已核对积分到账 +{points}"));
            }
            CreditObservation::NotObserved => {
                if expected_points <= 0 {
                    ledger["creditWatch"] = Value::Null;
                    let reason = "签到接口返回完成，但余额与积分流水均未见新增积分，请稍后重试";
                    if card.is_claimed() {
                        card = CardPart::Failed { message: reason.into() };
                    }
                    if task.is_claimed() {
                        task = TaskPart::Failed { message: reason.into() };
                    }
                } else if any_verified {
                    ledger["creditWatch"] = json!({
                        "day": day,
                        "at": logging::now_ms(),
                        "beforeBalance": before_balance,
                        "beforeCounts": before_income.as_ref().map(|s| &s.counts),
                        "expectedPoints": expected_points,
                    });
                    let reason =
                        "已提交签到且官方状态显示已完成，但余额与积分流水暂未见新增积分，稍后自动复核";
                    if card.is_claimed() {
                        card = CardPart::Pending { message: reason.into() };
                    }
                    if task.is_claimed() {
                        task = TaskPart::Pending { message: reason.into() };
                    }
                } else {
                    let reason = "签到提交后未在官方状态、余额及积分流水中确认到账，请稍后重试";
                    if card.is_claimed() {
                        card = CardPart::Failed { message: reason.into() };
                    }
                    if task.is_claimed() {
                        task = TaskPart::Failed { message: reason.into() };
                    }
                }
            }
            CreditObservation::Unavailable => {
                if all_claimed_verified && expected_points > 0 {
                    credit_note = Some("余额与流水复核暂不可用，请以官方余额为准".into());
                } else {
                    let reason = "签到结果待确认且暂无法核对余额与流水，稍后自动复核";
                    if card.is_claimed() {
                        card = CardPart::Pending { message: reason.into() };
                    }
                    if task.is_claimed() {
                        task = TaskPart::Pending { message: reason.into() };
                    }
                }
            }
        }
    } else if ledger["creditWatch"].is_object() && ledger["creditWatch"]["day"] == json!(day) {
        let current_balance = balance::read_total_balance(credentials).await.ok().flatten();
        let current_income = promotion::fetch_income_entries(credentials)
            .await
            .ok()
            .map(|entries| snapshot_income(&entries, &day));
        let gained = check_watch_gain(&ledger["creditWatch"], current_balance, current_income.as_ref());
        if let Some(points) = gained.filter(|points| *points > 0) {
            ledger["creditWatch"] = Value::Null;
            if !matches!(card, CardPart::Failed { .. } | CardPart::Pending { .. })
                && !matches!(task, TaskPart::Failed { .. } | TaskPart::Pending { .. })
            {
                delayed_state = Some(MergedReport {
                    outcome: "claimed",
                    credit: Some(points),
                    streak: card.streak().or_else(|| task.streak()),
                    message: format!("复核确认今日签到积分已到账 +{points}"),
                    retry_at: None,
                    verified: true,
                });
            }
        } else if !matches!(
            card,
            CardPart::Failed { .. } | CardPart::Pending { .. } | CardPart::DayNotTurned { .. }
        ) && !matches!(task, TaskPart::Failed { .. } | TaskPart::Pending { .. })
        {
            let watch_at = ledger["creditWatch"]["at"].as_i64().unwrap_or(0);
            if logging::now_ms().saturating_sub(watch_at) < WATCH_TIMEOUT_MS {
                delayed_state = Some(MergedReport {
                    outcome: "inactive",
                    credit: None,
                    streak: card.streak().or_else(|| task.streak()),
                    message: "官方状态显示已签，但余额与积分流水仍未见新增积分，稍后继续复核".into(),
                    retry_at: Some(logging::now_ms() + RETRY_DELAY_MS),
                    verified: false,
                });
            } else {
                ledger["creditWatch"] = Value::Null;
                delayed_state = Some(MergedReport {
                    outcome: "failed",
                    credit: None,
                    streak: card.streak().or_else(|| task.streak()),
                    message: "官方状态显示已签，但多次复核余额与积分流水均未见新增积分，请前往官方客户端核实".into(),
                    retry_at: None,
                    verified: false,
                });
            }
        }
    }

    let mut merged = match delayed_state {
        Some(state) => state,
        None => merge_parts(&card, &task, observed_credit, credit_note.as_deref(), logging::now_ms()),
    };

    ledger["completed"] = json!(matches!(merged.outcome, "claimed" | "done"));
    ledger["verified"] = json!(merged.verified);
    if matches!(merged.outcome, "claimed" | "done") || merged.retry_at.is_none() {
        ledger["inFlightUntil"] = json!(0);
    }
    ledger["retryAt"] = match merged.retry_at {
        Some(at) => json!(at),
        None => Value::Null,
    };
    ledger["updatedAt"] = json!(logging::now_ms());
    let _ = ctx.ledger_put(account, KIND, &ledger).await;

    let reward = if matches!(card, CardPart::DayNotTurned { .. }) {
        Value::Null
    } else {
        run_promotion(ctx, account, credentials, &mut ledger).await?
    };
    attach_promotion(&mut merged, &reward);

    Ok(build_output(
        &merged,
        json!({
            "success": merged.outcome == "claimed",
            "alreadyCompleted": merged.outcome == "done",
            "rewardPoints": merged.credit,
            "observedPoints": observed_credit,
            "card": card.to_detail(),
            "task": task.to_detail(),
            "promotionReward": reward,
        }),
    ))
}

/// 旧版 `daily_signin` 任务：先查任务列表判断是否已完成，未完成则提交并按需复核。
async fn run_daily_task(
    ctx: &PluginCtx,
    account: &str,
    credentials: &AutoClawCredentials,
    ledger: &mut Value,
) -> Result<TaskPart, GatewayError> {
    let task_entry = match find_daily_task(credentials).await {
        Ok(entry) => entry,
        Err(error) if is_fatal_error(&error) => return Err(error),
        Err(error) if is_endpoint_retired(&error) => return Ok(TaskPart::Inactive),
        Err(error) => {
            return Ok(TaskPart::Failed {
                message: format!("每日签到任务列表查询失败（{}）", error.message),
            })
        }
    };
    let Some(task) = task_entry else {
        return Ok(TaskPart::Inactive);
    };
    let task_points = checkin_card::positive_points(&task["reward_points"]);
    if is_task_completed(&task) {
        ledger["inFlightUntil"] = json!(0);
        return Ok(TaskPart::Done {
            credit: task_points,
            streak: None,
        });
    }

    ledger["inFlightUntil"] = json!(logging::now_ms() + INFLIGHT_MS);
    let _ = ctx.ledger_put(account, KIND, ledger).await;

    let body = json!({ "task_id": DAILY_SIGNIN_TASK_ID, "source_id": "autoclaw" });
    let posted = match userapi_post(credentials, TASK_COMPLETE_PATH, &body, "签到").await {
        Ok(payload) => {
            if let Some(code) = payload.get("code").and_then(Value::as_i64) {
                if balance::is_auth_expired_code(code) {
                    return Err(GatewayError::with_status(401, "登录态已过期，无法签到").with_optional_code(Some(code)));
                }
            }
            Ok(payload)
        }
        Err(error) if is_fatal_error(&error) => return Err(error),
        Err(error) => Err(error),
    };
    let payload = match posted {
        Ok(payload) => payload,
        Err(error) if is_endpoint_retired(&error) => {
            ledger["inFlightUntil"] = json!(0);
            return Ok(TaskPart::Inactive);
        }
        Err(error) => {
            if let Ok(Some(after)) = find_daily_task(credentials).await {
                if is_task_completed(&after) {
                    ledger["inFlightUntil"] = json!(0);
                    return Ok(TaskPart::Claimed {
                        credit: checkin_card::positive_points(&after["reward_points"]).or(task_points),
                        streak: None,
                        server_verified: true,
                    });
                }
            }
            ledger["inFlightUntil"] = json!(0);
            return Ok(TaskPart::Failed {
                message: format!("每日签到请求失败（{}）", error.message),
            });
        }
    };

    let data = &payload["data"];
    if !data.is_object() {
        ledger["inFlightUntil"] = json!(0);
        return Ok(TaskPart::Failed {
            message: "每日签到未返回有效任务结果".into(),
        });
    }
    let points = checkin_card::positive_points(&data["reward_points"]).or(task_points);
    let already = data["already_completed"] == json!(true);
    let streak = data["continuous_days"]
        .as_i64()
        .and_then(|days| (days > 0).then(|| u32::try_from(days).ok()).flatten());

    let mut verified = match find_daily_task(credentials).await {
        Ok(Some(after)) => Some(is_task_completed(&after)),
        Ok(None) => None,
        Err(error) if is_fatal_error(&error) => return Err(error),
        Err(_) => None,
    };
    if verified == Some(false) {
        tokio::time::sleep(Duration::from_millis(800)).await;
        verified = match find_daily_task(credentials).await {
            Ok(Some(after)) => Some(is_task_completed(&after)),
            Ok(None) => None,
            Err(error) if is_fatal_error(&error) => return Err(error),
            Err(_) => None,
        };
    }
    ledger["inFlightUntil"] = json!(0);

    match verified {
        Some(true) => {
            if already {
                Ok(TaskPart::Done { credit: points, streak })
            } else {
                Ok(TaskPart::Claimed {
                    credit: points,
                    streak,
                    server_verified: true,
                })
            }
        }
        Some(false) => Ok(TaskPart::Failed {
            message: "每日签到提交后复核任务状态仍未完成，请稍后重试".into(),
        }),
        None => {
            if already {
                Ok(TaskPart::Done { credit: points, streak })
            } else if points.is_some() || data["success"] == json!(true) {
                Ok(TaskPart::Claimed {
                    credit: points,
                    streak,
                    server_verified: false,
                })
            } else {
                Ok(TaskPart::Pending {
                    message: "每日签到结果尚未确认，稍后只读核对任务状态".into(),
                })
            }
        }
    }
}

/// 拉任务列表找 `daily_signin` 条目；列表结构异常视为错误，条目缺失视为「无此任务」。
async fn find_daily_task(credentials: &AutoClawCredentials) -> Result<Option<Value>, GatewayError> {
    let payload = userapi_get(credentials, TASK_LIST_PATH, "任务列表查询").await?;
    if let Some(code) = payload.get("code").and_then(Value::as_i64) {
        if balance::is_auth_expired_code(code) {
            return Err(GatewayError::with_status(401, "登录态已过期，无法查询任务列表").with_optional_code(Some(code)));
        }
        if code != 0 {
            return Err(GatewayError::with_status(502, "AutoClaw 任务列表查询未完成"));
        }
    }
    let Some(tasks) = payload["data"].as_array() else {
        return Err(GatewayError::with_status(502, "AutoClaw 任务列表缺少有效数组"));
    };
    Ok(tasks
        .iter()
        .find(|task| task["task_id"] == json!(DAILY_SIGNIN_TASK_ID))
        .cloned())
}

fn is_task_completed(task: &Value) -> bool {
    task["completed"] == json!(true)
        || matches!(
            task.get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase()
                .as_str(),
            "completed" | "claimed" | "done"
        )
}

fn merge_parts(
    card: &CardPart,
    task: &TaskPart,
    observed_credit: Option<i64>,
    credit_note: Option<&str>,
    now: i64,
) -> MergedReport {
    if let CardPart::DayNotTurned { biz_date } = card {
        return MergedReport {
            outcome: "inactive",
            credit: None,
            streak: None,
            message: format!("官方签到尚未跨日（服务端日期 {biz_date}），稍后自动重试"),
            retry_at: Some(now + RETRY_DELAY_MS),
            verified: false,
        };
    }

    let rank = |outcome: &str| match outcome {
        "failed" => 0,
        "pending" => 1,
        "claimed" => 2,
        "done" => 3,
        "ineligible" => 4,
        _ => 5,
    };
    let card_state = match card {
        CardPart::Failed { .. } => "failed",
        CardPart::Pending { .. } => "pending",
        CardPart::Claimed { .. } => "claimed",
        CardPart::Done { .. } => "done",
        CardPart::Ineligible { .. } => "ineligible",
        CardPart::Inactive | CardPart::DayNotTurned { .. } => "inactive",
    };
    let task_state = match task {
        TaskPart::Failed { .. } => "failed",
        TaskPart::Pending { .. } => "pending",
        TaskPart::Claimed { .. } => "claimed",
        TaskPart::Done { .. } => "done",
        TaskPart::Inactive => "inactive",
    };
    // 取「更差」的那条（rank 越小越差），让未完成/失败如实反映。
    let best = if rank(card_state) <= rank(task_state) {
        card_state
    } else {
        task_state
    };
    let (outcome, retry_at) = match best {
        "failed" => ("failed", Some(now + RETRY_DELAY_MS)),
        "pending" => ("inactive", Some(now + RETRY_DELAY_MS)),
        "claimed" => ("claimed", None),
        "done" => ("done", None),
        "ineligible" => ("ineligible", None),
        _ => ("inactive", None),
    };

    let reported_claimed = [
        card.is_claimed().then(|| card.credit()).flatten(),
        task.is_claimed().then(|| task.credit()).flatten(),
    ]
    .into_iter()
    .flatten()
    .fold(0_i64, i64::saturating_add);
    let credit = if outcome == "claimed" {
        if reported_claimed > 0 {
            Some(reported_claimed)
        } else {
            observed_credit.filter(|points| *points > 0)
        }
    } else {
        None
    };
    let streak = card.streak().or_else(|| task.streak());

    let mut segments = Vec::new();
    if let Some(text) = card.summary() {
        segments.push(text);
    }
    if let Some(text) = task.summary() {
        if !segments.contains(&text) {
            segments.push(text);
        }
    }
    let mut message = if segments.is_empty() {
        match outcome {
            "claimed" => "签到成功".into(),
            "done" => "今天已签到".into(),
            "ineligible" => "该账号暂不符合签到条件".into(),
            "inactive" => "当前没有可参与的签到活动".into(),
            _ => "签到未完成，请稍后重试".into(),
        }
    } else if outcome == "done" {
        format!("今天已签到（{}）", segments.join(" · "))
    } else {
        segments.join(" · ")
    };
    if let Some(note) = credit_note.filter(|note| !note.is_empty()) {
        message = format!("{message}（{note}）");
    }

    let verified = match outcome {
        "claimed" => observed_credit.is_some() || credit_note.is_some(),
        "done" => card.is_done() || matches!(task, TaskPart::Done { .. }),
        _ => false,
    };

    MergedReport {
        outcome,
        credit,
        streak,
        message,
        retry_at,
        verified,
    }
}

/// 活动福利复核：读一次流水，今天未到账则触发一次登录活跃（受 retryAt 节流）。
async fn run_promotion(
    ctx: &PluginCtx,
    account: &str,
    credentials: &AutoClawCredentials,
    ledger: &mut Value,
) -> Result<Value, GatewayError> {
    let mut reward = match promotion::inspect_credentials(credentials).await {
        Ok(value) => value,
        Err(error) if error.code.as_deref() == Some("forbidden") => return Err(error),
        Err(_) => Value::Null,
    };
    if reward["granted"] == json!(false)
        && logging::now_ms().saturating_sub(ledger["promotionAttemptAt"].as_i64().unwrap_or(0))
            >= RETRY_DELAY_MS
    {
        ledger["promotionAttemptAt"] = json!(logging::now_ms());
        let _ = ctx.ledger_put(account, KIND, ledger).await;
        match promotion::activate_credentials(credentials).await {
            Ok(()) => {
                tokio::time::sleep(Duration::from_millis(PROMOTION_SETTLE_MS)).await;
                match promotion::inspect_credentials(credentials).await {
                    Ok(value) => reward = value,
                    Err(error) if error.code.as_deref() == Some("forbidden") => return Err(error),
                    Err(_) => {}
                }
            }
            Err(error) if error.code.as_deref() == Some("forbidden") => return Err(error),
            Err(error) => {
                reward = json!({ "granted": false, "error": error.message });
            }
        }
    }
    Ok(reward)
}

fn attach_promotion(report: &mut MergedReport, reward: &Value) {
    if reward["granted"] == json!(true) {
        if let Some(points) = checkin_card::positive_points(&reward["points"]) {
            if !report.message.is_empty() {
                report.message = format!("{}（活动福利 +{points} 已到账）", report.message);
            }
        }
    }
}

fn build_output(merged: &MergedReport, details: Value) -> Value {
    let credit = merged
        .credit
        .filter(|points| *points > 0)
        .map(|points| format!("{points} 积分"));
    json!({
        // 与旧口径对齐的字段（checkin_report_of / 界面 / 台账都读它）
        "success": merged.outcome == "claimed",
        "msg": merged.message,
        "rewardPoints": merged.credit,
        "alreadyCompleted": merged.outcome == "done",
        "streak": merged.streak,
        // 新口径字段
        "outcome": merged.outcome,
        "message": merged.message,
        "credit": credit,
        "retryAt": merged.retry_at,
        "details": details,
    })
}

/// 致命错误：登录态失效 / 账号封禁，向上抛不吞。
fn is_fatal_error(error: &GatewayError) -> bool {
    error.code.as_deref() == Some("forbidden")
        || error.status_code == 401
        || error.status_code == 403
        || error.upstream_code.is_some_and(balance::is_auth_expired_code)
}

/// 旧任务接口已下线：404/410 降级为「无此任务」，不再拖垮每日签到。
fn is_endpoint_retired(error: &GatewayError) -> bool {
    matches!(error.status_code, 404 | 410)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_card_and_task_credits_and_failures_honestly() {
        let both = merge_parts(
            &CardPart::Claimed {
                credit: Some(300),
                streak: Some(2),
                server_verified: true,
            },
            &TaskPart::Claimed {
                credit: Some(400),
                streak: Some(1),
                server_verified: true,
            },
            Some(700),
            Some("已核对积分到账 +700"),
            1000,
        );
        assert_eq!(both.outcome, "claimed");
        assert_eq!(both.credit, Some(700));
        assert_eq!(both.streak, Some(2));
        assert!(both.message.contains("连续签到 +300"));
        assert!(both.message.contains("每日签到 +400"));
        assert!(both.message.contains("已核对积分到账 +700"));

        let partial = merge_parts(
            &CardPart::Claimed {
                credit: Some(300),
                streak: Some(1),
                server_verified: true,
            },
            &TaskPart::Failed {
                message: "每日签到提交后复核任务状态仍未完成，请稍后重试".into(),
            },
            Some(300),
            None,
            1000,
        );
        assert_eq!(partial.outcome, "failed");
        assert!(partial.retry_at.is_some());
        assert!(partial.message.contains("连续签到 +300"));
        assert!(partial.message.contains("复核任务状态仍未完成"));
    }

    #[test]
    fn day_not_turned_schedules_retry_instead_of_marking_done() {
        let midnight = merge_parts(
            &CardPart::DayNotTurned {
                biz_date: "2026-11-30".into(),
            },
            &TaskPart::Inactive,
            None,
            None,
            10_000,
        );
        assert_eq!(midnight.outcome, "inactive");
        assert_eq!(midnight.retry_at, Some(10_000 + RETRY_DELAY_MS));
        assert!(!midnight.verified);
    }

    #[test]
    fn retired_legacy_task_endpoint_degrades_to_inactive_without_failing_card() {
        assert!(is_endpoint_retired(&GatewayError::with_status(404, "404 page not found")));
        assert!(is_endpoint_retired(&GatewayError::with_status(410, "gone")));
        assert!(!is_endpoint_retired(&GatewayError::with_status(401, "unauthorized")));
        assert!(!is_endpoint_retired(&GatewayError::with_status(500, "server error")));

        let claimed = merge_parts(
            &CardPart::Claimed {
                credit: Some(600),
                streak: Some(1),
                server_verified: true,
            },
            &TaskPart::Inactive,
            Some(600),
            Some("已核对积分到账 +600"),
            10_000,
        );
        assert_eq!(claimed.outcome, "claimed");
        assert_eq!(claimed.credit, Some(600));
        assert_eq!(claimed.streak, Some(1));
        assert_eq!(claimed.retry_at, None);
        assert!(claimed.verified);
        assert!(claimed.message.contains("连续签到 +600"));
        assert!(claimed.message.contains("已核对积分到账 +600"));
    }
}
