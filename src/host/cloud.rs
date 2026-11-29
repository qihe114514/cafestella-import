//! 宿主账号、设备凭证与云同步。HTTP 等待期间不持有全局状态锁。

use serde_json::{Value, json};
use std::collections::VecDeque;

use super::http::{self, ApiFailure};
use super::{State, random_cloud_id, render, save_cloud_state, update};
use crate::cloud::{self, BandSnapshot};

const GAME_SESSION: &str = "/games/cafestella/session";
const GAME_SAVES: &str = "/games/cafestella/saves";

pub use crate::cloud::{CloudPhase, remote_save_write_disabled_detail};

fn verify_game(value: &Value) -> Result<(), ApiFailure> {
    cloud::verify_game_response(value).map_err(ApiFailure::transport)
}

fn authorization_state(state: &mut State) -> cloud::AuthorizationState<'_> {
    cloud::AuthorizationState {
        phase: &mut state.cloud_phase,
        running: &mut state.cloud_running,
        challenge: &mut state.cloud_challenge,
        code: &mut state.cloud_code,
        expires_at: &mut state.cloud_expires_at,
        detail: &mut state.cloud_detail,
    }
}

#[derive(Clone)]
pub enum BandOperation {
    List { session: u64 },
    Put { run: CloudRun, band: BandSnapshot },
}
fn discard_pending_writes(queue: &mut VecDeque<BandOperation>, owner: &CloudRun) {
    queue.retain(|operation| {
        !matches!(
            operation,
            BandOperation::Put { run, .. } if run.same_owner(owner)
        )
    });
}

#[derive(Clone)]
pub struct CloudRun {
    pub generation: u64,
    pub session: u64,
    pub account_id: String,
    pub account_name: String,
}

impl CloudRun {
    pub(super) fn same_owner(&self, other: &Self) -> bool {
        self.generation == other.generation
            && self.session == other.session
            && self.account_id == other.account_id
    }
}

fn fail(generation: u64, phase: CloudPhase, message: impl Into<String>) {
    if update(|state| {
        state.cloud_generation == generation
            && state.cloud_phase == CloudPhase::WaitingAuthorization
    }) {
        render();
        return;
    }
    update(|state| {
        if state.cloud_generation != generation {
            return;
        }
        if state.cloud_pending.is_some() || state.cloud_reread.is_some() {
            super::invalidate_cloud_work(state);
        }
        state.cloud_phase = phase;
        state.cloud_detail = message.into();
        state.cloud_running = false;
    });
    render();
}

pub(super) fn live(state: &State, run: &CloudRun) -> bool {
    state.cloud_generation == run.generation
        && state.cloud_running
        && state.cloud_persisted.account_id == run.account_id
}

pub(super) fn band_write_live(state: &State, run: &CloudRun, band: &BandSnapshot) -> bool {
    live(state, run)
        && state.session == run.session
        && state.cloud_bound
        && !state.cloud_persisted.credential.is_empty()
        && state.cloud_pending.as_ref().is_some_and(|pending| {
            pending.owner.same_owner(run) && pending.band == *band && !pending.written
        })
}

pub(super) fn fail_band_run(run: &CloudRun, message: &str) {
    update(|state| {
        if band_run_matches(state, run) {
            fail_band_state(state, run, message);
        }
    });
    render();
}

fn band_run_matches(state: &State, run: &CloudRun) -> bool {
    state.session == run.session
        && live(state, run)
        && state
            .cloud_pending
            .as_ref()
            .is_some_and(|pending| pending.owner.same_owner(run))
}

fn fail_band_state(state: &mut State, run: &CloudRun, message: &str) {
    state.cloud_pending = None;
    take_matching_reread(state, run);
    discard_pending_writes(&mut state.band_queue, run);
    state.cloud_phase = CloudPhase::Failed;
    state.cloud_detail = format!("云端已保存，但手环尚未应用：{message}");
    state.cloud_running = false;
    state.saves_busy = false;
}

