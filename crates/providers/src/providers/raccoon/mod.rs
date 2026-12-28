//! 小浣熊：OpenAI 对话、图片生成/编辑、目录、积分与登录奖励。
//!
//! 官方 1.1.5 同时接受旧 JWT 与 IAM；后者没有 refresh grant。账号标识
//! 仍取 user_info 的平台 ID，不能把 IAM subject 当成旧数字账号 ID。
//! 对话消息原样保留，只按官方模型家族翻译思考字段；组织身份来自账号凭证。
//! 桌面登录态实时读盘，刷新只比较再写，不覆盖客户端刚换入的凭证。

mod account_view;
pub mod balance;
mod client_identity;
mod conversation;
pub mod credentials;
mod desktop;
mod fallback;
mod headers;
mod iam;
mod image_generation;
mod image_size;
pub mod jwt;
mod login;
pub mod models;
pub mod oauth;
pub mod onboarding;
mod reasoning;
mod upstream_errors;
mod verification;

use agent2api_provider_protocol as proto;
use agent2api_provider_sdk::{ChatPlan, PluginCtx, Provider, ProviderMeta, SendFuture};
use serde_json::{json, Value};

use crate::errors::GatewayError;

/// provider id（落盘契约，不能改）。
pub const ID: &str = "raccoon";

/// 默认 LLM 网关地址（源实现 `DEFAULT_LLM_BASE_URL`）
const DEFAULT_LLM_BASE_URL: &str = "https://xiaohuanxiong.com/api/web/llm/v2";

/// 默认鉴权 API 前缀（源实现 `DEFAULT_AUTH_ORIGIN` + `DEFAULT_AUTH_API_PREFIX`）
const DEFAULT_AUTH_ORIGIN: &str = "https://xiaohuanxiong.com";
const DEFAULT_AUTH_API_PREFIX: &str = "/api/web/auth/v1";

/// 小浣熊适配器。
pub struct RaccoonProvider;

impl Provider for RaccoonProvider {
    fn meta(&self) -> ProviderMeta {
        ProviderMeta::new(ID, "小浣熊")
            .with_capabilities(proto::Capabilities {
                chat: true,
                stateful: false,
                // 上游已无旧版刷新接口（IAM 迁移后 `/refresh` 下线），
                // 不再申报主动续期能力；批量维护据此跳过本家
                refresh: false,
                // GET {llmBase}/model_catalog
                model_refresh: true,
                usage: true,
                checkin: true,
                claims: true,
                // 回调型网页登录（office-raccoon://）
                web_login: true,
                // 上游会把 chunk 里的 model 换成内部名，客户端认自己请求的那个
                sse_model_rewrite: true,
                sse_strip_newline_chunks: false,
                // RACCOON_TOKEN 是脚本/CI 的常规入口
                anonymous_default_session: true,
                system_proxy_when_unset: false,
                refresh_uses_account: true,
                // 小浣熊不认「默认模型」概念（与内置实现同一条结论）
                supports_default_model: false,
                // `RACCOON_TOKEN` 旁路实现存在
                env_credentials: true,
            })
            .with_login(vec![
                proto::LoginMethod::Browser {
                    button: "网页登录".into(),
                    hint: Some("打开小浣熊官方登录页，登录后自动回填账号".into()),
                },
                proto::LoginMethod::Token {
                    label: "登录态 JSON".into(),
                    placeholder: "粘贴 auth.json 的内容，或直接粘贴 accessToken".into(),
                    extra_fields: vec![],
                },
                proto::LoginMethod::Desktop {
                    button: "导入本机登录态".into(),
                    hint: Some("自动识别新版客户端独立目录或 ~/.box-agent/config/auth.json".into()),
                },
            ])
            .with_models(models::raw_list())
            // 账号行：`credit_detail` —— 四个钱包桶（每日积分 / 每月会员积分 /
            // 奖励积分 / 充值积分）各一行：上游只给余额一个数，没有面额 / 已用 /
            // 到期（缺的键不出），明细比读数多的只是「钱在哪个桶里」。
            // 有效期键按两种记录形态都认：插件新落的账号写 `expiresAt`，
            // 升级上来的存量账号由网关旧投影写 `tokenExpiresAt`。
            .with_account_features(proto::AccountFeatures {
                usage: true,
                credit_detail: true,
                identifier: vec!["userId".to_string(), "uid".to_string()],
                expiry: vec!["expiresAt".to_string(), "tokenExpiresAt".to_string()],
                ..Default::default()
            })
            .with_checkin(proto::CheckinInfo {
                description: Some("每日积分领取：支持新版人机验证领取，并在账单核对到账".to_string()),
                modes: vec![proto::CheckinMode::Checkin],
                onboarding: true,
                ..Default::default()
            })
    }

    fn provider_id(&self) -> String {
        ID.to_string()
    }

    // ── 数据面 ────────────────────────────────────────────────

