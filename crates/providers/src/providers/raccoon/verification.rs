//! 每日积分领取人机验证：由管理界面按需完成阿里云 V2 验证，结果只交给等待它的领取。
//! 参数来自官方办公页阿里云验证码 V2 配置（prefix=hk1r5l, sceneId=1pkmy0x3, region=cn）。

use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::oneshot;

const PROVIDER: &str = "raccoon";
const CLIENT_TTL: Duration = Duration::from_secs(40);
const VERIFY_TTL: Duration = Duration::from_secs(50);
/// 本端前端按 5 秒轮询多个账号，等待窗口留出两轮以上避免多账号时错过手动任务
const MANUAL_CLIENT_WAIT_MS: u64 = 20_000;
const MAX_CLIENTS: usize = 32;
const MAX_PENDING: usize = 32;
const POLL_MS: u64 = 5_000;

const CAPTCHA_PREFIX: &str = "hk1r5l";
const CAPTCHA_SCENE_ID: &str = "1pkmy0x3";
const CAPTCHA_REGION: &str = "cn";
const CAPTCHA_PROTOCOL: &str = "v2";

struct Client {
    seen_at: Instant,
    ready: bool,
    account: String,
}

struct Request {
    account: String,
    plan_id: String,
    plan_name: String,
    config: Value,
    expires_at: i64,
    deadline: Instant,
    client_id: Option<String>,
    reply: oneshot::Sender<Result<String, String>>,
}

#[derive(Default)]
struct Broker {
    clients: BTreeMap<String, Client>,
    requests: BTreeMap<String, Request>,
}

fn broker() -> &'static Mutex<Broker> {
    static BROKER: OnceLock<Mutex<Broker>> = OnceLock::new();
    BROKER.get_or_init(|| Mutex::new(Broker::default()))
}

fn prune(broker: &mut Broker) {
    let now = Instant::now();
    broker
        .clients
        .retain(|_, client| now.duration_since(client.seen_at) < CLIENT_TTL);
    broker.requests.retain(|_, request| {
        request.deadline > now && !request.reply.is_closed()
    });
}

struct RequestGuard(String);

impl Drop for RequestGuard {
    fn drop(&mut self) {
        if let Ok(mut broker) = broker().lock() {
            broker.requests.remove(&self.0);
        }
    }
}

fn hash_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    format!("{:x}", hasher.finalize())
}

fn config_of(account: &str, token: &str) -> Value {
    let binding = hash_hex(&format!("{account}\u{0}{token}"));
    let config_id = hash_hex(
        &json!([
            PROVIDER,
            account,
            binding,
            CAPTCHA_PREFIX,
            CAPTCHA_SCENE_ID,
            CAPTCHA_REGION,
            CAPTCHA_PROTOCOL
        ])
        .to_string(),
    );
    let config_id = config_id.chars().take(32).collect::<String>();
    json!({
        "enabled": true,
        "engine": "aliyun",
        "provider": PROVIDER,
        "accountId": account,
        "configId": config_id,
        "prefix": CAPTCHA_PREFIX,
        "sceneId": CAPTCHA_SCENE_ID,
        "region": CAPTCHA_REGION,
        "skipModelRequest": false,
        "protocol": CAPTCHA_PROTOCOL
    })
}

fn text<'a>(payload: &'a Value, key: &str) -> &'a str {
    payload
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
}

fn proof(value: &str) -> Result<(), String> {
    if value.trim().is_empty() || value.len() > 16_384 || value.contains(['\r', '\n', '\0']) {
        return Err("请为当前账号重新完成每日积分人机验证".to_string());
    }
    Ok(())
}

/// 领取验证只能绑定到明确账号与提供商；由 admin_action 在分派前调用。
pub(super) fn bound(payload: &Value, account: &str) -> Result<(), String> {
    if text(payload, "provider") != PROVIDER || text(payload, "accountId") != account {
        return Err("领取验证必须明确绑定当前账号与提供商".to_string());
    }
    Ok(())
}

pub(super) fn capabilities() -> Value {
    json!({ "accountScoped": true, "schema": 1 })
}

