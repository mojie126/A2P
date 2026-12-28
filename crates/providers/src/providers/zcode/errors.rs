//! ZCode 上游业务错误；风控拒绝必须先于限额、凭证和内容策略判定。
//!
//! 429 类按业务码区分「并发/速率暂时拒绝」与「套餐额度耗尽」，避免把暂时性
//! 限流误标成账号额度用完（对齐上游 `wasm/zcode/src/errors.rs`）。

use agent2api_provider_protocol as proto;
use agent2api_provider_sdk::RetryDecision;
use chrono::{FixedOffset, NaiveDateTime, TimeZone};
use serde_json::Value;

use super::{captcha, claim, plan};

pub(super) fn classify(status: u16, body: &Value) -> proto::ErrorClass {
    let code = upstream_code(body);
    if version_refused(status, body) {
        return proto::ErrorClass::Fatal {
            status: 400,
            message: version_refused_message(),
            upstream_code: None,
        };
    }
    let raw = message(body)
        .unwrap_or(if status == 401 {
            "凭证被上游拒绝（套餐池通道认套餐 JWT、编码套餐认访问令牌）：\
             请在「账号」页重新登录该账号"
        } else {
            "上游错误"
        })
        .to_string();
    let failed = if (400..600).contains(&status) { status } else { 502 };

    if is_risk_rejection(status, body) {
        return proto::ErrorClass::Fatal {
            status: failed,
            message: composed(status, &raw, plan::code_hint(3012)),
            upstream_code: code,
        };
    }
    if code == Some(3007) {
        captcha::note_challenge_and_require_token();
        let out = if status == 429 || status < 400 { 428 } else { failed };
        return proto::ErrorClass::Fatal {
            status: out,
            message: composed(status, &raw, plan::code_hint(3007)),
            upstream_code: code,
        };
    }
    if status == 401 || matches!(code, Some(401 | 1000 | 1001 | 1002 | 1003 | 1004)) {
        return proto::ErrorClass::TokenExpired { message: composed(status, &raw, None) };
    }
    if code == Some(3001) {
        return proto::ErrorClass::Fatal {
            status: failed,
            message: composed(status, &raw, plan::code_hint(3001)),
            upstream_code: code,
        };
    }
    if is_blocked(body, code, &raw) {
        return proto::ErrorClass::ContentBlocked {
            status: failed,
            message: "ZCode 上游内容策略拒绝，请调整系统提示或对话内容后重试".to_string(),
            upstream_code: code,
        };
    }
    if let Some(message) = temporary_message(code) {
        return proto::ErrorClass::Fatal { status: 429, message: message.to_string(), upstream_code: code };
    }
    if let Some(message) = package_message(code) {
        return proto::ErrorClass::Fatal { status: 429, message: message.to_string(), upstream_code: code };
    }
    if let Some(message) = quota_message(code) {
        let message = match (code, quota_hint(&raw)) {
            (Some(1005), Some(hint)) => format!("{message}（{hint}）"),
            _ => message.to_string(),
        };
        return proto::ErrorClass::QuotaLimited {
            reset_at: reset_at(body),
            message,
            upstream_code: code,
            status: 429,
        };
    }
    if status == 429 {
        return proto::ErrorClass::Fatal {
            status: 429,
            message: "ZCode 上游返回 429，但没有明确的额度耗尽业务码；未把账号标记为额度用完，请核对上游限制原因"
                .to_string(),
            upstream_code: code,
        };
    }
    crate::content_block::classify_or_fatal(failed, body, composed(status, &raw, None), code)
}

fn composed(status: u16, raw: &str, hint: Option<&str>) -> String {
    match hint {
        Some(hint) if !hint.is_empty() => format!("上游返回 {status}: {raw}（{hint}）"),
        _ => format!("上游返回 {status}: {raw}"),
    }
}

fn quota_hint(raw: &str) -> Option<&'static str> {
    plan::quota_hint(raw)
}