    /// 对话消息保持原样，仅翻译已确认的模型思考字段。
    fn build_chat<'a>(
        &'a self,
        ctx: &'a PluginCtx,
        req: proto::ChatRequest,
    ) -> SendFuture<'a, ChatPlan> {
        Box::pin(async move {
            let (token, org_code) = request_identity(ctx, &req.account).await?;
            if token.is_empty() {
                return Err(
                    GatewayError::with_status(401, "小浣熊账号缺少 accessToken，无法转发")
                        .into_message(),
                );
            }
            // 头顺序逐字对齐官方 1.1.9：Content-Type / Accept → SDK 指纹 →
            // Authorization → 会话身份段（含组织码，位置固定在
            // x-client-channel 与 X-Stainless-Retry-Count 之间）。
            let (session_id, turn_id) = conversation::resolve_ids(&req, &token, &org_code);
            let org = if org_code.is_empty() {
                None
            } else {
                Some(org_code.as_str())
            };
            let mut headers: Vec<(String, String)> = vec![
                ("Content-Type".to_string(), "application/json".to_string()),
                ("Accept".to_string(), "application/json".to_string()),
            ];
            headers.extend(client_identity::sdk_headers());
            headers.push(("Authorization".to_string(), format!("Bearer {token}")));
            headers.extend(client_identity::rest_headers(&session_id, &turn_id, org));
            headers::append_external(&mut headers);
            let mut body = reasoning::normalize(&req.body, &req.wire_model)?;
            if req.stream {
                body["stream"] = json!(true);
                if !body.get("stream_options").is_some_and(Value::is_object) {
                    body["stream_options"] = json!({});
                }
                body["stream_options"]["include_usage"] = json!(true);
            }
            Ok(ChatPlan::chat(
                format!("{}/chat/completions", llm_base_url()),
                headers,
                body,
            ))
        })
    }

    // 对齐官方 wasm/raccoon/src/chat.rs 的 forward 判定：2xx 但返回
    // JSON 信封说明是错误响应而非 SSE 流，交宿主走错误分类。
    fn is_error_response(&self, status: u16, headers: &std::collections::BTreeMap<String, String>) -> bool {
        !(200..300).contains(&status) || headers.get("content-type")
            .is_some_and(|value| value.to_ascii_lowercase().contains("application/json"))
    }

    fn chat_policy(&self, _body: &Value) -> Value {
        json!({ "respectModelCooldown": true })
    }

    fn supports_image_generation(&self) -> bool {
        true
    }

    fn supports_image_editing(&self) -> bool {
        true
    }

    fn build_image_edit<'a>(
        &'a self,
        ctx: &'a PluginCtx,
        req: agent2api_provider_sdk::images::ImageRequest,
    ) -> SendFuture<'a, agent2api_provider_sdk::images::ImagePlan> {
        Box::pin(image_generation::build_edit(ctx, req))
    }

    fn build_image<'a>(
        &'a self,
        ctx: &'a PluginCtx,
        req: agent2api_provider_sdk::images::ImageRequest,
    ) -> SendFuture<'a, agent2api_provider_sdk::images::ImagePlan> {
        Box::pin(image_generation::build(ctx, req))
    }

    /// HTTP 与业务错误码共用分类；积分不足轮换账号，认证失败进入凭证恢复。
    fn classify(&self, status: u16, error_body: &Value) -> proto::ErrorClass {
        upstream_errors::classify(status, error_body)
    }

    fn reasoning_patch(&self, level: &str, model: &str, body: &Value) -> proto::ReasoningPatch {
        reasoning::patch(level, model, body)
    }

    fn outbound_reasoning(&self, body: &Value) -> Option<Option<String>> {
        Some(reasoning::outbound(body))
    }

    // ── 凭证 ──────────────────────────────────────────────────

    /// 取可用 access token（临期主动刷新；刷新结果按来源回写）。
    ///
    /// - `account` 非空 → 该账号的凭证（桌面端账号实时读 auth.json）
    /// - `account` 为空 → 环境变量凭证（若配置）→ 桌面端实时登录态
    fn ensure_token<'a>(&'a self, ctx: &'a PluginCtx, account: &'a str) -> SendFuture<'a, String> {
        Box::pin(async move {
            // 环境变量凭证优先于账号列表 —— 仅在**没有指定账号**时才看它
            // （源实现 `resolveCredentials` 的真实优先级是「账号列表 > 环境变量」，
            // 但那条链里的「账号列表」指的是**用户显式选中的账号**）。
            if account.is_empty() {
                if let Some(token) = env_access_token() {
                    if jwt::is_iam_token(&token) {
                        jwt::validate_iam_token(&token).map_err(GatewayError::into_message)?;
                    }
                    return Ok(token);
                }
            }
            let credentials = credentials::snapshot(ctx, account)
                .await
                .map_err(GatewayError::into_message)?;
            let refreshed = credentials::refresh(ctx, &credentials, false)
                .await
                .map_err(GatewayError::into_message)?;
            Ok(refreshed.token)
        })
    }

    /// 401（token 被上游拒绝）后的**强制**重读：不看临期窗口，直接重读登录态。
    ///
    /// 为什么必须覆盖默认实现：`ensure_token` 只在「临期」时重读，而 401
    /// 完全可能发生在一个时间上还很新的 token 上（服务端侧失效、账号被顶下线）。
    /// 此时只调 ensure 会拿回同一个被拒的 token；上游已无旧版刷新接口，
    /// 重读是唯一可能换到新凭证的动作（客户端重新登录后生效）。
    fn refresh_token<'a>(&'a self, ctx: &'a PluginCtx, account: &'a str) -> SendFuture<'a, String> {
        Box::pin(async move {
            if account.is_empty() && env_access_token().is_some() {
                // 环境变量凭证是静态的，没有可重读的来源
                return Err(GatewayError::with_status(
                    401,
                    "环境变量凭证（RACCOON_TOKEN）无法续期，请改用账号列表添加账号",
                )
                .into_message());
            }
            let credentials = credentials::snapshot(ctx, account)
                .await
                .map_err(GatewayError::into_message)?;
            let refreshed = credentials::refresh(ctx, &credentials, true)
                .await
                .map_err(GatewayError::into_message)?;
            Ok(refreshed.token)
        })
    }

    /// 临期判定恒为 false：上游已无旧版刷新接口，凭证不再有「主动续期」这条
    /// 路径 —— 批量维护不应把小浣熊账号点名去刷（刷了也只是重读一遍登录态）。
    /// 转发链路的临期重读由 `ensure_token` 自行处理，不经过这个判定。
    fn token_expiring<'a>(&'a self, _ctx: &'a PluginCtx, _account: &'a str) -> SendFuture<'a, bool> {
        Box::pin(async { Ok(false) })
    }

    // ── 目录 / 余额 / 签到 / 领取 ──────────────────────────────

    fn models<'a>(
        &'a self,
        _ctx: &'a PluginCtx,
        _account: &'a str,
    ) -> SendFuture<'a, proto::ModelList> {
        Box::pin(async { Ok(models::list()) })
    }

    /// 目录需要认证；续期后仍沿用该账号的组织身份，失败保留旧清单。
    fn refresh_models<'a>(
        &'a self,
        ctx: &'a PluginCtx,
        account: &'a str,
        force: bool,
    ) -> SendFuture<'a, proto::RefreshOutcome> {
        Box::pin(async move {
            let (token, org_code) = match request_identity(ctx, account).await {
                Ok(identity) => identity,
                Err(error) => return Ok(proto::RefreshOutcome::failed(error)),
            };
            Ok(models::refresh(&token, &org_code, None, force).await)
        })
    }

    fn quota_sources(&self, report: &Value) -> Vec<Value> {
        crate::quota::sources(&self.meta().id, report)
    }

    fn usage<'a>(&'a self, ctx: &'a PluginCtx, account: &'a str) -> SendFuture<'a, Value> {
        Box::pin(async move {
            balance::query_usage(ctx, account)
                .await
                .map_err(GatewayError::into_message)
        })
    }

    /// 每日签到：新版人机验证领取优先，旧版直接走 `setting_info` 触发 + 账单核对。
    fn checkin<'a>(
        &'a self,
        ctx: &'a PluginCtx,
        account: &'a str,
    ) -> SendFuture<'a, proto::CheckinReport> {
        Box::pin(async move {
            let claim = balance::claim_daily(ctx, account, false)
                .await
                .map_err(GatewayError::into_control_message)?;
            Ok(checkin_report_of(&claim))
        })
    }

    /// 手动签到（面板点击或批量）允许等待管理界面完成人机验证。
    fn checkin_with_options<'a>(
        &'a self,
        ctx: &'a PluginCtx,
        account: &'a str,
        manual: bool,
    ) -> SendFuture<'a, agent2api_provider_sdk::CheckinResult> {
        Box::pin(async move {
            let claim = balance::claim_daily(ctx, account, manual)
                .await
                .map_err(GatewayError::into_control_message)?;
            Ok(checkin_report_of(&claim).into())
        })
    }

    /// 新手任务：两条一次性首次登录奖励（电脑端 / 手机端）。
    fn claim_status<'a>(
        &'a self,
        ctx: &'a PluginCtx,
        account: &'a str,
        refresh: bool,
    ) -> SendFuture<'a, Value> {
        Box::pin(async move {
            onboarding::get_tasks(ctx, account, refresh)
                .await
                .map_err(GatewayError::into_message)
        })
    }

    fn claim<'a>(
        &'a self,
        ctx: &'a PluginCtx,
        account: &'a str,
        _claim: &'a str,
    ) -> SendFuture<'a, Value> {
        Box::pin(async move {
            onboarding::claim_all(ctx, account)
                .await
                .map_err(GatewayError::into_message)
        })
    }

    // ── 账号 ──────────────────────────────────────────────────

    /// 添加账号：手填 / 文件 / 桌面端导入。
    ///
    /// ── 三种来源的语义差别（与内置版 `api::accounts` 的分支逐条对齐）──
    ///   - `Manual`：payload 里可能是嵌套的 auth.json（`access_token` 那套），
    ///     也可能是用户直接粘的 JWT。两种都认；
    ///   - `FileText`：同上，只是多一个文件名（错误文案里带上）；
    ///   - `Desktop`：**不落凭证** —— 只建一条「指向本机文件」的记录，转发时
    ///     实时读 `~/.box-agent/config/auth.json`（客户端重新登录后下次请求即生效）。
    fn normalize_account<'a>(
        &'a self,
        _ctx: &'a PluginCtx,
        input: proto::NormalizeInput,
    ) -> SendFuture<'a, proto::NormalizedAccount> {
        Box::pin(async move {
            let mut account = normalize(input).map_err(GatewayError::into_message)?;
            let token = if account.desktop {
                credentials::desktop_credentials()
                    .map_err(GatewayError::into_message)?
                    .token
            } else {
                crate::store::pick(&account.secret, &["accessToken"])
            };
            if jwt::is_iam_token(&token) {
                let profile = iam::user_info(&token)
                    .await
                    .map_err(GatewayError::into_message)?;
                let user_id = crate::store::pick(&profile, &["id"]);
                let previous_id = crate::store::pick(&account.secret, &["userId"]);
                let previous_name = crate::store::pick(&account.secret, &["name"]);
                if previous_name == format!("账号 {previous_id}")
                    || account.desktop
                        && previous_name == format!("桌面端登录账号（{previous_id}）")
                {
                    let name = crate::store::pick(&profile, &["name"]);
                    account.secret["name"] = json!(if name.is_empty() {
                        format!("账号 {user_id}")
                    } else {
                        name
                    });
                }
                account.secret["userId"] = json!(user_id);
                if crate::store::pick(&account.secret, &["officeIdentity", "office_identity"])
                    .is_empty()
                {
                    let identity =
                        crate::store::pick(&profile, &["officeIdentity", "office_identity"]);
                    account.secret["officeIdentity"] = json!(if identity.is_empty() {
                        "personal".to_string()
                    } else {
                        identity
                    });
                }
                if !account.desktop {
                    account.identity = format!("user-{user_id}");
                }
                account.public = account_view(&account.secret, "");
            }
            Ok(account)
        })
    }

    fn account_view(&self, secret: &Value) -> Result<Value, String> {
        Ok(account_view(secret, ""))
    }

    fn account_identity(&self, secret: &Value) -> Result<String, String> {
        Ok(identity_of(secret))
    }

    // ── 管理动作 ──────────────────────────────────────────────

    /// 登录方式清单（`auth.methods`）
    ///
    /// 网关对原生插件不再回退旧版静态入口，不实现这个动作就会出现「该提供商
    /// 未声明动态登录方式」；其余管理动作没有实现，保持 501 语义
    fn admin_action<'a>(
        &'a self,
        _ctx: &'a PluginCtx,
        account: &'a str,
        action: &'a str,
        payload: &'a Value,
    ) -> SendFuture<'a, Value> {
        Box::pin(async move {
            match action {
                "auth.methods" => Ok(login::methods()),
                "claim.verification.capabilities" => Ok(verification::capabilities()),
                "claim.verification.poll" => {
                    verification::bound(payload, account)?;
                    verification::poll(payload)
                }
                "claim.verification.complete" => {
                    verification::bound(payload, account)?;
                    verification::complete(payload)
                }
                other => Err(agent2api_provider_sdk::unsupported(format!(
                    "小浣熊不支持管理动作「{other}」"
                ))),
            }
        })
    }

    // ── 登录 ──────────────────────────────────────────────────

    /// 授权地址（`office-raccoon://` 回调型）或本机登录态读取
    fn login_start<'a>(
        &'a self,
        _ctx: &'a PluginCtx,
        method: &'a str,
        payload: &'a Value,
    ) -> SendFuture<'a, proto::LoginStart> {
        Box::pin(async move {
            let index = payload.get("methodIndex").and_then(Value::as_u64);
            // 3 = 读取本机客户端登录态，点一下直接完成（不需要打开任何页面）
            if index == Some(3) {
                let proxy = payload
                    .get("proxy")
                    .filter(|value| !value.is_null())
                    .and_then(|value| serde_json::from_value::<proto::WireProxy>(value.clone()).ok());
                let normalized = normalize(proto::NormalizeInput {
                    provider: ID.to_string(),
                    source: proto::NormalizeSource::Desktop,
                    name: None,
                    proxy,
                })
                .map_err(GatewayError::into_message);
                return Ok(login::start_desktop_flow(normalized));
            }
            if method != "browser" && !method.is_empty() {
                return Err(format!("小浣熊不支持这种登录方式：{method}"));
            }
            let state = oauth::new_login_state();
            Ok(proto::LoginStart {
                flow: state.clone(),
                url: oauth::build_authorize_url(&state),
                instructions: "在打开的页面里完成登录，成功后会自动回到应用".to_string(),
                poll_interval_ms: 0,
                // 回调是自定义协议，只有应用内窗口能接住；系统浏览器需要系统
                // 注册 office-raccoon://（装了官方客户端才有），不能对外部模式
                // 宣称可用
                external_browser: false,
                allowed_hosts: login::BROWSER_ALLOWED_HOSTS
                    .iter()
                    .map(|host| (*host).to_string())
                    .collect(),
            })
        })
    }

    /// 本机登录态读取的轮询（读文件是即时动作，第一拍就能拿到结果）
    fn login_poll<'a>(
        &'a self,
        _ctx: &'a PluginCtx,
        flow: &'a str,
    ) -> SendFuture<'a, proto::LoginPoll> {
        Box::pin(async move { Ok(login::poll(flow)) })
    }

    fn login_cancel<'a>(&'a self, _ctx: &'a PluginCtx, flow: &'a str) -> SendFuture<'a, ()> {
        Box::pin(async move {
            login::cancel(flow);
            Ok(())
        })
    }

    /// 用回调里的一次性 code 换凭证。
    ///
    /// ── state 校验为什么在这里再做一次 ─────────────────────────
    /// 网关的登录任务已经比对过 state（它记着发起时那一个），但插件这一侧是
    /// **真正拿 code 去换凭证**的地方 —— 多一道校验零成本，而漏掉它的后果是
    /// 「用别人的 code 换来的凭证写进你的账号库」。
    fn login_callback<'a>(
        &'a self,
        _ctx: &'a PluginCtx,
        callback: proto::LoginCallback,
    ) -> SendFuture<'a, proto::LoginPoll> {
        Box::pin(async move {
            // `code` 与 `url` 两种入口给的形态不同：前者是纯 code，后者可能是
            // 整条 `office-raccoon://auth/callback?code=…&state=…`。
            let raw = if callback.url.trim().is_empty() {
                callback.code.clone()
            } else {
                callback.url.clone()
            };
            let code = if raw.contains("code=") {
                match oauth::parse_callback_code(&raw, &callback.flow) {
                    Ok(code) => code,
                    Err(error) => {
                        return Ok(proto::LoginPoll::Failed {
                            message: error.message,
                        });
                    }
                }
            } else {
                callback.code.trim().to_string()
            };
            if code.is_empty() {
                return Ok(proto::LoginPoll::Failed {
                    message: "回调里没有授权码，请重新发起登录".to_string(),
                });
            }
            match oauth::exchange_code(&code, &callback.flow).await {
                Ok(account) => Ok(proto::LoginPoll::Done { account }),
                Err(error) => Ok(proto::LoginPoll::Failed {
                    message: error.message,
                }),
            }
        })
    }
}

