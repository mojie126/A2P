use agent2api_provider_sdk::settings::{Field, Group, Schema};
use serde_json::{json, Value};

use super::claim;

fn translated(values: [&str; 6]) -> Value {
    json!(std::collections::BTreeMap::from_iter(
        ["zh-CN", "en", "ja", "ko", "pt-BR", "zh-Hant"].into_iter().zip(values),
    ))
}

pub fn group() -> Group { Group::new("ZCode") }

/// 「参与每日签到」开关的键名（`plugin.zcode.dailyCheckin`）。
///
/// 缺省（没有这一格）= 参与，与网关 `auto_checkin::daily_checkin_enabled`
/// 的读取口径一致，两个地区共用同一份设置
pub const SETTING_DAILY_CHECKIN: &str = "dailyCheckin";

/// 「使用 WARP 出口池」开关的键名（`plugin.zcode.warpEgress`）。
///
/// 关闭后网关不再为 ZCode 请求选择 WARP 出口，按账号页选择的代理方式发起；
/// 国内版与国际版共用这一份设置，缺省为开启
pub const SETTING_WARP_EGRESS: &str = "warpEgress";

pub fn schema() -> Schema {
    let mut checkin = Field::new(SETTING_DAILY_CHECKIN, translated([
        "参与每日签到", "Daily check-in", "毎日チェックイン", "매일 출석", "Check-in diário", "參與每日簽到",
    ]), "boolean", json!(true));
    checkin.description = translated([
        "关闭后不再自动领取每日赠送套餐，活动套餐仍可在活动福利里手动领取。国内版与国际版共用此开关。",
        "When off, daily gift plans are no longer claimed automatically; you can still claim offer plans manually. Shared by China and Global editions.",
        "オフにすると毎日の特典プランを自動受け取りしません。特典は特典一覧から手動で受け取れます。中国版と国際版で共有します。",
        "끄면 매일 증정 요금제를 자동으로 받지 않습니다. 혜택 목록에서 직접 받을 수 있습니다. 중국판과 국제판이 공유합니다.",
        "Quando desativado, os planos de brinde diários não são resgatados automaticamente; ainda é possível resgatá-los manualmente nas ofertas. Compartilhado pelas edições China e Global.",
        "關閉後不再自動領取每日贈送方案，活動方案仍可在活動福利裡手動領取。國內版與國際版共用此開關。",
    ]);
    let mut warp = Field::new(SETTING_WARP_EGRESS, translated([
        "使用 WARP 出口池", "Use WARP egress pool", "WARP 出口プールを使う", "WARP 출구 풀 사용", "Usar pool de saída WARP", "使用 WARP 出口池",
    ]), "boolean", json!(true));
    warp.description = translated([
        "关闭后 ZCode 请求不再使用 WARP 出口池，按账号页选择的代理方式发起（直连、系统代理或指定代理）。国内版与国际版共用此开关。",
        "When off, ZCode requests stop using the WARP egress pool and follow the proxy mode selected on the account page (direct, system proxy, or a specific proxy). Shared by China and Global editions.",
        "オフにすると ZCode のリクエストは WARP 出口プールを使わず、アカウント画面で選んだプロキシ方法（直接接続、システムプロキシ、指定プロキシ）で送信されます。中国版と国際版で共有します。",
        "끄면 ZCode 요청은 WARP 출구 풀을 사용하지 않고 계정 화면에서 선택한 프록시 방식(직접 연결, 시스템 프록시, 지정 프록시)으로 전송됩니다. 중국판과 국제판이 공유합니다.",
        "Quando desativado, as requisições do ZCode deixam de usar o pool de saída WARP e seguem o modo de proxy selecionado na página da conta (direto, proxy do sistema ou proxy específico). Compartilhado pelas edições China e Global.",
        "關閉後 ZCode 請求不再使用 WARP 出口池，按帳號頁選擇的代理方式發起（直連、系統代理或指定代理）。國內版與國際版共用此開關。",
    ]);
    let mut field = Field::new(claim::SETTING_APP_VERSION, translated([
        "客户端版本号", "Client version", "クライアントのバージョン", "클라이언트 버전", "Versão do cliente", "用戶端版本號",
    ]), "string", json!(claim::DEFAULT_APP_VERSION));
    field.trim = true;
    field.empty_is_default = true;
    field.max_length = Some(32);
    field.pattern = Some(r"\A[0-9][0-9A-Za-z._-]*\z".into());
    field.description = translated([
        "仅在官方客户端能看到活动、这里却没有时，填写官方客户端的实际版本。留空使用插件默认值，保存后刷新套餐。最多 32 个字符，以数字开头，只含字母、数字和 . _ -。",
        "Only change this if an offer appears in the official client but not here. Enter that client's actual version, or leave blank for the plugin default. Refresh plans after saving. Use up to 32 letters, digits, dots, underscores or hyphens, starting with a digit.",
        "公式クライアントに表示される特典がここにない場合のみ、その実際のバージョンを入力してください。空欄ではプラグインの既定値を使います。保存後にプランを更新してください。数字で始まる32文字以内の英数字と . _ - が使えます。",
        "공식 클라이언트에는 보이는 혜택이 여기에 없을 때만 실제 버전을 입력하세요. 비워 두면 플러그인 기본값을 사용합니다. 저장 후 요금제를 새로 고치세요. 숫자로 시작하는 최대 32자의 영문, 숫자 및 . _ - 를 사용할 수 있습니다.",
        "Altere apenas se uma oferta aparecer no cliente oficial, mas não aqui. Informe a versão real desse cliente ou deixe em branco para usar o padrão do plugin. Atualize os planos após salvar. Use até 32 letras, números, pontos, sublinhados ou hífens, começando por um número.",
        "僅在官方用戶端能看到活動、這裡卻沒有時，填寫官方用戶端的實際版本。留空使用外掛預設值，儲存後重新整理方案。最多 32 個字元，以數字開頭，只含字母、數字和 . _ -。",
    ]);
    let mut schema = Schema::new(translated([
        "活动与套餐", "Offers and plans", "特典とプラン", "혜택 및 요금제", "Ofertas e planos", "活動與方案",
    ]), vec![checkin, warp, field]);
    schema.storage_provider = Some(claim::APP_VERSION_SETTING_OWNER.into());
    schema.runtime_overrides = true;
    schema.description = translated([
        "签到开关、WARP 出口与活动查询使用；客户端版本号同时用于编码套餐与套餐池请求，低于 4.0.0 时按 4.0.0 发送。国内版与国际版共用这三项；环境变量 ZCODE_APP_VERSION 优先于手动设置。",
        "Used for check-in, WARP egress and offer discovery; the client version is used by both coding-plan and Start Plan requests, and values below 4.0.0 are sent as 4.0.0. All three settings are shared by China and Global editions; ZCODE_APP_VERSION overrides manual settings.",
        "チェックイン、WARP 出口、特典の検索に使います。クライアントのバージョンはコーディングプランと Start Plan の両方のリクエストに使われ、4.0.0 未満は 4.0.0 として送信されます。中国版と国際版でこれら三項目を共有し、環境変数 ZCODE_APP_VERSION が手動設定より優先されます。",
        "출석, WARP 출구, 혜택 조회에 사용되며 클라이언트 버전은 코딩 플랜과 Start Plan 요청 모두에 사용되고 4.0.0 미만은 4.0.0으로 전송됩니다. 중국판과 국제판이 세 항목을 공유하며 환경 변수 ZCODE_APP_VERSION이 수동 설정보다 우선합니다.",
        "Usados para check-in, saída WARP e descoberta de ofertas; a versão do cliente é usada nas requisições do plano de codificação e do Start Plan, e valores abaixo de 4.0.0 são enviados como 4.0.0. As três configurações são compartilhadas pelas edições China e Global; ZCODE_APP_VERSION tem prioridade sobre as configurações manuais.",
        "簽到開關、WARP 出口與活動查詢使用；用戶端版本號同時用於編碼方案與方案池請求，低於 4.0.0 時按 4.0.0 傳送。國內版與國際版共用這三項；環境變數 ZCODE_APP_VERSION 優先於手動設定。",
    ]);
    schema
}

pub fn overrides() -> Value {
    std::env::var("ZCODE_APP_VERSION").ok().map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty()).map(|value| json!({ claim::SETTING_APP_VERSION: {
            "source": "ZCODE_APP_VERSION", "value": value,
        } })).unwrap_or_else(|| json!({}))
}
