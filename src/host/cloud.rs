//! 宿主账号、设备凭证与云同步。HTTP 等待期间不持有全局状态锁。

use serde_json::{Value, json};

use super::http::{self, ApiFailure};
use super::{State, invalidate_cloud_work, random_cloud_id, render, save_cloud_state, update};
use crate::cloud::{self, BandSnapshot, CloudDocument, LocalState};

const GAME_SESSION: &str = "/games/cafestella/session";
const GAME_SAVES: &str = "/games/cafestella/saves";

pub(crate) enum BandRevisionConflict {
    NotCloudWrite,
    Retry(CloudRun),
    Exhausted,
}

fn verify_game(value: &Value) -> Result<(), ApiFailure> {
    if value.get("game").and_then(Value::as_str) != Some("cafestella")
        || value.get("gameProtocol").and_then(Value::as_u64) != Some(1)
    {
        return Err(ApiFailure::transport("云服务器未确认星光存档隔离协议"));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloudPhase {
    Unconfigured,
    Loading,
    SignedOut,
    Unbound,
    WaitingBinding,
    Idle,
    Syncing,
    Synced,
    Offline,
    Failed,
    Applying,
}

impl CloudPhase {
    pub fn wire(self) -> &'static str {
        match self {
            Self::Unconfigured => "unconfigured",
            Self::Loading => "loading",
            Self::SignedOut => "signed-out",
            Self::Unbound => "unbound",
            Self::WaitingBinding => "waiting-binding",
            Self::Idle => "idle",
            Self::Syncing => "syncing",
            Self::Synced => "synced",
            Self::Offline => "offline",
            Self::Failed => "failed",
            Self::Applying => "applying",
        }
    }
}

#[derive(Clone)]
pub struct DeviceAuthorization {
    challenge_id: String,
    claim_secret: String,
    device_id: String,
    account_id: String,
}

#[derive(Clone)]
pub struct RedeemedCredential {
    account_id: String,
    device_id: String,
    credential: String,
    response: Value,
}

fn required_string(value: &Value, key: &str) -> Result<String, ApiFailure> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| ApiFailure::transport("云服务返回的设备授权数据不完整"))
}

fn parse_authorization(
    value: &Value,
    device_id: String,
    account_id: String,
) -> Result<(DeviceAuthorization, String, String), ApiFailure> {
    let authorization = DeviceAuthorization {
        challenge_id: required_string(value, "challengeId")?,
        claim_secret: required_string(value, "claimSecret")?,
        device_id,
        account_id,
    };
    let command = required_string(value, "command")?;
    let expires = required_string(value, "expiresAt")?;
    if command.contains(&authorization.claim_secret)
        || expires.contains(&authorization.claim_secret)
    {
        return Err(ApiFailure::transport("云服务返回的授权命令不安全"));
    }
    Ok((authorization, command, expires))
}

#[derive(Clone)]
pub enum BandOperation {
    List { session: u64 },
    DeferredList { session: u64, account: String, ticket: u64 },
    Put { run: CloudRun, band: BandSnapshot },
}

#[derive(Clone)]
pub struct CloudRun {
    pub generation: u64,
    pub session: u64,
    pub account_id: String,
    pub account_name: String,
}

impl CloudRun {
    fn same_owner(&self, other: &Self) -> bool {
        self.generation == other.generation
            && self.session == other.session
            && self.account_id == other.account_id
    }
}

fn fail(generation: u64, phase: CloudPhase, message: impl Into<String>) {
    update(|state| {
        if state.cloud_generation != generation {
            return;
        }
        state.cloud_phase = phase;
        state.cloud_detail = message.into();
        state.cloud_running = false;
    });
    render();
    if update(|state| state.cloud_deferred_sync.is_some()) {
        super::schedule_deferred_cloud_sync();
    }
}

fn live(state: &State, run: &CloudRun) -> bool {
    state.cloud_generation == run.generation
        && state.cloud_running
        && state.cloud_persisted.account_id == run.account_id
}
pub(crate) fn live_for_ui(state: &State, run: &CloudRun) -> bool {
    state.cloud_generation == run.generation
        && state.session == run.session
        && state.cloud_persisted.account_id == run.account_id
}

fn write_identity_matches(run: &CloudRun, generation: u64, session: u64, account: &str, active: bool) -> bool {
    active && run.generation == generation && run.session == session && run.account_id == account
}

pub(crate) fn band_write_live(state: &State, run: &CloudRun) -> bool {
    write_identity_matches(run, state.cloud_generation, state.session, &state.cloud_persisted.account_id,
        state.cloud_running && state.cloud_bound && !state.cloud_persisted.credential.is_empty()
            && state.cloud_persisted.device_rotation_account.is_none()
            && state.cloud_pending.as_ref().is_some_and(|pending| pending.owner.same_owner(run)))
}

pub(crate) async fn verify_band_write(run: &CloudRun) -> Result<(), ApiFailure> {
    if !update(|state| band_write_live(state, run)) {
        return Err(ApiFailure::transport("手环写入任务已失效"));
    }
    if let Err(error) = verify_current_account(run).await {
        fail(run.generation, CloudPhase::Failed, "无法核实账号，手环写入已取消");
        return Err(error);
    }
    if !update(|state| band_write_live(state, run)) {
        return Err(ApiFailure::transport("手环写入任务已失效"));
    }
    Ok(())
}