fn is_blocked(body: &Value, code: Option<i64>, raw: &str) -> bool {
    body.get("code").and_then(Value::as_str) == Some("content_filter")
        || code == Some(1301)
        || ["blocked by security policy", "unapproved channel", "illegal api invocation"]
            .iter()
            .any(|pattern| raw.to_ascii_lowercase().contains(*pattern))
}

fn temporary_message(code: Option<i64>) -> Option<&'static str> {
    match code? {
        3008 => Some("ZCode 账号当前并发请求已满（3008），请等待正在运行的请求结束；不是额度用完"),
        3009 => Some("ZCode 当前模型并发请求已满（3009），请等待正在运行的请求结束；不是额度用完"),
        3010 => Some("ZCode 套餐池当前请求暂时繁忙（3010），请稍后重试；未判定额度用完"),
        1302 => Some("ZCode 账号触发短期速率限制（1302），请降低并发或请求频率；不是套餐额度用完"),
        1305 => Some("ZCode 上游模型暂时繁忙（1305），请稍后重试；不是账号额度用完"),
        _ => None,
    }
}

fn package_message(code: Option<i64>) -> Option<&'static str> {
    match code? {
        1309 => Some("ZCode 编码套餐已到期（1309），请在官方页面核对订阅；未切换或购买套餐"),
        1311 => Some("ZCode 当前订阅未开放所选模型权限（1311），不是余额不足"),
        1313 => Some("ZCode 上游公平使用策略限制（1313），请到官方页面核对；已停止重复请求"),
        1314 => Some("ZCode 企业套餐已失效（1314），请联系企业管理员"),
        1315 => Some("ZCode 当前套餐无所选模型的使用权限（1315），请核对订阅与模型"),
        _ => None,
    }
}

fn quota_message(code: Option<i64>) -> Option<&'static str> {
    match code? {
        1005 => Some("ZCode 套餐池当前模型没有可用额度（1005）：套餐可能未生效、已到期或模型额度已用完；未切换到付费通道"),
        1113 => Some("ZCode 当前通道没有可用余额或资源包（1113），请核对套餐通道、密钥及有效期；未自动切换或充值"),
        1308 => Some("ZCode 编码套餐当前使用窗口已达到上限（1308），请等待官方重置时间"),
        1310 => Some("ZCode 编码套餐每周或每月额度已达到上限（1310），请等待官方重置时间"),
        _ => None,
    }
}

fn reset_at(body: &Value) -> Option<i64> {
    let now = crate::http::now_ms();
    let explicit = [
        body.get("resetAt"),
        body.get("reset_at"),
        body.pointer("/error/resetAt"),
    ]
    .into_iter()
    .flatten()
    .find_map(|value| {
        value.as_i64().or_else(|| value.as_str()?.trim().parse::<i64>().ok())
    })
    .and_then(|at| {
        if at > 0 && at < 100_000_000_000 {
            at.checked_mul(1000)
        } else {
            Some(at)
        }
    });
    if let Some(at) = explicit.filter(|at| *at > now && *at <= (1_i64 << 53) - 1) {
        return Some(at);
    }
    if !matches!(upstream_code(body), Some(1308 | 1310)) {
        return None;
    }
    let raw = message(body)?;
    if !raw.contains("重置") && !raw.to_ascii_lowercase().contains("reset") {
        return None;
    }
    let zone = FixedOffset::east_opt(8 * 3600)?;
    raw.as_bytes()
        .windows(19)
        .filter_map(|bytes| std::str::from_utf8(bytes).ok())
        .filter_map(|text| {
            NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S")
                .ok()
                .or_else(|| NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S").ok())
        })
        .filter_map(|time| zone.from_local_datetime(&time).single().map(|time| time.timestamp_millis()))
        .find(|at| *at > now)
}

pub(super) fn retry_decision(status: u16, body: &Value) -> RetryDecision {
    if is_risk_rejection(status, body) {
        return RetryDecision::Stop {
            reason: "上游风控拒绝，停止本次请求，不再原地重发、刷新凭证或换账号".to_string(),
        };
    }
    RetryDecision::Default
}

/// 版本被拒：2xx、`code=0`、没有非空文案，且响应体不含任何有效载荷键。
///
/// 上游把不被接受的客户端版本表现为空成功响应，而不是错误状态；不单独判定
/// 时会落成通用的「上游返回 200」。
fn version_refused(status: u16, body: &Value) -> bool {
    if !(200..300).contains(&status) {
        return false;
    }
    let Some(map) = body.as_object() else {
        return false;
    };
    if body["success"] == false || upstream_code(body) != Some(0) || message(body).is_some() {
        return false;
    }
    !["data", "error", "content", "choices", "result", "usage", "parts", "candidates"]
        .iter()
        .any(|key| map.get(*key).is_some_and(|value| !value.is_null()))
}

fn version_refused_message() -> String {
    format!(
        "ZCode 上游返回空响应（200 code=0），当前请求的客户端版本（{}）可能已不被上游接受；\
         请在提供商设置中同步最新 ZCode 版本或更新插件后重试",
        claim::app_version()
    )
}

fn upstream_code(body: &Value) -> Option<i64> {
    [body.get("code"), body.pointer("/error/code")]
        .into_iter()
        .flatten()
        .find_map(|value| {
            value.as_i64().or_else(|| value.as_str()?.trim().parse::<i64>().ok())
        })
}

fn message(body: &Value) -> Option<&str> {
    [body.get("message"), body.get("msg"), body.pointer("/error/message"), body.pointer("/error/msg")]
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::trim)
        .find(|text| !text.is_empty())
        .or_else(|| body.as_str().map(str::trim).filter(|text| !text.is_empty()))
}

