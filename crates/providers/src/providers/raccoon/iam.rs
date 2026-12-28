//! IAM 首次迁移通过 user_info 校验；仅业务码 200901 触发一次 iam/confirm。
//! RaccoonWork 附加服务条款通过 /api/iam/v1/products/work/access 检测并在需要时自动确认。

use serde_json::{json, Value};

use crate::errors::GatewayError;
use crate::http::{send_raw, ApiResponse};

use super::credentials::AUTH_REQUEST_TIMEOUT_MS;

/// IAM 平台接口前缀（对齐上游 `endpoints::IAM`）
const IAM_PREFIX: &str = "/api/iam/v1";

fn iam_code(value: &Value) -> Option<&str> {
    value
        .get("code")
        .or_else(|| value.pointer("/error/code"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|code| !code.is_empty())
}

fn iam_headers() -> Vec<(String, String)> {
    let mut headers = super::headers::desktop_client_headers();
    headers.push(("Accept".to_string(), "application/json".to_string()));
    headers.push(("Accept-Language".to_string(), "zh".to_string()));
    headers.push(("X-Raccoon-Language".to_string(), "zh".to_string()));
    headers
}

fn iam_auth_error(reply: &ApiResponse) -> bool {
    let payload = reply.payload.as_ref().unwrap_or(&Value::Null);
    reply.status == 401
        || matches!(
            iam_code(payload),
            Some("AUTH_UNAUTHORIZED" | "AUTH_TOKEN_EXPIRED" | "TOKEN_EXPIRED" | "UNAUTHORIZED")
        )
        || super::upstream_errors::token_expired(payload)
}

fn upstream_error(reply: &ApiResponse) -> GatewayError {
    let payload = reply.payload.clone().unwrap_or(Value::Null);
    let code = super::upstream_errors::business_code(&payload);
    let message = super::upstream_errors::message(&payload);
    let status = if reply.status == 401 || super::upstream_errors::token_expired(&payload) {
        401
    } else {
        502
    };
    GatewayError::with_status(status, message).with_optional_code(code)
}

async fn confirm_work_agreement(token: &str) -> Result<(), GatewayError> {
    let url = format!(
        "{}{}/products/work/agreements/confirm",
        super::balance::main_site_url(),
        IAM_PREFIX
    );
    let headers = iam_headers();
    let mut request_headers = vec![
        ("Content-Type".to_string(), "application/json".to_string()),
        ("Authorization".to_string(), format!("Bearer {token}")),
    ];
    request_headers.extend(headers);
    let reply = send_raw(
        "POST",
        &url,
        Some(&json!({})),
        &request_headers,
        None,
        Some(AUTH_REQUEST_TIMEOUT_MS),
    )
    .await
    .map_err(|error| {
        GatewayError::with_status(
            502,
            format!("自动确认小浣熊 RaccoonWork 附加服务条款失败：{error}"),
        )
    })?;
    let payload = reply.payload.clone().unwrap_or(Value::Null);
    if (200..300).contains(&reply.status) && iam_code(&payload) == Some("OK") {
        return Ok(());
    }
    if iam_auth_error(&reply) {
        return Err(upstream_error(&reply));
    }
    let upstream = upstream_error(&reply);
    Err(GatewayError::with_status(
        upstream.status_code,
        format!(
            "自动确认小浣熊 RaccoonWork 附加服务条款失败：{}",
            upstream.message
        ),
    ))
}

/// 检查并在需要时自动确认《商汤小浣熊 RaccoonWork 附加服务条款》。
/// 仅对 IAM 令牌生效；已同意时直接跳过，未同意时自动提交确认。
pub(super) async fn ensure_work_agreement(token: &str) -> Result<(), GatewayError> {
    if token.is_empty() || !super::jwt::is_iam_token(token) {
        return Ok(());
    }
    let url = format!(
        "{}{}/products/work/access",
        super::balance::main_site_url(),
        IAM_PREFIX
    );
    let mut request_headers = vec![(
        "Authorization".to_string(),
        format!("Bearer {}", super::jwt::strip_bearer(token)),
    )];
    request_headers.extend(iam_headers());
    let reply = match send_raw(
        "GET",
        &url,
        None,
        &request_headers,
        None,
        Some(AUTH_REQUEST_TIMEOUT_MS),
    )
    .await
    {
        Ok(reply) => reply,
        Err(_) => return Ok(()),
    };
    if iam_auth_error(&reply) {
        return Err(upstream_error(&reply));
    }
    let payload = reply.payload.clone().unwrap_or(Value::Null);
    let code = iam_code(&payload);
    if code == Some("AUTH_ACCOUNT_DISABLED") {
        return Err(GatewayError::with_status(
            403,
            super::upstream_errors::message(&payload),
        ));
    }
    let ok = (200..300).contains(&reply.status) && code == Some("OK");
    let allowed = payload
        .pointer("/data/allowed")
        .or_else(|| payload.get("allowed"))
        .and_then(Value::as_bool);
    if ok && allowed == Some(true) {
        return Ok(());
    }
    let needs_agreement = (ok && allowed == Some(false))
        || code == Some("AGREEMENT_REQUIRED")
        || reply.status == 403;
    if needs_agreement {
        confirm_work_agreement(token).await?;
    }
    Ok(())
}

fn result(response: ApiResponse) -> Result<Value, GatewayError> {
    let payload = response.payload.unwrap_or(Value::Null);
    let code = super::upstream_errors::business_code(&payload);
    if response.status == 401 || super::upstream_errors::token_expired(&payload) {
        return Err(
            GatewayError::with_status(401, "小浣熊 IAM 登录态无效，请重新登录")
                .with_optional_code(code),
        );
    }
    if !response.ok || code != Some(0) {
        return Err(
            GatewayError::with_status(502, super::upstream_errors::message(&payload))
                .with_optional_code(code),
        );
    }
    payload
        .get("data")
        .filter(|data| data.is_object())
        .cloned()
        .ok_or_else(|| GatewayError::with_status(502, "小浣熊账号资料响应结构异常"))
}

/// IAM 首次迁移确认：业务码 200901 时调用一次，供任意控制面请求复用
pub(super) async fn confirm(token: &str) -> Result<(), GatewayError> {
    ensure_work_agreement(token).await?;
    let mut headers = super::headers::desktop_client_headers();
    headers.push(("Content-Type".to_string(), "application/json".to_string()));
    headers.push(("Authorization".to_string(), format!("Bearer {token}")));
    let confirmation = send_raw(
        "POST",
        &format!("{}/iam/confirm", super::auth_api_base()),
        Some(&json!({})),
        &headers,
        None,
        Some(AUTH_REQUEST_TIMEOUT_MS),
    )
    .await
    .map_err(|error| GatewayError::with_status(502, format!("小浣熊 IAM 确认失败: {error}")))?;
    let payload = confirmation.payload.unwrap_or(Value::Null);
    if !confirmation.ok || super::upstream_errors::business_code(&payload) != Some(0) {
        return Err(GatewayError::with_status(
            if confirmation.status == 401 || super::upstream_errors::token_expired(&payload) {
                401
            } else {
                502
            },
            super::upstream_errors::message(&payload),
        )
        .with_optional_code(super::upstream_errors::business_code(&payload)));
    }
    Ok(())
}

pub(super) async fn user_info(token: &str) -> Result<Value, GatewayError> {
    super::jwt::validate_iam_token(token)?;
    ensure_work_agreement(token).await?;
    let mut headers = super::headers::desktop_client_headers();
    headers.push(("Content-Type".to_string(), "application/json".to_string()));
    headers.push(("Authorization".to_string(), format!("Bearer {token}")));
    let user_url = format!("{}/user_info", super::auth_api_base());
    let request = || {
        send_raw(
            "GET",
            &user_url,
            None,
            &headers,
            None,
            Some(AUTH_REQUEST_TIMEOUT_MS),
        )
    };
    let response = request().await.map_err(|error| {
        GatewayError::with_status(502, format!("小浣熊账号资料查询失败: {error}"))
    })?;
    let needs_confirmation = response
        .payload
        .as_ref()
        .and_then(super::upstream_errors::business_code)
        == Some(200_901);
    let data = if needs_confirmation {
        confirm(token).await?;
        result(request().await.map_err(|error| {
            GatewayError::with_status(502, format!("小浣熊账号资料查询失败: {error}"))
        })?)?
    } else {
        result(response)?
    };
    if !data
        .get("id")
        .and_then(Value::as_str)
        .is_some_and(|id| !id.trim().is_empty() && id.len() <= 256)
    {
        return Err(GatewayError::with_status(
            502,
            "小浣熊账号资料缺少平台用户 ID",
        ));
    }
    Ok(data)
}