// ─── 公共辅助 ──────────────────────────────────────────────────

/// 账号公开视图（界面账号页读的那几个键）。
///
/// 与内置版 `raccoon_accounts` 的公开形态同一批键名：`name` / `uid` /
/// `tokenTail` / `expiresAt` / `officeIdentity`…。`tokenTail` 让用户能认出
/// 「这是哪把 token」，而完整 token 绝不下发。
pub fn account_view(secret: &Value, fallback_name: &str) -> Value {
    account_view::account_view(secret, fallback_name)
}

pub fn identity_of(secret: &Value) -> String {
    account_view::identity_of(secret)
}

/// 一次请求的凭证与组织身份必须来自同一份快照。
async fn request_identity(ctx: &PluginCtx, account: &str) -> Result<(String, String), String> {
    if account.is_empty() {
        if let Some(token) = env_access_token() {
            if jwt::is_iam_token(&token) {
                jwt::validate_iam_token(&token).map_err(GatewayError::into_message)?;
            }
            return Ok((token, String::new()));
        }
    }
    let credentials = credentials::snapshot(ctx, account)
        .await
        .map_err(GatewayError::into_message)?;
    let credentials = credentials::refresh(ctx, &credentials, false)
        .await
        .map_err(GatewayError::into_message)?;
    Ok((credentials.token, credentials.org_code))
}

