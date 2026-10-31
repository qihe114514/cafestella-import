//! 宿主账号、设备凭证与云同步。HTTP 等待期间不持有全局状态锁。

use serde_json::{Value, json};

use super::http::{self, ApiFailure};
use super::{State, random_cloud_id, render, save_cloud_state, update};
use crate::cloud::{self, BandSnapshot, CloudDocument, LocalState};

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
pub enum BandOperation {
    List { session: u64 },
    Put { session: u64, band: BandSnapshot },
}

#[derive(Clone)]
pub struct CloudRun {
    pub generation: u64,
    pub session: u64,
    pub account_id: String,
    pub account_name: String,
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
}

fn live(state: &State, run: &CloudRun) -> bool {
    state.cloud_generation == run.generation && state.cloud_running
}
pub(crate) fn live_for_ui(state: &State, run: &CloudRun) -> bool {
    state.cloud_generation == run.generation && state.session == run.session
}

async fn ensure_login(run: &CloudRun) -> Result<String, ApiFailure> {
    if !update(|state| live(state, run)) {
        return Err(ApiFailure::transport("云任务已失效"));
    }
    let (server, saved) =
        update(|state| (state.cloud_server.clone(), state.cloud_persisted.clone()));
    if !saved.credential.is_empty() {
        match http::request(
            &server,
            "GET",
            "/account/session",
            Some(&saved.credential),
            None,
        )
        .await
        {
            Ok(value) => {
                apply_account(run, &value);
                return Ok(saved.credential);
            }
            Err(error) if error.status == 401 => {
                update(|state| {
                    if !live(state, run) {
                        return;
                    }
                    state.cloud_persisted.credential.clear();
                    state.cloud_persisted.local = LocalState::default();
                });
                save_cloud_state();
            }
            Err(error) => return Err(error),
        }
    }
    let device_id = if saved.device_id.is_empty() {
        random_cloud_id()?
    } else {
        saved.device_id.clone()
    };
    let response = http::request(
        &server,
        "POST",
        "/account/login",
        None,
        Some(json!({
            "accountId": run.account_id, "accountName": run.account_name, "deviceId": device_id,
        })),
    )
    .await?;
    if !update(|state| live(state, run)) {
        return Err(ApiFailure::transport("云任务已失效"));
    }
    let credential = response
        .get("credential")
        .and_then(Value::as_str)
        .filter(|value| value.len() >= 32)
        .ok_or_else(|| ApiFailure::transport("云服务没有签发设备凭证"))?
        .to_string();
    update(|state| {
        if !live(state, run) {
            return;
        }
        state.cloud_persisted.device_id = device_id;
        state.cloud_persisted.credential = credential.clone();
        state.cloud_bound = response
            .pointer("/account/bound")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        state.cloud_qq = response
            .pointer("/account/qqMasked")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
    });
    save_cloud_state();
    apply_account(
        run,
        &json!({ "account": response.get("account").cloned().unwrap_or(Value::Null) }),
    );
    Ok(credential)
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
}

pub async fn load_account() {
    let generation = update(|state| {
        state.cloud_generation = state.cloud_generation.wrapping_add(1);
        state.cloud_running = true;
        state.cloud_phase = CloudPhase::Loading;
        state.cloud_detail = "正在读取 AstroBox 公开账号资料…".into();
        state.cloud_generation
    });
    render();
    if update(|state| state.cloud_server.is_empty()) {
        fail(
            generation,
            CloudPhase::Unconfigured,
            "请先在 packs/cloud-config.json 配置 HTTPS 云服务器地址",
        );
        return;
    }
    match astrobox_ng_wit::astrobox::psys_host_v4::account::get_current().await {
        Ok(Some(profile)) if !profile.id.is_empty() => {
            let run = CloudRun {
                generation,
                session: 0,
                account_id: profile.id,
                account_name: profile.name,
            };
            update(|state| {
                if state.cloud_generation != generation {
                    return;
                }
                state.cloud_account_name = run.account_name.clone();
                if state.cloud_persisted.account_id != run.account_id {
                    state.cloud_persisted.account_id = run.account_id.clone();
                    state.cloud_persisted.credential.clear();
                    state.cloud_persisted.local = LocalState::default();
                }
            });
            save_cloud_state();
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
                Err(error) => fail(generation, CloudPhase::Offline, error.message),
            }
        }
        Ok(_) => fail(
            generation,
            CloudPhase::SignedOut,
            "请先在 AstroBox 中登录账号",
        ),
        Err(error) => fail(
            generation,
            CloudPhase::Failed,
            format!("无法读取 AstroBox 账号：{error}"),
        ),
    }
}