pub(super) fn band_request_owner<'a>(
    state: &'a State,
    id: &str,
    session: u64,
) -> Option<&'a CloudRun> {
    state
        .cloud_band_request
        .as_ref()
        .and_then(|(owner_id, run)| (owner_id == id && run.session == session).then_some(run))
}

pub(super) fn take_band_request_owner(
    state: &mut State,
    id: &str,
    session: u64,
) -> Option<CloudRun> {
    band_request_owner(state, id, session)?;
    state.cloud_band_request.take().map(|(_, run)| run)
}

pub(super) fn take_matching_reread(state: &mut State, run: &CloudRun) -> bool {
    if !live(state, run)
        || !state
            .cloud_reread
            .as_ref()
            .is_some_and(|reread| reread.same_owner(run))
    {
        return false;
    }
    state.cloud_reread = None;
    true
}

pub(super) fn fail_band_request(
    state: &mut State,
    id: &str,
    kind: super::RequestKind,
    message: &str,
) {
    let session = state.session;
    let Some(run) = take_band_request_owner(state, id, session).filter(|run| live(state, run))
    else {
        return;
    };
    if kind == super::RequestKind::SaveList && !take_matching_reread(state, &run) {
        return;
    }
    if band_run_matches(state, &run) {
        fail_band_state(state, &run, message);
    } else if kind == super::RequestKind::SaveList && state.cloud_pending.is_none() {
        state.cloud_phase = CloudPhase::Failed;
        state.cloud_detail = message.into();
        state.cloud_running = false;
    }
}

pub(super) async fn verify_current_account(run: &CloudRun) -> Result<(), ApiFailure> {
    if !update(|state| live(state, run) && state.cloud_persisted.account_id == run.account_id) {
        return Err(ApiFailure::transport("云任务已失效"));
    }
    let profile = super::wit::astrobox::psys_host_v4::account::get_current()
        .await
        .map_err(|error| ApiFailure::transport(format!("无法核实 AstroBox 账号：{error}")))?;
    if profile
        .as_ref()
        .is_none_or(|profile| profile.id != run.account_id)
    {
        return Err(ApiFailure::transport(
            "AstroBox 账号已切换，请重新授权后再同步",
        ));
    }
    if !update(|state| live(state, run) && state.cloud_persisted.account_id == run.account_id) {
        return Err(ApiFailure::transport("云任务已失效"));
    }
    Ok(())
}

fn is_revision_conflict(error: &ApiFailure) -> bool {
    error.status == 409
        && error.code == "revision_conflict"
        && error
            .body
            .as_ref()
            .is_some_and(|body| verify_game(body).is_ok())
}

fn recover_legacy_device(generation: u64) {
    update(|state| {
        if state.cloud_generation != generation {
            return;
        }
        state.cloud_recovery_required = true;
        let result = cloud::persist_replacement(
            &mut state.cloud_persisted,
            |next| {
                let id = random_cloud_id()?;
                if id == next.device_id {
                    return Err(ApiFailure::transport("新设备标识重复"));
                }
                next.device_id = id;
                next.credential.clear();
                next.recovery_required = false;
                Ok(())
            },
            |next| super::write_cloud_state(next).map_err(ApiFailure::transport),
        );
        state.cloud_running = false;
        state.cloud_phase = CloudPhase::Unbound;
        match result {
            Ok(()) => {
                state.cloud_recovery_required = false;
                state.cloud_challenge = None;
                state.cloud_code.clear();
                state.cloud_expires_at.clear();
                state.cloud_bound = false;
                state.cloud_qq.clear();
                state.cloud_detail = "设备标识已更新，请重新申请授权并在 QQ 群再次批准".into();
            }
            Err(_) => {
                state.cloud_running = false;
                state.cloud_phase = CloudPhase::Unbound;
                state.cloud_detail =
                    "无法保存新设备标识，请检查本地存储并点击刷新账号状态重试；完成前不能申请授权"
                        .into();
            }
        }
    });
    render();
}