pub(crate) fn band_revision_mismatch(session: u64) -> BandRevisionConflict {
    let result = update(|state| {
        let Some(run) = state.cloud_put_run.clone() else {
            return BandRevisionConflict::NotCloudWrite;
        };
        if state.save_put_session != Some(session)
            || !band_write_live(state, &run)
            || run.session != session
        {
            return BandRevisionConflict::NotCloudWrite;
        }

        state.save_put_session = None;
        state.cloud_put_run = None;
        state.saves_busy = false;
        state.cloud_pending = None;
        state
            .band_queue
            .retain(|operation| !matches!(operation, BandOperation::Put { .. }));

        if !cloud::take_sync_conflict_retry(&mut state.cloud_conflict_retries) {
            state.cloud_reread = None;
            state.cloud_phase = CloudPhase::Failed;
            state.cloud_detail = "手环存档持续变化，云端数据已保存；请手动同步重试".into();
            state.cloud_running = false;
            BandRevisionConflict::Exhausted
        } else {
            state.cloud_reread = Some(run.clone());
            state.cloud_phase = CloudPhase::Syncing;
            state.cloud_detail = "手环存档已发生变化，正在读取最新进度并重新合并…".into();
            BandRevisionConflict::Retry(run)
        }
    });
    render();
    result
}

fn revoke_credential(run: &CloudRun, credential: &str) {
    let changed = update(|state| {
        if !live(state, run) || state.cloud_persisted.credential != credential {
            return false;
        }
        state.cloud_persisted.credential.clear();
        state.cloud_bound = false;
        state.cloud_qq.clear();
        invalidate_cloud_work(state);
        true
    });
    if changed && save_cloud_state().is_err() {
        tracing::warn!("cloud credential revocation could not be persisted");
    }
}

fn select_account(persisted: &mut super::CloudPersisted, account_id: &str) -> bool {
    if persisted.account_id == account_id {
        return false;
    }
    if !persisted.account_id.is_empty() {
        persisted.account_migration_pending = true;
    }
    persisted.account_id = account_id.to_string();
    persisted.credential.clear();
    persisted.device_id.clear();
    persisted.device_rotation_account = None;
    persisted.local = LocalState::default();
    true
}

fn select_account_transactionally(
    persisted: &super::CloudPersisted,
    account_id: &str,
    persist: impl FnOnce(&super::CloudPersisted) -> Result<(), String>,
) -> Result<super::CloudPersisted, String> {
    let mut next = persisted.clone();
    select_account(&mut next, account_id);
    persist(&next)?;
    Ok(next)
}

async fn verify_current_account(run: &CloudRun) -> Result<(), ApiFailure> {
    if !update(|state| live(state, run) && state.cloud_persisted.account_id == run.account_id) {
        return Err(ApiFailure::transport("云任务已失效"));
    }
    let profile = astrobox_ng_wit::astrobox::psys_host_v4::account::get_current()
        .await
        .map_err(|_| ApiFailure::transport("无法核实 AstroBox 账号"))?;
    let current = profile.filter(|p| !p.id.is_empty());
    if current.as_ref().is_some_and(|p| p.id == run.account_id) {
        if update(|state| live(state, run) && state.cloud_persisted.account_id == run.account_id) {
            return Ok(());
        }
        return Err(ApiFailure::transport("云任务已失效"));
    }
    let changed = update(|state| {
        if !live(state, run) {
            return false;
        }
        state.cloud_generation = state.cloud_generation.wrapping_add(1);
        state.cloud_running = false;
        state.cloud_authorization = None;
        state.cloud_redeemed = None;
        state.cloud_device_rotation = None;
        state.cloud_code.clear();
        state.cloud_expires_at.clear();
        state.cloud_bound = false;
        state.cloud_qq.clear();
        invalidate_cloud_work(state);
        match current {
            Some(profile) => {
                let persisted = match select_account_transactionally(
                    &state.cloud_persisted,
                    &profile.id,
                    |next| {
                        let text = serde_json::to_string(next).map_err(|error| error.to_string())?;
                        super::replace_cloud_state(&text)
                    },
                ) {
                    Ok(persisted) => persisted,
                    Err(error) => {
                        tracing::warn!(%error, "cloud account change could not be persisted");
                        state.account_auth = "error".into();
                        state.cloud_phase = CloudPhase::Failed;
                        state.cloud_detail = "账号已变化，但新账号状态保存失败；请重试读取账号".into();
                        return true;
                    }
                };
                state.cloud_persisted = persisted;
                state.cloud_account_name = profile.name;
                state.account_auth = "authorized".into();
                state.cloud_phase = CloudPhase::Unbound;
                state.cloud_detail = "AstroBox 账号已切换，请重新授权".into();
            }
            None => {
                state.account_auth = "denied".into();
                state.cloud_account_name.clear();
                state.cloud_phase = CloudPhase::SignedOut;
                state.cloud_detail = "请先在 AstroBox 中登录账号".into();
            }
        }
        true
    });
    if changed {
        render();
    }
    Err(ApiFailure::transport("AstroBox 账号已变化，云任务已取消"))
}

async fn ensure_login(run: &CloudRun) -> Result<String, ApiFailure> {
    verify_current_account(run).await?;
    if update(|state| state.cloud_device_rotation.is_some() || state.cloud_persisted.device_rotation_account.is_some()) {
        return Err(ApiFailure::transport("设备标识尚未保存，请先重新生成授权命令"));
    }
    if !update(|state| live(state, run)) {
        return Err(ApiFailure::transport("云任务已失效"));
    }
    let (server, saved) =
        update(|state| (state.cloud_server.clone(), state.cloud_persisted.clone()));
    if !saved.credential.is_empty() {
        if save_cloud_state().is_err() {
            return Err(ApiFailure::transport("无法保存设备凭证，请稍后重试"));
        }
        let credential = saved.credential;
        match http::request(&server, "GET", GAME_SESSION, Some(&credential), None).await {
            Ok(value) => {
                verify_current_account(run).await?;
                verify_game(&value)?;
                apply_account(run, &value);
                return Ok(credential);
            }
            Err(error) if error.status == 401 => {
                revoke_credential(run, &credential);
            }
            Err(error) => return Err(error),
        }
    }
    Err(ApiFailure::transport(
        "请生成授权命令，在 QQ 群发送后点击检查绑定",
    ))
}

