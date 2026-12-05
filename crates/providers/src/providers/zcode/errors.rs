//! ZCode 上游业务错误；风控拒绝必须先于限额、凭证和内容策略判定。

use agent2api_provider_protocol as proto;
use agent2api_provider_sdk::RetryDecision;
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
    let raw = message(body).unwrap_or(if status == 401 {
        "凭证被上游拒绝（套餐池通道认套餐 JWT、编码套餐认访问令牌）：\
         请在「账号」页重新登录该账号"
    } else {
        "上游错误"
    });
    let risk_rejected = is_risk_rejection(status, body);
    if code == Some(3007) {
        captcha::note_challenge_and_require_token();
    }
    let hint = if risk_rejected {
        plan::code_hint(3012)
    } else {
        code.and_then(plan::code_hint).or_else(|| {
            (status == 429 || code == Some(1005)).then(|| plan::quota_hint(raw)).flatten()
        })
    };
    let message = match hint {
        Some(hint) => format!("上游返回 {status}: {raw}（{hint}）"),
        None => format!("上游返回 {status}: {raw}"),
    };
    let failure_status = if (200..300).contains(&status) { 502 } else { status };
    if risk_rejected {
        return proto::ErrorClass::Fatal {
            status: failure_status,
            message,
            upstream_code: code,
        };
    }
    if status == 401 {
        return proto::ErrorClass::TokenExpired { message };
    }
    if status == 429 || code == Some(1005) {
        return proto::ErrorClass::QuotaLimited {
            reset_at: None,
            message,
            upstream_code: code,
            status: 429,
        };
    }
    crate::content_block::classify_or_fatal(failure_status, body, message, code)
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
    use serde_json::json;

    use super::version_refused;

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
}