/// 环境变量里的 access token（`RACCOON_TOKEN`，空白串视为未设置）。
fn env_access_token() -> Option<String> {
    std::env::var("RACCOON_TOKEN")
        .ok()
        .map(|value| jwt::strip_bearer(&value))
        .filter(|value| !value.is_empty())
}

/// LLM 网关地址（`RACCOON_LLM_BASE_URL` 可覆盖，末尾斜杠去掉）。
pub fn llm_base_url() -> String {
    base_url_from_env("RACCOON_LLM_BASE_URL", DEFAULT_LLM_BASE_URL)
}

/// 鉴权 API 基址（env 可覆盖；默认 `{origin}{prefix}`）。
pub fn auth_api_base() -> String {
    let fallback = format!("{DEFAULT_AUTH_ORIGIN}{DEFAULT_AUTH_API_PREFIX}");
    base_url_from_env("RACCOON_AUTH_API_BASE", &fallback)
}

/// 主站 origin（`RACCOON_MAIN_SITE_URL` 可覆盖）。
///
/// ⚠️ 本家有两个消费点各自读同一个环境变量：网页登录的授权页（`oauth.rs` 的
/// `main_origin()`）与余额 / 签到（`balance.rs` 的 `main_site_url()`）。两处都
/// 是在原文件里就地实现的（搬来时逐字保留），这里**不再**提供第三份 ——
/// 三个同样的读法只会让「换域名」时漏改一处。

