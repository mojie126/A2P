//! 签到前后积分余额与收入流水核对：屏蔽登录活跃 / 活动福利流水，仅统计新增签到入账。
//!
//! ── 移植来源与目的 ──────────────────────────────────────────
//! 对齐上游 WASM `checkin_observe.rs`：连续签到卡片或旧版 daily_signin 报告「已领」
//! 之后，用「签到前余额 + 收入流水指纹」与「签到后读数」做差，确认积分**真的入账**。
//! 直接相信接口返回的「成功」有前科：某些情况下接口回成功但积分未到账，这里用
//! 余额与流水两条独立证据兜底。
//!
//! ── 为什么屏蔽活动福利流水 ──────────────────────────────────
//! 登录活跃 / Weekly Perks 这类「活跃即发」的活动也走同一个积分收入流水
//! （见 `promotion` 模块头）。签到核对只关心**签到本身**的入账，因此先用
//! `promotion::is_reward` 把这些活动笔次剔除，避免把活动福利算成签到积分。
//!
//! ── 硬约束 ──────────────────────────────────────────────────
//! release 是 `panic=abort`：本文件零 unwrap/expect/panic。

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::{json, Value};

use crate::errors::GatewayError;

use super::checkin_card::positive_points;
use super::credentials::AutoClawCredentials;
use super::promotion;

/// 单页流水条数（与 promotion 的 `page_size=50` 一致；满页时今日窗口可能不完整）。
const LEDGER_PAGE_SIZE: usize = 50;

/// 第一次与第二次读后核对前的等待（与上游 `sdk::sleep` 同口径）。
const OBSERVE_WAIT_FIRST_MS: u64 = 1200;
const OBSERVE_WAIT_SECOND_MS: u64 = 1500;

/// 收入流水的快照（签到前基线）。
#[derive(Clone, Debug)]
pub(super) struct IncomeSnapshot {
    /// 指纹 → 出现次数（用于多重集差集，容忍同日多笔同名入账）。
    pub counts: BTreeMap<String, usize>,
    pub entries: Vec<Value>,
    pub complete: bool,
}

/// 一次到账核对结论。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum CreditObservation {
    Confirmed { observed_points: i64 },
    NotObserved,
    Unavailable,
}

fn is_fatal_error(error: &GatewayError) -> bool {
    error.code.as_deref() == Some("forbidden")
        || error.status_code == 401
        || error.status_code == 403
        || error.upstream_code.is_some_and(super::balance::is_auth_expired_code)
}

/// 读一次总余额（失败区分致命与非致命，见 `balance::read_total_balance`）。
async fn read_balance(
    credentials: &AutoClawCredentials,
) -> Result<Option<f64>, GatewayError> {
    super::balance::read_total_balance(credentials).await
}

/// 一笔流水的稳定指纹：优先业务 id，缺失时用内容哈希。
fn entry_fingerprint(entry: &Value) -> String {
    for key in ["id", "ledger_id", "entry_id", "transaction_id", "biz_id"] {
        let id = match entry.get(key) {
            Some(Value::String(text)) => text.trim().to_string(),
            Some(Value::Number(number)) => number.to_string(),
            Some(Value::Bool(flag)) => flag.to_string(),
            _ => String::new(),
        };
        if !id.is_empty() {
            return format!("id:{id}");
        }
    }
    let seed = json!([
        entry["wallet_id"],
        entry["amount"],
        entry["description"],
        entry["mutation_type"],
        entry["created_at"],
        entry["wallet_expires_at"],
        entry["metadata"],
    ]);
    short_hash(&seed.to_string())
}

fn short_hash(value: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(value.as_bytes());
    format!("{digest:x}")[..32].to_string()
}

/// 这笔流水是不是「非活动福利的入账」（返回其正数积分）。
fn is_non_campaign_income(entry: &Value) -> Option<i64> {
    if promotion::is_reward(entry) {
        return None;
    }
    let mutation = entry
        .get("mutation_type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    if matches!(mutation.as_str(), "debit" | "expire") {
        return None;
    }
    positive_points(&entry["amount"])
}

/// 收入流水 → 快照（按指纹计数；判断窗口是否完整）。
pub(super) fn snapshot_income(entries: &[Value], today: &str) -> IncomeSnapshot {
    let mut counts = BTreeMap::new();
    for entry in entries {
        if is_non_campaign_income(entry).is_some() {
            *counts.entry(entry_fingerprint(entry)).or_insert(0) += 1;
        }
    }
    let complete = entries.len() < LEDGER_PAGE_SIZE
        || entries
            .last()
            .and_then(|entry| entry["metadata"]["grant_date"].as_str())
            .is_some_and(|date| date < today);
    IncomeSnapshot {
        counts,
        entries: entries.to_vec(),
        complete,
    }
}

/// 签后流水相对签前基线的**新增签到积分**（多重集差集求和）。
pub(super) fn diff_income_points(before: &BTreeMap<String, usize>, after_entries: &[Value]) -> i64 {
    let mut remaining = before.clone();
    let mut gained = 0_i64;
    for entry in after_entries {
        let Some(amount) = is_non_campaign_income(entry) else {
            continue;
        };
        let key = entry_fingerprint(entry);
        if let Some(count) = remaining.get_mut(&key) {
            if *count > 0 {
                *count -= 1;
                continue;
            }
        }
        gained = gained.saturating_add(amount);
    }
    gained
}