fn is_risk_rejection(status: u16, body: &Value) -> bool {
    match upstream_code(body) {
        Some(code) => code == 3012,
        None => {
            // 只有上游明确的风控原文才能补判；普通 405 不能等同于账号受限。
            matches!(status, 403 | 405)
                && message(body).is_some_and(|text| {
                    text.to_ascii_lowercase()
                        .contains("request has been blocked due to unusual activity")
                })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn classification_kind(status: u16, body: &serde_json::Value) -> &'static str {
        match classify(status, body) {
            proto::ErrorClass::QuotaLimited { .. } => "quota",
            proto::ErrorClass::TokenExpired { .. } => "token",
            proto::ErrorClass::ContentBlocked { .. } => "blocked",
            proto::ErrorClass::Fatal { .. } => "fatal",
        }
    }

    #[test]
    fn an_empty_success_with_zero_code_is_a_version_refusal() {
        assert!(version_refused(200, &json!({ "code": 0, "success": true, "message": "" })));
        assert!(version_refused(200, &json!({ "code": 0 })));
    }

    #[test]
    fn payloads_and_errors_are_not_version_refusals() {
        assert!(!version_refused(400, &json!({ "code": 0 })));
        assert!(!version_refused(200, &json!({ "code": 0, "data": {"plans": []} })));
        assert!(!version_refused(200, &json!({ "code": 0, "message": "bad version" })));
        assert!(!version_refused(200, &json!({ "code": 1005, "message": "quota" })));
        assert!(!version_refused(200, &json!({ "success": false, "code": 0 })));
    }

    #[test]
    fn distinguishes_temporary_429_from_quota_exhaustion() {
        assert_eq!(classification_kind(429, &json!({ "code": 1302, "message": "too fast" })), "fatal");
        assert_eq!(classification_kind(429, &json!({ "code": 3008, "message": "busy" })), "fatal");
        assert_eq!(classification_kind(429, &json!({ "code": 1313, "message": "fair use" })), "fatal");
        assert_eq!(classification_kind(429, &json!({ "code": 1005, "message": "quota" })), "quota");
        assert_eq!(classification_kind(429, &json!({ "code": 1310, "message": "quota" })), "quota");
        assert_eq!(classification_kind(429, &json!({ "message": "too many requests" })), "fatal");
        assert_eq!(classification_kind(429, &json!({ "code": 3012, "message": "blocked" })), "fatal");
    }
}