/// 发起一次人机验证并等待前端回传 captcha_param；调用时不得持有账号锁。
pub(super) async fn prepare(
    account: &str,
    token: &str,
    plan_id: &str,
    plan_name: &str,
    manual: bool,
    deadline: Instant,
) -> Result<String, String> {
    let config = config_of(account, token);
    let request_id = crate::ids::random_id("raccoon_claim");
    let (reply, mut receive) = oneshot::channel();
    let ready = {
        let mut broker = broker().lock().map_err(|_| "领取验证服务暂不可用".to_string())?;
        prune(&mut broker);
        if broker.requests.values().any(|request| request.account == account) {
            return Err("当前账号已有领取等待验证".to_string());
        }
        if broker.requests.len() >= MAX_PENDING {
            return Err("已有领取正在等待验证，请稍后重试".to_string());
        }
        let ready = broker
            .clients
            .values()
            .any(|client| client.ready && client.account == account);
        if !ready && !manual {
            return Err(
                "小浣熊每日积分需要人机验证，请打开管理面板手动签到或前往小浣熊网页/客户端领取"
                    .to_string(),
            );
        }
        let budget = deadline
            .saturating_duration_since(Instant::now())
            .saturating_sub(Duration::from_secs(25))
            .min(VERIFY_TTL);
        if budget < Duration::from_secs(5) {
            return Err("本轮剩余时间不足以完成验证，请重新签到".to_string());
        }
        let request_deadline = Instant::now() + budget;
        broker.requests.insert(
            request_id.clone(),
            Request {
                account: account.to_string(),
                plan_id: plan_id.to_string(),
                plan_name: plan_name.to_string(),
                config,
                expires_at: crate::logging::now_ms() + budget.as_millis() as i64,
                deadline: request_deadline,
                client_id: None,
                reply,
            },
        );
        ready
    };
    let request_deadline = {
        let broker = broker().lock().map_err(|_| "领取验证服务暂不可用".to_string())?;
        broker
            .requests
            .get(&request_id)
            .map(|request| request.deadline)
            .ok_or_else(|| "领取验证已取消或过期，请重新签到".to_string())?
    };
    let _guard = RequestGuard(request_id.clone());
    let unclaimed_deadline = Instant::now() + Duration::from_millis(MANUAL_CLIENT_WAIT_MS);
    loop {
        match receive.try_recv() {
            Ok(Ok(param)) => {
                proof(&param)?;
                return Ok(param);
            }
            Ok(Err(message)) => return Err(message),
            Err(oneshot::error::TryRecvError::Closed) => {
                return Err("领取验证已取消或过期，请重新签到".to_string());
            }
            Err(oneshot::error::TryRecvError::Empty) => {}
        }
        let now = Instant::now();
        let (present, claimed) = {
            let broker = broker().lock().map_err(|_| "领取验证服务暂不可用".to_string())?;
            match broker.requests.get(&request_id) {
                Some(request) => (true, request.client_id.is_some()),
                None => (false, false),
            }
        };
        if !present {
            return Err("领取验证已取消或过期，请重新签到".to_string());
        }
        if !ready && !claimed && now >= unclaimed_deadline {
            return Err(
                "没有可用的验证码界面，请保持管理面板在前台后重试，或前往小浣熊网页/客户端领取"
                    .to_string(),
            );
        }
        if now >= request_deadline {
            return Err("每日积分人机验证超时，请重新签到".to_string());
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

/// 心跳与领取任务同一个短请求，不查询上游、不读取账号凭证。
pub(super) fn poll(payload: &Value) -> Result<Value, String> {
    let client_id = text(payload, "clientId");
    if client_id.is_empty() || client_id.len() > 128 || client_id.chars().any(char::is_control) {
        return Err("验证界面标识无效".to_string());
    }
    let account = text(payload, "accountId");
    let ready = payload.get("ready").and_then(Value::as_bool) == Some(true);
    let mut broker = broker().lock().map_err(|_| "领取验证服务暂不可用".to_string())?;
    prune(&mut broker);
    if !broker.clients.contains_key(client_id) && broker.clients.len() >= MAX_CLIENTS {
        return Err("验证界面过多，请关闭多余面板".to_string());
    }
    broker.clients.insert(
        client_id.to_string(),
        Client {
            seen_at: Instant::now(),
            ready,
            account: account.to_string(),
        },
    );
    let owned = broker.requests.iter().find_map(|(id, request)| {
        (request.client_id.as_deref() == Some(client_id) && request.account == account)
            .then(|| id.clone())
    });
    let selected = match owned {
        Some(id) => Some(id),
        None if ready => broker.requests.iter().find_map(|(id, request)| {
            (request.client_id.is_none() && request.account == account).then(|| id.clone())
        }),
        None => None,
    };
    let active = selected.is_some();
    let mut task = Value::Null;
    if let Some(id) = selected {
        if let Some(request) = broker.requests.get_mut(&id) {
            request.client_id = Some(client_id.to_string());
            task = json!({
                "requestId": id,
                "provider": PROVIDER,
                "accountId": request.account,
                "planId": request.plan_id,
                "planName": request.plan_name,
                "expiresAt": request.expires_at,
                "remainingMs": request.deadline.saturating_duration_since(Instant::now()).as_millis() as u64,
                "config": request.config,
            });
        }
    }
    Ok(json!({ "supported": true, "pollMs": POLL_MS, "active": active, "task": task }))
}

/// 只接受独占领取本任务的面板回传；超时、串账号、串计划与重复回传均不交给领取。
pub(super) fn complete(payload: &Value) -> Result<Value, String> {
    let mut broker = broker().lock().map_err(|_| "领取验证服务暂不可用".to_string())?;
    prune(&mut broker);
    let request_id = text(payload, "requestId");
    let client_id = text(payload, "clientId");
    let Some(request) = broker.requests.get(request_id) else {
        return Ok(json!({ "accepted": false, "reason": "expired" }));
    };
    let config_id = request.config["configId"].as_str().unwrap_or("");
    if request.client_id.as_deref() != Some(client_id)
        || request.account != text(payload, "accountId")
        || request.plan_id != text(payload, "planId")
        || config_id != text(payload, "configId")
        || text(payload, "provider") != PROVIDER
    {
        return Err("验证结果与当前账号、配置或界面不匹配".to_string());
    }
    let status = text(payload, "status");
    let result = match status {
        "verified" => {
            let param = text(payload, "param");
            proof(param)?;
            Ok(param.to_string())
        }
        "cancelled" => Err("已取消每日积分人机验证".to_string()),
        "timeout" => Err("每日积分人机验证超时，请重新签到".to_string()),
        "failed" => Err("每日积分人机验证未通过，请重新签到".to_string()),
        _ => return Err("领取验证结果状态无效".to_string()),
    };
    if let Some(client) = broker.clients.get_mut(client_id) {
        client.ready = result.is_ok();
        client.seen_at = Instant::now();
    }
    let accepted = broker
        .requests
        .remove(request_id)
        .is_some_and(|request| request.reply.send(result).is_ok());
    Ok(json!({ "accepted": accepted }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_binds_account_and_captcha_params() {
        let config = config_of("acc-1", "token-a");
        assert_eq!(config["provider"], json!("raccoon"));
        assert_eq!(config["accountId"], json!("acc-1"));
        assert_eq!(config["prefix"], json!("hk1r5l"));
        assert_eq!(config["sceneId"], json!("1pkmy0x3"));
        assert_eq!(config["region"], json!("cn"));
        assert_eq!(config["protocol"], json!("v2"));
        assert_eq!(config["configId"].as_str().map(str::len), Some(32));
        assert_ne!(config["configId"], config_of("acc-1", "token-b")["configId"]);
    }

    #[test]
    fn bound_requires_matching_provider_and_account() {
        let payload = json!({ "provider": "raccoon", "accountId": "acc-1" });
        assert!(bound(&payload, "acc-1").is_ok());
        assert!(bound(&payload, "acc-2").is_err());
        let other = json!({ "provider": "zcode", "accountId": "acc-1" });
        assert!(bound(&other, "acc-1").is_err());
    }

    #[test]
    fn proof_rejects_empty_and_oversized_tokens() {
        assert!(proof("ok-token").is_ok());
        assert!(proof("").is_err());
        assert!(proof("line\nbreak").is_err());
        assert!(proof(&"a".repeat(16_385)).is_err());
    }
}