/// 到账核对主流程：最多两次「读余额 + 读流水」，任一出现新增即确认到账。
///
/// `before_balance` 与 `before_income` 全为 None 时直接 `Unavailable`（没有基线
/// 就没有可比对象）；两次都读不到任何一侧也判 `Unavailable`；只读到流水但今日
/// 窗口不完整亦判 `Unavailable`，避免把「没读全」误报成「没到账」。
pub(super) async fn observe_credit_arrival(
    credentials: &AutoClawCredentials,
    today: &str,
    before_balance: Option<f64>,
    before_income: Option<&IncomeSnapshot>,
) -> Result<CreditObservation, GatewayError> {
    if before_balance.is_none() && before_income.is_none() {
        return Ok(CreditObservation::Unavailable);
    }
    let mut any_readable = false;
    let mut ledger_incomplete_only = false;
    for attempt in 0..2 {
        let wait = if attempt == 0 {
            OBSERVE_WAIT_FIRST_MS
        } else {
            OBSERVE_WAIT_SECOND_MS
        };
        tokio::time::sleep(Duration::from_millis(wait)).await;
        let after_balance = read_balance(credentials).await?;
        let after_entries = match promotion::fetch_income_entries(credentials).await {
            Ok(entries) => Some(entries),
            Err(error) if is_fatal_error(&error) => return Err(error),
            Err(_) => None,
        };
        let ledger_gain = before_income
            .zip(after_entries.as_deref())
            .map(|(before, entries)| diff_income_points(&before.counts, entries))
            .unwrap_or(0);
        let balance_gain = before_balance
            .zip(after_balance)
            .map(|(before, after)| after - before)
            .filter(|delta| delta.is_finite() && *delta > 0.001)
            .map(|delta| delta.round() as i64)
            .unwrap_or(0);
        if ledger_gain > 0 {
            return Ok(CreditObservation::Confirmed {
                observed_points: ledger_gain,
            });
        }
        if balance_gain > 0 {
            return Ok(CreditObservation::Confirmed {
                observed_points: balance_gain,
            });
        }
        let balance_checked = before_balance.is_some() && after_balance.is_some();
        let ledger_checked = before_income.is_some() && after_entries.is_some();
        let ledger_complete = after_entries
            .as_deref()
            .is_some_and(|entries| snapshot_income(entries, today).complete);
        any_readable |= balance_checked || ledger_checked;
        ledger_incomplete_only = !balance_checked && ledger_checked && !ledger_complete;
        if !balance_checked && !ledger_checked {
            break;
        }
    }
    if !any_readable || ledger_incomplete_only {
        Ok(CreditObservation::Unavailable)
    } else {
        Ok(CreditObservation::NotObserved)
    }
}

/// 对上一轮写入的 `creditWatch` 做一次复核：有新增签到积分则返回其值。
pub(super) fn check_watch_gain(
    watch: &Value,
    current_balance: Option<f64>,
    current_income: Option<&IncomeSnapshot>,
) -> Option<i64> {
    if let (Some(before_map), Some(after)) = (watch["beforeCounts"].as_object(), current_income) {
        let mut before = BTreeMap::new();
        for (k, v) in before_map {
            if let Some(count) = v.as_u64() {
                before.insert(k.clone(), count as usize);
            }
        }
        let ledger_gain = diff_income_points(&before, &after.entries);
        if ledger_gain > 0 {
            return Some(ledger_gain);
        }
    }
    watch["beforeBalance"]
        .as_f64()
        .zip(current_balance)
        .map(|(before, after)| after - before)
        .filter(|delta| delta.is_finite() && *delta > 0.001)
        .map(|delta| delta.round() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diffs_new_checkin_income_while_ignoring_campaign_rewards() {
        let before_entries = vec![
            json!({ "id": "1", "amount": 5000, "description": "AutoClaw 用户登录奖励", "metadata": { "event_type": "autoclaw_user_active_20261201", "grant_date": "2026-12-01" } }),
            json!({ "id": "2", "amount": 300, "description": "每日签到奖励", "metadata": { "grant_date": "2026-11-30" } }),
        ];
        let after_entries = vec![
            json!({ "id": "4", "amount": 400, "description": "每日签到", "metadata": { "grant_date": "2026-12-01" } }),
            json!({ "id": "3", "amount": 300, "description": "每日签到奖励", "metadata": { "grant_date": "2026-12-01" } }),
            json!({ "id": "5", "amount": 4000, "description": "AutoClaw Weekly Perks", "metadata": { "event_type": "autoclaw_weekly_perks_20261201", "grant_date": "2026-12-01" } }),
            json!({ "id": "1", "amount": 5000, "description": "AutoClaw 用户登录奖励", "metadata": { "event_type": "autoclaw_user_active_20261201", "grant_date": "2026-12-01" } }),
            json!({ "id": "2", "amount": 300, "description": "每日签到奖励", "metadata": { "grant_date": "2026-11-30" } }),
        ];
        let snap = snapshot_income(&before_entries, "2026-12-01");
        assert_eq!(diff_income_points(&snap.counts, &after_entries), 700);
    }
}