async fn ensure_login(run: &CloudRun) -> Result<String, ApiFailure> {
    if update(|state| state.cloud_recovery_required) {
        return Err(ApiFailure::transport("请先完成设备标识恢复"));
    }
    verify_current_account(run).await?;
    let (server, saved) =
        update(|state| (state.cloud_server.clone(), state.cloud_persisted.clone()));
    if !saved.credential.is_empty() {
        match http::request(&server, "GET", GAME_SESSION, Some(&saved.credential), None).await {
            Ok(value) => {
                verify_current_account(run).await?;
                verify_game(&value)?;
                apply_account(run, &value);
                return Ok(saved.credential);
            }
            Err(error)
                if error.status == 401
                    || (error.status == 403 && error.code == "qq_binding_required") =>
            {
                update(|state| {
                    if !live(state, run) {
                        return;
                    }
                    state.cloud_persisted.credential.clear();
                    state.cloud_bound = false;
                    state.cloud_qq.clear();
                });
                save_cloud_state();
            }
            Err(error) => return Err(error),
        }
    }
    if update(|state| state.cloud_challenge.is_some()) {
        return Err(ApiFailure::transport("请先完成 QQ 设备授权"));
    }
    let device_id = if saved.device_id.is_empty() {
        random_cloud_id()?
    } else {
        saved.device_id.clone()
    };
    let response = http::request(
        &server,
        "POST",
        "/account/device-authorization",
        None,
        Some(json!({
            "accountId": run.account_id, "accountName": run.account_name, "deviceId": device_id,
        })),
    )
    .await?;
    verify_current_account(run).await?;
    let field = |name: &str| {
        response
            .get(name)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let challenge = field("challengeId").ok_or_else(|| ApiFailure::transport("授权响应无效"))?;
    let secret = field("claimSecret").ok_or_else(|| ApiFailure::transport("授权响应无效"))?;
    let command = field("command").ok_or_else(|| ApiFailure::transport("授权响应无效"))?;
    let expires = field("expiresAt").ok_or_else(|| ApiFailure::transport("授权响应无效"))?;
    if command.contains(&secret) || expires.contains(&secret) {
        return Err(ApiFailure::transport("授权响应无效"));
    }
    update(|state| {
        if !live(state, run) {
            return;
        }
        state.cloud_persisted.device_id = device_id;
        authorization_state(state).authorization_ready(challenge, secret, command, expires);
        state.cloud_bound = false;
        state.cloud_qq.clear();
    });
    save_cloud_state();
    render();
    Err(ApiFailure::transport("请先完成 QQ 设备授权"))
}

/// 把服务端的公开账号字段写进状态。
///
/// 主账号是 QQ：`nickname` + 完整 `qq`。AstroBox 关联名单独放在
/// `cloud_account_name`，不参与主标题。旧的 `qqMasked` 只作兼容兜底。
fn apply_account(run: &CloudRun, response: &Value) {
    update(|state| {
        if !live(state, run) {
            return;
        }
        let account = response.get("account");
        let text = |key: &str| {
            account
                .and_then(|value| value.get(key))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        };
        // 兼容旧服务端：没有 `nickname` 时退回 `displayName`，再退回打码 QQ。
        let name = |key: &str| -> String {
            let primary = text(key);
            if !primary.is_empty() {
                return primary;
            }
            let alt = text("displayName");
            if !alt.is_empty() {
                return alt;
            }
            text("qqMasked")
        };
        state.cloud_bound = account
            .and_then(|value| value.get("bound"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        state.cloud_qq = text("qq");
        if state.cloud_qq.is_empty() {
            // 兼容尚未升级的服务端：旧字段是打码 QQ，只能显示，不能当完整号。
            state.cloud_qq = text("qqMasked");
        }
        state.cloud_qq_name = name("nickname");
        state.cloud_account_name = text("accountName");
        state.account_authorized = true;
        state.account_auth = "authorized".into();
        state.cloud_phase = if state.cloud_bound {
            CloudPhase::Idle
        } else {
            CloudPhase::Unbound
        };
        // 绑定成功之后那条一次性命令就作废了：不清掉的话账号页会一直停在
        // 「复制这条命令去群里发送 + 检查绑定」，用户会以为还没绑上。
        if state.cloud_bound {
            state.cloud_code.clear();
            state.cloud_expires_at.clear();
        }
        state.cloud_detail = if state.cloud_bound {
            "QQ 主账号已绑定，连接手环后自动同步".into()
        } else {
            "AstroBox 账号已授权；请绑定一个 QQ 作为主账号".into()
        };
    });
    render();
}

/// 只在用户明确点击「授权 AstroBox 账号」后调用。
///
/// 插件首次打开时**不能**在 `on_load` 里自动读账号：用户还没看到授权说明，
/// 也没有机会确认把哪个 AstroBox 账号关联到 QQ。这里把授权做成一个显式动作。
pub async fn authorize() {
    let generation = update(|state| {
        state.cloud_generation = state.cloud_generation.wrapping_add(1);
        super::invalidate_cloud_work(state);
        state.cloud_running = true;
        state.cloud_phase = CloudPhase::Loading;
        state.account_auth = "authorizing".into();
        state.cloud_detail = "正在请求 AstroBox 账号资料…".into();
        state.cloud_generation
    });
    render();
    if update(|state| state.cloud_server.is_empty()) {
        fail(
            generation,
            CloudPhase::Unconfigured,
            "云端地址未配置，请更新插件",
        );
        return;
    }
    match super::wit::astrobox::psys_host_v4::account::get_current().await {
        Ok(Some(profile)) if !profile.id.is_empty() => {
            let run = CloudRun {
                generation,
                session: 0,
                account_id: profile.id,
                account_name: profile.name,
            };
            let switched = update(|state| {
                if state.cloud_generation != generation {
                    return false;
                }
                if state.cloud_persisted.account_id != run.account_id {
                    let result = cloud::persist_replacement(
                        &mut state.cloud_persisted,
                        |next| {
                            next.account_migration_pending |= !next.account_id.is_empty();
                            next.account_id = run.account_id.clone();
                            next.account_name = run.account_name.clone();
                            next.device_id.clear();
                            next.credential.clear();
                            next.recovery_required = false;
                            cloud::reset_for_account_change(&mut next.local);
                            Ok::<(), String>(())
                        },
                        super::write_cloud_state,
                    );
                    if result.is_err() {
                        return false;
                    }
                    super::invalidate_cloud_work(state);
                    state.cloud_challenge = None;
                    state.cloud_code.clear();
                    state.cloud_expires_at.clear();
                    state.cloud_recovery_required = false;
                    state.cloud_bound = false;
                    state.cloud_qq.clear();
                    state.cloud_qq_name.clear();
                }
                state.cloud_account_name = run.account_name.clone();
                state.account_authorized = true;
                state.account_auth = "authorized".into();
                state.cloud_persisted.account_name = run.account_name.clone();
                true
            });
            if !switched {
                set_auth_error(generation, "error", "无法保存账号切换，本地存档未改变");
                return;
            }
            match ensure_login(&run).await {
                // 成功路径的「相位」由 `apply_account` 写好，**详情文案必须留着**。
                // 旧实现这里传了一个空串给 `fail()`，把 `apply_account` 刚写好的那句话
                // 又清掉了 —— 界面上「状态」一栏于是永远显示「—」。
                Ok(_) => update(|state| {
                    if state.cloud_generation != generation {
                        return;
                    }
                    state.cloud_running = false;
                    state.cloud_phase = if state.cloud_bound {
                        CloudPhase::Idle
                    } else {
                        CloudPhase::Unbound
                    };
                    if state.cloud_detail.is_empty() {
                        state.cloud_detail = if state.cloud_bound {
                            "QQ 主账号已绑定，连接手环后自动同步".into()
                        } else {
                            "AstroBox 账号已授权；请绑定一个 QQ 作为主账号".into()
                        };
                    }
                }),
                Err(error) => {
                    if !update(|state| state.cloud_phase == CloudPhase::WaitingAuthorization) {
                        set_auth_error(generation, "authorized", error.message);
                    }
                }
            }
            render();
        }
        Ok(_) => {
            update(|state| {
                if state.cloud_generation != generation {
                    return;
                }
                state.account_authorized = false;
                state.account_auth = "denied".into();
            });
            fail(
                generation,
                CloudPhase::SignedOut,
                "请先在 AstroBox 中登录账号，再回来授权",
            );
        }
        Err(error) => {
            set_auth_error(
                generation,
                "error",
                format!("无法读取 AstroBox 账号：{error}"),
            );
        }
    }
}

fn set_auth_error(generation: u64, auth: &str, message: impl Into<String>) {
    update(|state| {
        if state.cloud_generation != generation {
            return;
        }
        state.account_auth = auth.into();
        state.cloud_phase = CloudPhase::Offline;
        state.cloud_detail = message.into();
        state.cloud_running = false;
    });
    render();
}

/// 恢复已授权账号的登录状态。
///
/// 只有本机曾经明确授权过（`account_auth=authorized` 或已保存同一 AstroBox 账号的
/// 设备凭证）才自动进行；否则账号页停在“授权 AstroBox 账号”按钮。
pub async fn restore_if_authorized() {
    let authorized = update(|state| {
        state.account_authorized
            || (!state.cloud_persisted.credential.is_empty()
                && !state.cloud_persisted.account_id.is_empty())
    });
    if authorized {
        authorize().await;
    } else {
        update(|state| {
            state.cloud_phase = CloudPhase::SignedOut;
            state.account_auth = "idle".into();
            state.cloud_detail = "授权 AstroBox 账号后，绑定一个 QQ 作为主账号".into();
        });
        render();
    }
}

pub async fn binding_code() {
    let authorized = update(|state| {
        if !state.account_authorized || state.cloud_bound || state.cloud_running {
            return false;
        }
        state.cloud_generation = state.cloud_generation.wrapping_add(1);
        state.cloud_running = false;
        state.cloud_challenge = None;
        state.cloud_code.clear();
        state.cloud_expires_at.clear();
        let persisted = cloud::persist_replacement(
            &mut state.cloud_persisted,
            |next| {
                next.credential.clear();
                Ok::<(), String>(())
            },
            super::write_cloud_state,
        )
        .is_ok();
        if !persisted {
            state.cloud_phase = CloudPhase::Failed;
            state.cloud_detail = "无法保存授权状态，请检查本地存储后重试".into();
        }
        persisted
    });
    if authorized {
        authorize().await;
    } else {
        render();
    }
}

pub async fn session() {
    let (generation, account_id, account_name, authorized, already_running) = update(|state| {
        let started = authorization_state(state).begin_check();
        (
            state.cloud_generation,
            state.cloud_persisted.account_id.clone(),
            state.cloud_account_name.clone(),
            state.account_authorized,
            !started,
        )
    });
    if already_running {
        return;
    }
    if update(|state| state.cloud_recovery_required) {
        recover_legacy_device(generation);
        return;
    }
    if !authorized {
        fail(
            generation,
            CloudPhase::SignedOut,
            "请先点「授权 AstroBox 账号」",
        );
        return;
    }
    let run = CloudRun {
        generation,
        session: 0,
        account_id,
        account_name,
    };
    if let Err(error) = verify_current_account(&run).await {
        set_auth_error(generation, "error", error.message);
        return;
    }
    let pending = update(|state| (state.cloud_server.clone(), state.cloud_challenge.clone()));
    if let (server, Some((challenge, secret))) = pending {
        let prepared = update(|state| {
            if !live(state, &run) {
                return false;
            }
            let result = cloud::persist_replacement(
                &mut state.cloud_persisted,
                |next| {
                    next.credential.clear();
                    next.recovery_required = true;
                    Ok::<(), String>(())
                },
                super::write_cloud_state,
            );
            match result {
                Ok(()) => true,
                Err(_) => {
                    state.cloud_running = false;
                    state.cloud_phase = CloudPhase::WaitingAuthorization;
                    state.cloud_detail = "无法保存授权恢复状态，请检查本地存储后重试".into();
                    false
                }
            }
        });
        if !prepared {
            render();
            return;
        }
        let result = http::request(
            &server,
            "POST",
            "/account/device-authorization/redeem",
            None,
            Some(json!({ "challengeId": challenge, "claimSecret": secret })),
        )
        .await;
        if let Err(error) = verify_current_account(&run).await {
            set_auth_error(generation, "error", error.message);
            return;
        }
        match result {
            Ok(value) => {
                let credential = cloud::redeemed_credential(&value);
                if let Some(credential) = credential {
                    let stored = update(|state| {
                        if !live(state, &run) {
                            return false;
                        }
                        let result = cloud::persist_replacement(
                            &mut state.cloud_persisted,
                            |next| {
                                next.credential = credential.to_owned();
                                next.recovery_required = false;
                                Ok::<(), String>(())
                            },
                            super::write_cloud_state,
                        );
                        if result.is_ok() {
                            authorization_state(state).redeemed();
                            true
                        } else {
                            state.cloud_recovery_required = true;
                            state.cloud_running = false;
                            state.cloud_detail =
                                "无法保存设备凭证，请恢复本地存储后重新授权".into();
                            false
                        }
                    });
                    if stored {
                        match ensure_login(&run).await {
                            Ok(_) => update(|state| {
                                if !live(state, &run) {
                                    return;
                                }
                                let bound = state.cloud_bound;
                                authorization_state(state).finish_check(bound);
                            }),
                            Err(error) => fail(generation, CloudPhase::Offline, error.message),
                        }
                    }
                } else {
                    update(|state| {
                        if live(state, &run) {
                            authorization_state(state).invalid_redemption();
                        }
                    });
                }
            }
            Err(error)
                if cloud::redeem_failure(error.status, &error.code)
                    == cloud::RedeemFailure::Pending =>
            {
                update(|state| {
                    authorization_state(state).pending();
                })
            }
            Err(error)
                if cloud::redeem_failure(error.status, &error.code)
                    == cloud::RedeemFailure::LegacyDeviceConflict =>
            {
                recover_legacy_device(generation);
            }
            Err(error)
                if cloud::redeem_failure(error.status, &error.code)
                    == cloud::RedeemFailure::Invalid =>
            {
                update(|state| {
                    state.cloud_challenge = None;
                    state.cloud_code.clear();
                    state.cloud_expires_at.clear();
                    state.cloud_running = false;
                    state.cloud_phase = CloudPhase::Unbound;
                    state.cloud_detail = "授权已失效，请重新生成命令".into();
                })
            }
            Err(_) => update(|state| {
                state.cloud_running = false;
                state.cloud_phase = CloudPhase::WaitingAuthorization;
                state.cloud_detail = "领取失败，结果可能已被消费；请重新生成授权命令".into();
            }),
        }
        render();
        return;
    }
    match ensure_login(&run).await {
        // 成功时 `apply_account` 已经把相位与详情写好了；这里只负责收掉「正在连接」。
        Ok(_) => update(|state| {
            let bound = state.cloud_bound;
            authorization_state(state).finish_check(bound);
        }),
        Err(error) => fail(generation, CloudPhase::Offline, error.message),
    }
    render();
}

/// 忘记本机授权：清除设备凭证、AstroBox 关联和云同步基线，但**不删除云端账号**。
///
/// 下一次必须重新点「授权 AstroBox 账号」并重新绑定 QQ；服务端的一对一约束不变，
/// 因此这条动作不会释放、也不会让其他 AstroBox 账号抢占同一个 QQ。
pub async fn forget_local_account() {
    update(|state| {
        if state.cloud_recovery_required {
            return;
        }
        state.cloud_generation = state.cloud_generation.wrapping_add(1);
        super::invalidate_cloud_work(state);
        state.cloud_persisted = super::CloudPersisted {
            local: state.cloud_persisted.local.clone(),
            account_migration_pending: state.cloud_persisted.account_migration_pending
                || !state.cloud_persisted.account_id.is_empty(),
            ..Default::default()
        };
        state.cloud_challenge = None;
        state.cloud_running = false;
        state.cloud_bound = false;
        state.account_authorized = false;
        state.account_auth = "idle".into();
        state.cloud_qq.clear();
        state.cloud_qq_name.clear();
        state.cloud_account_name.clear();
        state.cloud_code.clear();
        state.cloud_expires_at.clear();
        state.cloud_phase = CloudPhase::SignedOut;
        state.cloud_detail = "已忘记本机授权；云端账号和存档没有被删除".into();
    });
    super::save_cloud_state();
    render();
}

/// 每次网络往返后先读取最新本机，再决定合并/写回；旧任务不会越过此屏障。
pub async fn band_ready(run: CloudRun, band: BandSnapshot) {
    if let Err(error) = verify_current_account(&run).await {
        fail(run.generation, CloudPhase::Failed, error.message);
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
            fail(run.generation, CloudPhase::Failed, error.message);
        }
        return;
    }
    if update(|state| state.cloud_pending.is_some()) {
        let decision = update(|state| {
            let Some(pending) = state.cloud_pending.as_ref() else {
                return None;
            };
            if !pending.owner.same_owner(&run) {
                return None;
            }
            Some(cloud::confirm_band(
                &pending.source_band,
                &pending.band,
                &band,
                pending.written,
            ))
        });
        match decision {
            Some(cloud::BandConfirmation::Complete) => {
                applied(&run, &band);
                return;
            }
            Some(cloud::BandConfirmation::Write) => {
                let target = update(|state| {
                    let pending = state.cloud_pending.as_mut()?;
                    if !pending.owner.same_owner(&run) {
                        return None;
                    }
                    pending.band.revision = band.revision;
                    Some(pending.band.clone())
                });
                if let Some(band) = target {
                    super::request_band_operation(BandOperation::Put {
                        run: run.clone(),
                        band,
                    })
                    .await;
                }
                return;
            }
            Some(cloud::BandConfirmation::Failed) => {
                fail_band_run(&run, "手环写回后仍未出现云端合并结果");
                return;
            }
            Some(cloud::BandConfirmation::Retry) => {
                let retry = update(|state| {
                    if !live(state, &run) {
                        return false;
                    }
                    state.cloud_conflict_retries += 1;
                    if state.cloud_conflict_retries > 3 {
                        return false;
                    }
                    state.cloud_pending = None;
                    state.cloud_reread = None;
                    state.cloud_phase = CloudPhase::Syncing;
                    state.cloud_detail = "检测到新的本机进度，正在重新合并…".into();
                    true
                });
                if !retry {
                    fail_band_run(&run, "手环存档持续变化，请重试");
                    return;
                }
            }
            None => return,
        }
    }
    let result = async {
        verify_current_account(&run).await?;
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
        let latest = http::request(&server, "GET", GAME_SAVES, Some(&credential), None).await?;
        verify_game(&latest)?;
        let document = cloud::parse_remote_document(
            latest
                .get("document")
                .ok_or_else(|| ApiFailure::transport("云存档响应缺少文档"))?,
        )
        .map_err(ApiFailure::transport)?;
        let revision = latest
            .get("revision")
            .and_then(Value::as_u64)
            .ok_or_else(|| ApiFailure::transport("云存档响应缺少修订号"))?;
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
        match result {
            Ok(value) => {
                verify_game(&value)?;
                cloud::validate_put_response(&value, revision, &merged.document)
                    .map_err(ApiFailure::transport)?;
                verify_current_account(&run).await?;
                if !update(|state| {
                    if !live(state, &run) || state.session != run.session {
                        return false;
                    }
                    state.cloud_pending = Some(super::CloudBandPut {
                        owner: run.clone(),
                        source_band: band.clone(),
                        band: merged.band.clone(),
                        written: false,
                        local,
                        merged,
                    });
                    state.cloud_phase = CloudPhase::Applying;
                    state.cloud_detail = "云端已保存，正在核对手环最新存档…".into();
                    state.cloud_reread = Some(run.clone());
                    true
                }) {
                    return Ok(());
                }
                render();
                super::request_band_operation(BandOperation::List {
                    session: run.session,
                })
                .await;
            }
            Err(error) if is_revision_conflict(&error) => {
                if !update(|state| {
                    if !live(state, &run) {
                        return false;
                    }
                    state.cloud_conflict_retries += 1;
                    state.cloud_conflict_retries <= 3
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
        fail(run.generation, CloudPhase::Failed, error.message);
    }
}

fn applied(run: &CloudRun, band: &BandSnapshot) {
    update(|state| {
        if state.session != run.session || !live(state, run) {
            return;
        }
        let Some(pending) = state.cloud_pending.as_ref() else {
            return;
        };
        if !pending.owner.same_owner(run) || !cloud::band_contents_match(band, &pending.band) {
            return;
        }
        let conflicts = pending.merged.conflicts;
        let mut merged = pending.merged.clone();
        merged.band.revision = band.revision;
        let local = cloud::accepted(&pending.local, &merged);
        state.cloud_pending = None;
        state.cloud_reread = None;
        state.cloud_running = false;
        if cloud::persist_replacement(
            &mut state.cloud_persisted,
            |next| {
                next.local = local;
                Ok::<(), String>(())
            },
            super::write_cloud_state,
        )
        .is_err()
        {
            state.cloud_phase = CloudPhase::Failed;
            state.cloud_detail = "同步结果无法保存到本机，请重试".into();
            return;
        }
        state.cloud_phase = CloudPhase::Synced;
        state.cloud_detail = if conflicts > 0 {
            format!("云端与手环已同步；保留了 {conflicts} 份冲突副本")
        } else {
            "云端与手环已同步".into()
        };
    });
    render();
}

#[cfg(test)]
mod tests {
    use super::{BandOperation, discard_pending_writes};
    use crate::cloud::BandSnapshot;
    use std::collections::VecDeque;

    #[test]
    fn disabled_remote_write_discards_only_matching_session_puts() {
        let mut queue = VecDeque::from([
            BandOperation::List { session: 7 },
            BandOperation::Put {
                run: super::CloudRun {
                    generation: 1,
                    session: 7,
                    account_id: "first".into(),
                    account_name: String::new(),
                },
                band: BandSnapshot::default(),
            },
            BandOperation::Put {
                run: super::CloudRun {
                    generation: 1,
                    session: 8,
                    account_id: "first".into(),
                    account_name: String::new(),
                },
                band: BandSnapshot::default(),
            },
            BandOperation::Put {
                run: super::CloudRun {
                    generation: 2,
                    session: 7,
                    account_id: "first".into(),
                    account_name: String::new(),
                },
                band: BandSnapshot::default(),
            },
        ]);

        discard_pending_writes(
            &mut queue,
            &super::CloudRun {
                generation: 1,
                session: 7,
                account_id: "first".into(),
                account_name: String::new(),
            },
        );

        assert_eq!(queue.len(), 3);
        assert!(matches!(queue[0], BandOperation::List { session: 7 }));
        assert!(matches!(&queue[1], BandOperation::Put { run, .. } if run.session == 8));
        assert!(matches!(&queue[2], BandOperation::Put { run, .. } if run.generation == 2));
    }
}