/// 读一个「基址」环境变量：去空白、去末尾斜杠；为空则用默认值。
///
/// 源实现还做协议校验（只允许 https 或本机 http）并在非法时**抛错**；
/// 这里不抛错（插件零 panic，且这是一个纯配置项）：非法值原样使用，
/// 请求失败时由传输层报出可读错误。
fn base_url_from_env(name: &str, fallback: &str) -> String {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .map(|value| value.trim_end_matches('/').to_string())
        .unwrap_or_else(|| fallback.to_string())
}

/// 签到结果 → 协议化的 `CheckinReport`。
fn checkin_report_of(claim: &Value) -> proto::CheckinReport {
    let success = claim
        .get("success")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let message = claim
        .get("msg")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string);
    let credit = claim
        .get("credit")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
        .or_else(|| {
            claim
                .get("grantsToday")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| item.get("points").and_then(Value::as_i64))
                        .sum::<i64>()
                })
                .filter(|points| *points > 0)
                .map(|points| format!("{points} 积分"))
        });
    let text = message.clone().unwrap_or_default();
    let outcome = match claim.get("outcome").and_then(Value::as_str) {
        Some("claimed") => proto::CheckinOutcome::Claimed,
        Some("done") => proto::CheckinOutcome::Done,
        Some("ineligible") => proto::CheckinOutcome::Ineligible,
        Some("inactive") => proto::CheckinOutcome::Inactive,
        Some("captcha") => proto::CheckinOutcome::Captcha,
        Some("failed") => proto::CheckinOutcome::Failed,
        _ if claim.get("alreadyCompleted").and_then(Value::as_bool) == Some(true) => {
            proto::CheckinOutcome::Done
        }
        _ if success => proto::CheckinOutcome::Claimed,
        _ if text.contains("未见") || text.contains("未能核对") => proto::CheckinOutcome::Inactive,
        _ => proto::CheckinOutcome::Failed,
    };
    proto::CheckinReport {
        outcome,
        credit,
        streak: None,
        message,
    }
}