pub async fn binding_code() {
    let (generation, account_id, account_name) = update(|state| {
        state.cloud_running = true;
        state.cloud_phase = CloudPhase::Loading;
        state.cloud_detail = "正在生成一次性绑定码…".into();
        (
            state.cloud_generation,
            state.cloud_persisted.account_id.clone(),
            state.cloud_account_name.clone(),
        )
    });
    let run = CloudRun {
        generation,
        session: 0,
        account_id,
        account_name,
    };
    render();
    let result = async {
        let credential = ensure_login(&run).await?;
        http::request(
            &update(|state| state.cloud_server.clone()),
            "POST",
            "/account/binding-code",
            Some(&credential),
            None,
        )
        .await
    }
    .await;
    match result {
        Ok(value) => {
            update(|state| {
                if !live(state, &run) {
                    return;
                }
                state.cloud_phase = CloudPhase::WaitingBinding;
                state.cloud_code = value
                    .get("command")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                state.cloud_expires_at = value
                    .get("expiresAt")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                state.cloud_detail =
                    "到指定 QQ 群发送这条命令；绑定码 10 分钟内有效且只能使用一次".into();
            });
        }
        Err(error) => fail(generation, CloudPhase::Failed, error.message),
    }
    render();
}

pub async fn session() {
    let (generation, account_id, account_name) = update(|state| {
        state.cloud_running = true;
        (
            state.cloud_generation,
            state.cloud_persisted.account_id.clone(),
            state.cloud_account_name.clone(),
        )
    });
    let run = CloudRun {
        generation,
        session: 0,
        account_id,
        account_name,
    };
    match ensure_login(&run).await {
        Ok(_) => update(|state| state.cloud_running = false),
        Err(error) => fail(generation, CloudPhase::Offline, error.message),
    }
    render();
}

/// 每次网络往返后先读取最新本机，再决定合并/写回；旧任务不会越过此屏障。
pub async fn band_ready(run: CloudRun, band: BandSnapshot) {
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
        let same = update(|state| {
            state.cloud_pending.as_ref().is_some_and(|pending| {
                let mut expected = pending.band.clone();
                expected.revision = band.revision;
                expected == band
            })
        });
        if same {
            super::request_band_operation(BandOperation::Put {
                session: run.session,
                band,
            })
            .await;
        } else {
            update(|state| {
                state.cloud_pending = None;
                state.cloud_reread = Some(run.clone());
                state.cloud_phase = CloudPhase::Syncing;
                state.cloud_detail = "检测到新的本机进度，正在重新合并…".into();
            });
            super::request_band_operation(BandOperation::List {
                session: run.session,
            })
            .await;
        }
        return;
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
        let latest = http::request(&server, "GET", "/saves", Some(&credential), None).await?;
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
        let result = http::request(
            &server,
            "PUT",
            "/saves",
            Some(&credential),
            Some(json!({
                "expectedRevision": revision, "document": merged.document,
            })),
        )
        .await;
        match result {
            Ok(_) => {
                update(|state| {
                    if !live(state, &run) {
                        return;
                    }
                    state.cloud_pending = Some(super::CloudBandPut {
                        band: merged.band.clone(),
                        local: state.cloud_persisted.local.clone(),
                        merged,
                    });
                    state.cloud_phase = CloudPhase::Applying;
                    state.cloud_detail = "云端已保存，正在核对手环最新存档…".into();
                    state.cloud_reread = Some(run.clone());
                });
                render();
                super::request_band_operation(BandOperation::List {
                    session: run.session,
                })
                .await;
            }
            Err(error) if error.status == 409 => {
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

pub fn applied(session: u64) {
    let accepted = update(|state| {
        if state.session != session {
            return None;
        }
        let pending = state.cloud_pending.as_ref()?;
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
        let run = state.cloud_reread.clone().unwrap_or(CloudRun {
            generation: state.cloud_generation,
            session,
            account_id: state.cloud_persisted.account_id.clone(),
            account_name: state.cloud_account_name.clone(),
        });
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
        if state.session != session {
            return;
        }
        state.cloud_pending = None;
        state.cloud_phase = CloudPhase::Failed;
        state.cloud_detail = format!("云端已保存，但手环尚未应用：{message}");
        state.cloud_running = false;
    });
    render();
}