fn apply_account(run: &CloudRun, response: &Value) {
    update(|state| {
        if !live(state, run) {
            return;
        }
        let account = response.get("account");
        state.cloud_bound = account
            .and_then(|value| value.get("bound"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        state.cloud_qq = account
            .and_then(|value| value.get("qqMasked"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        state.cloud_phase = if state.cloud_bound {
            CloudPhase::Idle
        } else {
            CloudPhase::Unbound
        };
        state.cloud_detail = if state.cloud_bound {
            "QQ 已绑定，连接手环后自动同步".into()
        } else {
            "请生成绑定码，到指定 QQ 群发送".into()
        };
    });
    render();
    if update(|state| state.cloud_deferred_sync.is_some()) {
        super::schedule_deferred_cloud_sync();
    }
}

pub async fn load_account() {
    let Some(generation) = update(|state| {
        if state.cloud_redeem_gate.busy() { return None; }
        state.cloud_generation = state.cloud_generation.wrapping_add(1);
        invalidate_cloud_work(state);
        state.cloud_running = true;
        state.cloud_phase = CloudPhase::Loading;
        state.account_auth = "authorizing".into();
        state.cloud_detail = "正在读取 AstroBox 公开账号资料…".into();
        Some(state.cloud_generation)
    }) else { return; };
    render();
    if update(|state| state.cloud_server.is_empty()) {
        update(|state| { if state.cloud_generation == generation { state.account_auth = "error".into(); } });
        fail(
            generation,
            CloudPhase::Unconfigured,
            "请先在 packs/cloud-config.json 配置 HTTPS 云服务器地址",
        );
        return;
    }
    match astrobox_ng_wit::astrobox::psys_host_v4::account::get_current().await {
        Ok(Some(profile)) if !profile.id.is_empty() => {
            if update(|state| state.cloud_generation != generation) { return; }
            let run = CloudRun {
                generation,
                session: 0,
                account_id: profile.id,
                account_name: profile.name,
            };
            let selected = update(|state| {
                if state.cloud_generation != generation {
                    return false;
                }
                if state.cloud_persisted.account_id != run.account_id {
                    let persisted = select_account_transactionally(
                        &state.cloud_persisted,
                        &run.account_id,
                        |next| {
                            let text = serde_json::to_string(next).map_err(|error| error.to_string())?;
                            super::replace_cloud_state(&text)
                        },
                    );
                    let Ok(persisted) = persisted else {
                        invalidate_cloud_work(state);
                        state.cloud_running = false;
                        state.account_auth = "error".into();
                        state.cloud_phase = CloudPhase::Failed;
                        state.cloud_detail = "无法保存新账号状态；原账号授权仍保留，请重试".into();
                        return false;
                    };
                    state.cloud_persisted = persisted;
                    state.cloud_authorization = None;
                    state.cloud_redeemed = None;
                    state.cloud_device_rotation = None;
                    state.cloud_code.clear();
                    state.cloud_expires_at.clear();
                    state.cloud_bound = false;
                    state.cloud_qq.clear();
                }
                state.cloud_account_name = run.account_name.clone();
                state.account_auth = "authorized".into();
                true
            });
            if !selected {
                render();
                return;
            }
            match ensure_login(&run).await {
                Ok(_) => fail(
                    generation,
                    if update(|state| state.cloud_bound) {
                        CloudPhase::Idle
                    } else {
                        CloudPhase::Unbound
                    },
                    "",
                ),
                Err(error) if update(|state| state.cloud_persisted.credential.is_empty() || state.cloud_persisted.device_rotation_account.is_some()) => {
                    fail(generation, CloudPhase::Unbound, error.message)
                }
                Err(error) => fail(generation, CloudPhase::Offline, error.message),
            }
        }
        Ok(_) => {
            update(|state| {
                if state.cloud_generation != generation {
                    return;
                }
                invalidate_cloud_work(state);
                state.cloud_authorization = None;
                state.cloud_redeemed = None;
                state.cloud_device_rotation = None;
                state.cloud_code.clear();
                state.cloud_expires_at.clear();
                state.cloud_bound = false;
                state.cloud_qq.clear();
                state.cloud_pending = None;
                state.cloud_reread = None;
                state.cloud_account_name.clear();
                state.account_auth = "denied".into();
            });
            fail(
                generation,
                CloudPhase::SignedOut,
                "请先在 AstroBox 中登录账号",
            );
        }
        Err(error) => {
            update(|state| { if state.cloud_generation == generation { state.account_auth = "error".into(); } });
            fail(generation, CloudPhase::Failed, format!("无法读取 AstroBox 账号：{error}"));
        },
    }
}

pub async fn restore_if_authorized() {
    let restore = update(|state| !state.cloud_persisted.account_id.is_empty()
        && (!state.cloud_persisted.credential.is_empty() || state.cloud_persisted.device_rotation_account.is_some()));
    if restore {
        load_account().await;
    } else {
        update(|state| {
            state.account_auth = "idle".into();
            state.cloud_phase = CloudPhase::SignedOut;
            state.cloud_detail = "授权 AstroBox 账号后，绑定一个 QQ 作为主账号".into();
        });
        render();
    }
}

pub fn forget_local_account() {
    let result = update(|state| {
        if state.cloud_redeem_gate.busy() {
            state.cloud_detail = "正在领取设备凭证，请稍后再忘记授权".into();
            return false;
        }
        let next = super::CloudPersisted {
            local: state.cloud_persisted.local.clone(),
            account_migration_pending: state.cloud_persisted.account_migration_pending
                || !state.cloud_persisted.account_id.is_empty(),
            ..Default::default()
        };
        let saved = serde_json::to_string(&next).map_err(|error| error.to_string())
            .and_then(|text| super::replace_cloud_state(&text));
        if saved.is_err() {
            state.cloud_detail = "无法保存授权清除结果，请重试；本机授权未清除".into();
            return false;
        }
        state.cloud_generation = state.cloud_generation.wrapping_add(1);
        state.cloud_persisted = next;
        state.account_auth = "idle".into();
        state.cloud_running = false;
        state.cloud_authorization = None;
        state.cloud_redeemed = None;
        state.cloud_device_rotation = None;
        invalidate_cloud_work(state);
        state.cloud_bound = false;
        state.cloud_qq.clear();
        state.cloud_account_name.clear();
        state.cloud_code.clear();
        state.cloud_expires_at.clear();
        state.cloud_phase = CloudPhase::SignedOut;
        state.cloud_detail = "已忘记本机授权；云端账号和存档没有被删除".into();
        true
    });
    if !result { tracing::warn!("local cloud authorization was not forgotten"); }
    render();
}

async fn complete_device_rotation(run: &CloudRun) -> Result<bool, ApiFailure> {
    verify_current_account(run).await?;
    if update(|state| state.cloud_persisted.device_rotation_account.as_deref().is_some_and(|account| account != run.account_id)) {
        return Err(ApiFailure::transport("设备轮换账号不匹配，云操作已停止"));
    }
    let rotation = update(|state| {
        if !live(state, run) { return None; }
        if state.cloud_persisted.device_rotation_account.is_some() && state.cloud_persisted.device_rotation_account.as_deref() != Some(run.account_id.as_str()) { return None; }
        if state.cloud_device_rotation.is_none() && state.cloud_persisted.device_rotation_account.is_some() {
            state.cloud_device_rotation = Some((run.account_id.clone(), String::new()));
        }
        let (account, device) = state.cloud_device_rotation.as_ref()?;
        if account != &run.account_id { return None; }
        let device = device.clone();
        Some(device)
    });
    let Some(mut device) = rotation else { return Ok(false); };
    if device.is_empty() {
        device = random_cloud_id()?;
        let staged = update(|state| {
            if !live(state, run) { return false; }
            let old_device = state.cloud_persisted.device_id.clone();
            let Some((account, id)) = state.cloud_device_rotation.as_mut() else { return false; };
            if account != &run.account_id || !id.is_empty() || device == old_device { return false; }
            *id = device.clone();
            true
        });
        if !staged { return Err(ApiFailure::transport("无法生成新设备标识，请重试")); }
    }
    let previous = update(|state| {
        if !live(state, run) || state.cloud_device_rotation.as_ref().is_none_or(|(account, id)| account != &run.account_id || id != &device) { return None; }
        let previous = (state.cloud_persisted.device_id.clone(), state.cloud_persisted.credential.clone(), state.cloud_persisted.device_rotation_account.clone());
        state.cloud_persisted.device_id = device.clone();
        state.cloud_persisted.credential.clear();
        state.cloud_persisted.device_rotation_account = None;
        Some(previous)
    });
    let Some((previous_device, previous_credential, previous_rotation_account)) = previous else { return Err(ApiFailure::transport("云任务已失效")); };
    if save_cloud_state().is_err() {
        update(|state| {
            if state.cloud_persisted.account_id == run.account_id && state.cloud_device_rotation.as_ref().is_some_and(|(account, id)| account == &run.account_id && id == &device) && state.cloud_persisted.device_id == device {
                state.cloud_persisted.device_id = previous_device;
                state.cloud_persisted.credential = previous_credential;
                state.cloud_persisted.device_rotation_account = previous_rotation_account;
            }
        });
        return Err(ApiFailure::transport("新设备标识保存失败，请再次操作重试"));
    }
    let committed = update(|state| {
        if !live(state, run) || state.cloud_device_rotation.as_ref().is_none_or(|(account, id)| account != &run.account_id || id != &device) { return false; }
        state.cloud_device_rotation = None;
        state.cloud_bound = false;
        state.cloud_qq.clear();
        true
    });
    if !committed { return Err(ApiFailure::transport("云任务已失效")); }
    Ok(true)
}

pub async fn binding_code() {
    let Some((generation, account_id, account_name)) = update(|state| {
        if state.account_auth != "authorized" {
            state.cloud_detail = "请先授权 AstroBox 账号".into();
            return None;
        }
        if state.cloud_redeem_gate.busy() { return None; }
        state.cloud_generation = state.cloud_generation.wrapping_add(1);
        state.cloud_running = true;
        state.cloud_phase = CloudPhase::Loading;
        state.cloud_detail = "正在生成一次性绑定码…".into();
        Some((
            state.cloud_generation,
            state.cloud_persisted.account_id.clone(),
            state.cloud_account_name.clone(),
        ))
    }) else { return; };
    let run = CloudRun {
        generation,
        session: 0,
        account_id,
        account_name,
    };
    render();
    if update(|state| state.cloud_redeemed.is_some()) {
        finish_redeemed(&run).await;
        return;
    }
    if update(|state| state.cloud_authorization.is_some() && state.cloud_persisted.device_rotation_account.as_deref() == Some(run.account_id.as_str()) && state.cloud_device_rotation.is_none()) {
        fail(generation, CloudPhase::WaitingBinding, "上次领取结果未确认，请检查绑定并恢复设备授权");
        return;
    }
    let result = async {
        if complete_device_rotation(&run).await? {
            return Err(ApiFailure::transport("设备标识已更新，请再次生成命令并在 QQ 群再次审批"));
        }
        if run.account_id.is_empty() {
            return Err(ApiFailure::transport("请先读取 AstroBox 账号"));
        }
        let (server, saved_device) = update(|state| {
            (
                state.cloud_server.clone(),
                state.cloud_persisted.device_id.clone(),
            )
        });
        let device_id = if saved_device.is_empty() {
            random_cloud_id()?
        } else {
            saved_device
        };
        let value = http::request(
            &server,
            "POST",
            "/account/device-authorization",
            None,
            Some(json!({
                "accountId": run.account_id, "accountName": run.account_name, "deviceId": device_id,
            })),
        )
        .await?;
        verify_current_account(&run).await?;
        parse_authorization(&value, device_id, run.account_id.clone())
    }
    .await;
    match result {
        Ok((authorization, command, expires)) => {
            update(|state| {
                if !live(state, &run) {
                    return;
                }
                if state.cloud_redeemed.is_some() {
                    state.cloud_phase = CloudPhase::WaitingBinding;
                    state.cloud_detail = "设备授权已领取，请点击检查绑定完成保存".into();
                    state.cloud_running = false;
                    return;
                }
                state.cloud_authorization = Some(authorization);
                state.cloud_phase = CloudPhase::WaitingBinding;
                state.cloud_code = command;
                state.cloud_expires_at = expires;
                state.cloud_detail = "到指定 QQ 群发送命令，再点击检查绑定领取设备授权".into();
                state.cloud_running = false;
            });
        }
        Err(error) => fail(generation, CloudPhase::Unbound, error.message),
    }
    render();
}

fn redeemed_for_account(value: &Option<RedeemedCredential>, account_id: &str) -> bool {
    value.as_ref().is_some_and(|r| r.account_id == account_id)
}

async fn finish_redeemed(run: &CloudRun) {
    if let Err(error) = verify_current_account(run).await {
        fail(run.generation, CloudPhase::WaitingBinding, format!("设备授权已领取，请检查账号后再次刷新：{}", error.message));
        return;
    }
    let redeemed = update(|state| {
        if !live(state, run) { return None; }
        let redeemed = state.cloud_redeemed.as_ref()?;
        if redeemed.account_id != run.account_id { return None; }
        let redeemed = redeemed.clone();
        state.cloud_persisted.device_id = redeemed.device_id.clone();
        state.cloud_persisted.credential = redeemed.credential.clone();
        state.cloud_persisted.device_rotation_account = None;
        state.cloud_authorization = None;
        state.cloud_code.clear();
        state.cloud_expires_at.clear();
        Some(redeemed)
    });
    let Some(redeemed) = redeemed else { return; };
    if save_cloud_state().is_err() {
        update(|state| {
            if live(state, run) { state.cloud_persisted.device_rotation_account = Some(run.account_id.clone()); }
        });
        fail(run.generation, CloudPhase::WaitingBinding, "设备授权已领取，保存失败，请再次检查绑定重试");
        return;
    }
    update(|state| { if live(state, run) { state.cloud_redeemed = None; } });
    apply_account(run, &redeemed.response);
    update(|state| { if live(state, run) { state.cloud_running = false; } });
    render();
}

pub async fn session() {
    let Some((generation, account_id, account_name)) = update(|state| {
        if state.account_auth != "authorized" { return None; }
        if state.cloud_redeem_gate.busy() { return None; }
        state.cloud_generation = state.cloud_generation.wrapping_add(1);
        state.cloud_running = true;
        Some((
            state.cloud_generation,
            state.cloud_persisted.account_id.clone(),
            state.cloud_account_name.clone(),
        ))
    }) else { return; };
    let run = CloudRun {
        generation,
        session: 0,
        account_id,
        account_name,
    };
    if let Err(error) = verify_current_account(&run).await {
        fail(generation, CloudPhase::Failed, error.message);
        return;
    }
    if update(|state| redeemed_for_account(&state.cloud_redeemed, &run.account_id)) {
        finish_redeemed(&run).await;
        return;
    }
    match complete_device_rotation(&run).await {
        Ok(true) => {
            fail(generation, CloudPhase::Unbound, "设备标识已更新，请重新生成命令并在 QQ 群再次审批");
            return;
        }
        Ok(false) => {}
        Err(error) => { fail(generation, CloudPhase::Unbound, error.message); return; }
    }
    let authorization = update(|state| state.cloud_authorization.clone());
    if let Some(authorization) = authorization.filter(|a| a.account_id == run.account_id) {
        let identity = cloud::RedeemIdentity { generation, account: run.account_id.clone(), challenge: authorization.challenge_id.clone(), device: authorization.device_id.clone() };
        let prepared = update(|state| {
            if !live(state, &run) || state.cloud_authorization.as_ref().is_none_or(|a| a.challenge_id != identity.challenge || a.account_id != identity.account || a.device_id != identity.device) || !state.cloud_redeem_gate.begin(identity.clone()) { return false; }
            state.cloud_persisted.device_rotation_account = Some(run.account_id.clone());
            true
        });
        if !prepared { return; }
        let guard_identity = identity.clone();
        let _guard = cloud::RedeemGuard::new(move || {
            let released = update(|state| {
                if state.cloud_redeem_gate.matches(&guard_identity) {
                    state.cloud_redeem_gate.finish(&guard_identity);
                    if state.cloud_generation == guard_identity.generation && state.cloud_running {
                        state.cloud_running = false;
                        state.cloud_phase = CloudPhase::WaitingBinding;
                        state.cloud_detail = "领取已中断，请检查绑定以恢复授权".into();
                    }
                    true
                } else {
                    false
                }
            });
            if released { super::schedule_deferred_cloud_sync(); }
        });
        if save_cloud_state().is_err() {
            fail(generation, CloudPhase::WaitingBinding, "无法保存授权恢复标记，未发送领取请求；请重试");
            return;
        }
        if !update(|state| live(state, &run) && state.cloud_redeem_gate.matches(&identity) && state.cloud_authorization.as_ref().is_some_and(|a| a.challenge_id == identity.challenge && a.device_id == identity.device && a.account_id == identity.account)) {
            return;
        }
        let server = update(|state| state.cloud_server.clone());
        let result = http::request(&server, "POST", "/account/device-authorization/redeem", None,
            Some(json!({ "challengeId": authorization.challenge_id, "claimSecret": authorization.claim_secret }))).await;
        let valid = update(|state| live(state, &run) && state.cloud_redeem_gate.matches(&identity) && state.cloud_authorization.as_ref().is_some_and(|a| a.challenge_id == identity.challenge && a.device_id == identity.device && a.account_id == identity.account));
        if !valid {
            return;
        }
        match result {
            Ok(value) => {
                let credential = value.get("credential").and_then(Value::as_str).filter(|s| s.len() >= 32).map(str::to_owned);
                if let Some(credential) = credential.filter(|_| value.get("account").is_some_and(Value::is_object)) {
                    let stored = update(|state| {
                        if !live(state, &run) || !state.cloud_redeem_gate.matches(&identity) || state.cloud_authorization.as_ref().is_none_or(|a| a.challenge_id != identity.challenge || a.device_id != identity.device || a.account_id != identity.account) || state.cloud_redeemed.is_some() { return false; }
                        state.cloud_redeemed = Some(RedeemedCredential {
                            account_id: authorization.account_id,
                            device_id: authorization.device_id,
                            credential,
                            response: value,
                        });
                        if state.cloud_authorization.as_ref().is_some_and(|a| a.challenge_id == authorization.challenge_id) {
                            state.cloud_authorization = None;
                        }
                        true
                    });
                    if stored { finish_redeemed(&run).await; }
                } else {
                    fail(generation, CloudPhase::WaitingBinding, "云服务返回的设备凭证无效，请重试");
                }
            }
            Err(error) if cloud::legacy_device_conflict(error.status, &error.code) => {
                if let Err(error) = verify_current_account(&run).await {
                    fail(generation, CloudPhase::WaitingBinding, error.message);
                    return;
                }
                let matches = update(|state| live(state, &run) && state.cloud_authorization.as_ref().is_some_and(|a| a.challenge_id == authorization.challenge_id && a.account_id == run.account_id));
                if !matches { return; }
                let staged = update(|state| {
                    if !live(state, &run) || state.cloud_authorization.as_ref().is_none_or(|a| a.challenge_id != authorization.challenge_id || a.account_id != run.account_id) { return false; }
                    state.cloud_device_rotation = Some((run.account_id.clone(), String::new()));
                    state.cloud_authorization = None;
                    state.cloud_code.clear();
                    state.cloud_expires_at.clear();
                    true
                });
                if !staged { return; }
                match complete_device_rotation(&run).await {
                    Ok(true) => fail(generation, CloudPhase::Unbound, "设备标识已更新，请重新生成命令并在 QQ 群再次审批"),
                    Ok(false) => {},
                    Err(error) => fail(generation, CloudPhase::Unbound, error.message),
                }
            }
            Err(error) if error.status == 409 && error.code == "authorization_pending" => {
                let cleared = update(|state| {
                    if !live(state, &run) { return false; }
                    state.cloud_persisted.device_rotation_account = None;
                    true
                });
                if cleared && save_cloud_state().is_err() {
                    update(|state| { if live(state, &run) { state.cloud_persisted.device_rotation_account = Some(run.account_id.clone()); } });
                    fail(generation, CloudPhase::WaitingBinding, "等待审批，保存恢复状态失败，请重试");
                    return;
                }
                fail(
                    generation,
                    CloudPhase::WaitingBinding,
                    "等待 QQ 群授权，请发送命令后再次检查绑定",
                );
            }
            Err(_) => fail(
                generation,
                CloudPhase::WaitingBinding,
                "领取设备授权失败，请重试或重新生成命令",
            ),
        }
    } else {
        match ensure_login(&run).await {
            Ok(_) => {
                if save_cloud_state().is_err() {
                    fail(
                        generation,
                        CloudPhase::Failed,
                        "无法保存设备凭证，请刷新账号状态重试",
                    );
                } else {
                    update(|state| {
                        if live(state, &run) {
                            state.cloud_running = false;
                        }
                    });
                }
            }
            Err(error) if update(|state| state.cloud_persisted.credential.is_empty()) => {
                fail(generation, CloudPhase::Unbound, error.message)
            }
            Err(error) => fail(generation, CloudPhase::Offline, error.message),
        }
    }
    render();
}

/// 每次网络往返后先读取最新本机，再决定合并/写回；旧任务不会越过此屏障。
pub async fn band_ready(run: CloudRun, band: BandSnapshot) {
    if let Err(error) = verify_current_account(&run).await {
        fail(run.generation, CloudPhase::Failed, error.message);
        return;
    }
    if update(|state| live(state, &run) && state.cloud_persisted.account_migration_pending) {
        fail(
            run.generation,
            CloudPhase::Idle,
            "账号已切换；请先确认是否将当前手环存档迁入新账号",
        );
        return;
    }
    if update(|state| {
        state.cloud_pending.is_none()
            && state.cloud_phase != CloudPhase::Applying
            && state.cloud_phase != CloudPhase::Syncing
    }) {
        let result = async {
            ensure_login(&run).await?;
            if !update(|state| {
                live(state, &run) && state.session == run.session && state.cloud_bound
            }) {
                return Err(ApiFailure::transport("账号或手环连接已变化，云同步已取消"));
            }
            update(|state| {
                state.cloud_phase = CloudPhase::Syncing;
                state.cloud_reread = Some(run.clone());
            });
            super::request_band_operation(BandOperation::List {
                session: run.session,
            })
            .await;
            Ok(())
        }
        .await;
        if let Err(error) = result {
            let phase = if update(|state| state.cloud_persisted.credential.is_empty()) {
                CloudPhase::Unbound
            } else {
                CloudPhase::Failed
            };
            fail(run.generation, phase, error.message);
        }
        return;
    }
    if update(|state| state.cloud_pending.is_some()) {
        let pending = update(|state| state.cloud_pending.clone());
        let Some(pending) = pending else { return; };
        if !pending.owner.same_owner(&run) {
            update(|state| {
                super::discard_cloud_write(state);
                state.cloud_reread = Some(run.clone());
                state.cloud_phase = CloudPhase::Syncing;
                state.cloud_detail = "同步任务已更新，正在重新核对手环存档…".into();
            });
            super::request_band_operation(BandOperation::List {
                session: run.session,
            })
            .await;
            return;
        }

        if cloud::band_contents_match(&pending.band, &band) {
            let local = cloud::accepted(&pending.local, &pending.merged);
            let detail = if pending.merged.conflicts > 0 {
                format!(
                    "云端与手环已同步；保留了 {} 份冲突副本",
                    pending.merged.conflicts
                )
            } else {
                "云端与手环已同步".into()
            };
            update(|state| {
                if state.cloud_pending.as_ref().is_some_and(|current| current.owner.same_owner(&run)) {
                    state.cloud_pending = None;
                    state.cloud_reread = None;
                    state.cloud_put_run = None;
                    state.save_put_session = None;
                }
            });
            super::persist_cloud_success(run, local, detail);
            return;
        }

        update(|state| {
            state.cloud_pending = None;
            state.cloud_put_run = None;
            state.save_put_session = None;
            state.band_queue.retain(|operation| !matches!(operation, BandOperation::Put { .. }));
            state.cloud_reread = Some(run.clone());
            state.cloud_phase = CloudPhase::Syncing;
            state.cloud_detail = "检测到新的本机进度，正在重新合并…".into();
        });
    }
    let result = async {
        let (server, credential) = update(|state| {
            (
                state.cloud_server.clone(),
                state.cloud_persisted.credential.clone(),
            )
        });
        if credential.is_empty() {
            return Err(ApiFailure::transport("设备凭证缺失，请重新登录"));
        }
        let local = update(|state| state.cloud_persisted.local.clone());
        let latest = match http::request(&server, "GET", GAME_SAVES, Some(&credential), None).await
        {
            Err(error) if error.status == 401 => {
                revoke_credential(&run, &credential);
                return Err(ApiFailure::transport("设备授权已失效，请重新生成授权命令"));
            }
            other => other?,
        };
        verify_current_account(&run).await?;
        verify_game(&latest)?;
        let document: CloudDocument =
            serde_json::from_value(latest.get("document").cloned().unwrap_or(Value::Null))
                .map_err(|_| ApiFailure::transport("云存档文档格式错误"))?;
        let revision = latest.get("revision").and_then(Value::as_u64).unwrap_or(0);
        let merged = cloud::merge(
            &local,
            &band,
            &document,
            super::now_ms(),
            &mut cloud::RandomIds,
        )
        .map_err(ApiFailure::transport)?;
        verify_current_account(&run).await?;
        let result = http::request(
            &server,
            "PUT",
            GAME_SAVES,
            Some(&credential),
            Some(json!({
                "expectedRevision": revision, "document": merged.document,
            })),
        )
        .await;
        if result.as_ref().is_err_and(|error| error.status == 401) {
            revoke_credential(&run, &credential);
        }
        verify_current_account(&run).await?;
        match result {
            Ok(value) => {
                verify_game(&value)?;
                let merged_band = merged.band.clone();
                let apply_to_band = !cloud::band_contents_match(&band, &merged_band);
                let accepted = update(|state| {
                    if !live(state, &run) {
                        return false;
                    }
                    state.cloud_pending = Some(super::CloudBandPut {
                        owner: run.clone(),
                        band: merged_band.clone(),
                        local: state.cloud_persisted.local.clone(),
                        merged,
                    });
                    state.cloud_phase = CloudPhase::Applying;
                    state.cloud_detail = if apply_to_band {
                        "云端已保存，正在应用合并后的手环存档…".into()
                    } else {
                        "云端已保存，正在核对手环最新存档…".into()
                    };
                    state.cloud_reread = Some(run.clone());
                    true
                });
                if accepted {
                    render();
                    let operation = if apply_to_band {
                        BandOperation::Put {
                            run: run.clone(),
                            band: merged_band,
                        }
                    } else {
                        BandOperation::List {
                            session: run.session,
                        }
                    };
                    super::request_band_operation(operation).await;
                }
            }
            Err(error) if error.status == 401 => {
                revoke_credential(&run, &credential);
                return Err(ApiFailure::transport("设备授权已失效，请重新生成授权命令"));
            }
            Err(error) if error.status == 409 => {
                if !update(|state| {
                    if !live(state, &run) {
                        return false;
                    }
                    cloud::take_sync_conflict_retry(&mut state.cloud_conflict_retries)
                }) {
                    return Err(ApiFailure::transport("云端连续发生修订冲突，请稍后重试"));
                }
                update(|state| state.cloud_reread = Some(run.clone()));
                super::request_band_operation(BandOperation::List {
                    session: run.session,
                })
                .await;
            }
            Err(error) => return Err(error),
        }
        Ok(())
    }
    .await;
    if let Err(error) = result {
        let phase = if update(|state| state.cloud_persisted.credential.is_empty()) {
            CloudPhase::Unbound
        } else {
            CloudPhase::Failed
        };
        fail(run.generation, phase, error.message);
    }
}

pub async fn applied(session: u64) {
    let run = update(|state| state.cloud_reread.clone());
    let Some(run) = run else {
        return;
    };
    if let Err(error) = verify_current_account(&run).await {
        fail(run.generation, CloudPhase::Failed, error.message);
        return;
    }
    let accepted = update(|state| {
        if state.session != session {
            return None;
        }
        let pending = state.cloud_pending.as_ref()?;
        let run = state.cloud_reread.as_ref()?;
        if !pending.owner.same_owner(run) || !live_for_ui(state, run) {
            return None;
        }
        if state.cloud_persisted.local.observed != pending.band {
            return None;
        }
        let local = cloud::accepted(&pending.local, &pending.merged);
        let detail = if pending.merged.conflicts > 0 {
            format!(
                "云端与手环已同步；保留了 {} 份冲突副本",
                pending.merged.conflicts
            )
        } else {
            "云端与手环已同步".into()
        };
        let run = run.clone();
        state.cloud_pending = None;
        state.cloud_reread = None;
        Some((run, local, detail))
    });
    if let Some((run, local, detail)) = accepted {
        super::persist_cloud_success(run, local, detail);
    }
}

pub fn apply_failed(session: u64, message: &str) {
    update(|state| {
        let owner_is_current = state.cloud_pending.as_ref().is_some_and(|pending| {
            pending.owner.session == session
                && pending.owner.generation == state.cloud_generation
                && pending.owner.account_id == state.cloud_persisted.account_id
        });
        if state.session != session || !owner_is_current || state.cloud_redeem_gate.busy() {
            return;
        }
        state.cloud_pending = None;
        state.cloud_phase = CloudPhase::Failed;
        state.cloud_detail = format!("云端已保存，但手环尚未应用：{message}");
        state.cloud_running = false;
    });
    render();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authorization_keeps_secret_out_of_display() {
        let value = json!({"challengeId":"challenge", "claimSecret":"private-secret", "command":"authorize 123456", "expiresAt":"2026-11-08T12:00:00Z"});
        let (authorization, command, expires) =
            parse_authorization(&value, "device".into(), "account".into()).unwrap();
        assert_eq!(authorization.claim_secret, "private-secret");
        assert!(!command.contains(&authorization.claim_secret));
        assert!(!expires.contains(&authorization.claim_secret));
        let mut leaked = value.clone();
        leaked["command"] = json!("authorize private-secret");
        assert!(parse_authorization(&leaked, "device".into(), "account".into()).is_err());
        leaked["command"] = json!("authorize 123456");
        leaked["expiresAt"] = json!("private-secret");
        assert!(parse_authorization(&leaked, "device".into(), "account".into()).is_err());
    }

    #[test]
    fn persisted_rotation_survives_restart_and_switch_resets_identity() {
        let mut saved = super::super::CloudPersisted::default();
        saved.account_id = "first".into();
        saved.device_id = "old-device".into();
        saved.credential = "old-credential".into();
        saved.local.observed.revision = 42;
        saved.device_rotation_account = Some("first".into());
        let bytes = serde_json::to_vec(&saved).unwrap();
        let mut restarted: super::super::CloudPersisted = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(restarted.device_rotation_account.as_deref(), Some("first"));
        assert_eq!(restarted.local.observed.revision, 42);
        assert!(select_account(&mut restarted, "second"));
        assert!(restarted.account_migration_pending);
        assert!(restarted.device_rotation_account.is_none());
        assert!(restarted.credential.is_empty());
        assert!(restarted.device_id.is_empty());
        assert_eq!(restarted.local, LocalState::default());
    }

    #[test]
    fn redeemed_credential_stays_account_bound_during_retry() {
        let redeemed = RedeemedCredential { account_id: "first".into(), device_id: "device".into(), credential: "secret".into(), response: json!({"account":{}}) };
        let pending = Some(redeemed);
        assert!(redeemed_for_account(&pending, "first"));
        // A temporary lookup error must leave the stored result untouched.
        assert!(redeemed_for_account(&pending, "first"));
        assert!(!redeemed_for_account(&pending, "second"));
    }

    #[test]
    fn queued_write_rejects_changed_account_or_generation() {
        let run = CloudRun { generation: 3, session: 7, account_id: "first".into(), account_name: String::new() };
        assert!(write_identity_matches(&run, 3, 7, "first", true));
        assert!(!write_identity_matches(&run, 3, 7, "second", true));
        assert!(!write_identity_matches(&run, 4, 7, "first", true));
        assert!(!write_identity_matches(&run, 3, 8, "first", true));
        assert!(!write_identity_matches(&run, 3, 7, "first", false));
    }

    #[test]
    fn account_switch_clears_credential_and_baseline_but_same_account_preserves_them() {
        let mut persisted = super::super::CloudPersisted::default();
        persisted.account_id = "first".into();
        persisted.credential = "credential".into();
        persisted.local.observed.revision = 42;
        assert!(!select_account(&mut persisted, "first"));
        assert_eq!(persisted.credential, "credential");
        assert_eq!(persisted.local.observed.revision, 42);
        assert!(select_account(&mut persisted, "second"));
        assert!(persisted.credential.is_empty());
        assert_eq!(persisted.local, LocalState::default());
    }

    #[test]
    fn failed_account_persistence_does_not_publish_candidate_identity() {
        let mut persisted = super::super::CloudPersisted::default();
        persisted.account_id = "first".into();
        persisted.device_id = "device-first".into();
        persisted.credential = "credential-first".into();
        persisted.local.observed.revision = 42;
        let result = select_account_transactionally(&persisted, "second", |_| {
            Err("disk full".into())
        });
        assert!(result.is_err());
        assert_eq!(persisted.account_id, "first");
        assert_eq!(persisted.device_id, "device-first");
        assert_eq!(persisted.credential, "credential-first");
        assert_eq!(persisted.local.observed.revision, 42);
    }

    #[test]
    fn authorization_requires_fields_and_game_echo() {
        assert!(parse_authorization(&json!({}), "device".into(), "account".into()).is_err());
        assert!(verify_game(&json!({"game":"cafestella", "gameProtocol":1})).is_ok());
        assert!(verify_game(&json!({"game":"other", "gameProtocol":1})).is_err());
        assert!(verify_game(&json!({"game":"cafestella"})).is_err());
    }
}