// ─── 账号规范化 ────────────────────────────────────────────────

/// 把三种来源统一成一条可落库的账号。
///
/// ── 为什么 Desktop 不落凭证 ────────────────────────────────
/// 桌面端账号的凭证在客户端自己的文件里，落一份快照会让「客户端重新登录」后
/// 网关还拿着旧 token。所以只建一条带 `desktop: true` 标记的记录，转发时实时读。
fn normalize(input: proto::NormalizeInput) -> Result<proto::NormalizedAccount, GatewayError> {
    match input.source {
        proto::NormalizeSource::Desktop => {
            let summary = credentials::desktop_summary()
                .map_err(|reason| GatewayError::with_status(400, reason))?;
            let user_id = summary
                .get("userId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let name = if user_id.is_empty() {
                "桌面端登录账号".to_string()
            } else {
                format!("桌面端登录账号（{user_id}）")
            };
            // 不落 token：只留身份与展示字段（`desktop: true` 让转发路径实时读文件）
            let secret = json!({
                "desktop": true,
                "userId": user_id,
                "tokenTail": summary.get("tokenTail").cloned().unwrap_or(Value::Null),
                "expiresAt": summary.get("tokenExpiresAt").cloned().unwrap_or(Value::Null),
                "name": name,
                "officeIdentity": summary.get("officeIdentity"),
                "officeOrgName": summary.get("officeOrgName"),
                "officeOrgRole": summary.get("officeOrgRole"),
            });
            Ok(proto::NormalizedAccount {
                public: account_view(&secret, &name),
                secret,
                identity: credentials::DESKTOP_ACCOUNT_ID.to_string(),
                desktop: true,
            })
        }
        proto::NormalizeSource::Manual { payload } => {
            // 动态登录方式提交的形状是 `{methodIndex, inputs:{…}}`；旧入口把
            // 字段直接放在顶层，两种都要认
            let fields = payload
                .get("inputs")
                .filter(|value| value.is_object())
                .unwrap_or(&payload);
            // 「导入登录态 JSON」把整份 auth.json 当一段文本提交，优先按 JSON 解析
            if let Some(text) = fields
                .get("credentialJson")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
            {
                let parsed: Value = serde_json::from_str(text).map_err(|_| {
                    GatewayError::with_status(400, "登录态 JSON 不是合法 JSON，请粘贴 auth.json 的完整内容")
                })?;
                return from_payload(&parsed, input.name.as_deref());
            }
            from_payload(fields, input.name.as_deref())
        }
        proto::NormalizeSource::FileText { content, file_name } => {
            let parsed: Value = serde_json::from_str(&content).map_err(|_| {
                let label = file_name.unwrap_or_else(|| "凭证文件".to_string());
                GatewayError::with_status(
                    400,
                    format!("{label} 不是合法 JSON（请选择小浣熊客户端登录后生成的 auth.json）"),
                )
            })?;
            from_payload(&parsed, input.name.as_deref())
        }
        proto::NormalizeSource::FileBase64 { .. } => Err(GatewayError::with_status(
            400,
            "小浣熊不支持二进制凭证文件（请选择 auth.json 这类 JSON 文件）",
        )),
    }
}

/// 从一份 JSON 载荷里解析账号（手填与文件导入共用）。
///
/// 兼容两种形态：嵌套的 auth.json（`access_token` 那套）与用户直接粘的一串 JWT。
/// 载荷里的刷新令牌不再读取 —— 上游已无旧版刷新接口。
fn from_payload(
    payload: &Value,
    explicit_name: Option<&str>,
) -> Result<proto::NormalizedAccount, GatewayError> {
    // 直接粘 JWT：整串当一个 token 处理
    let raw_token = payload.as_str().map(str::trim).unwrap_or("");
    if !raw_token.is_empty() {
        return from_token(raw_token, explicit_name);
    }
    let pick = |keys: &[&str]| -> String {
        for key in keys {
            let value = payload
                .get(*key)
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if !value.is_empty() {
                return value.to_string();
            }
        }
        String::new()
    };
    let token = pick(&["token", "accessToken", "access_token", "auth_token"]);
    if token.is_empty() {
        return Err(GatewayError::with_status(
            400,
            "缺少 token（accessToken / access_token）",
        ));
    }
    from_token(&token, explicit_name).map(|mut account| {
        // office_* 三件套原样保留（展示都要它们）
        if let Some(object) = account.secret.as_object_mut() {
            for (target, keys) in [
                ("officeIdentity", &["officeIdentity", "office_identity"][..]),
                ("officeOrgName", &["officeOrgName", "office_org_name"][..]),
                ("officeOrgRole", &["officeOrgRole", "office_org_role"][..]),
            ] {
                for key in keys {
                    let value = payload
                        .get(*key)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or("");
                    if !value.is_empty() {
                        object.insert(target.to_string(), Value::String(value.to_string()));
                        break;
                    }
                }
            }
        }
        account.public = account_view(&account.secret, &pick(&["name", "nickname"]));
        account
    })
}

/// 从一枚 JWT 造账号（**必须**是有效 JWT：userId 与过期时刻都从它读）。
///
/// 刷新令牌不再落库：上游已无旧版刷新接口，残留的刷新令牌没有续期入口，
/// 落进 secret 只会让人误以为还能续期。
fn from_token(
    token: &str,
    explicit_name: Option<&str>,
) -> Result<proto::NormalizedAccount, GatewayError> {
    let token = jwt::strip_bearer(token);
    let Some(claims) = jwt::decode_jwt_claims(&token) else {
        return Err(GatewayError::with_status(400, "token 不是有效的 JWT"));
    };
    if jwt::is_iam_token(&token) {
        jwt::validate_iam_token(&token)?;
    }
    let user_id = {
        let extracted = jwt::extract_user_id(&claims);
        if extracted.is_empty() {
            "unknown".to_string()
        } else {
            extracted
        }
    };
    let mut secret = json!({
        "accessToken": token.clone(),
        "userId": user_id,
    });
    if let Some(expires_at) = jwt::jwt_expiry_ms(&token) {
        secret["expiresAt"] = Value::from(expires_at);
    }
    let display = jwt::display_name(&claims);
    let name = explicit_name
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| {
            if display.trim().is_empty() {
                None
            } else {
                Some(display)
            }
        })
        .unwrap_or_else(|| format!("账号 {user_id}"));
    secret["name"] = Value::String(name.clone());
    Ok(proto::NormalizedAccount {
        public: account_view(&secret, &name),
        secret,
        identity: format!("user-{user_id}"),
        desktop: false,
    })
}

#[cfg(test)]
mod login_tests {
    use agent2api_provider_protocol as proto;
    use serde_json::json;

    use super::{login, normalize};

    /// 一段未签名的 JWT：解码只看 payload，签名由上游校验
    fn jwt_with(claims: serde_json::Value) -> String {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use base64::Engine;
        let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap());
        format!("eyJhbGciOiJub25lIn0.{payload}.sig")
    }

    /// 四种登录方式都要申报，索引不重复，且只有一条本机读取
    #[test]
    fn methods_cover_the_declared_entries() {
        let methods = login::methods();
        let list = methods["methods"].as_array().expect("methods 必须是数组");
        let indices: Vec<u64> = list.iter().filter_map(|item| item["methodIndex"].as_u64()).collect();
        assert_eq!(indices, vec![0, 1, 2, 3]);
        let local: Vec<&serde_json::Value> = list.iter().filter(|item| item["localOnly"] == true).collect();
        assert_eq!(local.len(), 1);
        assert_eq!(local[0]["type"], json!("oauth"));
        // 网页登录必须是应用内窗口：自定义协议回调交给壳侧捕获
        assert_eq!(list[0]["embeddedOnly"], json!(true));
        assert_eq!(list[0]["desktopOnly"], json!(true));
    }

    /// 动态登录方式提交的是 `{methodIndex, inputs}`，令牌字段要能解析出来；
    /// 载荷里的刷新令牌不再落库（上游已无旧版刷新接口）
    #[test]
    fn manual_inputs_are_unwrapped() {
        let token = jwt_with(json!({ "sub": "user-1", "name": "测试账号", "exp": 4_102_444_800i64 }));
        let account = normalize(proto::NormalizeInput {
            provider: "raccoon".to_string(),
            source: proto::NormalizeSource::Manual {
                payload: json!({ "methodIndex": 1, "inputs": {
                    "accessToken": token,
                    "refreshToken": "refresh-1",
                    "officeIdentity": "personal",
                }}),
            },
            name: None,
            proxy: None,
        })
        .expect("应当归一成功");
        assert_eq!(account.secret["accessToken"], json!(token));
        assert_eq!(account.secret.get("refreshToken"), None);
        assert_eq!(account.secret["officeIdentity"], json!("personal"));
        assert_eq!(account.identity, "user-user-1");
    }

    /// 「导入登录态 JSON」把整份 auth.json 当文本提交，要按 JSON 解析，
    /// 而不是当成裸 JWT；刷新令牌同样不落库
    #[test]
    fn credential_json_is_parsed() {
        let token = jwt_with(json!({ "sub": "abc123", "name": "导入账号", "exp": 4_102_444_800i64 }));
        let raw = json!({ "access_token": token, "refresh_token": "r2", "office_identity": "org" });
        let account = normalize(proto::NormalizeInput {
            provider: "raccoon".to_string(),
            source: proto::NormalizeSource::Manual {
                payload: json!({ "methodIndex": 2, "inputs": { "credentialJson": raw.to_string() } }),
            },
            name: None,
            proxy: None,
        })
        .expect("应当归一成功");
        assert_eq!(account.secret["accessToken"], json!(token));
        assert_eq!(account.secret.get("refreshToken"), None);
        assert_eq!(account.secret["officeIdentity"], json!("org"));
    }

    /// 非法 JSON 必须报错，不能把它当令牌存下去
    #[test]
    fn invalid_credential_json_is_rejected() {
        let error = normalize(proto::NormalizeInput {
            provider: "raccoon".to_string(),
            source: proto::NormalizeSource::Manual {
                payload: json!({ "methodIndex": 2, "inputs": { "credentialJson": "{not-json" } }),
            },
            name: None,
            proxy: None,
        })
        .expect_err("非法 JSON 必须被拒绝");
        assert!(error.message.contains("登录态 JSON"));
    }

    /// 本机流程只有一次读取机会：拿到 Done 之后过期或取消都要变成失败
    #[test]
    fn desktop_flow_is_one_shot() {
        let start = login::start_desktop_flow(Err("没有本机登录态".to_string()));
        assert!(!start.flow.is_empty());
        assert!(start.url.is_empty());
        assert!(start.poll_interval_ms > 0);
        match login::poll(&start.flow) {
            proto::LoginPoll::Failed { message } => assert!(message.contains("没有本机登录态")),
            _ => panic!("应当返回失败"),
        }
        login::cancel(&start.flow);
        assert!(matches!(login::poll(&start.flow), proto::LoginPoll::Failed { .. }));
    }
}

#[cfg(test)]
mod checkin_report_tests {
    use super::*;

    #[test]
    fn explicit_outcome_and_credit_are_mapped() {
        let claimed = checkin_report_of(&json!({
            "outcome": "claimed",
            "credit": "30 积分",
            "msg": "今日积分 +30"
        }));
        assert!(matches!(claimed.outcome, proto::CheckinOutcome::Claimed));
        assert_eq!(claimed.credit.as_deref(), Some("30 积分"));

        let captcha = checkin_report_of(&json!({
            "outcome": "captcha",
            "msg": "需要人机验证"
        }));
        assert!(matches!(captcha.outcome, proto::CheckinOutcome::Captcha));

        let done = checkin_report_of(&json!({
            "outcome": "done",
            "alreadyCompleted": true,
            "grantsToday": [{ "points": 12 }]
        }));
        assert!(matches!(done.outcome, proto::CheckinOutcome::Done));
        assert_eq!(done.credit.as_deref(), Some("12 积分"));
    }
}
