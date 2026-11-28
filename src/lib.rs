//! 星光咖啡馆与死神之蝶导入插件（WASM 组件本体）。
//! 纯协议、存档合并逻辑可在宿主机测试；宿主调用集中在 wasm32 的 host 模块。
#![recursion_limit = "256"]
mod cloud;
mod panel_auth;
mod request;
#[path = "host/saves.rs"]
mod saves;
use cafestella_ui::{ModeParams, TransferMode, chunk_label};
use std::sync::atomic::{AtomicBool, Ordering};

static PACK_SEND_ACTIVE: AtomicBool = AtomicBool::new(false);
static PACK_SEND_PENDING: AtomicBool = AtomicBool::new(false);

struct PackSendGuard;

impl PackSendGuard {
    fn try_acquire() -> Option<Self> {
        PACK_SEND_ACTIVE
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| Self)
    }
}

impl Drop for PackSendGuard {
    fn drop(&mut self) {
        PACK_SEND_ACTIVE.store(false, Ordering::Release);
    }
}

fn request_pack_send() -> Option<PackSendGuard> {
    PACK_SEND_PENDING.store(false, Ordering::Relaxed);
    match PackSendGuard::try_acquire() {
        Some(guard) => Some(guard),
        None => {
            PACK_SEND_PENDING.store(true, Ordering::Release);
            None
        }
    }
}

fn take_pending_pack_send() -> bool {
    PACK_SEND_PENDING.swap(false, Ordering::AcqRel)
}

#[cfg(test)]
mod pack_send_guard_tests {
    use super::{PackSendGuard, request_pack_send, take_pending_pack_send};

    #[test]
    fn overlapping_send_requests_are_drained_after_the_active_sender() {
        let first = PackSendGuard::try_acquire().expect("first sender acquires the guard");
        assert!(request_pack_send().is_none());
        assert!(take_pending_pack_send());
        drop(first);
        assert!(request_pack_send().is_some());
    }
}

const MAX_SAVE_SLOTS: usize = 20;
const SAVE_PROTOCOL: u32 = 1;
const INITIAL_WINDOW: usize = TransferMode::Steady.params().initial_window;

#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
#[derive(Clone, Copy)]
struct TransferLimits {
    mode: TransferMode,
    params: ModeParams,
    chunk_bytes: usize,
}
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
impl TransferLimits {
    fn new(mode: TransferMode, chunk_bytes: usize) -> Self {
        Self {
            mode,
            params: mode.params(),
            chunk_bytes,
        }
    }
}
fn wire_limit(params: ModeParams, chunk_bytes: usize) -> usize {
    params.wire_bytes.max(chunk_bytes.div_ceil(3) * 4 + 1024)
}
fn negotiated_window(_mode: TransferMode, _receive_window: Option<u64>, _protocol: u32) -> usize {
    1
}

fn band_10_chunk_limit(device_name: &str, max_chunk: usize) -> usize {
    let name = device_name
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase();
    let is_band_10 = [
        "小米手环10",
        concat!("xiaomi", "smart", "band", "10"),
        concat!("mi", "band", "10"),
        "xiaomiband10",
        "mismartband10",
        "miband10",
    ]
    .iter()
    .filter_map(|prefix| name.strip_prefix(prefix))
    .any(|suffix| matches!(suffix, "" | "nfc" | "nfc版" | "陶瓷版" | "ceramicedition"));
    if is_band_10 {
        max_chunk.min(4 * 1024)
    } else {
        max_chunk
    }
}

fn effective_chunk_bytes(preferred: usize, device_limit: usize) -> usize {
    preferred.min(device_limit).max(1024)
}

fn ack_timeout_ms(mode: TransferMode, rtt_ms: u64) -> u64 {
    let params = mode.params();
    let ceiling = params.stall_floor_ms.max(5000);
    if rtt_ms == 0 {
        return (params.stall_floor_ms + 1000).min(ceiling);
    }
    rtt_ms
        .saturating_mul(2)
        .saturating_add(900)
        .clamp(params.stall_floor_ms, ceiling)
}
fn effective_mode(
    requested: TransferMode,
    protocol: u32,
    band_max_chunk: usize,
    have_capabilities: bool,
) -> (TransferMode, String) {
    if requested != TransferMode::Turbo {
        return (TransferMode::Steady, String::new());
    }
    if !have_capabilities {
        return (TransferMode::Steady, "还没和手环协商完能力".into());
    }
    if protocol < 3 {
        return (
            TransferMode::Steady,
            "手环端应用版本过旧（不支持粗确认）".into(),
        );
    }
    let need = TransferMode::Turbo.params().chunk_bytes;
    if band_max_chunk < need {
        return (
            TransferMode::Steady,
            format!("手环最多只收 {} 分片", chunk_label(band_max_chunk)),
        );
    }
    (TransferMode::Turbo, String::new())
}
fn mark_first_hello_for_session(session: u64, handled_session: &mut Option<u64>) -> bool {
    if *handled_session == Some(session) {
        return false;
    }
    *handled_session = Some(session);
    true
}
fn pack_manifest_invalid(
    has_manifest: bool,
    pack_id: &str,
    chapter_name: &str,
    file_count: usize,
) -> bool {
    !has_manifest || pack_id.is_empty() || chapter_name.is_empty() || file_count == 0
}
fn saves_capability_missing(alive: bool, save_protocol: Option<u32>) -> bool {
    alive && save_protocol.is_none()
}
fn major_version(app_version: &str) -> Option<u32> {
    app_version
        .trim_start_matches(|c: char| !c.is_ascii_digit())
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect::<String>()
        .parse()
        .ok()
}
/// 本作没有旧代版本，不启用母本的 1.x 闸门。
const MIN_APP_MAJOR: u32 = 0;
fn hello_reports_legacy(app_version: &str, supports_saves: bool) -> bool {
    if MIN_APP_MAJOR == 0 {
        return false;
    }
    match major_version(app_version) {
        Some(major) => major < MIN_APP_MAJOR,
        None => !supports_saves,
    }
}
fn resume_index_for_bytes(layout: &[(usize, bool)], done_bytes: usize) -> usize {
    if done_bytes == 0 {
        return 0;
    }
    let mut seen = 0usize;
    for (index, (bytes, is_file_start)) in layout.iter().enumerate() {
        if *is_file_start && seen >= done_bytes {
            return index;
        }
        seen = seen.saturating_add(*bytes);
    }
    layout.len()
}
fn resume_index_for_path(layout: &[(String, bool)], path: &str) -> Option<usize> {
    if path.is_empty() {
        return None;
    }
    layout
        .iter()
        .position(|(item, is_file_start)| *is_file_start && item == path)
}
const MAX_AUTO_RESUME: u8 = 3;
const AUTO_RESUME_WINDOW_MS: u64 = 5 * 60 * 1000;
fn auto_resume_budget(now_ms: u64, window_start_ms: u64, attempts: u8) -> (u8, u64, bool) {
    let expired =
        window_start_ms == 0 || now_ms.saturating_sub(window_start_ms) >= AUTO_RESUME_WINDOW_MS;
    if expired {
        return (1, now_ms, true);
    }
    let used = attempts.saturating_add(1);
    (used, window_start_ms, used <= MAX_AUTO_RESUME)
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Keepalive {
    Ping,
    Hello,
    PackList,
}
fn keepalive_action(supports_ping: bool, beat: u32) -> Keepalive {
    if supports_ping {
        Keepalive::Ping
    } else if beat % 3 == 0 {
        Keepalive::PackList
    } else {
        Keepalive::Hello
    }
}
fn session_loss_exhausted(stalls: u8) -> bool {
    stalls >= 8
}
fn busy_retry_delay_ms(attempt: u8) -> u64 {
    1000_u64.saturating_mul(u64::from(attempt.max(1))).min(8000)
}
fn busy_restart_timer_matches(
    timer_session: Option<u64>,
    session: u64,
    timer_request_id: &str,
    transfer_request_id: &str,
    started: bool,
    connecting: bool,
    delay_ms: u64,
) -> bool {
    !started
        && !connecting
        && delay_ms > 0
        && timer_session == Some(session)
        && timer_request_id == transfer_request_id
}
fn gap_streak_exhausted(streak: u8) -> bool {
    streak >= 12
}
fn pack_commit_verified(
    commit_id: Option<&str>,
    request_id: &str,
    complete_received: bool,
) -> bool {
    !request_id.is_empty() && commit_id.map_or(complete_received, |id| id == request_id)
}
fn ready_response_is_expected(waiting_ready: bool, ready: bool) -> bool {
    waiting_ready && !ready
}
fn ready_wait_expired(deadline_ms: u128, now_ms: u128) -> bool {
    deadline_ms > 0 && now_ms > deadline_ms
}
const TRANSFER_SILENT_MS: u128 = 30_000;
fn transfer_live(
    started: bool,
    ready: bool,
    ready_deadline_ms: u128,
    last_progress_ms: u128,
    now_ms: u128,
) -> bool {
    if !started {
        return false;
    }
    if !ready {
        return ready_deadline_ms > 0 && !ready_wait_expired(ready_deadline_ms, now_ms);
    }
    last_progress_ms > 0 && now_ms.saturating_sub(last_progress_ms) <= TRANSFER_SILENT_MS
}

#[cfg(target_arch = "wasm32")]
extern crate self as astrobox_ng_wit;
#[cfg(target_arch = "wasm32")]
pub use host::wit::{astrobox, exports};

#[cfg(target_arch = "wasm32")]
mod host {
    pub mod wit {
        wit_bindgen::generate!({ path: "wit", world: "psys-world-v4-http", generate_all, pub_export_macro: true, default_bindings_module: "crate::host::wit" });
    }
    use crate::request::{FOLLOWUP_DELAY_MS, PendingRequest, RequestKind, Slot, TimeoutAction};
    use crate::saves;
    use crate::saves::now_ms;
    use crate::{
        INITIAL_WINDOW, Keepalive, MAX_AUTO_RESUME, MAX_SAVE_SLOTS, SAVE_PROTOCOL, TransferLimits,
        ack_timeout_ms, auto_resume_budget, busy_restart_timer_matches, busy_retry_delay_ms,
        effective_mode, gap_streak_exhausted, hello_reports_legacy, keepalive_action,
        mark_first_hello_for_session, negotiated_window, pack_commit_verified,
        ready_response_is_expected, resume_index_for_bytes, resume_index_for_path,
        saves_capability_missing, session_loss_exhausted, transfer_live, wire_limit,
    };
    use astrobox_ng_wit::astrobox::psys_host_v4 as psys_host;
    use astrobox_ng_wit::exports::astrobox::psys_plugin_v4::{
        event::{self, EventType},
        lifecycle,
    };
    use base64::{Engine, engine::general_purpose::STANDARD};
    use cafestella_ui::{
        Action, CHUNK_OPTIONS, DeviceView, ErrorCode, ErrorView, InstalledView, Limits, LogFilter,
        PRESS_TIMEOUT_MS, PackView, Page, ReadingStatsView, RefreshPlan, RefreshStep, ResumeView,
        SaveExportView, SaveImportView, SessionStage, Snapshot, StatusKind, TransferMode,
        TransferView, band_envelope, chunk_label, human_bytes, parse_action, refresh_steps,
    };
    use serde_json::{Value, json};
    use std::collections::BTreeMap;
    use std::fs;
    use std::io::{Read, Seek};
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex, OnceLock};
    use zip::ZipArchive;
    mod clipboard;
    mod cloud;
    mod http;
    mod logger;
    mod render;
    mod server;
    mod web;

    const PACKAGE_NAME: &str = "cn.cafestella.qihe";
    const PANEL_PROBE_TIMEOUT_NS: u64 = 5_000_000_000;
    async fn send_message(addr: &str, payload: &str) -> Result<(), String> {
        psys_host::interconnect::send_qaic_message(
            addr.to_string(),
            PACKAGE_NAME.to_string(),
            payload.to_string(),
        )
        .await
    }
    async fn launch_qa(addr: &str, app: &psys_host::thirdpartyapp::AppInfo) -> Result<(), String> {
        psys_host::thirdpartyapp::launch_qa(
            addr.to_string(),
            app.clone(),
            "pages/index".to_string(),
        )
        .await
    }
    async fn thirdparty_app_list(
        addr: &str,
    ) -> Result<Vec<psys_host::thirdpartyapp::AppInfo>, String> {
        psys_host::thirdpartyapp::get_thirdparty_app_list(addr.to_string()).await
    }
    async fn register_interconnect(addr: &str) -> Result<(), String> {
        psys_host::register::register_interconnect_recv(addr.to_string(), PACKAGE_NAME.to_string())
            .await
    }
    const LIBRARY_DIR: &str = "packs";
    const LIBRARY_INDEX: &str = "index.json";
    const DEFAULT_CHUNK_BYTES: usize = 16384;
    const MAX_PACK_BYTES: usize = 20_000_000;
    const WINDOW_GROWTH_ACKS: usize = 8;
    const POST_COMPLETE_DELAY_MS: u64 = 1500;
    const APP_START_DELAY_MS: u64 = 2000;
    const READY_TIMEOUT_MS: u64 = 3000;
    const MAX_READY_ATTEMPTS: u8 = 2;
    const READY_WAIT_SLACK_MS: u128 = 2_000;
    const PROBE_INTERVAL_MS: u64 = 2500;
    const MAX_PROBE_ATTEMPTS: u32 = 12;
    const HEARTBEAT_INTERVAL_MS: u64 = 5_000;
    const HEARTBEAT_SILENT_MS: u128 = 12_000;
    const HEARTBEAT_MAX_MISSES: u32 = 3;
    const MAX_SAVE_SHARDS: u64 = 64;

    struct PackFile {
        path: String,
        bytes: Arc<Vec<u8>>,
    }
    #[derive(Clone)]
    struct PackMeta {
        name: String,
        pack_id: String,
        chapter_number: usize,
        chapter_name: String,
        file_count: usize,
        total_bytes: usize,
    }
    struct TransferChunk {
        path: Arc<str>,
        append: bool,
        end: bool,
        source: Arc<Vec<u8>>,
        offset: usize,
        bytes: usize,
    }
    struct Transfer {
        request_id: String,
        chunk_bytes: usize,
        mode: TransferMode,
        chunks: Vec<TransferChunk>,
        next_index: usize,
        acked_index: usize,
        in_flight: Vec<(usize, u128)>,
        in_flight_bytes: usize,
        window_size: usize,
        window_cap: usize,
        paused_until_ms: u128,
        acked_bytes: usize,
        speed_kbps: f64,
        speed_window_start: u128,
        speed_window_bytes: usize,
        rtt_ms: u64,
        retry_count: u8,
        stable_acks: usize,
        stall_count: u8,
        session_losses: u8,
        restart_delay_ms: u64,
        gap_streak: u8,
        last_ack_ms: u128,
        last_send_ms: u128,
        protocol: u32,
        ready: bool,
        started: bool,
        waiting_ready: bool,
        ready_attempts: u8,
        ready_deadline_ms: u128,
        last_progress_ms: u128,
        resumed: bool,
    }
    #[derive(Clone)]
    struct InstalledPack {
        id: String,
        name: String,
        chapter_number: usize,
        bytes: usize,
        files: usize,
        commit_request_id: Option<String>,
    }
    #[derive(Clone)]
    struct InstallCheck {
        pack_id: String,
        transfer_id: String,
        device_addr: String,
        complete_received: bool,
    }
    #[derive(Clone)]
    struct ResumeInfo {
        pack_id: String,
        chapter_name: String,
        bytes: usize,
        chunks: usize,
        resume_from: usize,
        received_bytes: usize,
        files_done: usize,
    }
    #[derive(Clone)]
    struct LibraryPack {
        file: String,
        id: String,
        number: usize,
        title: String,
        bytes: usize,
        files: usize,
        minutes: usize,
        scenes: usize,
        dialogues: usize,
    }
    struct State {
        element_id: Option<String>,
        native_ui: bool,
        probe_send_failed: bool,
        panel_probe_pending: bool,
        version: String,
        device_addr: String,
        device_name: String,
        connected: bool,
        alive: bool,
        probe_attempt: u32,
        send_failures: u32,
        session: u64,
        hello_ok_session: Option<u64>,
        heartbeat_misses: u32,
        last_alive_ms: u128,
        stage: SessionStage,
        error: Option<ErrorView>,
        installed_broken: Vec<String>,
        reconnect_pending: bool,
        connect_in_progress: bool,
        auto_resume: Option<(usize, String, u8, u64)>,
        library: Vec<LibraryPack>,
        library_error: String,
        sync_queue: Vec<usize>,
        pending_checked: bool,
        pending_answered: bool,
        status: String,
        status_kind: StatusKind,
        transfer: Option<Transfer>,
        installed: Vec<InstalledPack>,
        cache_bytes: usize,
        cache_files: usize,
        pack_files: Vec<PackFile>,
        pack_meta: Option<PackMeta>,
        chunk_bytes: usize,
        transfer_mode: TransferMode,
        turbo_blocked: String,
        request: Slot,
        refresh_queue: Vec<RefreshStep>,
        resume: Option<ResumeInfo>,
        page: Page,
        auto_launch: bool,
        hover: Option<String>,
        line_filter: Option<String>,
        log_filter: LogFilter,
        pressed: Option<(String, u128)>,
        last_action: String,
        last_action_ms: u128,
        save_auto: Option<Value>,
        save_slots: Vec<Value>,
        saves_error: String,
        save_protocol: Option<u32>,
        saves_unsupported: bool,
        band_version: String,
        window_cap: usize,
        sync_protocol: u32,
        transfer_tick_armed: bool,
        restart_transfer: bool,
        verify_pack: Option<InstallCheck>,
        verify_request: Option<String>,
        verify_attempts: u8,
        supports_ping: bool,
        band_chunk_bytes: usize,
        batch_chunks: usize,
        batch_bytes: usize,
        save_revision_supported: bool,
        band_game_legacy: bool,
        confirm_delete_save: Option<String>,
        saves_busy: bool,
        saves_notice: String,
        save_export: Option<(usize, usize, bool)>,
        save_import: Option<(usize, usize, usize, usize)>,
        stats: Option<ReadingStatsView>,
        stats_error: String,
        stats_supported: bool,
        stats_busy: bool,
        cloud_phase: cloud::CloudPhase,
        account_auth: String,
        cloud_detail: String,
        cloud_account_name: String,
        cloud_bound: bool,
        cloud_qq: String,
        cloud_code: String,
        cloud_expires_at: String,
        cloud_authorization: Option<cloud::DeviceAuthorization>,
        cloud_redeemed: Option<cloud::RedeemedCredential>,
        cloud_device_rotation: Option<(String, String)>,
        cloud_redeem_gate: crate::cloud::RedeemGate,
        cloud_deferred_sync: Option<crate::cloud::DeferredSync>,
        cloud_deferred_ticket: u64,
        cloud_reread: Option<cloud::CloudRun>,
        cloud_generation: u64,
        cloud_running: bool,
        cloud_synced_session: Option<u64>,
        cloud_conflict_retries: u8,
        cloud_persisted: CloudPersisted,
        cloud_persist_failure: bool,
        cloud_server: String,
        cloud_pending: Option<CloudBandPut>,
        band_queue: std::collections::VecDeque<cloud::BandOperation>,
        save_list_session: Option<u64>,
        save_put_session: Option<u64>,
        cloud_put_run: Option<cloud::CloudRun>,
    }
    fn state() -> &'static Mutex<State> {
        static STATE: OnceLock<Mutex<State>> = OnceLock::new();
        STATE.get_or_init(|| {
            Mutex::new(State {
                element_id: None,
                native_ui: false,
                probe_send_failed: false,
                panel_probe_pending: false,
                version: String::new(),
                device_addr: String::new(),
                device_name: String::new(),
                connected: false,
                alive: false,
                probe_attempt: 0,
                send_failures: 0,
                session: 0,
                hello_ok_session: None,
                stage: SessionStage::Idle,
                error: None,
                installed_broken: Vec::new(),
                heartbeat_misses: 0,
                last_alive_ms: 0,
                reconnect_pending: false,
                connect_in_progress: false,
                auto_resume: None,
                library: Vec::new(),
                library_error: String::new(),
                sync_queue: Vec::new(),
                pending_checked: false,
                pending_answered: false,
                status: "先点「连接设备」，再同步补全资源包".into(),
                status_kind: StatusKind::Info,
                transfer: None,
                installed: Vec::new(),
                cache_bytes: 0,
                cache_files: 0,
                pack_files: Vec::new(),
                pack_meta: None,
                chunk_bytes: DEFAULT_CHUNK_BYTES,
                transfer_mode: TransferMode::default(),
                turbo_blocked: String::new(),
                request: Slot::idle(),
                refresh_queue: Vec::new(),
                resume: None,
                page: Page::Push,
                auto_launch: true,
                hover: None,
                line_filter: None,
                log_filter: LogFilter::All,
                pressed: None,
                last_action: String::new(),
                last_action_ms: 0,
                save_auto: None,
                save_slots: Vec::new(),
                saves_error: String::new(),
                save_protocol: None,
                saves_unsupported: false,
                band_version: String::new(),
                window_cap: INITIAL_WINDOW,
                sync_protocol: 2,
                transfer_tick_armed: false,
                restart_transfer: false,
                verify_pack: None,
                verify_request: None,
                verify_attempts: 0,
                supports_ping: false,
                band_chunk_bytes: DEFAULT_CHUNK_BYTES,
                batch_chunks: 0,
                batch_bytes: 0,
                save_revision_supported: false,
                band_game_legacy: false,
                confirm_delete_save: None,
                saves_busy: false,
                saves_notice: String::new(),
                save_export: None,
                save_import: None,
                stats: None,
                stats_error: String::new(),
                stats_supported: false,
                stats_busy: false,
                cloud_server: String::new(),
                cloud_phase: cloud::CloudPhase::Loading,
                account_auth: "idle".into(),
                cloud_detail: String::new(),
                cloud_account_name: String::new(),
                cloud_bound: false,
                cloud_qq: String::new(),
                cloud_code: String::new(),
                cloud_expires_at: String::new(),
                cloud_authorization: None,
                cloud_redeemed: None,
                cloud_device_rotation: None,
                cloud_redeem_gate: crate::cloud::RedeemGate::default(),
                cloud_deferred_sync: None,
                cloud_deferred_ticket: 0,
                cloud_reread: None,
                cloud_generation: 0,
                cloud_running: false,
                cloud_synced_session: None,
                cloud_conflict_retries: 0,
                cloud_persisted: CloudPersisted::default(),
                cloud_persist_failure: false,
                cloud_pending: None,
                band_queue: std::collections::VecDeque::new(),
                save_list_session: None,
                save_put_session: None,
                cloud_put_run: None,
            })
        })
    }
    fn update<T>(action: impl FnOnce(&mut State) -> T) -> T {
        let (result, wake) = {
            let mut state = state().lock().unwrap_or_else(|error| error.into_inner());
            let running = state.cloud_running;
            let result = action(&mut state);
            (
                result,
                running && !state.cloud_running && state.cloud_deferred_sync.is_some(),
            )
        };
        if wake {
            schedule_deferred_cloud_sync();
        }
        result
    }
    fn set_stage(stage: SessionStage) {
        update(|state| {
            if stage > state.stage {
                state.stage = stage;
            }
        });
    }
    fn set_error(code: ErrorCode, detail: impl Into<String>) {
        update(|state| state.error = Some(ErrorView::new(code, detail)));
    }
    fn clear_error() {
        update(|state| state.error = None);
    }
    fn set_status(kind: StatusKind, text: impl Into<String>) {
        update(|state| {
            state.status_kind = kind;
            state.status = text.into();
        });
    }
    fn arm_timer(delay_ms: u64, payload: String) {
        let _ = psys_host::timer::set_timeout(delay_ms, &payload);
    }
    fn arm_install_check(delay_ms: u64, kind: &str) {
        let payload = update(|state| {
            let check = state.verify_pack.as_ref()?;
            Some(
                json!({ "type": "stella.timer", "kind": kind, "session": state.session,
                "transferId": check.transfer_id })
                .to_string(),
            )
        });
        if let Some(payload) = payload {
            arm_timer(delay_ms, payload);
        }
    }
    fn arm_busy_transfer_restart() {
        let timer = update(|state| {
            let transfer = state.transfer.as_ref().filter(|transfer| {
                !state.connect_in_progress && !transfer.started && transfer.restart_delay_ms > 0
            })?;
            Some((
                json!({ "type": "stella.timer", "kind": "restart-transfer", "session": state.session,
                    "requestId": transfer.request_id }).to_string(),
                transfer.restart_delay_ms,
            ))
        });
        if let Some((payload, delay_ms)) = timer {
            arm_timer(delay_ms, payload);
        }
    }
    fn connection_attempt() -> Option<crate::cloud::RedeemGuard<impl FnOnce()>> {
        let acquired = update(|state| {
            if state.connect_in_progress {
                return false;
            }
            state.connect_in_progress = true;
            true
        });
        acquired.then(|| {
            crate::cloud::RedeemGuard::new(|| {
                update(|state| state.connect_in_progress = false);
                arm_busy_transfer_restart();
            })
        })
    }
    fn cancel_busy_recovery() -> bool {
        update(|state| {
            let recovering = state.transfer.as_ref().is_some_and(|transfer| {
                transfer.restart_delay_ms > 0
                    || (transfer.waiting_ready && transfer.session_losses > 0)
            });
            if recovering {
                state.transfer = None;
                state.transfer_tick_armed = false;
                state.pack_meta = None;
                state.pack_files.clear();
            }
            recovering
        })
    }
    fn retry_verify_registration() -> bool {
        let retry = update(|state| {
            if state.verify_pack.is_none() {
                return false;
            }
            state.verify_attempts = state.verify_attempts.saturating_add(1);
            if state.verify_attempts >= 3 {
                state.verify_pack = None;
                state.verify_request = None;
                false
            } else {
                true
            }
        });
        if retry {
            arm_install_check(1500, "verify-register");
        }
        retry
    }
    fn finish_transfer(state: &mut State, complete_received: bool) {
        state.verify_pack =
            state
                .pack_meta
                .as_ref()
                .zip(state.transfer.as_ref())
                .map(|(meta, transfer)| InstallCheck {
                    pack_id: meta.pack_id.clone(),
                    transfer_id: transfer.request_id.clone(),
                    device_addr: state.device_addr.clone(),
                    complete_received,
                });
        state.transfer = None;
        state.transfer_tick_armed = false;
        state.pack_meta = None;
        state.pack_files = Vec::new();
        state.resume = None;
        state.auto_resume = None;
        state.verify_request = None;
        state.verify_attempts = 0;
        state.status = "传输完成，正在核对手环安装状态…".into();
        state.status_kind = StatusKind::Info;
    }

    const CLOUD_STATE_FILE: &str = "cloud-state.json";
    const CLOUD_CONFIG_FILE: &str = "packs/cloud-config.json";
    #[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
    struct CloudPersisted {
        #[serde(default, rename = "accountId")]
        account_id: String,
        #[serde(default, rename = "deviceId")]
        device_id: String,
        #[serde(default)]
        credential: String,
        #[serde(default)]
        local: crate::cloud::LocalState,
        #[serde(
            default,
            rename = "deviceRotationAccount",
            skip_serializing_if = "Option::is_none"
        )]
        device_rotation_account: Option<String>,
        #[serde(default, rename = "accountMigrationPending")]
        account_migration_pending: bool,
    }
    #[derive(Clone)]
    struct CloudBandPut {
        owner: cloud::CloudRun,
        band: crate::cloud::BandSnapshot,
        local: crate::cloud::LocalState,
        merged: crate::cloud::Merged,
    }

    fn discard_cloud_write(state: &mut State) {
        let cancel_write = state.save_put_session.is_some() || state.cloud_put_run.is_some();
        let cancel_request = state
            .request
            .get()
            .is_some_and(|request| cancel_write && request.kind == RequestKind::SavePut);
        if cancel_request {
            state.request = Slot::idle();
        }
        if cancel_write {
            state.saves_busy = false;
        }
        state
            .band_queue
            .retain(|operation| !matches!(operation, cloud::BandOperation::Put { .. }));
        state.cloud_pending = None;
        state.save_put_session = None;
        state.cloud_put_run = None;
    }

    fn invalidate_cloud_work(state: &mut State) {
        let cancel_read = state.request.get().is_some_and(|request| {
            request.kind == RequestKind::SaveList
                && (state.cloud_reread.is_some()
                    || state
                        .cloud_deferred_sync
                        .as_ref()
                        .is_some_and(|pending| pending.accepts(&request.id)))
        });
        if cancel_read {
            state.request = Slot::idle();
            state.saves_busy = false;
        }
        state.cloud_deferred_sync = None;
        state.cloud_reread = None;
        state.cloud_synced_session = None;
        state.cloud_conflict_retries = 0;
        state.band_queue.clear();
        state.save_list_session = None;
        discard_cloud_write(state);
    }
    fn random_cloud_id() -> Result<String, http::ApiFailure> {
        http::random_id().map_err(http::ApiFailure::transport)
    }
    fn replace_cloud_state(text: &str) -> Result<(), String> {
        let temporary = format!("{CLOUD_STATE_FILE}.tmp");
        fs::write(&temporary, text)
            .and_then(|_| fs::rename(&temporary, CLOUD_STATE_FILE))
            .map_err(|error| error.to_string())
    }
    fn save_cloud_state() -> Result<(), String> {
        crate::cloud::write_locked(state(), |state| {
            let text =
                serde_json::to_string(&state.cloud_persisted).map_err(|error| error.to_string())?;
            replace_cloud_state(&text)
        })
    }
    fn confirm_cloud_migration() -> Result<bool, String> {
        let mut state = state().lock().unwrap_or_else(|error| error.into_inner());
        if !state.cloud_persisted.account_migration_pending {
            return Ok(false);
        }
        if state.cloud_running {
            return Err("账号操作仍在进行，请稍后确认迁移".into());
        }
        if state.account_auth != "authorized"
            || !state.cloud_bound
            || state.cloud_persisted.credential.is_empty()
        {
            return Err("请先完成 AstroBox 授权与 QQ 绑定".into());
        }
        let mut persisted = state.cloud_persisted.clone();
        persisted.account_migration_pending = false;
        let text = serde_json::to_string(&persisted).map_err(|error| error.to_string())?;
        replace_cloud_state(&text)?;
        state.cloud_persisted = persisted;
        Ok(true)
    }
    fn assign_ids_and_save_cloud_state(
        session: u64,
        band: &crate::cloud::BandSnapshot,
    ) -> Result<(), String> {
        let mut state = state().lock().unwrap_or_else(|error| error.into_inner());
        if state.session != session {
            return Err("连接已变化，忽略旧存档回包".into());
        }
        let candidate = crate::cloud::assign_ids_transactionally(
            &state.cloud_persisted.local,
            band,
            now_ms(),
            &mut crate::cloud::RandomIds,
            |local| {
                let mut persisted = state.cloud_persisted.clone();
                persisted.local = local.clone();
                let text = serde_json::to_string(&persisted).map_err(|error| error.to_string())?;
                replace_cloud_state(&text)
            },
        )?;
        state.cloud_persisted.local = candidate;
        Ok(())
    }
    /// 只有基线/观察快照真正落盘，才允许对外宣称云同步完成。
    fn persist_cloud_success(
        run: cloud::CloudRun,
        local: crate::cloud::LocalState,
        detail: String,
    ) {
        let previous = update(|state| state.cloud_persisted.local.clone());
        update(|state| state.cloud_persisted.local = local);
        match save_cloud_state() {
            Ok(()) => {
                update(|state| {
                    if !cloud::live_for_ui(state, &run) {
                        return;
                    }
                    state.cloud_phase = cloud::CloudPhase::Synced;
                    state.cloud_detail = detail;
                    state.cloud_running = false;
                });
            }
            Err(error) => {
                tracing::warn!(%error, "cloud baseline could not be persisted");
                update(|state| {
                    if state.cloud_generation != run.generation {
                        return;
                    }
                    state.cloud_persisted.local = previous;
                    state.cloud_synced_session = None;
                    state.cloud_persist_failure = true;
                    state.cloud_phase = cloud::CloudPhase::Failed;
                    state.cloud_detail =
                        "云端与手环已写入，但本地同步基线保存失败；请重试，未标记为完整同步".into();
                    state.cloud_running = false;
                });
            }
        }
        render();
    }
    fn load_cloud() {
        if let Ok(text) = fs::read_to_string(CLOUD_CONFIG_FILE)
            && let Ok(value) = serde_json::from_str::<Value>(&text)
            && let Some(server) = value.get("server").and_then(Value::as_str)
        {
            update(|state| state.cloud_server = server.trim_end_matches('/').to_string());
        }
        if let Ok(text) = fs::read_to_string(CLOUD_STATE_FILE) {
            match serde_json::from_str::<CloudPersisted>(&text) {
                Ok(saved) => update(|state| state.cloud_persisted = saved),
                Err(error) => {
                    tracing::warn!(%error, "cloud state unreadable; cloud sync will rebuild its baseline")
                }
            }
        }
    }
    fn band_is_free(state: &State, session: u64) -> bool {
        state.session == session
            && state.connected
            && state.save_protocol.is_some()
            && !state.request.busy()
            && state.refresh_queue.is_empty()
            && !state
                .transfer
                .as_ref()
                .is_some_and(|transfer| transfer.started)
            && !state.saves_busy
    }
    fn schedule_deferred_cloud_sync() {
        arm_timer(
            FOLLOWUP_DELAY_MS,
            json!({ "type": "stella.timer", "kind": "cloud-deferred" }).to_string(),
        );
    }
    fn deferred_read_failed(session: u64, account: &str, id: Option<&str>) {
        let retry = update(|state| {
            let Some(pending) = state.cloud_deferred_sync.as_mut() else {
                return false;
            };
            if pending.session != session || pending.account != account || !pending.fail(id) {
                return false;
            }
            state.cloud_detail = if pending.exhausted() {
                "自动同步读取失败，请点同步重试".into()
            } else {
                "自动同步读取失败，将重试；也可点同步手动重试".into()
            };
            !pending.exhausted()
        });
        if retry {
            schedule_deferred_cloud_sync();
        }
        render();
    }
    async fn request_band_operation(operation: cloud::BandOperation) {
        let session = match operation {
            cloud::BandOperation::List { session }
            | cloud::BandOperation::DeferredList { session, .. } => session,
            cloud::BandOperation::Put { ref run, .. } => run.session,
        };
        update(|state| {
            if state.session == session
                && !state
                    .band_queue
                    .iter()
                    .any(|queued| match (queued, &operation) {
                        (
                            cloud::BandOperation::DeferredList {
                                session: a,
                                account: b,
                                ticket: c,
                            },
                            cloud::BandOperation::DeferredList {
                                session: x,
                                account: y,
                                ticket: z,
                            },
                        ) => a == x && b == y && c == z,
                        _ => std::mem::discriminant(queued) == std::mem::discriminant(&operation),
                    })
            {
                state.band_queue.push_back(operation);
            }
        });
        pump_band_queue().await;
    }
    async fn pump_band_queue() {
        let next = update(|state| {
            let session = state.session;
            if !band_is_free(state, session) {
                return None;
            }
            let account = state.cloud_persisted.account_id.clone();
            let pending = state.cloud_deferred_sync.clone();
            crate::cloud::pop_valid_operation(&mut state.band_queue, |operation| match operation {
                cloud::BandOperation::DeferredList {
                    session: owner,
                    account: owner_account,
                    ticket,
                } => {
                    *owner == session
                        && *owner_account == account
                        && pending
                            .as_ref()
                            .is_some_and(|p| p.queued_for(*owner, owner_account, *ticket))
                        && state.cloud_bound
                        && !state.cloud_persisted.credential.is_empty()
                        && state.cloud_persisted.device_rotation_account.is_none()
                        && state.cloud_redeemed.is_none()
                }
                _ => true,
            })
        });
        let Some(operation) = next else { return };
        match operation {
            cloud::BandOperation::List { session } => {
                update(|state| state.save_list_session = Some(session));
                request_save_list().await;
            }
            cloud::BandOperation::DeferredList {
                session,
                account,
                ticket,
            } => {
                let valid = update(|state| {
                    state.session == session
                        && state.cloud_persisted.account_id == account
                        && state.cloud_bound
                        && !state.cloud_persisted.credential.is_empty()
                        && state.cloud_persisted.device_rotation_account.is_none()
                        && state.cloud_redeemed.is_none()
                        && state
                            .cloud_deferred_sync
                            .as_ref()
                            .is_some_and(|pending| pending.queued_for(session, &account, ticket))
                });
                if valid {
                    update(|state| state.save_list_session = Some(session));
                    request_deferred_save_list(session, account, ticket).await;
                } else {
                    arm_timer(
                        FOLLOWUP_DELAY_MS,
                        json!({ "type": "stella.timer", "kind": "band-pump", "session": session })
                            .to_string(),
                    );
                }
            }
            cloud::BandOperation::Put { run, band } => {
                if cloud::verify_band_write(&run).await.is_err() {
                    return;
                }
                let run_copy = run.clone();
                let accepted = update(|state| {
                    if !cloud::band_write_live(state, &run) {
                        return false;
                    }
                    state.save_put_session = Some(run.session);
                    state.cloud_put_run = Some(run);
                    true
                });
                if accepted {
                    request_cloud_save_put(run_copy, band.slots, band.auto_save).await;
                }
            }
        }
    }
    fn build_chunks(files: &[PackFile], chunk_bytes: usize) -> Vec<TransferChunk> {
        let mut chunks = Vec::new();
        for file in files {
            let total = file.bytes.len().div_ceil(chunk_bytes).max(1);
            let path: Arc<str> = Arc::from(file.path.as_str());
            for (index, chunk) in file.bytes.chunks(chunk_bytes).enumerate() {
                chunks.push(TransferChunk {
                    path: Arc::clone(&path),
                    append: index > 0,
                    end: index + 1 == total,
                    source: Arc::clone(&file.bytes),
                    offset: index * chunk_bytes,
                    bytes: chunk.len(),
                });
            }
        }
        chunks
    }
    fn transfer_with_chunks(
        limits: TransferLimits,
        chunks: Vec<TransferChunk>,
        window_cap: usize,
        protocol: u32,
    ) -> Transfer {
        Transfer {
            request_id: format!("pack-{}", now_ms()),
            chunk_bytes: limits.chunk_bytes,
            mode: limits.mode,
            chunks,
            next_index: 0,
            acked_index: 0,
            in_flight: Vec::new(),
            in_flight_bytes: 0,
            window_size: limits.params.initial_window.min(window_cap),
            window_cap,
            paused_until_ms: 0,
            acked_bytes: 0,
            speed_kbps: 0.0,
            speed_window_start: now_ms(),
            speed_window_bytes: 0,
            rtt_ms: 0,
            retry_count: 0,
            stable_acks: 0,
            stall_count: 0,
            session_losses: 0,
            restart_delay_ms: 0,
            gap_streak: 0,
            last_ack_ms: 0,
            last_send_ms: 0,
            protocol,
            ready: false,
            started: false,
            waiting_ready: false,
            ready_attempts: 0,
            ready_deadline_ms: 0,
            last_progress_ms: 0,
            resumed: false,
        }
    }
    fn prefix_bytes(chunks: &[TransferChunk], count: usize) -> usize {
        chunks
            .iter()
            .take(count.min(chunks.len()))
            .map(|chunk| chunk.bytes)
            .sum()
    }
    fn begin_packet(meta: &PackMeta, transfer: &Transfer) -> String {
        let params = transfer.mode.params();
        json!({
        "type": "stella.files.begin", "requestId": transfer.request_id, "name": meta.name,
        "packId": meta.pack_id, "chapterNumber": meta.chapter_number, "chapterName": meta.chapter_name,
        "files": meta.file_count, "bytes": meta.total_bytes, "chunks": transfer.chunks.len(),
        "chunkBytes": transfer.chunk_bytes, "window": transfer.window_cap,
        "mode": transfer.mode.wire(), "ackEvery": params.ack_every, "ackMs": params.ack_ms,
        "ack": "batch", "sync": transfer.protocol,
    }).to_string()
    }
    fn locate_library_dir() -> Result<PathBuf, String> {
        let nested = PathBuf::from(LIBRARY_DIR);
        if nested.join(LIBRARY_INDEX).exists() {
            return Ok(nested);
        }
        let flat = PathBuf::from(".");
        if flat.join(LIBRARY_INDEX).exists() {
            return Ok(flat);
        }
        let cwd = std::env::current_dir()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|_| "未知".into());
        let visible = fs::read_dir(".")
            .map(|entries| {
                entries
                    .flatten()
                    .take(12)
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("、")
            })
            .unwrap_or_else(|_| "无法列目录".into());
        Err(format!(
            "找不到 {LIBRARY_DIR}/{LIBRARY_INDEX}（当前目录 {cwd}，可见文件：{visible}）"
        ))
    }
    fn load_library() -> Result<Vec<LibraryPack>, String> {
        let root = locate_library_dir()?;
        let index_path = root.join(LIBRARY_INDEX);
        let raw = fs::read(&index_path)
            .map_err(|error| format!("读取 {} 失败：{error}", index_path.display()))?;
        let parsed: Value = serde_json::from_slice(&raw)
            .map_err(|error| format!("{} 不是合法 JSON：{error}", index_path.display()))?;
        let entries = parsed
            .get("packs")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut packs = Vec::new();
        for entry in entries {
            let Some(file) = entry.get("file").and_then(Value::as_str) else {
                continue;
            };
            let Some(id) = entry.get("id").and_then(Value::as_str) else {
                continue;
            };
            if !root.join(file).exists() {
                return Err(format!("资源包文件缺失：{file}"));
            }
            packs.push(LibraryPack {
                file: file.into(),
                id: id.into(),
                number: entry.get("number").and_then(Value::as_u64).unwrap_or(0) as usize,
                title: entry
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or(id)
                    .into(),
                bytes: entry.get("bytes").and_then(Value::as_u64).unwrap_or(0) as usize,
                files: entry.get("files").and_then(Value::as_u64).unwrap_or(0) as usize,
                minutes: entry.get("minutes").and_then(Value::as_u64).unwrap_or(0) as usize,
                scenes: entry.get("scenes").and_then(Value::as_u64).unwrap_or(0) as usize,
                dialogues: entry.get("dialogues").and_then(Value::as_u64).unwrap_or(0) as usize,
            });
        }
        if packs.is_empty() {
            return Err("插件内没有补全资源包".into());
        }
        packs.sort_by_key(|pack| pack.number);
        Ok(packs)
    }
    fn library_summary(packs: &[LibraryPack]) -> String {
        let bytes: usize = packs.iter().map(|pack| pack.bytes).sum();
        let files: usize = packs.iter().map(|pack| pack.files).sum();
        format!(
            "{} 个补全资源包 · {files} 个文件 · {}",
            packs.len(),
            human_bytes(bytes)
        )
    }
    fn find_library_pack(number: usize) -> Option<LibraryPack> {
        state()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .library
            .iter()
            .find(|pack| pack.number == number)
            .cloned()
    }
    async fn start_embedded_transfer(number: usize) {
        let blocked = update(|state| {
            if state.band_game_legacy {
                Some("手环端游戏版本不兼容，请更新后再同步")
            } else if state.verify_pack.is_some() {
                Some("正在核对手环安装状态，请等核对结束再推送")
            } else if state.transfer.as_ref().is_some_and(|transfer| {
                transfer_live(
                    transfer.started,
                    transfer.ready,
                    transfer.ready_deadline_ms,
                    transfer.last_progress_ms,
                    now_ms(),
                )
            }) {
                Some("已有资源包正在推送")
            } else {
                None
            }
        });
        if let Some(message) = blocked {
            set_status(StatusKind::Warn, message);
            render();
            return;
        }
        let Some(pack) = find_library_pack(number) else {
            set_status(
                StatusKind::Bad,
                format!("找不到编号为 {number} 的资源包，请检查资源包清单"),
            );
            render();
            return;
        };
        let path = match locate_library_dir() {
            Ok(root) => root.join(&pack.file),
            Err(message) => {
                set_status(StatusKind::Bad, message);
                render();
                return;
            }
        };
        let archive = match fs::File::open(&path) {
            Ok(archive) => archive,
            Err(error) => {
                set_status(StatusKind::Bad, format!("读取补全资源包失败：{error}"));
                render();
                return;
            }
        };
        if archive
            .metadata()
            .map(|metadata| metadata.len() > MAX_PACK_BYTES as u64)
            .unwrap_or(true)
        {
            set_error(ErrorCode::BadPack, format!("{} 体积异常", pack.title));
            set_status(
                StatusKind::Bad,
                format!("{} 体积异常，请重新安装插件", pack.title),
            );
            render();
            return;
        }
        let (mut meta, files) = match parse_pack(archive) {
            Ok(value) => value,
            Err(message) => {
                set_error(ErrorCode::BadPack, format!("{}：{message}", pack.title));
                set_status(StatusKind::Bad, format!("{}：{message}", pack.title));
                render();
                return;
            }
        };
        meta.name = pack.title.clone();
        let mut message = String::new();
        let mut kind = StatusKind::Good;
        update(|state| {
            let (mode, blocked) = effective_mode(
                state.transfer_mode,
                state.sync_protocol,
                state.band_chunk_bytes,
                state.save_protocol.is_some(),
            );
            state.turbo_blocked = blocked;
            let chunk_bytes =
                super::effective_chunk_bytes(state.chunk_bytes, state.band_chunk_bytes);
            let chunks = build_chunks(&files, chunk_bytes);
            let count = chunks.len();
            let matches_resume = state
                .resume
                .as_ref()
                .map(|pending| pending.pack_id == meta.pack_id && pending.bytes == meta.total_bytes)
                .unwrap_or(false);
            let limits = TransferLimits::new(mode, chunk_bytes);
            state.transfer = Some(transfer_with_chunks(
                limits,
                chunks,
                state.window_cap,
                state.sync_protocol,
            ));
            state.transfer_tick_armed = false;
            state.verify_pack = None;
            state.verify_request = None;
            state.verify_attempts = 0;
            state.pack_files = files;
            state.pack_meta = Some(meta.clone());
            if matches_resume {
                message = format!(
                    "{}（阅读约 {} 分钟）与未完成传输匹配，正在接着传",
                    meta.name, pack.minutes
                );
            } else {
                if state.resume.is_some() {
                    state.resume = None;
                    kind = StatusKind::Warn;
                }
                message = format!(
                    "正在同步 {}（全文阅读约 {} 分钟 · {count} 个分片 · {}档）",
                    meta.name,
                    pack.minutes,
                    mode.label()
                );
            }
        });
        set_status(kind, message);
        render();
        start_transfer().await;
    }
    async fn resume_transfer() {
        let (target, busy) = {
            let current = state().lock().unwrap_or_else(|error| error.into_inner());
            let now = now_ms();
            let busy = current.transfer.as_ref().is_some_and(|transfer| {
                transfer_live(
                    transfer.started,
                    transfer.ready,
                    transfer.ready_deadline_ms,
                    transfer.last_progress_ms,
                    now,
                )
            });
            if busy {
                (None, true)
            } else {
                let pack_id = current.resume.as_ref().map(|item| item.pack_id.clone());
                (
                    pack_id.and_then(|id| {
                        current
                            .library
                            .iter()
                            .find(|pack| pack.id == id)
                            .map(|pack| pack.number)
                    }),
                    false,
                )
            }
        };
        match target {
            Some(number) => start_embedded_transfer(number).await,
            None if busy => {
                set_status(StatusKind::Warn, "上一轮传输还没结束，请稍后重试");
                render();
            }
            None => {
                set_status(
                    StatusKind::Warn,
                    "手环上没有可继续的断点，请在推送页重新同步补全资源包",
                );
                render();
            }
        }
    }
    async fn queue_sync(numbers: Vec<usize>) {
        let first = {
            let mut current = state().lock().unwrap_or_else(|error| error.into_inner());
            current.sync_queue = numbers;
            if current.sync_queue.is_empty() {
                None
            } else {
                Some(current.sync_queue.remove(0))
            }
        };
        save_persisted();
        match first {
            Some(number) => start_embedded_transfer(number).await,
            None => {
                set_status(StatusKind::Info, "没有需要同步的资源包");
                render();
            }
        }
    }
    fn pop_sync_queue() -> Option<(usize, usize)> {
        let result = {
            let mut current = state().lock().unwrap_or_else(|error| error.into_inner());
            if current.sync_queue.is_empty() {
                None
            } else {
                let number = current.sync_queue.remove(0);
                Some((number, current.sync_queue.len()))
            }
        };
        if result.is_some() {
            save_persisted();
        }
        result
    }
    fn parse_pack(reader: impl Read + Seek) -> Result<(PackMeta, Vec<PackFile>), String> {
        let mut archive = ZipArchive::new(reader).map_err(|_| "资源包无法读取".to_string())?;
        let mut meta = PackMeta {
            name: String::new(),
            pack_id: String::new(),
            chapter_number: 0,
            chapter_name: String::new(),
            file_count: 0,
            total_bytes: 0,
        };
        let mut files = Vec::new();
        let mut has_manifest = false;
        for index in 0..archive.len() {
            let entry = archive
                .by_index(index)
                .map_err(|_| "资源包条目错误".to_string())?;
            if entry.is_dir() {
                continue;
            }
            let path = entry.name().replace('\\', "/");
            if path.starts_with('/') || path.split('/').any(|part| part == ".." || part.is_empty())
            {
                return Err("资源包路径无效".into());
            }
            let remaining = MAX_PACK_BYTES.saturating_sub(meta.total_bytes);
            if entry.size() > remaining as u64 {
                return Err("资源包解压后过大".into());
            }
            let mut bytes = Vec::with_capacity(entry.size() as usize);
            entry
                .take(remaining as u64 + 1)
                .read_to_end(&mut bytes)
                .map_err(|_| "资源包读取失败".to_string())?;
            if bytes.len() > remaining {
                return Err("资源包解压后过大".into());
            }
            if path == "pack.txt" {
                let manifest: Value =
                    serde_json::from_slice(&bytes).map_err(|_| "资源包清单无效".to_string())?;
                meta.pack_id = manifest
                    .get("packId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                meta.chapter_number = manifest
                    .get("chapterNumber")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize;
                meta.chapter_name = manifest
                    .get("chapterName")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                has_manifest = true;
            }
            meta.total_bytes += bytes.len();
            meta.file_count += 1;
            files.push(PackFile {
                path,
                bytes: Arc::new(bytes),
            });
        }
        if crate::pack_manifest_invalid(
            has_manifest,
            &meta.pack_id,
            &meta.chapter_name,
            files.len(),
        ) {
            return Err("资源包元数据无效".into());
        }
        Ok((meta, files))
    }
    fn snapshot() -> Snapshot {
        let current = state().lock().unwrap_or_else(|error| error.into_inner());
        let (mode, mode_blocked) = effective_mode(
            current.transfer_mode,
            current.sync_protocol,
            current.band_chunk_bytes,
            current.save_protocol.is_some(),
        );
        let library: Vec<PackView> = current
            .library
            .iter()
            .map(|pack| PackView {
                number: pack.number,
                id: pack.id.clone(),
                title: pack.title.clone(),
                minutes: pack.minutes,
                bytes: pack.bytes,
                files: pack.files,
                scenes: pack.scenes,
                dialogues: pack.dialogues,
                installed: current.installed.iter().any(|record| record.id == pack.id),
                queued: current.sync_queue.contains(&pack.number),
                active: current
                    .pack_meta
                    .as_ref()
                    .is_some_and(|meta| meta.chapter_number == pack.number),
            })
            .collect();
        let installed: Vec<InstalledView> = current
            .installed
            .iter()
            .map(|record| InstalledView {
                id: record.id.clone(),
                name: record.name.clone(),
                bytes: record.bytes,
                files: record.files,
                stale: !current.library.iter().any(|pack| pack.id == record.id),
            })
            .collect();
        let transfer = current.transfer.as_ref().map(|transfer| {
            let total = current
                .pack_meta
                .as_ref()
                .map_or(0, |meta| meta.total_bytes);
            let received = transfer.acked_bytes;
            let percent = if total > 0 {
                ((received as u64 * 100) / total as u64).min(100) as u32
            } else {
                0
            };
            TransferView {
                chapter: current
                    .pack_meta
                    .as_ref()
                    .map_or_else(String::new, |meta| meta.chapter_name.clone()),
                percent,
                received,
                total,
                chunks_done: transfer.acked_index,
                chunks_total: transfer.chunks.len(),
                speed_kbps: transfer.speed_kbps,
                rtt_ms: transfer.rtt_ms,
                retries: transfer.retry_count,
                resumed: transfer.resumed,
                ready: transfer.ready,
                started: transfer.started,
                stalled: !transfer_live(
                    transfer.started,
                    transfer.ready,
                    transfer.ready_deadline_ms,
                    transfer.last_progress_ms,
                    now_ms(),
                ),
                chunk_bytes: transfer.chunk_bytes,
            }
        });
        let resume = current.resume.as_ref().map(|pending| ResumeView {
            pack_id: pending.pack_id.clone(),
            chapter: pending.chapter_name.clone(),
            percent: if pending.bytes > 0 {
                (pending.received_bytes * 100 / pending.bytes) as u32
            } else {
                0
            },
            received: pending.received_bytes,
            total: pending.bytes,
            files_done: pending.files_done,
            resume_from: pending.resume_from,
        });
        let resume_checking = current.connected
            && current.alive
            && current.pending_checked
            && !current.pending_answered
            && current.resume.is_none()
            && !current
                .transfer
                .as_ref()
                .is_some_and(|transfer| transfer.started);
        let logs = if current.page == Page::Settings {
            logger::snapshot()
        } else {
            Vec::new()
        };
        let (log_warns, log_errors) = logger::counts();
        Snapshot {
            native_ui: current.native_ui,
            probe_send_failed: current.probe_send_failed,
            panel_probe_pending: current.panel_probe_pending,
            page: current.page,
            version: current.version.clone(),
            stage: current.stage,
            error: current.error.clone(),
            installed_broken: current.installed_broken.clone(),
            device: DeviceView {
                name: current.device_name.clone(),
                addr: current.device_addr.clone(),
                connected: current.connected,
                alive: current.alive,
                probe_attempt: current.probe_attempt,
                probe_max: MAX_PROBE_ATTEMPTS,
            },
            library,
            library_error: current.library_error.clone(),
            installed,
            transfer,
            verifying_install: current.verify_pack.is_some(),
            resume,
            resume_checking,
            cache_bytes: current.cache_bytes,
            cache_files: current.cache_files,
            chunk_bytes: current.chunk_bytes,
            transfer_mode: mode,
            turbo_blocked: if mode_blocked.is_empty() {
                current.turbo_blocked.clone()
            } else {
                mode_blocked
            },
            queue: current.sync_queue.clone(),
            status: current.status.clone(),
            status_kind: current.status_kind,
            auto_launch: current.auto_launch,
            hover: current.hover.clone(),
            pressed: current
                .pressed
                .as_ref()
                .filter(|(_, at)| now_ms().saturating_sub(*at) < PRESS_TIMEOUT_MS)
                .map(|(id, _)| id.clone()),
            line_filter: current.line_filter.clone(),
            save_auto: current.save_auto.clone(),
            save_slots: current.save_slots.clone(),
            saves_error: current.saves_error.clone(),
            confirm_delete_save: current.confirm_delete_save.clone(),
            save_protocol: current.save_protocol,
            saves_unsupported: current.saves_unsupported,
            saves_busy: current.saves_busy,
            band_version: current.band_version.clone(),
            band_game_legacy: current.band_game_legacy,
            saves_notice: current.saves_notice.clone(),
            save_export: current
                .save_export
                .map(|(bytes, slots, verified)| SaveExportView {
                    bytes,
                    slots,
                    verified,
                }),
            save_import: current
                .save_import
                .map(
                    |(incoming, duplicates, existing, _truncated)| SaveImportView {
                        incoming,
                        duplicates,
                        existing,
                    },
                ),
            cloud_phase: current.cloud_phase.wire().into(),
            cloud_detail: current.cloud_detail.clone(),
            cloud_migration_pending: current.cloud_persisted.account_migration_pending,
            cloud_migration_ready: current.account_auth == "authorized"
                && current.cloud_bound
                && !current.cloud_persisted.credential.is_empty(),
            cloud_account_name: current.cloud_account_name.clone(),
            cloud_qq: current.cloud_qq.clone(),
            cloud_code: current.cloud_code.clone(),
            cloud_expires_at: current.cloud_expires_at.clone(),
            stats: current.stats.clone(),
            stats_error: current.stats_error.clone(),
            stats_supported: current.stats_supported,
            stats_busy: current.stats_busy,
            logs,
            log_errors,
            log_warns,
            log_filter: current.log_filter,
            brand: brand_image(),
            limits: Limits {
                request_timeout_ms: RequestKind::PackList.timeout_ms(),
                saves_timeout_ms: RequestKind::SaveList.timeout_ms(),
                retry_delay_ms: mode.params().tick_ms,
                max_retries: mode.params().give_up_stalls,
                initial_window: mode.params().initial_window.min(current.window_cap),
                probe_interval_ms: HEARTBEAT_INTERVAL_MS,
                probe_attempts: MAX_PROBE_ATTEMPTS,
                max_pack_bytes: MAX_PACK_BYTES,
            },
        }
    }
    fn render() {
        let element_id = state()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .element_id
            .clone();
        let Some(element_id) = element_id else { return };
        render::paint(&element_id, &cafestella_ui::build(&snapshot()));
    }
    async fn launch_app() {
        if update(|state| state.verify_pack.is_some()) {
            set_status(StatusKind::Warn, "正在核对手环安装状态，请稍候");
            render();
            return;
        }
        let addr = state()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .device_addr
            .clone();
        if addr.is_empty() {
            set_status(StatusKind::Warn, "先点「连接设备」把手环连上，再打开游戏");
            render();
            return;
        }
        let Some(_attempt) = connection_attempt() else {
            return;
        };
        update(|state| {
            state.alive = false;
            state.probe_attempt = 0;
            state.session = state.session.wrapping_add(1);
        });
        let outcome = launch_watch_app(&addr).await;
        let (kind, text) = match outcome {
            LaunchOutcome::Launched => (
                StatusKind::Good,
                "已打开《星光咖啡馆与死神之蝶》，正在等待它回应…".to_string(),
            ),
            other => (StatusKind::Warn, other.hint()),
        };
        set_status(kind, text);
        render();
        arm_probe(APP_START_DELAY_MS, update(|state| state.session));
    }
    fn parse_event_payload(payload: &str) -> String {
        if let Ok(value) = serde_json::from_str::<Value>(payload) {
            if value.get("type").is_some() {
                return payload.to_string();
            }
            let text = if let Some(text) = value.get("payloadText").and_then(Value::as_str) {
                text.to_string()
            } else if let Some(inner) = value.get("payload") {
                inner
                    .as_str()
                    .map_or_else(|| inner.to_string(), str::to_string)
            } else {
                payload.to_string()
            };
            if let Ok(value) = serde_json::from_str::<Value>(&text)
                && let Some(inner) = value.get("str").and_then(Value::as_str)
            {
                return inner.to_string();
            }
            return text;
        }
        payload.into()
    }
    fn inline_asset(relative: &str, mime: &str) -> Option<Arc<str>> {
        let bytes = fs::read(relative).ok()?;
        Some(Arc::from(format!(
            "data:{mime};base64,{}",
            STANDARD.encode(&bytes)
        )))
    }
    fn brand_image() -> Option<Arc<str>> {
        static CACHE: OnceLock<Option<Arc<str>>> = OnceLock::new();
        CACHE
            .get_or_init(|| inline_asset("icon.png", "image/png"))
            .clone()
    }
    fn plugin_version() -> String {
        fs::read_to_string("manifest.json")
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|value| {
                value
                    .get("version")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_default()
    }
    fn chunk_payload(transfer: &Transfer, index: usize) -> String {
        let chunk = &transfer.chunks[index];
        json!({ "type": "stella.files.chunk", "requestId": transfer.request_id, "index": index,
        "path": chunk.path.as_ref(), "append": chunk.append, "end": chunk.end,
        "data": STANDARD.encode(&chunk.source[chunk.offset..chunk.offset + chunk.bytes]) })
        .to_string()
    }
    fn next_packet() -> Option<(String, String, usize)> {
        let mut guard = state().lock().unwrap_or_else(|error| error.into_inner());
        if guard.device_addr.is_empty() {
            return None;
        }
        let addr = guard.device_addr.clone();
        let transfer = guard.transfer.as_mut()?;
        if !transfer.started
            || !transfer.ready
            || transfer.next_index >= transfer.chunks.len()
            || transfer.paused_until_ms > now_ms()
            || !transfer.in_flight.is_empty()
        {
            return None;
        }
        let params = transfer.mode.params();
        let limit = wire_limit(params, transfer.chunk_bytes);
        let index = transfer.next_index;
        let payload = chunk_payload(transfer, index);
        if payload.len() > limit {
            tracing::warn!(
                index,
                bytes = payload.len(),
                limit,
                "chunk payload over the wire limit"
            );
            return None;
        }
        let sent_at = now_ms();
        transfer.next_index += 1;
        transfer.in_flight.push((index, sent_at));
        transfer.in_flight_bytes = transfer.chunks[index].bytes;
        transfer.last_send_ms = sent_at;
        Some((addr, payload, index))
    }
    fn clear_request(id: &str) {
        update(|state| {
            state.request.clear_if_matches(id);
        });
        arm_timer(
            FOLLOWUP_DELAY_MS,
            json!({ "type": "stella.timer", "kind": "band-pump" }).to_string(),
        );
    }
    fn settle_refresh_step() {
        if update(|state| !state.refresh_queue.is_empty()) {
            arm_timer(
                FOLLOWUP_DELAY_MS,
                json!({ "type": "stella.timer", "kind": "refresh-next" }).to_string(),
            );
        }
    }
    async fn run_refresh_step(step: RefreshStep) {
        match step {
            RefreshStep::PackList => request_pack_list(false).await,
            RefreshStep::SaveList => {
                if !update(|state| matches!(state.status_kind, StatusKind::Bad)) {
                    set_status(StatusKind::Info, "正在读取手环存档…");
                }
                request_save_list().await;
            }
            RefreshStep::StatsList => {
                if !update(|state| matches!(state.status_kind, StatusKind::Bad)) {
                    set_status(StatusKind::Info, "正在读取手环上的阅读统计…");
                }
                request_stats().await;
            }
        }
    }
    async fn dispatch_request(kind: RequestKind, payload: String, id: String, probe: bool) {
        dispatch_request_owned(kind, payload, id, probe, None).await;
    }
    async fn dispatch_request_owned(
        kind: RequestKind,
        payload: String,
        id: String,
        probe: bool,
        deferred: Option<(u64, String, u64)>,
    ) {
        if kind == RequestKind::SavePut {
            let cloud_write = update(|state| state.save_put_session.is_some());
            let run = update(|state| state.cloud_put_run.clone());
            if cloud_write {
                let Some(run) = run else {
                    return;
                };
                if cloud::verify_band_write(&run).await.is_err() {
                    return;
                }
            }
        }
        let (addr, session, busy) = {
            let current = state().lock().unwrap_or_else(|error| error.into_inner());
            (
                current.device_addr.clone(),
                current.session,
                current.request.busy(),
            )
        };
        if busy {
            update(|state| {
                if state.session != session {
                    return;
                }
                match kind {
                    RequestKind::SaveList if state.save_list_session == Some(session) => {
                        let operation = match &deferred {
                            Some((session, account, ticket)) => {
                                cloud::BandOperation::DeferredList {
                                    session: *session,
                                    account: account.clone(),
                                    ticket: *ticket,
                                }
                            }
                            None => cloud::BandOperation::List { session },
                        };
                        if !state
                            .band_queue
                            .iter()
                            .any(|queued| match (queued, &operation) {
                                (
                                    cloud::BandOperation::DeferredList {
                                        session: a,
                                        account: b,
                                        ticket: c,
                                    },
                                    cloud::BandOperation::DeferredList {
                                        session: x,
                                        account: y,
                                        ticket: z,
                                    },
                                ) => a == x && b == y && c == z,
                                _ => {
                                    std::mem::discriminant(queued)
                                        == std::mem::discriminant(&operation)
                                }
                            })
                        {
                            state.band_queue.push_back(operation);
                        }
                    }
                    RequestKind::SavePut if state.save_put_session == Some(session) => {
                        if let Some((band, run)) = state
                            .cloud_pending
                            .as_ref()
                            .zip(state.cloud_put_run.as_ref())
                            .map(|(pending, run)| (pending.band.clone(), run.clone()))
                        {
                            let operation = cloud::BandOperation::Put { run, band };
                            if !state
                                .band_queue
                                .iter()
                                .any(|queued| matches!(queued, cloud::BandOperation::Put { .. }))
                            {
                                state.band_queue.push_back(operation);
                            }
                        }
                    }
                    _ => {}
                }
            });
            arm_timer(
                FOLLOWUP_DELAY_MS,
                json!({ "type": "stella.timer", "kind": "band-pump", "session": session })
                    .to_string(),
            );
            return;
        }
        if addr.is_empty() {
            if let Some((owner_session, account, ticket)) = &deferred {
                let matches = update(|state| {
                    state.cloud_deferred_sync.as_ref().is_some_and(|pending| {
                        pending.session == *owner_session
                            && pending.account == *account
                            && pending.ticket() == *ticket
                    })
                });
                if matches {
                    deferred_read_failed(*owner_session, account, None);
                }
            }
            update(|state| {
                if state.verify_request.as_deref() == Some(id.as_str()) {
                    state.verify_request = None;
                    state.verify_attempts += 1;
                    if state.verify_attempts >= 3 {
                        state.verify_pack = None;
                    }
                }
            });
            set_status(StatusKind::Bad, "尚未连接手环，请先点「连接设备」");
            render();
            return;
        }
        if let Some((owner_session, account, ticket)) = &deferred {
            let accepted = update(|state| {
                if state.session != *owner_session || state.cloud_persisted.account_id != *account {
                    return false;
                }
                state.cloud_deferred_sync.as_mut().is_some_and(|pending| {
                    pending.sent_for(Some((*owner_session, account, *ticket)), &id)
                })
            });
            if !accepted {
                return;
            }
        }
        update(|state| {
            state.request.arm(PendingRequest {
                kind,
                id: id.clone(),
                payload: payload.clone(),
                addr: addr.clone(),
                session,
                attempts: 1,
                probe,
            });
        });
        let account = update(|state| state.cloud_persisted.account_id.clone());
        let send_guard_id = id.clone();
        let mut send_guard = Some(crate::cloud::RedeemGuard::new(move || {
            if kind == RequestKind::SaveList {
                update(|state| {
                    if state.cloud_deferred_sync.as_ref().is_some_and(|pending| {
                        pending.session == session
                            && pending.account == account
                            && pending.accepts(&send_guard_id)
                    }) {
                        state.request.clear_if_matches(&send_guard_id);
                        state.saves_busy = false;
                    }
                });
                deferred_read_failed(session, &account, Some(&send_guard_id));
            }
        }));
        if send_message(&addr, &payload).await.is_err() {
            clear_request(&id);
            drop(send_guard.take());
            let failures = update(|state| {
                state.send_failures += 1;
                if state.send_failures >= 3 && state.connected {
                    state.alive = false;
                    state.reconnect_pending = true;
                }
                state.send_failures
            });
            tracing::warn!(kind = kind.label(), addr = %addr, failures, "interconnect send failed");
            let (retry_verify, drop_verify) = update(|state| {
                let mine = state.verify_request.as_deref() == Some(id.as_str());
                if !mine {
                    return (false, false);
                }
                state.verify_request = None;
                state.verify_attempts += 1;
                if state.verify_attempts < 3 {
                    (true, false)
                } else {
                    state.verify_pack = None;
                    (false, true)
                }
            });
            if retry_verify {
                arm_install_check(1000, "verify-complete");
            } else if drop_verify {
                set_status(
                    StatusKind::Bad,
                    "核对安装状态失败：请刷新已安装资源包列表确认资源是否已装上",
                );
            }
            set_status(
                StatusKind::Bad,
                format!(
                    "{}失败：消息发不出去（已失败 {failures} 次），请重新连接设备",
                    kind.label()
                ),
            );
            render();
            return;
        }
        if let Some(mut guard) = send_guard {
            guard.disarm();
        }
        arm_timer(
            kind.timeout_ms(),
            json!({ "type": "stella.timer", "kind": "request", "requestId": id }).to_string(),
        );
    }
    fn fail_request(kind: RequestKind, request_id: &str) {
        if kind == RequestKind::SaveList {
            let (session, account) =
                update(|state| (state.session, state.cloud_persisted.account_id.clone()));
            deferred_read_failed(session, &account, Some(request_id));
        }
        let failure = update(|state| {
            let session = state.session;
            let mut failure = None;
            if state.save_put_session.take() == Some(session) && kind == RequestKind::SavePut {
                failure = Some("手环写回超时，云端数据仍保留");
            }
            if state.save_list_session.take() == Some(session) && kind == RequestKind::SaveList {
                if state.cloud_pending.is_some() {
                    failure = Some("无法核对手环写回结果");
                } else if state.cloud_deferred_sync.is_none()
                    && crate::cloud::automatic_cloud_start_allowed(&state.cloud_redeem_gate)
                {
                    state.cloud_phase = cloud::CloudPhase::Failed;
                    state.cloud_detail = "读取手环存档超时，请重试".into();
                    state.cloud_running = false;
                }
            }
            (session, failure)
        });
        if let (session, Some(message)) = failure {
            cloud::apply_failed(session, message);
        }
        let (alive, save_protocol) = {
            let current = state().lock().unwrap_or_else(|error| error.into_inner());
            (current.alive, current.save_protocol)
        };
        let saves_blocked = kind.is_saves() && saves_capability_missing(alive, save_protocol);
        let stats_blocked = matches!(kind, RequestKind::StatsList)
            && update(|state| state.save_protocol.is_some() && !state.stats_supported);
        let message = match kind {
            RequestKind::Pending => {
                "手环没有响应（未完成传输状态未知），请确认游戏已打开后重新连接"
            }
            RequestKind::PackList => {
                "手环没有响应（已安装资源包列表读取失败），请确认游戏已打开后重新连接"
            }
            RequestKind::Delete => "手环没有响应，资源包未删除，请稍后重试",
            RequestKind::ClearCache => "手环没有响应，未完成缓存未清理，请稍后重试",
            RequestKind::Ping => "手环没有响应（心跳超时）",
            RequestKind::Hello
            | RequestKind::SaveList
            | RequestKind::SavePut
            | RequestKind::SaveDelete
            | RequestKind::SaveActivate => {
                if saves_blocked {
                    "存档通道不可用：手环端应用版本过旧"
                } else {
                    "手环没有响应（存档操作超时），请确认游戏已打开后重试"
                }
            }
            RequestKind::StatsList => {
                if stats_blocked {
                    "阅读统计通道不可用：手环端应用版本过旧"
                } else {
                    "手环没有响应（阅读统计读取超时），请确认游戏已打开后重试"
                }
            }
        };
        let code = match kind {
            RequestKind::StatsList if stats_blocked => ErrorCode::Protocol,
            RequestKind::Hello
            | RequestKind::SaveList
            | RequestKind::SavePut
            | RequestKind::SaveDelete
            | RequestKind::SaveActivate
                if saves_blocked =>
            {
                ErrorCode::Protocol
            }
            _ => ErrorCode::Timeout,
        };
        if matches!(kind, RequestKind::PackList) {
            let mine = update(|state| state.verify_request.as_deref() == Some(request_id));
            if mine {
                let retry = update(|state| {
                    state.verify_request = None;
                    state.verify_attempts += 1;
                    state.verify_attempts < 3
                });
                if retry {
                    set_status(StatusKind::Warn, "核对安装状态失败，正在重试…");
                    render();
                    arm_install_check(500, "verify-complete");
                    return;
                }
                update(|state| {
                    state.verify_pack = None;
                    state.verify_attempts = 0;
                });
                set_status(
                    StatusKind::Bad,
                    "核对安装状态失败：请刷新已安装资源包列表确认资源是否已装上",
                );
                render();
                return;
            }
        }
        set_error(code, message);
        set_status(StatusKind::Bad, message);
        if kind.is_saves() {
            update(|state| {
                if saves_blocked {
                    state.saves_unsupported = true;
                    if crate::MIN_APP_MAJOR > 0 {
                        state.band_game_legacy = true;
                    }
                } else if state.saves_error.is_empty() {
                    state.saves_error = message.into();
                }
                state.saves_busy = false;
            });
        }
        if matches!(kind, RequestKind::StatsList) {
            update(|state| {
                state.stats_busy = false;
                if !stats_blocked && state.stats_error.is_empty() {
                    state.stats_error = message.into();
                }
            });
        }
        render();
        settle_refresh_step();
    }
    async fn handle_request_timeout(request_id: &str) {
        let action = update(|state| state.request.on_timeout(request_id));
        let retry = match action {
            TimeoutAction::Ignore | TimeoutAction::DropProbe => return,
            TimeoutAction::GiveUp(kind) => {
                fail_request(kind, request_id);
                return;
            }
            TimeoutAction::Retry => {
                let current = state().lock().unwrap_or_else(|error| error.into_inner());
                current.request.get().map(|request| {
                    (
                        request.kind,
                        request.payload.clone(),
                        request.addr.clone(),
                        current.cloud_put_run.clone(),
                        current.save_put_session.is_some(),
                    )
                })
            }
        };
        let Some((kind, payload, addr, cloud_run, cloud_write)) = retry else {
            return;
        };
        if kind == RequestKind::SavePut && cloud_write {
            let Some(run) = cloud_run else {
                clear_request(request_id);
                return;
            };
            if cloud::verify_band_write(&run).await.is_err() {
                clear_request(request_id);
                return;
            }
        }
        let _ = send_message(&addr, &payload).await;
        set_status(
            StatusKind::Warn,
            format!("{}超时，正在自动补试…", kind.label()),
        );
        render();
        arm_timer(
            kind.timeout_ms(),
            json!({ "type": "stella.timer", "kind": "request", "requestId": request_id })
                .to_string(),
        );
    }
    async fn send_packet(addr: String, payload: String, index: usize, retry: bool) {
        if retry || index == 0 || index % 64 == 0 {
            tracing::info!(index, bytes = payload.len(), retry, "sending pack chunk");
        }
        if send_message(&addr, &payload).await.is_err() {
            fail_transfer(ErrorCode::Link, "发送被链路拒绝");
        }
    }
    async fn send_next_packet() {
        loop {
            let Some(_send_guard) = crate::request_pack_send() else {
                return;
            };
            loop {
                if let Some((addr, payload, index)) = next_packet() {
                    send_packet(addr, payload, index, false).await;
                }
                arm_transfer_tick();
                if !crate::take_pending_pack_send() {
                    break;
                }
            }
            drop(_send_guard);
            if !crate::take_pending_pack_send() {
                return;
            }
        }
    }
    fn arm_transfer_tick() {
        let (request_id, tick_ms) = {
            let mut current = state().lock().unwrap_or_else(|error| error.into_inner());
            if current.transfer_tick_armed {
                return;
            }
            let (id, tick) = match current.transfer.as_ref() {
                Some(transfer) if transfer.started => {
                    (transfer.request_id.clone(), transfer.mode.params().tick_ms)
                }
                _ => return,
            };
            current.transfer_tick_armed = true;
            (id, tick)
        };
        arm_timer(
            tick_ms,
            json!({ "type": "stella.timer", "kind": "transfer-tick", "requestId": request_id })
                .to_string(),
        );
    }
    async fn tick_transfer() {
        let now = now_ms();
        let mut send = false;
        let mut stalled = false;
        let mut give_up = false;
        let mut completed_early = false;
        update(|state| {
            let Some(transfer) = state.transfer.as_mut() else {
                return;
            };
            if !transfer.started || !transfer.ready || transfer.paused_until_ms > now {
                return;
            }
            let params = transfer.mode.params();
            let timeout = ack_timeout_ms(transfer.mode, transfer.rtt_ms) as u128;
            if transfer.acked_index >= transfer.chunks.len() {
                completed_early = now.saturating_sub(transfer.last_ack_ms) > 12_000;
                return;
            }
            if transfer.in_flight.len() < transfer.window_size
                && transfer.next_index < transfer.chunks.len()
            {
                send = true;
            }
            let quiet = now.saturating_sub(transfer.last_ack_ms.max(transfer.last_send_ms));
            if !transfer.in_flight.is_empty() && quiet > timeout {
                transfer.stall_count += 1;
                transfer.retry_count += 1;
                transfer.window_size = (transfer.window_size / 2).max(1);
                transfer.next_index = transfer.acked_index;
                transfer.in_flight.clear();
                transfer.in_flight_bytes = 0;
                transfer.last_ack_ms = now;
                transfer.last_progress_ms = now;
                stalled = true;
                if transfer.stall_count >= params.give_up_stalls {
                    give_up = true;
                } else {
                    send = true;
                }
                tracing::warn!(
                    window = transfer.window_size,
                    acked = transfer.acked_index,
                    stalls = transfer.stall_count,
                    quiet,
                    "transfer stalled; resending from the last cumulative ack"
                );
            }
        });
        if completed_early {
            update(|state| finish_transfer(state, false));
            save_persisted();
            render();
            arm_install_check(300, "verify-complete");
            return;
        }
        if give_up {
            fail_transfer(ErrorCode::Timeout, "连续多次没有收到手环确认");
            return;
        }
        if stalled {
            set_status(StatusKind::Warn, "手环确认变慢，正在从已确认的位置重发…");
            render();
        }
        if send {
            send_next_packet().await;
        } else if update(|state| {
            state
                .transfer
                .as_ref()
                .is_some_and(|transfer| transfer.started && transfer.ready)
        }) {
            arm_transfer_tick();
        }
    }
    fn fail_transfer(code: ErrorCode, reason: &str) {
        let mut exhausted = false;
        update(|state| {
            if let Some(transfer) = state.transfer.as_mut() {
                transfer.started = false;
                transfer.ready = false;
                transfer.waiting_ready = false;
                transfer.ready_deadline_ms = 0;
                transfer.last_progress_ms = 0;
                transfer.in_flight.clear();
                transfer.window_size = transfer
                    .mode
                    .params()
                    .initial_window
                    .min(transfer.window_cap);
            }
            if let Some(meta) = state.pack_meta.as_ref() {
                let pack_id = meta.pack_id.clone();
                let chapter_number = meta.chapter_number;
                let previous = state.auto_resume.as_ref().filter(|item| item.1 == pack_id);
                let attempts = previous.map(|item| item.2).unwrap_or(0);
                let window_start = previous.map(|item| item.3).unwrap_or(0);
                let (used, window_start, allowed) =
                    auto_resume_budget(now_ms() as u64, window_start, attempts);
                if allowed {
                    state.auto_resume = Some((chapter_number, pack_id, used, window_start));
                } else {
                    tracing::warn!(attempts = used, pack = %pack_id, "auto-resume budget exhausted");
                    state.auto_resume = None;
                    exhausted = true;
                }
            }
            state.transfer = None;
            state.transfer_tick_armed = false;
            state.pack_meta = None;
            state.pack_files = Vec::new();
            state.stage = state.stage.min(SessionStage::AppAlive);
            state.error = Some(ErrorView::new(code, reason));
            state.status = if exhausted {
                format!("连接已断开（{reason}）。自动续传已达上限，重连后点「继续传输」接着传")
            } else {
                format!("连接已断开（{reason}）。正在自动重连并接着传（也可以手动重连）")
            };
            state.status_kind = StatusKind::Bad;
            state.reconnect_pending = true;
            state.alive = false;
        });
        save_persisted();
        render();
    }
    async fn handle_ready_timeout(request_id: &str) {
        let resend = {
            let mut guard = state().lock().unwrap_or_else(|error| error.into_inner());
            let addr = guard.device_addr.clone();
            let meta = guard.pack_meta.clone();
            match (meta, guard.transfer.as_mut()) {
                (Some(meta), Some(transfer))
                    if transfer.waiting_ready && transfer.request_id == request_id =>
                {
                    if transfer.ready_attempts < MAX_READY_ATTEMPTS {
                        transfer.ready_attempts += 1;
                        Some((addr, begin_packet(&meta, transfer)))
                    } else {
                        None
                    }
                }
                _ => return,
            }
        };
        match resend {
            Some((addr, payload)) => {
                set_status(StatusKind::Warn, "手环未响应，正在重发导入请求…");
                render();
                let _ = send_message(&addr, &payload).await;
                arm_timer(
                    READY_TIMEOUT_MS,
                    json!({ "type": "stella.timer", "kind": "ready", "requestId": request_id })
                        .to_string(),
                );
            }
            None => fail_transfer(ErrorCode::Timeout, "手环未响应导入请求"),
        }
    }
    async fn handle_timer(payload: &str) {
        let Ok(value) = serde_json::from_str::<Value>(payload) else {
            return;
        };
        if value.get("type").and_then(Value::as_str) != Some("stella.timer") {
            return;
        }
        let kind = value.get("kind").and_then(Value::as_str);
        if matches!(
            kind,
            Some("verify-complete" | "verify-tick" | "verify-register")
        ) && !update(|state| {
            state.verify_pack.as_ref().is_some_and(|check| {
                check.device_addr == state.device_addr
                    && value.get("session").and_then(Value::as_u64) == Some(state.session)
                    && value.get("transferId").and_then(Value::as_str)
                        == Some(check.transfer_id.as_str())
            })
        }) {
            return;
        }
        match kind {
            Some("request") => {
                if let Some(id) = value.get("requestId").and_then(Value::as_str) {
                    handle_request_timeout(id).await;
                }
            }
            Some("ready") => {
                if let Some(id) = value.get("requestId").and_then(Value::as_str) {
                    handle_ready_timeout(id).await;
                }
            }
            Some("pending") => request_pending().await,
            Some("hello") => request_hello().await,
            Some("send-next") => send_next_packet().await,
            Some("verify-tick") => {
                let (pending, waiting) =
                    update(|state| (state.verify_pack.clone(), state.verify_request.clone()));
                if pending.is_none() {
                    return;
                }
                if let Some(id) = waiting {
                    let still_mine = update(|state| {
                        state
                            .request
                            .get()
                            .map(|request| request.id == id)
                            .unwrap_or(false)
                    });
                    if still_mine {
                        arm_install_check(1000, "verify-tick");
                    } else {
                        update(|state| state.verify_request = None);
                        arm_install_check(500, "verify-complete");
                    }
                } else {
                    arm_install_check(200, "verify-complete");
                }
            }
            Some("verify-register") => connect_device().await,
            Some("restart-transfer") => {
                let matches = update(|state| {
                    state.transfer.as_ref().is_some_and(|transfer| {
                        busy_restart_timer_matches(
                            value.get("session").and_then(Value::as_u64),
                            state.session,
                            value.get("requestId").and_then(Value::as_str).unwrap_or(""),
                            &transfer.request_id,
                            transfer.started,
                            state.connect_in_progress,
                            transfer.restart_delay_ms,
                        )
                    })
                });
                if matches {
                    start_transfer().await;
                }
            }
            Some("verify-complete") => {
                let (pending, in_flight) =
                    update(|state| (state.verify_pack.is_some(), state.verify_request.is_some()));
                if !pending {
                    return;
                }
                if in_flight {
                    arm_install_check(500, "verify-tick");
                    return;
                }
                if update(|state| state.request.busy()) {
                    arm_install_check(FOLLOWUP_DELAY_MS, "verify-complete");
                    return;
                }
                let id = format!("packs-verify-{}", now_ms());
                update(|state| state.verify_request = Some(id.clone()));
                arm_install_check(1000, "verify-tick");
                let payload = json!({ "type": "stella.pack.list", "requestId": id }).to_string();
                dispatch_request(RequestKind::PackList, payload, id, false).await;
            }
            Some("next-queued") => {
                if value.get("session").and_then(Value::as_u64)
                    != Some(update(|state| state.session))
                {
                    return;
                }
                let busy = update(|state| {
                    state.verify_pack.is_some()
                        || state
                            .transfer
                            .as_ref()
                            .is_some_and(|transfer| transfer.started)
                });
                if busy {
                    return;
                }
                if let Some((number, remaining)) = pop_sync_queue() {
                    tracing::info!(
                        number,
                        remaining,
                        "starting queued pack after a lost completion receipt"
                    );
                    start_embedded_transfer(number).await;
                }
            }
            Some("probe") => {
                let session = value.get("session").and_then(Value::as_u64).unwrap_or(0);
                if update(|state| state.session == session) {
                    probe_tick(session).await;
                } else {
                    tracing::debug!(session, "stale probe/heartbeat timer ignored");
                }
            }
            Some("list") => {
                if update(|state| state.request.busy()) {
                    arm_timer(
                        FOLLOWUP_DELAY_MS,
                        json!({ "type": "stella.timer", "kind": "list" }).to_string(),
                    );
                } else {
                    request_pack_list(false).await;
                }
            }
            Some("resume") => tick_transfer().await,
            Some("transfer-tick") => {
                let request_id = value.get("requestId").and_then(Value::as_str).unwrap_or("");
                let current = update(|state| {
                    state.transfer_tick_armed = false;
                    state
                        .transfer
                        .as_ref()
                        .map(|transfer| transfer.request_id.clone())
                        .unwrap_or_default()
                });
                if current == request_id {
                    tick_transfer().await;
                }
            }
            Some("refresh-next") => {
                let next = update(|state| {
                    if state.refresh_queue.is_empty() {
                        None
                    } else {
                        Some(state.refresh_queue.remove(0))
                    }
                });
                if let Some(step) = next {
                    run_refresh_step(step).await;
                }
            }
            Some("saves-list") => {
                request_band_operation(cloud::BandOperation::List {
                    session: update(|state| state.session),
                })
                .await
            }
            Some("cloud-deferred") => {
                let session = update(|state| {
                    let pending = state.cloud_deferred_sync.as_ref()?;
                    if pending.session != state.session
                        || pending.account != state.cloud_persisted.account_id
                    {
                        state.cloud_deferred_sync = None;
                        return None;
                    }
                    if !pending.ready(
                        state.session,
                        &state.cloud_persisted.account_id,
                        state.connected,
                        state.cloud_bound
                            && !state.cloud_persisted.credential.is_empty()
                            && state.cloud_persisted.device_rotation_account.is_none()
                            && state.cloud_redeemed.is_none(),
                        state.save_revision_supported,
                        state.cloud_redeem_gate.busy(),
                    ) || state.cloud_running
                    {
                        return None;
                    }
                    let session = pending.session;
                    let account = pending.account.clone();
                    state.cloud_deferred_ticket = state.cloud_deferred_ticket.wrapping_add(1);
                    let ticket = state.cloud_deferred_ticket;
                    if !state
                        .cloud_deferred_sync
                        .as_mut()
                        .unwrap()
                        .queue_with_ticket(ticket)
                    {
                        return None;
                    }
                    Some((session, account, ticket))
                });
                if let Some((session, account, ticket)) = session {
                    let guard_account = account.clone();
                    let mut guard = crate::cloud::RedeemGuard::new(move || {
                        update(|state| {
                            state.band_queue.retain(|operation| !matches!(operation, cloud::BandOperation::DeferredList { session: s, account: a, ticket: t } if *s == session && *a == guard_account && *t == ticket));
                        });
                        let matches = update(|state| {
                            state.cloud_deferred_sync.as_ref().is_some_and(|pending| {
                                pending.session == session
                                    && pending.account == guard_account
                                    && pending.ticket() == ticket
                            })
                        });
                        if matches {
                            deferred_read_failed(session, &guard_account, None);
                        }
                        arm_timer(FOLLOWUP_DELAY_MS, json!({ "type": "stella.timer", "kind": "band-pump", "session": session }).to_string());
                    });
                    request_band_operation(cloud::BandOperation::DeferredList {
                        session,
                        account,
                        ticket,
                    })
                    .await;
                    guard.disarm();
                }
            }
            Some("band-pump") => {
                let timer_session = value.get("session").and_then(Value::as_u64);
                if timer_session.is_none_or(|session| update(|state| state.session) == session) {
                    pump_band_queue().await;
                }
            }
            Some("stats-list") => request_stats().await,
            _ => {}
        }
    }
    async fn connect_device() {
        let Some(_attempt) = connection_attempt() else {
            return;
        };
        let devices = psys_host::device::get_connected_device_list().await;
        let owner_addr = update(|state| {
            state
                .verify_pack
                .as_ref()
                .map(|check| check.device_addr.clone())
                .or_else(|| {
                    state
                        .transfer
                        .as_ref()
                        .filter(|transfer| transfer.restart_delay_ms > 0)
                        .map(|_| state.device_addr.clone())
                })
        });
        let target = match &owner_addr {
            Some(addr) => devices.iter().find(|device| &device.addr == addr),
            None => devices.first(),
        };
        let Some(device) = target else {
            let known: Vec<String> = psys_host::device::get_device_list()
                .await
                .into_iter()
                .take(3)
                .map(|item| item.name)
                .collect();
            let detail = if known.is_empty() {
                "（设备接口没有返回记录；若 AstroBox 显示已连接，请检查本插件的“设备”权限）"
                    .to_string()
            } else {
                format!("（记录里有 {}，但当前都不在线）", known.join("、"))
            };
            set_status(
                StatusKind::Bad,
                format!("未找到在线的手环{detail}，请在 AstroBox 连接设备后重试"),
            );
            update(|state| state.connected = false);
            let verifying = update(|state| state.verify_pack.is_some());
            if verifying && !retry_verify_registration() {
                set_status(
                    StatusKind::Bad,
                    "未找到在线手环，安装核对已停止；连接后刷新资源包列表确认结果",
                );
            }
            if cancel_busy_recovery() {
                set_status(
                    StatusKind::Bad,
                    "原手环不在线，自动续传已暂停；重连后可继续传输",
                );
            }
            render();
            return;
        };
        let addr = device.addr.clone();
        let name = device.name.clone();
        let connected_to_target = update(|state| {
            if state.device_addr != addr {
                if state.verify_pack.is_some()
                    || state.transfer.as_ref().is_some_and(|transfer| {
                        transfer_live(
                            transfer.started,
                            transfer.ready,
                            transfer.ready_deadline_ms,
                            transfer.last_progress_ms,
                            now_ms(),
                        ) || transfer.restart_delay_ms > 0
                    })
                {
                    return false;
                }
                if !state.device_addr.is_empty() {
                    state.sync_queue.clear();
                    state.auto_resume = None;
                    state.resume = None;
                    state.installed.clear();
                    state.transfer = None;
                    state.pack_meta = None;
                    state.pack_files.clear();
                    state.transfer_tick_armed = false;
                }
            }
            state.device_addr = addr.clone();
            state.device_name = name;
            state.alive = false;
            state.probe_attempt = 0;
            state.send_failures = 0;
            state.session = state.session.wrapping_add(1);
            state.verify_request = None;
            state.request = Slot::idle();
            state.band_queue.clear();
            state.save_list_session = None;
            state.save_put_session = None;
            state.cloud_put_run = None;
            state.cloud_pending = None;
            if crate::cloud::connection_invalidates_cloud(&state.cloud_redeem_gate) {
                state.cloud_generation = state.cloud_generation.wrapping_add(1);
                state.cloud_running = false;
            }
            state.cloud_reread = None;
            if matches!(
                state.cloud_phase,
                cloud::CloudPhase::Syncing | cloud::CloudPhase::Applying
            ) {
                state.cloud_phase = cloud::CloudPhase::Offline;
                state.cloud_detail = "连接已变化，本次云同步已取消；将重新读取并合并".into();
            }
            with_shards(&SAVE_SHARDS, SaveShardSlot::reset);
            with_shards(&STATS_SHARDS, SaveShardSlot::reset);
            state.stage = SessionStage::DeviceFound;
            state.error = None;
            state.installed_broken.clear();
            state.band_game_legacy = false;
            state.heartbeat_misses = 0;
            state.last_alive_ms = now_ms();
            state.reconnect_pending = false;
            state.pending_checked = false;
            state.pending_answered = false;
            if state.transfer.as_ref().is_some_and(|transfer| {
                !transfer.ready
                    && transfer.restart_delay_ms == 0
                    && !(transfer.waiting_ready && transfer.session_losses > 0)
                    && !transfer_live(
                        transfer.started,
                        transfer.ready,
                        transfer.ready_deadline_ms,
                        transfer.last_progress_ms,
                        now_ms(),
                    )
            }) {
                state.transfer = None;
                state.transfer_tick_armed = false;
                state.pack_meta = None;
                state.pack_files = Vec::new();
            }
            state.status = "正在连接手环…".into();
            state.status_kind = StatusKind::Info;
            true
        });
        if !connected_to_target {
            set_status(
                StatusKind::Warn,
                "当前手环的传输或安装核对尚未结束，请重连原手环",
            );
            render();
            return;
        }
        render();
        if register_interconnect(&addr).await.is_err() {
            set_status(
                StatusKind::Bad,
                "已找到设备，但回包注册失败，请重试或重启 AstroBox",
            );
            update(|state| state.connected = false);
            let verifying = update(|state| state.verify_pack.is_some());
            if verifying && !retry_verify_registration() {
                set_status(
                    StatusKind::Bad,
                    "回包注册连续失败，已停止安装核对；请刷新资源包列表确认结果",
                );
            }
            if cancel_busy_recovery() {
                set_status(
                    StatusKind::Bad,
                    "回包注册失败，自动续传已暂停；重连后可继续传输",
                );
            }
            render();
            return;
        }
        update(|state| state.connected = true);
        arm_install_check(POST_COMPLETE_DELAY_MS, "verify-complete");
        set_stage(SessionStage::ChannelRegistered);
        let auto_launch = update(|state| state.auto_launch);
        let launch = if auto_launch {
            launch_watch_app(&addr).await
        } else {
            LaunchOutcome::Skipped
        };
        let hint = launch.hint();
        update(|state| {
            state.status = format!("已连接手环。{hint}");
            state.status_kind = if launch.is_problem() {
                StatusKind::Warn
            } else {
                StatusKind::Good
            };
        });
        render();
        tracing::info!(?hint, "connect finished");
        arm_probe(APP_START_DELAY_MS, update(|state| state.session));
    }
    #[derive(Debug, Clone)]
    enum LaunchOutcome {
        Launched,
        NotFound(String),
        Denied,
        ListFailed,
        Skipped,
    }
    impl LaunchOutcome {
        fn hint(&self) -> String {
            match self {
                LaunchOutcome::Launched => {
                    "已自动打开《星光咖啡馆与死神之蝶》，正在等待它回应…".into()
                }
                LaunchOutcome::NotFound(names) => {
                    format!("但手环应用列表里没有本应用（检测到 {names}），请确认 RPK 已安装")
                }
                LaunchOutcome::Denied => "尝试打开游戏被系统拒绝，请手动在手环上打开".into(),
                LaunchOutcome::ListFailed => {
                    "读取手环应用列表失败（需要 thirdpartyapp 权限），请手动打开游戏".into()
                }
                LaunchOutcome::Skipped => {
                    "未自动打开应用，可在「设置」页开启自动打开，或点「打开游戏」".into()
                }
            }
        }
        fn is_problem(&self) -> bool {
            !matches!(self, LaunchOutcome::Launched)
        }
    }
    async fn launch_watch_app(addr: &str) -> LaunchOutcome {
        let direct = psys_host::thirdpartyapp::AppInfo {
            package_name: PACKAGE_NAME.into(),
            fingerprint: Vec::new(),
            version_code: 0,
            can_remove: false,
            app_name: "星光咖啡馆与死神之蝶".into(),
        };
        if launch_qa(addr, &direct).await.is_ok() {
            tracing::info!("launched watch app by package name");
            return LaunchOutcome::Launched;
        }
        tracing::warn!("direct launch rejected, falling back to the app list");
        let Ok(apps) = thirdparty_app_list(addr).await else {
            return LaunchOutcome::ListFailed;
        };
        let Some(app) = apps.iter().find(|item| item.package_name == PACKAGE_NAME) else {
            let names: Vec<&str> = apps
                .iter()
                .take(3)
                .map(|item| item.app_name.as_str())
                .collect();
            let summary = if names.is_empty() {
                "0 个应用".to_string()
            } else {
                format!("{} 个：{}", apps.len(), names.join("、"))
            };
            return LaunchOutcome::NotFound(summary);
        };
        match launch_qa(addr, app).await {
            Ok(()) => {
                tracing::info!("launched watch app from the app list");
                LaunchOutcome::Launched
            }
            Err(_) => {
                tracing::warn!("launch_qa rejected by host");
                LaunchOutcome::Denied
            }
        }
    }
    async fn request_pending() {
        let id = format!("pend-{}", now_ms());
        dispatch_request(
            RequestKind::Pending,
            json!({ "type": "stella.pack.pending", "requestId": id }).to_string(),
            id,
            false,
        )
        .await;
    }
    async fn request_pack_list(probe: bool) {
        let id = format!("packs-{}", now_ms());
        dispatch_request(
            RequestKind::PackList,
            json!({ "type": "stella.pack.list", "requestId": id }).to_string(),
            id,
            probe,
        )
        .await;
    }
    async fn request_delete_pack(pack_id: &str) {
        let id = format!("delete-{}", now_ms());
        dispatch_request(
            RequestKind::Delete,
            json!({ "type": "stella.pack.delete", "requestId": id, "packId": pack_id }).to_string(),
            id,
            false,
        )
        .await;
    }
    async fn request_clear_cache() {
        let id = format!("cache-{}", now_ms());
        dispatch_request(
            RequestKind::ClearCache,
            json!({ "type": "stella.pack.clear-cache", "requestId": id }).to_string(),
            id,
            false,
        )
        .await;
    }
    async fn request_hello() {
        let id = format!("hello-{}", now_ms());
        tracing::info!(request = %id, "hello sent (stella.app.hello)");
        dispatch_request(
            RequestKind::Hello,
            json!({ "type": "stella.app.hello", "requestId": id, "protocol": SAVE_PROTOCOL })
                .to_string(),
            id,
            false,
        )
        .await;
    }
    async fn request_save_list() {
        with_shards(&SAVE_SHARDS, SaveShardSlot::reset);
        let id = format!("saves-{}", now_ms());
        dispatch_request(
            RequestKind::SaveList,
            json!({ "type": "stella.saves.list", "requestId": id }).to_string(),
            id,
            false,
        )
        .await;
    }
    async fn request_deferred_save_list(session: u64, account: String, ticket: u64) {
        with_shards(&SAVE_SHARDS, SaveShardSlot::reset);
        let id = format!("saves-{}-deferred-{ticket}", now_ms());
        dispatch_request_owned(
            RequestKind::SaveList,
            json!({ "type": "stella.saves.list", "requestId": id }).to_string(),
            id,
            false,
            Some((session, account, ticket)),
        )
        .await;
    }
    async fn request_stats() {
        with_shards(&STATS_SHARDS, SaveShardSlot::reset);
        let id = format!("stats-{}", now_ms());
        dispatch_request(
            RequestKind::StatsList,
            json!({ "type": "stella.stats.list", "requestId": id }).to_string(),
            id,
            false,
        )
        .await;
    }
    async fn request_cloud_save_put(
        run: cloud::CloudRun,
        saves: Vec<Value>,
        auto_save: Option<Value>,
    ) {
        if cloud::verify_band_write(&run).await.is_err() {
            return;
        }
        request_save_put("replace", saves, auto_save).await;
    }
    async fn request_save_put(action: &str, saves: Vec<Value>, auto_save: Option<Value>) {
        let id = format!("savput-{}", now_ms());
        let payload = json!({
        "type": "stella.saves.put", "requestId": id, "action": action,
        "confirm": action == "replace", "saves": saves, "autoSave": auto_save,
        "expectedRevision": update(|state| state.cloud_pending.as_ref().map(|pending| pending.band.revision)),
    }).to_string();
        dispatch_request(RequestKind::SavePut, payload, id, false).await;
    }
    async fn request_save_delete(slot: usize) {
        let id = format!("savdel-{}", now_ms());
        dispatch_request(
            RequestKind::SaveDelete,
            json!({ "type": "stella.saves.delete", "requestId": id, "slot": slot }).to_string(),
            id,
            false,
        )
        .await;
    }
    async fn request_save_activate(slot: usize) {
        let id = format!("savact-{}", now_ms());
        dispatch_request(
            RequestKind::SaveActivate,
            json!({ "type": "stella.saves.activate", "requestId": id, "slot": slot }).to_string(),
            id,
            false,
        )
        .await;
    }
    async fn probe_tick(session: u64) {
        let (addr, alive, busy, last_alive) = {
            let current = state().lock().unwrap_or_else(|error| error.into_inner());
            (
                current.device_addr.clone(),
                current.alive,
                current.request.busy(),
                current.last_alive_ms,
            )
        };
        if addr.is_empty() {
            return;
        }
        if alive {
            let ping_supported = update(|state| state.supports_ping);
            let silent_limit = if ping_supported {
                HEARTBEAT_SILENT_MS
            } else {
                20_000
            };
            let silent = now_ms().saturating_sub(last_alive);
            if silent > silent_limit {
                let misses = update(|state| {
                    state.heartbeat_misses += 1;
                    state.heartbeat_misses
                });
                if misses >= HEARTBEAT_MAX_MISSES {
                    tracing::warn!(misses, silent, "heartbeat lost: scheduling reconnect");
                    set_status(StatusKind::Warn, "手环应用失去响应，正在自动重连…");
                    update(|state| {
                        state.alive = false;
                        state.reconnect_pending = true;
                    });
                    render();
                    return;
                }
                tracing::warn!(misses, silent, "heartbeat missed");
                set_status(
                    StatusKind::Warn,
                    format!("手环应用没有响应（{misses}/{HEARTBEAT_MAX_MISSES}）…"),
                );
                render();
            }
            if !busy {
                let beat = update(|state| {
                    state.probe_attempt = state.probe_attempt.wrapping_add(1);
                    state.probe_attempt
                });
                match keepalive_action(ping_supported, beat) {
                    Keepalive::Ping => request_ping().await,
                    Keepalive::Hello => request_hello().await,
                    Keepalive::PackList => request_pack_list(true).await,
                }
            }
            arm_probe(HEARTBEAT_INTERVAL_MS, session);
            return;
        }
        if !busy {
            let attempt = update(|state| {
                state.probe_attempt = state.probe_attempt.saturating_add(1);
                state.probe_attempt
            });
            if attempt == 1 {
                set_status(
                    StatusKind::Info,
                    "正在等待《星光咖啡馆与死神之蝶》回应…（可在手表上打开应用）",
                );
            } else if attempt == MAX_PROBE_ATTEMPTS {
                let send_failures = update(|state| state.send_failures);
                set_status(
                    StatusKind::Warn,
                    if send_failures > 0 {
                        "消息发不到手环：请确认蓝牙连接正常，必要时重新连接设备（插件会继续重试）"
                            .to_string()
                    } else {
                        "还没收到游戏的回应。请在手表上打开应用并停在它上面（插件会继续重试）"
                            .to_string()
                    },
                );
                log_installed_apps(&addr).await;
            }
            render();
            if attempt % 3 == 0 {
                request_pack_list(true).await;
            } else {
                request_ping().await;
            }
        }
        let attempt = update(|state| state.probe_attempt);
        arm_probe(
            if attempt < MAX_PROBE_ATTEMPTS {
                PROBE_INTERVAL_MS
            } else {
                6000
            },
            session,
        );
    }
    async fn log_installed_apps(addr: &str) {
        match thirdparty_app_list(addr).await {
            Ok(apps) => {
                let summary: Vec<String> = apps
                    .iter()
                    .map(|app| {
                        format!(
                            "{}({})@{}",
                            app.app_name, app.package_name, app.version_code
                        )
                    })
                    .collect();
                match apps.iter().find(|app| app.package_name == PACKAGE_NAME) {
                    Some(app) => {
                        tracing::warn!(version_code = app.version_code, installed = %summary.join("、"), "band third-party app list")
                    }
                    None => {
                        tracing::warn!(installed = %summary.join("、"), "band third-party app list: our package is NOT installed")
                    }
                }
            }
            Err(_) => tracing::warn!("band third-party app list unavailable"),
        }
    }
    async fn request_ping() {
        let id = format!("ping-{}", now_ms());
        dispatch_request(RequestKind::Ping, ping_payload(&id), id, true).await;
    }
    fn ping_payload(id: &str) -> String {
        json!({ "type": "stella.app.ping", "requestId": id, "t": now_ms() as u64 }).to_string()
    }
    fn mark_alive() {
        let now = now_ms();
        update(|state| {
            if !state.alive {
                state.alive = true;
                state.probe_attempt = 0;
            }
            state.last_alive_ms = now;
            state.heartbeat_misses = 0;
        });
        set_stage(SessionStage::AppAlive);
    }
    const SETTINGS_FILE: &str = "state.json";
    #[derive(serde::Serialize, serde::Deserialize, Default)]
    struct Persisted {
        #[serde(default, rename = "settingsVersion")]
        settings_version: u32,
        #[serde(default, rename = "chunkBytes")]
        chunk_bytes: usize,
        #[serde(default, rename = "transferMode")]
        transfer_mode: String,
        #[serde(default, rename = "autoLaunch")]
        auto_launch: Option<bool>,
        #[serde(default, rename = "queue")]
        queue: Vec<usize>,
        #[serde(default, rename = "autoResumeChapter")]
        auto_resume_chapter: Option<usize>,
        #[serde(default, rename = "autoResumePack")]
        auto_resume_pack: String,
        #[serde(default, rename = "autoResumeAttempts")]
        auto_resume_attempts: u8,
        #[serde(default, rename = "autoResumeWindowStart")]
        auto_resume_window_start: u64,
    }
    fn save_persisted() {
        let data = {
            let current = state().lock().unwrap_or_else(|error| error.into_inner());
            Persisted {
                settings_version: 3,
                chunk_bytes: current.chunk_bytes,
                transfer_mode: current.transfer_mode.wire().to_string(),
                auto_launch: Some(current.auto_launch),
                queue: current.sync_queue.clone(),
                auto_resume_chapter: current.auto_resume.as_ref().map(|item| item.0),
                auto_resume_pack: current
                    .auto_resume
                    .as_ref()
                    .map(|item| item.1.clone())
                    .unwrap_or_default(),
                auto_resume_attempts: current.auto_resume.as_ref().map(|item| item.2).unwrap_or(0),
                auto_resume_window_start: current
                    .auto_resume
                    .as_ref()
                    .map(|item| item.3)
                    .unwrap_or(0),
            }
        };
        match serde_json::to_string(&data) {
            Ok(text) => {
                if let Err(error) = fs::write(SETTINGS_FILE, text) {
                    tracing::warn!(%error, file = SETTINGS_FILE, "settings could not be saved");
                }
            }
            Err(error) => tracing::warn!(%error, "settings could not be serialized"),
        }
    }
    fn load_persisted() {
        let text = match fs::read_to_string(SETTINGS_FILE) {
            Ok(text) => text,
            Err(_) => return,
        };
        let saved = match serde_json::from_str::<Persisted>(&text) {
            Ok(saved) => saved,
            Err(error) => {
                tracing::warn!(%error, file = SETTINGS_FILE, "saved settings unreadable; using defaults");
                return;
            }
        };
        update(|state| {
            if CHUNK_OPTIONS.contains(&saved.chunk_bytes) {
                state.chunk_bytes = saved.chunk_bytes;
            }
            if saved.settings_version < 2 && saved.chunk_bytes == 8192 {
                state.chunk_bytes = TransferMode::Steady.default_chunk();
            }
            if let Some(mode) = TransferMode::parse(&saved.transfer_mode) {
                state.transfer_mode = mode;
            }
            if let Some(flag) = saved.auto_launch {
                state.auto_launch = flag;
            }
            // 第 0 包是公共资源，恢复队列时不能过滤掉。
            state.sync_queue = saved.queue;
            if let Some(number) = saved.auto_resume_chapter
                && !saved.auto_resume_pack.is_empty()
            {
                state.auto_resume = Some((
                    number,
                    saved.auto_resume_pack,
                    saved.auto_resume_attempts.min(MAX_AUTO_RESUME),
                    saved.auto_resume_window_start,
                ));
            }
        });
        let (chunk_bytes, queue, auto_resume) = {
            let current = state().lock().unwrap_or_else(|error| error.into_inner());
            (
                current.chunk_bytes,
                current.sync_queue.len(),
                current.auto_resume.is_some(),
            )
        };
        tracing::info!(chunk_bytes, queue, auto_resume, "restored saved settings");
    }
    fn arm_probe(delay_ms: u64, session: u64) {
        arm_timer(
            delay_ms,
            json!({ "type": "stella.timer", "kind": "probe", "session": session }).to_string(),
        );
    }
    fn current_mode() -> (TransferMode, String) {
        update(|state| {
            effective_mode(
                state.transfer_mode,
                state.sync_protocol,
                state.band_chunk_bytes,
                state.save_protocol.is_some(),
            )
        })
    }
    fn set_chunk_size(size: usize) -> bool {
        if !CHUNK_OPTIONS.contains(&size) {
            return false;
        }
        apply_chunk_size(size);
        true
    }
    fn apply_chunk_size(size: usize) {
        let mut message = String::new();
        let mut kind = StatusKind::Info;
        update(|state| {
            if state.chunk_bytes == size {
                return;
            }
            let previous_size =
                super::effective_chunk_bytes(state.chunk_bytes, state.band_chunk_bytes);
            state.chunk_bytes = size;
            let effective_size = super::effective_chunk_bytes(size, state.band_chunk_bytes);
            if previous_size == effective_size {
                message = format!(
                    "分片偏好已设为 {}，当前设备仍使用 {}",
                    chunk_label(size),
                    chunk_label(effective_size)
                );
                return;
            }
            let busy = state
                .transfer
                .as_ref()
                .map(|transfer| transfer.started)
                .unwrap_or(false);
            let (mode, _) = effective_mode(
                state.transfer_mode,
                state.sync_protocol,
                state.band_chunk_bytes,
                state.save_protocol.is_some(),
            );
            let count = if state.pack_meta.is_some() {
                let chunks = build_chunks(&state.pack_files, effective_size);
                let count = chunks.len();
                let limits = TransferLimits::new(mode, effective_size);
                state.transfer = Some(transfer_with_chunks(
                    limits,
                    chunks,
                    state.window_cap,
                    state.sync_protocol,
                ));
                count
            } else {
                state.transfer = None;
                state.transfer_tick_armed = false;
                0
            };
            if busy {
                state.resume = None;
                kind = StatusKind::Warn;
                message = format!(
                    "已切换为 {} 分片，当前同步已取消（断点作废），请重新点同步",
                    chunk_label(effective_size)
                );
            } else if state.resume.is_some() {
                state.resume = None;
                kind = StatusKind::Warn;
                message = format!(
                    "分片大小已设为 {}，与未完成传输不一致，断点已作废",
                    chunk_label(effective_size)
                );
            } else if count > 0 {
                message = format!(
                    "分片大小已设为 {}，共 {count} 个分片",
                    chunk_label(effective_size)
                );
            } else {
                message = format!("分片大小已设为 {}", chunk_label(size));
            }
        });
        set_status(kind, message);
        render();
        save_persisted();
    }
    fn set_transfer_mode(mode: TransferMode) {
        let (busy, hint) = update(|state| {
            if state.transfer_mode == mode {
                return (false, String::new());
            }
            state.transfer_mode = mode;
            let busy = state
                .transfer
                .as_ref()
                .map(|transfer| transfer.started)
                .unwrap_or(false);
            (busy, mode.hint().to_string())
        });
        if hint.is_empty() {
            return;
        }
        apply_chunk_size(mode.default_chunk());
        let (effective, blocked) = current_mode();
        let message = if effective != mode {
            format!(
                "已选「{}」，但{}，这一轮仍按正常档跑",
                mode.label(),
                blocked
            )
        } else if busy {
            format!(
                "已切换到「{}」：{}。当前同步已取消，请重新点同步",
                mode.label(),
                hint
            )
        } else {
            format!("已切换到「{}」：{}", mode.label(), hint)
        };
        set_status(
            if effective == mode {
                StatusKind::Info
            } else {
                StatusKind::Warn
            },
            message,
        );
        render();
        save_persisted();
    }
    async fn start_transfer() {
        let packet = {
            let mut current = state().lock().unwrap_or_else(|error| error.into_inner());
            if current.device_addr.is_empty() {
                None
            } else {
                let addr = current.device_addr.clone();
                let meta = current.pack_meta.clone();
                current.transfer_tick_armed = false;
                match (meta, current.transfer.as_mut()) {
                    (Some(meta), Some(transfer)) => {
                        if transfer_live(
                            transfer.started,
                            transfer.ready,
                            transfer.ready_deadline_ms,
                            transfer.last_progress_ms,
                            now_ms(),
                        ) {
                            None
                        } else {
                            transfer.request_id = format!("pack-{}", now_ms());
                            transfer.restart_delay_ms = 0;
                            transfer.window_size = transfer
                                .mode
                                .params()
                                .initial_window
                                .min(transfer.window_cap);
                            transfer.gap_streak = 0;
                            transfer.next_index = transfer.acked_index;
                            transfer.in_flight_bytes = 0;
                            transfer.last_ack_ms = now_ms();
                            transfer.last_send_ms = now_ms();
                            transfer.acked_bytes =
                                prefix_bytes(&transfer.chunks, transfer.acked_index);
                            transfer.speed_kbps = 0.0;
                            transfer.speed_window_start = now_ms();
                            transfer.speed_window_bytes = 0;
                            transfer.rtt_ms = 0;
                            transfer.retry_count = 0;
                            transfer.ready = false;
                            transfer.started = true;
                            transfer.waiting_ready = true;
                            transfer.ready_attempts = 1;
                            transfer.ready_deadline_ms = now_ms()
                                + READY_TIMEOUT_MS as u128 * (MAX_READY_ATTEMPTS as u128 + 1)
                                + READY_WAIT_SLACK_MS;
                            transfer.last_progress_ms = now_ms();
                            transfer.resumed = false;
                            transfer.in_flight.clear();
                            Some((
                                addr,
                                transfer.request_id.clone(),
                                begin_packet(&meta, transfer),
                            ))
                        }
                    }
                    _ => None,
                }
            }
        };
        let Some((addr, request_id, payload)) = packet else {
            update(|state| {
                let live = state.transfer.as_ref().is_some_and(|transfer| {
                    transfer_live(
                        transfer.started,
                        transfer.ready,
                        transfer.ready_deadline_ms,
                        transfer.last_progress_ms,
                        now_ms(),
                    )
                });
                if live {
                    state.status = "同步已开始，请等待完成或失败".into();
                } else if state.pack_meta.is_none() {
                    state.status = "请先在推送页同步补全资源包".into();
                } else {
                    state.status = "请先点「连接设备」".into();
                }
                state.status_kind = StatusKind::Warn;
            });
            render();
            return;
        };
        if send_message(&addr, &payload).await.is_ok() {
            set_stage(SessionStage::Transferring);
            clear_error();
            set_status(StatusKind::Info, "已发送导入请求，等待手环确认…");
            arm_timer(
                READY_TIMEOUT_MS,
                json!({ "type": "stella.timer", "kind": "ready", "requestId": request_id })
                    .to_string(),
            );
            tracing::info!(bytes = payload.len(), "sent pack begin request");
        } else {
            update(|state| {
                if let Some(transfer) = state.transfer.as_mut() {
                    transfer.started = false;
                    transfer.waiting_ready = false;
                }
            });
            set_status(StatusKind::Bad, "无法发送，请确认游戏已在手环上打开");
        }
        render();
    }
    fn apply_ready(
        transfer: &mut Transfer,
        reported_from: usize,
        resume_bytes: usize,
        resume_path: &str,
        resumed: bool,
    ) {
        let resume_from = if resume_bytes > 0 {
            let layout: Vec<(usize, bool)> = transfer
                .chunks
                .iter()
                .map(|chunk| (chunk.bytes, !chunk.append))
                .collect();
            resume_index_for_bytes(&layout, resume_bytes)
        } else if !resume_path.is_empty() {
            let layout: Vec<(String, bool)> = transfer
                .chunks
                .iter()
                .map(|chunk| (chunk.path.to_string(), !chunk.append))
                .collect();
            resume_index_for_path(&layout, resume_path)
                .unwrap_or_else(|| reported_from.min(transfer.chunks.len()))
        } else {
            reported_from.min(transfer.chunks.len())
        };
        let resume_from = resume_from.min(transfer.chunks.len());
        transfer.next_index = resume_from;
        transfer.acked_index = resume_from;
        transfer.in_flight.clear();
        transfer.in_flight_bytes = 0;
        transfer.window_size = transfer
            .mode
            .params()
            .initial_window
            .min(transfer.window_cap);
        transfer.retry_count = 0;
        transfer.gap_streak = 0;
        transfer.stable_acks = 0;
        transfer.rtt_ms = 0;
        transfer.speed_window_start = now_ms();
        transfer.speed_window_bytes = 0;
        transfer.speed_kbps = 0.0;
        transfer.acked_bytes = prefix_bytes(&transfer.chunks, resume_from);
        transfer.ready = true;
        transfer.started = true;
        transfer.waiting_ready = false;
        transfer.ready_deadline_ms = 0;
        transfer.last_progress_ms = now_ms();
        transfer.last_ack_ms = now_ms();
        transfer.last_send_ms = now_ms();
        transfer.resumed = resumed || resume_from > 0;
    }
    async fn handle_interconnect(payload: &str) -> bool {
        let Ok(message) = serde_json::from_str::<Value>(&parse_event_payload(payload)) else {
            return false;
        };
        mark_alive();
        let request_id = message
            .get("requestId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if message.get("type").and_then(Value::as_str) == Some("stella.files.complete") {
            let accepted = update(|state| {
                let Some(check) = state.verify_pack.as_mut() else {
                    return false;
                };
                if check.transfer_id != request_id || check.device_addr != state.device_addr {
                    return false;
                }
                check.complete_received = true;
                true
            });
            if accepted {
                save_persisted();
                arm_install_check(POST_COMPLETE_DELAY_MS, "verify-complete");
                return false;
            }
        }
        match message.get("type").and_then(Value::as_str) {
            Some("stella.app.pong") => {
                clear_request(&request_id);
                let need = update(|state| state.save_protocol.is_none() && !state.request.busy());
                if need {
                    arm_timer(
                        FOLLOWUP_DELAY_MS,
                        json!({ "type": "stella.timer", "kind": "hello" }).to_string(),
                    );
                }
                return false;
            }
            Some("stella.pack.pending") => {
                clear_request(&request_id);
                let pending = message
                    .get("pending")
                    .filter(|value| !value.is_null())
                    .and_then(|value| {
                        Some(ResumeInfo {
                            pack_id: value.get("packId").and_then(Value::as_str)?.to_string(),
                            chapter_name: value
                                .get("chapterName")
                                .and_then(Value::as_str)
                                .unwrap_or("未命名资源包")
                                .to_string(),
                            bytes: value.get("bytes").and_then(Value::as_u64).unwrap_or(0) as usize,
                            chunks: value.get("chunks").and_then(Value::as_u64).unwrap_or(0)
                                as usize,
                            resume_from: value
                                .get("resumeFrom")
                                .and_then(Value::as_u64)
                                .unwrap_or(0) as usize,
                            received_bytes: value
                                .get("receivedBytes")
                                .and_then(Value::as_u64)
                                .unwrap_or(0) as usize,
                            files_done: value.get("filesDone").and_then(Value::as_u64).unwrap_or(0)
                                as usize,
                        })
                    });
                update(|state| {
                    state.resume = pending;
                    state.pending_answered = true;
                    state.status = match state.resume.as_ref() {
                        Some(pending) => {
                            let percent = if pending.bytes > 0 {
                                pending.received_bytes * 100 / pending.bytes
                            } else {
                                0
                            };
                            format!(
                                "发现未完成传输：{} · 已传 {}%，点「继续传输」接着传",
                                pending.chapter_name, percent
                            )
                        }
                        None => "手环上没有未完成的传输".into(),
                    };
                    state.status_kind = if state.resume.is_some() {
                        StatusKind::Warn
                    } else {
                        StatusKind::Info
                    };
                });
                if let Some(item) = state()
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .resume
                    .clone()
                {
                    tracing::info!(pack = %item.pack_id, bytes = item.bytes, chunks = item.chunks, resume_bytes = item.received_bytes, files_done = item.files_done, "band reported an unfinished transfer");
                }
                render();
                let resume_now = update(|state| {
                    let pending_id = state.resume.as_ref().map(|item| item.pack_id.clone());
                    match (&state.auto_resume, pending_id) {
                        (Some((number, id, _, _)), Some(pending)) if *id == pending => {
                            let number = *number;
                            state.auto_resume = None;
                            Some(number)
                        }
                        _ => {
                            state.auto_resume = None;
                            None
                        }
                    }
                });
                save_persisted();
                if let Some(number) = resume_now {
                    tracing::info!(number, "auto-resuming the interrupted chapter");
                    start_embedded_transfer(number).await;
                    return false;
                }
                arm_timer(
                    300,
                    json!({ "type": "stella.timer", "kind": "list" }).to_string(),
                );
                return false;
            }
            Some("stella.pack.list") => {
                if !update(|state| {
                    state.request.get().is_some_and(|request| {
                        request.id == request_id
                            && request.kind == RequestKind::PackList
                            && request.session == state.session
                    })
                }) {
                    return false;
                }
                clear_request(&request_id);
                let installed: Vec<InstalledPack> = message
                    .get("packs")
                    .and_then(Value::as_array)
                    .map(|packs| {
                        packs
                            .iter()
                            .filter_map(|pack| {
                                let id = pack.get("packId").and_then(Value::as_str)?;
                                let name = pack
                                    .get("chapterName")
                                    .or_else(|| pack.get("name"))
                                    .and_then(Value::as_str)
                                    .unwrap_or(id);
                                Some(InstalledPack {
                                    id: id.into(),
                                    name: name.into(),
                                    chapter_number: pack
                                        .get("chapterNumber")
                                        .and_then(Value::as_u64)
                                        .unwrap_or(usize::MAX as u64)
                                        as usize,
                                    bytes: pack.get("bytes").and_then(Value::as_u64).unwrap_or(0)
                                        as usize,
                                    files: pack.get("files").and_then(Value::as_u64).unwrap_or(0)
                                        as usize,
                                    commit_request_id: pack
                                        .get("commitRequestId")
                                        .and_then(Value::as_str)
                                        .map(str::to_string),
                                })
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                let mut installed = installed;
                installed.sort_by_key(|pack| pack.chapter_number);
                let cache_bytes = message
                    .get("cacheBytes")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize;
                let cache_files = message
                    .get("cacheFiles")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize;
                let broken: Vec<String> = message
                    .get("broken")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                if !broken.is_empty() {
                    tracing::warn!(?broken, "band registry has unreadable entries");
                }
                let (verify, own_verification) = update(|state| {
                    let Some(check) = state
                        .verify_pack
                        .as_ref()
                        .filter(|check| check.device_addr == state.device_addr)
                    else {
                        return (false, false);
                    };
                    let own = state.verify_request.as_deref() == Some(request_id.as_str());
                    let verified = own
                        && installed.iter().any(|pack| {
                            pack.id == check.pack_id
                                && pack_commit_verified(
                                    pack.commit_request_id.as_deref(),
                                    &check.transfer_id,
                                    check.complete_received,
                                )
                        });
                    (verified, own)
                });
                let ask_pending = {
                    let mut current = state().lock().unwrap_or_else(|error| error.into_inner());
                    let ask = !current.pending_checked;
                    current.pending_checked = true;
                    current.installed = installed;
                    current.installed_broken = broken;
                    current.stage = current.stage.max(SessionStage::CatalogReady);
                    current.cache_bytes = cache_bytes;
                    current.cache_files = cache_files;
                    if current.resume.is_none() && cache_bytes == 0 {
                        let installed_count = current
                            .library
                            .iter()
                            .filter(|pack| {
                                current.installed.iter().any(|record| record.id == pack.id)
                            })
                            .count();
                        current.status = format!(
                            "已连接《星光咖啡馆与死神之蝶》，手环已安装 {} 个资源包",
                            installed_count
                        );
                        current.status_kind = StatusKind::Good;
                    }
                    ask
                };
                if own_verification {
                    if verify {
                        update(|state| {
                            state.verify_pack = None;
                            state.verify_request = None;
                            state.verify_attempts = 0;
                        });
                        set_status(StatusKind::Good, "本章导入完成（已核对本次安装记录）");
                        render();
                        arm_timer(
                            300,
                            json!({ "type": "stella.timer", "kind": "next-queued", "session": update(|state| state.session) }).to_string(),
                        );
                    } else {
                        let own = update(|state| {
                            state.verify_request.as_deref() == Some(request_id.as_str())
                        });
                        if own {
                            let attempts = update(|state| {
                                state.verify_request = None;
                                state.verify_attempts += 1;
                                state.verify_attempts
                            });
                            if attempts < 3 {
                                set_status(StatusKind::Warn, "手环还没有登记这一章，正在重试核对…");
                                render();
                                arm_install_check(1500, "verify-complete");
                            } else {
                                update(|state| {
                                    state.verify_request = None;
                                    state.verify_pack = None;
                                });
                                set_status(StatusKind::Bad, "手环没有登记本次安装，请重新同步");
                                render();
                            }
                        }
                    }
                }
                render();
                if ask_pending {
                    arm_timer(
                        200,
                        json!({ "type": "stella.timer", "kind": "pending" }).to_string(),
                    );
                }
                settle_refresh_step();
                return false;
            }
            Some("stella.pack.deleted") => {
                clear_request(&request_id);
                let id = message
                    .get("packId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let success = message
                    .get("success")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                update(|state| {
                    if success {
                        state.installed.retain(|pack| pack.id != id);
                    }
                    state.status = if success {
                        format!("已删除 {id}")
                    } else {
                        format!("删除 {id} 失败")
                    };
                    state.status_kind = if success {
                        StatusKind::Good
                    } else {
                        StatusKind::Bad
                    };
                });
                render();
                return false;
            }
            Some("stella.pack.cache-cleared") => {
                clear_request(&request_id);
                let success = message
                    .get("success")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                update(|state| {
                    if success {
                        state.cache_bytes = 0;
                        state.cache_files = 0;
                        state.resume = None;
                    }
                    state.status = if success {
                        "未完成缓存已清理".into()
                    } else {
                        "清理未完成缓存失败".into()
                    };
                    state.status_kind = if success {
                        StatusKind::Good
                    } else {
                        StatusKind::Bad
                    };
                });
                render();
                return false;
            }
            Some("stella.app.hello-ok") => {
                clear_request(&request_id);
                let protocol = message.get("protocol").and_then(Value::as_u64).unwrap_or(0) as u32;
                let version = message
                    .get("appVersion")
                    .and_then(Value::as_str)
                    .unwrap_or("未知")
                    .to_string();
                let version_code = message
                    .get("versionCode")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let features: Vec<String> = message
                    .get("features")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                let supports_saves = features.iter().any(|feature| feature == "saves");
                let save_revision_supported =
                    features.iter().any(|feature| feature == "save-revision");
                let supports_stats = features.iter().any(|feature| feature == "stats");
                let receive_window = message.get("receiveWindow").and_then(Value::as_u64);
                let sync_protocol = if features.iter().any(|feature| feature == "sync3") {
                    3
                } else {
                    message
                        .get("syncProtocol")
                        .and_then(Value::as_u64)
                        .unwrap_or(2) as u32
                };
                let band_max_chunk = message
                    .get("maxChunkBytes")
                    .and_then(Value::as_u64)
                    .or_else(|| message.get("chunkBytes").and_then(Value::as_u64))
                    .unwrap_or(DEFAULT_CHUNK_BYTES as u64)
                    .clamp(1024, 64 * 1024) as usize;
                let band_chunk_bytes = message
                    .get("chunkBytes")
                    .and_then(Value::as_u64)
                    .unwrap_or(DEFAULT_CHUNK_BYTES as u64)
                    .clamp(1024, 64 * 1024) as usize;
                let band_max_chunk =
                    update(|state| super::band_10_chunk_limit(&state.device_name, band_max_chunk));
                let batch_chunks = message
                    .get("batchChunks")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize;
                let batch_bytes = message
                    .get("batchBytes")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize;
                let requested_mode = update(|state| {
                    state.band_chunk_bytes = band_max_chunk;
                    state.transfer_mode
                });
                let (effective, blocked) =
                    effective_mode(requested_mode, sync_protocol, band_max_chunk, true);
                let window_cap = negotiated_window(effective, receive_window, sync_protocol);
                tracing::info!(protocol, version = %version, version_code, ?features, receive_window, window_cap, sync_protocol, band_chunk_bytes, band_max_chunk, batch_chunks, batch_bytes, mode = effective.wire(), blocked = %blocked, "band capability reported");
                set_stage(SessionStage::Handshaked);
                let first_hello = update(|state| {
                    mark_first_hello_for_session(state.session, &mut state.hello_ok_session)
                });
                update(|state| {
                    state.band_version = version.clone();
                    state.window_cap = window_cap;
                    state.sync_protocol = sync_protocol;
                    state.supports_ping = sync_protocol >= 3;
                    state.turbo_blocked = blocked;
                    state.batch_chunks = if batch_chunks > 1 { batch_chunks } else { 0 };
                    state.batch_bytes = batch_bytes;
                    state.band_game_legacy = hello_reports_legacy(&version, supports_saves);
                    if state.band_game_legacy {
                        state.sync_queue.clear();
                        state.auto_resume = None;
                    }
                    state.save_protocol =
                        (protocol >= SAVE_PROTOCOL && supports_saves).then_some(protocol);
                    state.stats_supported = supports_stats;
                    state.save_revision_supported = save_revision_supported;
                    if !supports_stats {
                        state.stats = None;
                        state.stats_busy = false;
                    }
                    if state.save_protocol.is_some() {
                        state.saves_error.clear();
                        state.saves_unsupported = false;
                        if state.error.as_ref().map(|error| error.code) == Some(ErrorCode::Protocol)
                        {
                            state.error = None;
                        }
                        state.status =
                            format!("手环端支持存档管理（应用 v{version} · 协议 {protocol}）");
                        state.status_kind = StatusKind::Good;
                    } else {
                        tracing::warn!(
                            protocol,
                            ?features,
                            "band app reported insufficient save capability"
                        );
                        state.saves_unsupported = true;
                        state.status = "存档通道不可用：手环端应用版本过旧".into();
                        state.status_kind = StatusKind::Warn;
                    }
                });
                if update(|state| state.band_game_legacy) {
                    save_persisted();
                }
                render();
                if first_hello {
                    run_refresh(RefreshPlan {
                        pack_list: true,
                        save_list: supports_saves && protocol >= SAVE_PROTOCOL,
                        stats_list: false,
                    })
                    .await;
                }
                if first_hello
                    && supports_saves
                    && protocol >= SAVE_PROTOCOL
                    && !update(|state| state.band_game_legacy)
                {
                    set_status(StatusKind::Info, "正在读取手环存档…");
                    render();
                }
                if first_hello
                    && supports_stats
                    && state()
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .page
                        == Page::Stats
                {
                    arm_timer(
                        FOLLOWUP_DELAY_MS,
                        json!({ "type": "stella.timer", "kind": "stats-list" }).to_string(),
                    );
                }
                return false;
            }
            Some("stella.saves.data") => {
                let session = update(|state| {
                    state.request.get().and_then(|request| {
                        (request.id == request_id && request.session == state.session)
                            .then_some(request.session)
                    })
                });
                let Some(session) = session else { return false };
                let account = update(|state| state.cloud_persisted.account_id.clone());
                let guard_id = request_id.clone();
                let mut reply_guard = crate::cloud::RedeemGuard::new(move || {
                    update(|state| {
                        if state.cloud_deferred_sync.as_ref().is_some_and(|pending| {
                            pending.session == session
                                && pending.account == account
                                && pending.accepts(&guard_id)
                        }) {
                            state.request.clear_if_matches(&guard_id);
                            state.saves_busy = false;
                        }
                    });
                    deferred_read_failed(session, &account, Some(&guard_id));
                });
                let shards = match push_save_shard(&message) {
                    Ok(Some(shards)) => shards,
                    Ok(None) => {
                        reply_guard.disarm();
                        return false;
                    }
                    Err(reason) => {
                        tracing::warn!(request_id = %request_id, reason = %reason, "band save reply rejected");
                        let hint = format!("读取手环存档失败：{reason}");
                        update(|state| {
                            state.saves_busy = false;
                            state.saves_error = hint.clone();
                            state.status = hint;
                            state.status_kind = StatusKind::Bad;
                        });
                        render();
                        return false;
                    }
                };
                let saves = match band_envelope(&shards) {
                    Ok(saves) => saves,
                    Err(error) => {
                        let reason = error.message().to_string();
                        tracing::warn!(request_id = %request_id, shards = shards.len(), reason = %reason, "band save reply unreadable");
                        let hint = format!("读取手环存档失败：{reason}");
                        update(|state| {
                            state.saves_busy = false;
                            state.saves_error = hint.clone();
                            state.status = hint;
                            state.status_kind = StatusKind::Bad;
                        });
                        render();
                        return false;
                    }
                };
                for warning in &saves.warnings {
                    tracing::warn!(request_id = %request_id, warning = %warning, "band save list warning");
                }
                let auto_save = saves.auto_save.clone();
                let slots = saves.slots.clone();
                let reported = saves.reported;
                clear_request(&request_id);
                let band = crate::cloud::BandSnapshot {
                    revision: saves.revision,
                    auto_save: auto_save.clone(),
                    slots: slots.clone(),
                };
                if let Err(error) = assign_ids_and_save_cloud_state(session, &band) {
                    tracing::warn!(%error, "stable cloud save IDs could not be persisted");
                    let hint = format!("本地云存档身份保存失败：{error}");
                    update(|state| {
                        if state.session == session {
                            state.saves_error = hint.clone();
                            state.saves_busy = false;
                            state.status = hint.clone();
                            state.status_kind = StatusKind::Bad;
                            state.cloud_running = false;
                            state.cloud_synced_session = None;
                            state.cloud_phase = cloud::CloudPhase::Failed;
                            state.cloud_detail =
                                "稳定 ID 保存失败，本次云同步已取消；请重试".into();
                        }
                    });
                    render();
                    return false;
                }
                let cloud_decision = update(|state| -> (Option<cloud::CloudRun>, bool, bool) {
                    if !crate::cloud::automatic_cloud_start_allowed(&state.cloud_redeem_gate) {
                        if state.cloud_deferred_sync.as_ref().is_none_or(|pending| {
                            pending.session != session
                                || pending.account != state.cloud_persisted.account_id
                        }) {
                            state.cloud_deferred_sync = Some(crate::cloud::DeferredSync::new(
                                session,
                                state.cloud_persisted.account_id.clone(),
                            ));
                        }
                        if let Some(pending) = state.cloud_deferred_sync.as_mut() {
                            pending.defer_reply(&request_id);
                        }
                        state.cloud_detail =
                            "存档同步等待授权完成；若未自动继续，请点检查绑定或同步".into();
                        return (None, false, false);
                    }
                    let completed_deferred =
                        state.cloud_deferred_sync.as_ref().is_some_and(|pending| {
                            pending.session == session
                                && pending.account == state.cloud_persisted.account_id
                                && pending.accepts(&request_id)
                        });
                    if completed_deferred
                        && (state.cloud_running
                            || !state.cloud_bound
                            || state.cloud_persisted.credential.is_empty()
                            || state.cloud_persisted.device_rotation_account.is_some()
                            || state.cloud_redeemed.is_some()
                            || !state.connected)
                    {
                        state
                            .cloud_deferred_sync
                            .as_mut()
                            .unwrap()
                            .defer_reply(&request_id);
                        return (None, false, false);
                    }
                    if completed_deferred {
                        state.cloud_synced_session = None;
                    }
                    if std::mem::take(&mut state.cloud_persist_failure) {
                        if completed_deferred {
                            state
                                .cloud_deferred_sync
                                .as_mut()
                                .unwrap()
                                .handoff(&request_id);
                        }
                        let run = state.cloud_reread.clone().unwrap_or(cloud::CloudRun {
                            generation: state.cloud_generation,
                            session,
                            account_id: state.cloud_persisted.account_id.clone(),
                            account_name: state.cloud_account_name.clone(),
                        });
                        state.cloud_reread = Some(run.clone());
                        state.cloud_phase = cloud::CloudPhase::Applying;
                        state.cloud_running = true;
                        state.cloud_detail = "本地基线保存失败，正在重新读取并确认…".into();
                        return (Some(run), false, false);
                    }
                    let run = cloud::CloudRun {
                        generation: state.cloud_generation,
                        session,
                        account_id: state.cloud_persisted.account_id.clone(),
                        account_name: state.cloud_account_name.clone(),
                    };
                    let eligible = state.session == session
                        && state.cloud_bound
                        && !state.cloud_persisted.account_migration_pending
                        && state.save_revision_supported
                        && state.cloud_synced_session != Some(session)
                        && !state
                            .transfer
                            .as_ref()
                            .is_some_and(|transfer| transfer.started);
                    if state.cloud_pending.is_some() && state.cloud_reread.is_some() {
                        if completed_deferred {
                            state
                                .cloud_deferred_sync
                                .as_mut()
                                .unwrap()
                                .handoff(&request_id);
                        }
                        (state.cloud_reread.take(), false, false)
                    } else if let Some(run) = state
                        .cloud_reread
                        .clone()
                        .filter(|run| run.session == session)
                    {
                        if completed_deferred {
                            state
                                .cloud_deferred_sync
                                .as_mut()
                                .unwrap()
                                .handoff(&request_id);
                        }
                        state.cloud_reread = None;
                        (Some(run), false, false)
                    } else if eligible {
                        if completed_deferred {
                            state.cloud_deferred_sync = None;
                        }
                        state.cloud_synced_session = Some(session);
                        state.cloud_generation = state.cloud_generation.wrapping_add(1);
                        state.cloud_conflict_retries = 0;
                        state.cloud_running = true;
                        state.cloud_phase = cloud::CloudPhase::Syncing;
                        state.cloud_detail = "本机存档已读取，正在与云端合并…".into();
                        (
                            Some(cloud::CloudRun {
                                generation: state.cloud_generation,
                                ..run
                            }),
                            false,
                            false,
                        )
                    } else if completed_deferred {
                        state
                            .cloud_deferred_sync
                            .as_mut()
                            .unwrap()
                            .defer_reply(&request_id);
                        state.cloud_detail = "自动同步等待手环空闲；如未继续，请点同步".into();
                        (None, false, false)
                    } else if state.cloud_pending.is_some()
                        && state.cloud_persisted.local.observed == band
                    {
                        let owner = state.cloud_pending.as_ref().unwrap().owner.clone();
                        state.cloud_reread = Some(owner.clone());
                        (Some(owner), false, false)
                    } else {
                        (None, false, state.cloud_pending.take().is_some())
                    }
                });
                update(|state| {
                    if state
                        .cloud_deferred_sync
                        .as_ref()
                        .is_some_and(|pending| pending.exhausted())
                    {
                        state.cloud_detail = "自动同步等待重读次数已用完，请点同步重试".into();
                    }
                });
                reply_guard.disarm();
                let installed = state()
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .installed
                    .len();
                tracing::info!(
                    count = slots.len(),
                    reported = reported.unwrap_or(0),
                    auto = auto_save.is_some(),
                    installed,
                    "band save list received"
                );
                update(|state| {
                    state.save_auto = auto_save;
                    state.save_slots = slots;
                    state.saves_error.clear();
                    state.saves_busy = false;
                    state.status = format!("手环上有 {} 条手动存档", state.save_slots.len());
                    state.status_kind = StatusKind::Info;
                });
                render();
                settle_refresh_step();
                if let Some(run) = cloud_decision.0 {
                    cloud::band_ready(run, band).await;
                    if update(|state| state.cloud_deferred_sync.is_some() && !state.cloud_running) {
                        schedule_deferred_cloud_sync();
                    }
                }
                if cloud_decision.1 {
                    cloud::applied(session).await;
                }
                if cloud_decision.2 {
                    cloud::apply_failed(
                        session,
                        "写回后的本机存档与云端合并结果不一致，请重新同步",
                    );
                }
                return false;
            }
            Some("stella.stats.data") => {
                clear_request(&request_id);
                let shards = match push_stats_shard(&message) {
                    Ok(Some(shards)) => shards,
                    Ok(None) => return false,
                    Err(reason) => {
                        tracing::warn!(request_id = %request_id, reason = %reason, "band stats reply rejected");
                        fail_stats(&format!("读取阅读统计失败：{reason}"));
                        return false;
                    }
                };
                let payload = match shard_payload(&shards) {
                    Ok(value) => value,
                    Err(reason) => {
                        tracing::warn!(request_id = %request_id, reason = %reason, "band stats reply unreadable");
                        fail_stats(&format!("读取阅读统计失败：{reason}"));
                        return false;
                    }
                };
                let stats = match ReadingStatsView::from_json(&payload) {
                    Ok(stats) => stats,
                    Err(error) => {
                        let reason = error.message().to_string();
                        fail_stats(&format!("读取阅读统计失败：{reason}"));
                        return false;
                    }
                };
                tracing::info!(
                    days = stats.total_day_count,
                    recent = stats.recent.len(),
                    "band stats received"
                );
                update(|state| {
                    state.status = if stats.has_data() {
                        format!(
                            "手环上累计阅读 {} 天 · 今日 {}",
                            stats.total_days_label, stats.today_label
                        )
                    } else {
                        "手环上还没有阅读记录".into()
                    };
                    state.status_kind = StatusKind::Info;
                    state.stats = Some(stats);
                    state.stats_error.clear();
                    state.stats_busy = false;
                });
                render();
                settle_refresh_step();
                return false;
            }
            Some("stella.saves.put-ok") => {
                let session = update(|state| {
                    state.request.get().and_then(|request| {
                        (request.id == request_id && request.session == state.session)
                            .then_some(request.session)
                    })
                });
                let Some(session) = session else { return false };
                clear_request(&request_id);
                let cloud_put = update(|state| {
                    let cloud = state.save_put_session == Some(session)
                        && state
                            .cloud_put_run
                            .as_ref()
                            .is_some_and(|run| cloud::band_write_live(state, run));
                    if cloud {
                        state.save_put_session = None;
                    }
                    if cloud {
                        state.cloud_put_run = None;
                    }
                    cloud
                });
                if cloud_put {
                    update(|state| state.saves_busy = false);
                    request_band_operation(cloud::BandOperation::List { session }).await;
                    return false;
                }
                let count = message.get("count").and_then(Value::as_u64).unwrap_or(0);
                let total = message.get("slots").and_then(Value::as_u64).unwrap_or(0);
                let (notice, truncated) = match state()
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .save_import
                    .take()
                {
                    Some((incoming, duplicates, existing, truncated)) => {
                        let mut notice = SaveImportView {
                            incoming,
                            duplicates,
                            existing,
                        }
                        .notice();
                        if truncated > MAX_SAVE_SLOTS {
                            notice.push_str(&format!(
                                "；剪贴板里有 {truncated} 条，超出 {MAX_SAVE_SLOTS} 槽的没有写入"
                            ));
                        }
                        (notice, truncated > MAX_SAVE_SLOTS)
                    }
                    None => (
                        format!("已写入 {count} 条存档，手环上现在有 {total} 条"),
                        false,
                    ),
                };
                tracing::info!(count, total, notice = %notice, truncated, "band accepted save write");
                update(|state| {
                    state.saves_busy = false;
                    state.saves_notice = notice.clone();
                    state.status = notice;
                    state.status_kind = if truncated {
                        StatusKind::Warn
                    } else {
                        StatusKind::Good
                    };
                });
                render();
                arm_timer(
                    FOLLOWUP_DELAY_MS,
                    json!({ "type": "stella.timer", "kind": "saves-list" }).to_string(),
                );
                return false;
            }
            Some("stella.saves.deleted") => {
                clear_request(&request_id);
                let removed = message.get("removed").and_then(Value::as_u64).unwrap_or(0);
                let count = message.get("count").and_then(Value::as_u64).unwrap_or(0);
                tracing::info!(removed, count, "band deleted a save slot");
                update(|state| {
                    state.saves_busy = false;
                    state.confirm_delete_save = None;
                    state.saves_notice = format!("已删除存档 {}，还剩 {count} 条", removed + 1);
                    state.status = state.saves_notice.clone();
                    state.status_kind = StatusKind::Good;
                });
                render();
                arm_timer(
                    FOLLOWUP_DELAY_MS,
                    json!({ "type": "stella.timer", "kind": "saves-list" }).to_string(),
                );
                return false;
            }
            Some("stella.saves.activated") => {
                clear_request(&request_id);
                let slot = message.get("slot").and_then(Value::as_u64).unwrap_or(0);
                let chapter = message
                    .get("chapterTitle")
                    .and_then(Value::as_str)
                    .unwrap_or("未知章节")
                    .to_string();
                tracing::info!(slot, chapter = %chapter, "band activated a save for continue");
                update(|state| {
                    state.saves_busy = false;
                    state.saves_notice = format!("已把存档 {} 设为继续阅读（{chapter}）", slot + 1);
                    state.status = "读档完成：手环首页的「继续阅读」会从这里开始".into();
                    state.status_kind = StatusKind::Good;
                });
                render();
                return false;
            }
            Some("stella.saves.error") => {
                let session = update(|state| {
                    state.request.get().and_then(|request| {
                        (request.id == request_id && request.session == state.session)
                            .then_some(request.session)
                    })
                });
                let Some(session) = session else { return false };
                let error = message
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_string();
                clear_request(&request_id);
                if error == "revision-mismatch" {
                    match cloud::band_revision_mismatch(session) {
                        cloud::BandRevisionConflict::Retry(run) => {
                            update(|state| {
                                if state.session == session {
                                    state.saves_busy = false;
                                    state.saves_error.clear();
                                    state.status = "正在读取最新存档并重新合并…".into();
                                    state.status_kind = StatusKind::Info;
                                }
                            });
                            request_band_operation(cloud::BandOperation::List {
                                session: run.session,
                            })
                            .await;
                            render();
                            return false;
                        }
                        cloud::BandRevisionConflict::Exhausted => {
                            update(|state| {
                                if state.session == session {
                                    state.saves_busy = false;
                                    state.saves_error =
                                        "手环存档持续变化；云端数据已保留，请手动同步重试".into();
                                    state.status = state.saves_error.clone();
                                    state.status_kind = StatusKind::Warn;
                                }
                            });
                            render();
                            return false;
                        }
                        cloud::BandRevisionConflict::NotCloudWrite => {}
                    }
                }
                let account = update(|state| state.cloud_persisted.account_id.clone());
                deferred_read_failed(session, &account, Some(&request_id));
                clear_request(&request_id);
                if update(|state| state.save_put_session.take() == Some(session)) {
                    update(|state| state.saves_busy = false);
                    cloud::apply_failed(session, "手环拒绝了写回，请重试");
                }
                let read_failed = update(|state| {
                    if state.save_list_session.take() != Some(session) {
                        return false;
                    }
                    state.saves_busy = false;
                    if state.cloud_pending.is_some() {
                        true
                    } else {
                        if state.cloud_deferred_sync.is_none()
                            && crate::cloud::automatic_cloud_start_allowed(&state.cloud_redeem_gate)
                        {
                            state.cloud_phase = cloud::CloudPhase::Failed;
                            state.cloud_detail = "无法重新读取手环存档，请重试".into();
                            state.cloud_running = false;
                        }
                        false
                    }
                });
                if read_failed {
                    cloud::apply_failed(session, "写回后无法重新读取手环存档");
                }
                let hint = match error.as_str() {
                    "slot-missing" => "手环上这个槽位已经不存在了，点「刷新」看看现在的列表",
                    "empty" => "没有可写入的存档",
                    "replace-needs-confirm" => "整表替换没有被确认",
                    "write-failed" => "手环写入存储失败（空间不足或被系统拒绝）",
                    "revision-mismatch" => "存档已被其他操作修改，请刷新后重试",
                    _ => "手环端处理存档请求失败",
                };
                tracing::warn!(%error, "band rejected a save request");
                update(|state| {
                    state.saves_busy = false;
                    state.saves_error = format!("{hint}（{error}）");
                    state.status = state.saves_error.clone();
                    state.status_kind = StatusKind::Bad;
                });
                render();
                return false;
            }
            _ => {}
        }
        let is_current = state()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .transfer
            .as_ref()
            .map(|item| item.request_id == request_id)
            .unwrap_or(false);
        if !is_current {
            return false;
        }
        let mut send_next = false;
        match message.get("type").and_then(Value::as_str) {
            Some("stella.files.ready") => {
                let resume_from = message
                    .get("resumeFrom")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize;
                let resume_bytes = message
                    .get("resumeBytes")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize;
                let resume_path = message
                    .get("resumePath")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let resumed = message
                    .get("resumed")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                    || resume_bytes > 0
                    || !resume_path.is_empty();
                let mut should_send = false;
                let mut resumed_now = false;
                let mut next_index = 0;
                update(|state| {
                    if let Some(item) = state.transfer.as_mut()
                        && ready_response_is_expected(item.waiting_ready, item.ready)
                    {
                        apply_ready(item, resume_from, resume_bytes, &resume_path, resumed);
                        resumed_now = item.resumed;
                        next_index = item.next_index;
                        should_send = true;
                    }
                });
                if should_send {
                    update(|state| {
                        if resumed_now {
                            state.resume = None;
                        }
                        state.status = if resumed_now {
                            format!("手环已就绪，从第 {} 个分片继续传输", next_index + 1)
                        } else {
                            "手环已就绪，正在传输".into()
                        };
                        state.status_kind = StatusKind::Info;
                    });
                }
                tracing::info!(
                    resume_from,
                    resume_bytes,
                    resumed,
                    "received pack ready response"
                );
                render();
                send_next = should_send;
            }
            Some("stella.files.chunk-ok") => {
                let reported = message
                    .get("upToIndex")
                    .and_then(Value::as_i64)
                    .or_else(|| message.get("index").and_then(Value::as_i64))
                    .unwrap_or(0);
                let new_acked = (reported + 1).max(0) as usize;
                let mut accepted = false;
                update(|state| {
                    let now = now_ms();
                    let mut progress = None;
                    if let Some(item) = state.transfer.as_mut() {
                        item.last_ack_ms = now;
                        item.last_progress_ms = now;
                        if new_acked > item.acked_index {
                            let old_acked = item.acked_index;
                            let new_acked = new_acked.min(item.chunks.len());
                            let mut sample = 0u64;
                            item.in_flight.retain(|(value, sent_at)| {
                                if *value < new_acked {
                                    sample = sample.max(now.saturating_sub(*sent_at) as u64);
                                    false
                                } else {
                                    true
                                }
                            });
                            item.in_flight_bytes = item
                                .in_flight
                                .iter()
                                .filter_map(|(value, _)| {
                                    item.chunks.get(*value).map(|chunk| chunk.bytes)
                                })
                                .sum();
                            if sample > 0 {
                                item.rtt_ms = if item.rtt_ms == 0 {
                                    sample
                                } else {
                                    (item.rtt_ms * 3 + sample) / 4
                                };
                            }
                            item.acked_index = new_acked;
                            let before = prefix_bytes(&item.chunks, old_acked);
                            item.acked_bytes = prefix_bytes(&item.chunks, new_acked);
                            item.speed_window_bytes += item.acked_bytes.saturating_sub(before);
                            let elapsed = now.saturating_sub(item.speed_window_start);
                            if elapsed >= 250 {
                                item.speed_kbps = (item.speed_window_bytes as f64 * 1000.0
                                    / elapsed.max(1) as f64
                                    / 1024.0
                                    * 10.0)
                                    .round()
                                    / 10.0;
                                item.speed_window_start = now;
                                item.speed_window_bytes = 0;
                            }
                            item.retry_count = 0;
                            item.stall_count = 0;
                            item.session_losses = 0;
                            item.gap_streak = 0;
                            item.stable_acks += new_acked - old_acked;
                            if item.stable_acks >= WINDOW_GROWTH_ACKS
                                && item.window_size < item.window_cap
                            {
                                item.window_size += 1;
                                item.stable_acks = 0;
                            }
                            progress = Some(format!(
                                "正在同步 {}/{} · {} 分片",
                                item.acked_index,
                                item.chunks.len(),
                                chunk_label(item.chunk_bytes)
                            ));
                            accepted = true;
                        }
                    }
                    if let Some(progress) = progress {
                        state.status = progress;
                        state.status_kind = StatusKind::Info;
                    }
                });
                if accepted {
                    render();
                    tracing::debug!(acked = new_acked, "cumulative chunk acknowledgement");
                    arm_timer(
                        25,
                        json!({ "type": "stella.timer", "kind": "send-next" }).to_string(),
                    );
                }
            }
            Some("stella.files.gap") => {
                let next = message.get("next").and_then(Value::as_u64).unwrap_or(0) as usize;
                let mut healed = false;
                update(|state| {
                    if let Some(item) = state.transfer.as_mut() {
                        let next = next.min(item.chunks.len());
                        item.next_index = next;
                        item.in_flight.clear();
                        item.in_flight_bytes = 0;
                        item.retry_count = item.retry_count.saturating_add(1);
                        item.gap_streak = item.gap_streak.saturating_add(1);
                        item.window_size = (item.window_size / 2).max(1);
                        item.last_ack_ms = now_ms();
                        item.last_progress_ms = now_ms();
                        healed = true;
                        tracing::warn!(
                            next,
                            window = item.window_size,
                            "band reported a gap; resending from next"
                        );
                    }
                });
                if healed {
                    let exhausted = update(|state| {
                        state
                            .transfer
                            .as_ref()
                            .is_some_and(|transfer| gap_streak_exhausted(transfer.gap_streak))
                    });
                    if exhausted {
                        fail_transfer(ErrorCode::Window, "手环连续报告分片缺口");
                        return false;
                    }
                    set_status(StatusKind::Warn, "手环报告分片缺口，正在补发…");
                    render();
                    send_next = true;
                }
            }
            Some("stella.files.pause") => {
                let ms = message
                    .get("ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(1000)
                    .min(8000);
                update(|state| {
                    if let Some(item) = state.transfer.as_mut() {
                        let deadline = now_ms() + ms as u128;
                        item.paused_until_ms = deadline;
                        item.last_ack_ms = deadline;
                        item.last_send_ms = deadline;
                    }
                });
                set_status(
                    StatusKind::Warn,
                    format!("手环写盘较慢，暂停 {ms} ms 后自动继续"),
                );
                render();
                arm_timer(
                    ms + 40,
                    json!({ "type": "stella.timer", "kind": "resume" }).to_string(),
                );
            }
            Some("stella.files.complete") => {
                update(|state| {
                    finish_transfer(state, true);
                    state.cache_bytes = 0;
                    state.cache_files = 0;
                });
                save_persisted();
                render();
                arm_install_check(POST_COMPLETE_DELAY_MS, "verify-complete");
                return false;
            }
            Some("stella.files.error") => {
                let raw = message
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_string();
                let code = match ErrorCode::from_wire(&raw) {
                    ErrorCode::Unknown => {
                        ErrorCode::from_wire(raw.split('-').next().unwrap_or(&raw))
                    }
                    known => known,
                };
                let detail = message
                    .get("detail")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| raw.clone());
                let recoverable = [
                    "busy",
                    "no-session",
                    "session-timeout",
                    "write-stall",
                    "window",
                    "resume-not-at-file-start",
                ]
                .iter()
                .any(|prefix| raw == *prefix || raw.starts_with(&format!("{prefix}-")));
                if recoverable {
                    tracing::warn!(raw = %raw, "band lost the receive session; restarting from the persisted cursor");
                    let mut give_up = false;
                    let busy = raw == "busy";
                    update(|state| {
                        if let Some(transfer) = state.transfer.as_mut() {
                            transfer.started = false;
                            transfer.ready = false;
                            transfer.waiting_ready = false;
                            transfer.in_flight.clear();
                            transfer.in_flight_bytes = 0;
                            transfer.session_losses = transfer.session_losses.saturating_add(1);
                            give_up = session_loss_exhausted(transfer.session_losses);
                            transfer.restart_delay_ms = if busy {
                                busy_retry_delay_ms(transfer.session_losses)
                            } else {
                                0
                            };
                        }
                        state.restart_transfer = state.transfer.is_some() && !give_up && !busy;
                        state.status = if give_up {
                            "手环连续多次丢失接收会话，已暂停自动重试".into()
                        } else {
                            "手环的接收会话已重置，正在按断点续传…".into()
                        };
                        state.status_kind = StatusKind::Warn;
                    });
                    if give_up {
                        fail_transfer(ErrorCode::Timeout, "手环连续丢失接收会话");
                        update(|state| {
                            state.auto_resume = None;
                            state.status =
                                "手环连续丢失接收会话，已停止自动续传；重连后点「继续传输」".into();
                            state.status_kind = StatusKind::Bad;
                        });
                        save_persisted();
                        render();
                        return false;
                    }
                    render();
                    if busy {
                        arm_busy_transfer_restart();
                    }
                    return false;
                }
                tracing::warn!(raw = %raw, ?code, "band rejected the import");
                update(|state| {
                    if let Some(transfer) = state.transfer.as_mut() {
                        transfer.started = false;
                        transfer.waiting_ready = false;
                        transfer.in_flight.clear();
                    }
                    state.error = Some(ErrorView::new(code, detail));
                    state.stage = state.stage.min(SessionStage::AppAlive);
                    state.status = format!("{}：{}", code.label(), code.advice());
                    state.status_kind = StatusKind::Bad;
                    state.transfer = None;
                    state.transfer_tick_armed = false;
                    state.pack_meta = None;
                    state.pack_files = Vec::new();
                });
                render();
                return false;
            }
            _ => {}
        }
        send_next
    }
    fn duplicate(event_id: &str) -> bool {
        let now = now_ms();
        let mut result = false;
        update(|state| {
            result =
                state.last_action == event_id && now.saturating_sub(state.last_action_ms) < 500;
            if !result {
                state.last_action = event_id.into();
                state.last_action_ms = now;
            }
        });
        result
    }
    fn mark_action_completed(event_id: &str) {
        update(|state| {
            state.last_action = event_id.into();
            state.last_action_ms = now_ms();
        });
    }
    static SAVE_SHARDS: OnceLock<Mutex<SaveShardSlot>> = OnceLock::new();
    static STATS_SHARDS: OnceLock<Mutex<SaveShardSlot>> = OnceLock::new();
    #[derive(Default)]
    struct SaveShardSlot {
        request_id: String,
        session: Option<u64>,
        total: Option<u64>,
        parts: BTreeMap<u64, Value>,
        finished: bool,
        bytes: usize,
    }
    impl SaveShardSlot {
        fn reset(&mut self) {
            self.request_id.clear();
            self.session = None;
            self.total = None;
            self.parts.clear();
            self.finished = false;
            self.bytes = 0;
        }
        fn missing(&self) -> u64 {
            self.total
                .map(|total| total.saturating_sub(self.parts.len() as u64))
                .unwrap_or(0)
        }
        fn ordered(&self) -> Vec<Value> {
            self.parts.values().cloned().collect()
        }
    }
    fn with_shards<T>(
        slot: &'static OnceLock<Mutex<SaveShardSlot>>,
        body: impl FnOnce(&mut SaveShardSlot) -> T,
    ) -> T {
        let mut guard = slot
            .get_or_init(|| Mutex::new(SaveShardSlot::default()))
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        body(&mut guard)
    }
    fn push_shard_into(
        slot: &'static OnceLock<Mutex<SaveShardSlot>>,
        message: &Value,
        what: &str,
    ) -> Result<Option<Vec<Value>>, String> {
        let seq = message.get("seq").and_then(Value::as_u64).unwrap_or(0);
        let total = message
            .get("total")
            .and_then(Value::as_u64)
            .filter(|value| *value > 0);
        let last = message
            .get("last")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let bytes = message
            .get("data")
            .and_then(Value::as_str)
            .map(str::len)
            .unwrap_or(0);
        if seq >= MAX_SAVE_SHARDS {
            return Err(format!(
                "手环回包的第 {seq} 片超出上限（最多 {MAX_SAVE_SHARDS} 片），请重试一次"
            ));
        }
        let outcome = with_shards(slot, |slot| {
            let request_id = message
                .get("requestId")
                .and_then(Value::as_str)
                .unwrap_or("");
            let session = update(|state| {
                state.request.get().and_then(|request| {
                    (request.id == request_id && request.session == state.session)
                        .then_some(request.session)
                })
            });
            if slot.parts.is_empty() {
                slot.request_id = request_id.to_string();
                slot.session = session;
            }
            if slot.request_id != request_id || slot.session.is_none() || slot.session != session {
                return Err("这是旧请求或旧连接的回包，已忽略".into());
            }
            if let (Some(seen), Some(expected)) = (total, slot.total)
                && seen != expected
            {
                slot.reset();
                return Err(format!(
                    "手环回包前后对不上：先说 {expected} 片，这一片又说 {seen} 片，请重试"
                ));
            }
            if total.is_some() {
                slot.total = total;
            }
            if slot.parts.contains_key(&seq) {
                let had = slot.parts[&seq]
                    .get("data")
                    .and_then(Value::as_str)
                    .map(str::len)
                    .unwrap_or(0);
                tracing::warn!(
                    what,
                    seq,
                    had,
                    now = bytes,
                    "band shard repeated: keeping the latest copy"
                );
            } else {
                slot.bytes += bytes;
            }
            slot.parts.insert(seq, message.clone());
            slot.finished |= last;
            if !(slot.finished && slot.missing() == 0) {
                let (total, have) = (slot.total.unwrap_or(0), slot.parts.len());
                tracing::info!(what, seq, total, have, "band shard buffered");
                return Ok(None);
            }
            Ok(Some((slot.ordered(), slot.bytes)))
        })?;
        let Some((shards, bytes)) = outcome else {
            return Ok(None);
        };
        with_shards(slot, SaveShardSlot::reset);
        tracing::info!(
            what,
            shards = shards.len(),
            bytes,
            "band shard reply complete"
        );
        Ok(Some(shards))
    }
    fn push_save_shard(message: &Value) -> Result<Option<Vec<Value>>, String> {
        push_shard_into(&SAVE_SHARDS, message, "存档")
    }
    fn push_stats_shard(message: &Value) -> Result<Option<Vec<Value>>, String> {
        push_shard_into(&STATS_SHARDS, message, "统计")
    }
    fn shard_payload(shards: &[Value]) -> Result<Value, String> {
        let mut text = String::new();
        for (index, shard) in shards.iter().enumerate() {
            match shard.get("data") {
                Some(Value::String(piece)) => text.push_str(piece),
                Some(other) => text.push_str(&other.to_string()),
                None => return Err(format!("手环回包格式不对（第 {index} 片）：缺少 data 字段")),
            }
        }
        serde_json::from_str(&text).map_err(|error| {
            format!(
                "手环回包格式不对（{} 片拼起来共 {} 字节，不是合法 JSON）：{error}",
                shards.len(),
                text.len()
            )
        })
    }
    fn fail_stats(hint: &str) {
        tracing::warn!(hint, "band stats read failed");
        update(|state| {
            state.stats_busy = false;
            state.stats_error = hint.to_string();
            state.status = hint.to_string();
            state.status_kind = StatusKind::Bad;
        });
        render();
    }
    async fn dispatch_ui_event(event_id: &str, kind: event::UiEvent) {
        let Some(action) = parse_action(event_id) else {
            return;
        };
        let pointer = matches!(kind, event::UiEvent::Click | event::UiEvent::PointerUp);
        let down = matches!(kind, event::UiEvent::PointerDown);
        let hover_event = matches!(
            kind,
            event::UiEvent::MouseEnter | event::UiEvent::MouseLeave
        );
        if action.is_ui_only() {
            let changed = match &action {
                Action::Hover(_) if hover_event => {
                    let moved = set_hover(&action);
                    let released = clear_pressed();
                    moved || released
                }
                Action::Press(_) if down => set_pressed(&action),
                _ => false,
            };
            if changed {
                render();
            }
            return;
        }
        if matches!(
            &action,
            Action::Nav(_) | Action::UseNative | Action::BackToLanding
        ) {
            if pointer {
                clear_pressed();
                handle_action(action).await;
                render();
            }
            return;
        }
        if !pointer || duplicate(event_id) {
            return;
        }
        clear_pressed();
        set_status(StatusKind::Info, "正在处理…");
        render();
        handle_action(action).await;
        mark_action_completed(event_id);
    }
    fn set_hover(action: &Action) -> bool {
        let Action::Hover(target) = action else {
            return false;
        };
        let next = (!target.is_empty()).then(|| target.clone());
        update(|state| {
            if state.hover == next {
                return false;
            }
            state.hover = next;
            true
        })
    }
    fn set_pressed(action: &Action) -> bool {
        let Action::Press(target) = action else {
            return false;
        };
        let next = target.clone();
        update(|state| {
            if state.pressed.as_ref().is_some_and(|(id, _)| *id == next) {
                return false;
            }
            state.pressed = Some((next, now_ms()));
            true
        })
    }
    fn clear_pressed() -> bool {
        update(|state| state.pressed.take().is_some())
    }
    async fn run_refresh(plan: RefreshPlan) {
        let mut steps = refresh_steps(plan);
        if steps.is_empty() {
            return;
        }
        let first = steps.remove(0);
        update(|state| state.refresh_queue = steps);
        run_refresh_step(first).await;
    }
    async fn wake_deferred_manually() {
        update(|state| {
            let Some(pending) = state.cloud_deferred_sync.as_mut() else {
                return;
            };
            if pending.session != state.session
                || pending.account != state.cloud_persisted.account_id
            {
                return;
            }
            let old = pending.retry_manually();
            if let Some(id) = old {
                if state.request.clear_if_matches(&id) {
                    state.save_list_session = None;
                    state.saves_busy = false;
                }
            }
        });
        handle_timer(&json!({ "type": "stella.timer", "kind": "cloud-deferred" }).to_string())
            .await;
    }
    async fn send_panel_probe() -> Result<(), &'static str> {
        let deadline = wasip3::clocks::monotonic_clock::now().saturating_add(PANEL_PROBE_TIMEOUT_NS);
        let devices = match http::deadline::until_deadline(
            psys_host::device::get_connected_device_list(),
            wasip3::clocks::monotonic_clock::wait_until(deadline),
        )
        .await
        {
            Some(devices) => devices,
            None => return Err("查询在线手环超时，未能发送探测。"),
        };
        let current_addr = update(|state| state.device_addr.clone());
        let device = devices
            .iter()
            .find(|device| device.addr == current_addr)
            .or_else(|| devices.first())
            .ok_or("没有找到在线手环，未能发送探测。")?;
        let payload = ping_payload(&format!("panel-probe-{}", now_ms()));
        let deadline = wasip3::clocks::monotonic_clock::now().saturating_add(PANEL_PROBE_TIMEOUT_NS);
        match http::deadline::until_deadline(
            send_message(&device.addr, &payload),
            wasip3::clocks::monotonic_clock::wait_until(deadline),
        )
        .await
        {
            Some(Ok(())) => Ok(()),
            Some(Err(_)) => Err("未能向手环发送探测。"),
            None => Err("向手环发送探测超时。"),
        }
    }
    async fn open_panel_after_probe() {
        let started = update(|state| {
            if state.native_ui || state.panel_probe_pending {
                return false;
            }
            state.panel_probe_pending = true;
            state.probe_send_failed = false;
            true
        });
        if !started {
            return;
        }
        set_status(StatusKind::Info, "正在向手环发送探测…");
        render();
        let result = send_panel_probe().await;
        let on_landing = update(|state| {
            state.panel_probe_pending = false;
            state.probe_send_failed = result.is_err();
            !state.native_ui
        });
        if !on_landing {
            return;
        }
        if let Err(message) = result {
            set_status(StatusKind::Warn, message);
            render();
        } else {
            server::reopen().await;
        }
    }
    async fn handle_action(action: Action) {
        match action {
            Action::OpenPanel => open_panel_after_probe().await,
            Action::OpenPanelAnyway => {
                if update(|state| !state.native_ui && state.probe_send_failed) {
                    server::reopen().await;
                }
            }
            Action::UseNative | Action::BackToLanding => {
                update(|state| {
                    state.native_ui = matches!(action, Action::UseNative);
                    state.hover = None;
                });
            }
            Action::Nav(page) => {
                update(|state| {
                    state.page = page;
                    state.hover = None;
                });
                if page == Page::Stats {
                    let need = update(|state| {
                        state.stats.is_none()
                            && state.save_protocol.is_some()
                            && state.stats_supported
                            && !state.stats_busy
                    });
                    if need {
                        arm_timer(
                            FOLLOWUP_DELAY_MS,
                            json!({ "type": "stella.timer", "kind": "stats-list" }).to_string(),
                        );
                    }
                }
            }
            Action::Hover(_) | Action::Press(_) => {}
            Action::Connect => connect_device().await,
            Action::Launch => launch_app().await,
            Action::SyncAll => {
                let queue: Vec<usize> = update(|state| {
                    state
                        .library
                        .iter()
                        .filter(|pack| !state.installed.iter().any(|item| item.id == pack.id))
                        .map(|pack| pack.number)
                        .collect()
                });
                queue_sync(queue).await;
            }
            Action::Sync(number) => start_embedded_transfer(number).await,
            Action::Resume => resume_transfer().await,
            Action::RefreshList => run_refresh(action.refresh_plan()).await,
            Action::ClearCache => request_clear_cache().await,
            Action::Delete(pack_id) => request_delete_pack(&pack_id).await,
            Action::Chunk(size) => {
                set_chunk_size(size);
            }
            Action::Mode(mode) => set_transfer_mode(mode),
            Action::AutoLaunch(enabled) => {
                update(|state| state.auto_launch = enabled);
                save_persisted();
                set_status(
                    StatusKind::Info,
                    if enabled {
                        "连接后会顺便打开《星光咖啡馆与死神之蝶》"
                    } else {
                        "连接后不再自动打开游戏，需要手动打开"
                    },
                );
            }
            Action::Line(line) => update(|state| state.line_filter = line),
            Action::LogFilter(filter) => update(|state| state.log_filter = filter),
            Action::LogClear => {
                logger::clear();
                set_status(StatusKind::Info, "已清空日志");
            }
            Action::SavesRefresh => {
                update(|state| {
                    state.saves_error.clear();
                    state.saves_notice.clear();
                    state.saves_busy = true;
                });
                run_refresh(action.refresh_plan()).await;
            }
            Action::StatsRefresh => {
                update(|state| {
                    state.stats_error.clear();
                    state.stats_busy = true;
                });
                run_refresh(action.refresh_plan()).await;
            }
            Action::SavesExport => start_save_export().await,
            Action::SavesImport => start_save_import().await,
            Action::SavesLoad(slot) => {
                let Some(slot) = slot else {
                    set_status(StatusKind::Info, "自动存档就是「继续阅读」，不用手动读");
                    return;
                };
                update(|state| {
                    state.saves_error.clear();
                    state.saves_busy = true;
                });
                request_save_activate(slot).await;
            }
            Action::SavesDelete(slot) => {
                update(|state| state.confirm_delete_save = Some(saves::slot_key(slot)));
                set_status(
                    StatusKind::Warn,
                    "再点一次「确认删除」才会真的从手环上删掉这条存档",
                );
            }
            Action::SavesConfirmDelete(slot) => {
                update(|state| state.confirm_delete_save = None);
                match slot {
                    Some(slot) => {
                        update(|state| {
                            state.saves_error.clear();
                            state.saves_busy = true;
                        });
                        request_save_delete(slot).await;
                    }
                    None => set_status(
                        StatusKind::Warn,
                        "自动存档不能在这里删除：手环上继续玩一段就会覆盖它",
                    ),
                }
            }
            Action::SavesCancelDelete => {
                update(|state| state.confirm_delete_save = None);
                set_status(StatusKind::Info, "已取消删除");
            }
            Action::CloudBindingCode => cloud::binding_code().await,
            Action::CloudSession => {
                cloud::session().await;
                wake_deferred_manually().await;
            }
            Action::CloudMigrate => match confirm_cloud_migration() {
                Ok(true) => {
                    let session = update(|state| {
                        state.cloud_synced_session = None;
                        state.cloud_detail = "已确认将当前手环存档迁入新账号，正在同步…".into();
                        (state.cloud_bound
                            && !state.cloud_persisted.credential.is_empty()
                            && state.connected
                            && state.save_revision_supported)
                            .then_some(state.session)
                    });
                    if let Some(session) = session {
                        request_band_operation(cloud::BandOperation::List { session }).await;
                    } else {
                        set_status(
                            StatusKind::Info,
                            "已确认迁移；连接手环并完成 QQ 绑定后将同步",
                        );
                    }
                }
                Ok(false) => {}
                Err(error) => set_status(StatusKind::Bad, format!("迁移确认未能保存：{error}")),
            },
            Action::CloudSync => {
                if update(|state| state.cloud_persisted.account_migration_pending) {
                    update(|state| {
                        state.cloud_detail =
                            "账号已切换；请先确认是否将当前手环存档迁入新账号".into();
                    });
                    render();
                    return;
                }
                if update(|state| state.cloud_deferred_sync.is_some()) {
                    wake_deferred_manually().await;
                    return;
                }
                let request = update(|state| {
                    if state.cloud_running || !state.cloud_bound {
                        return None;
                    }
                    state.cloud_synced_session = None;
                    Some(state.session)
                });
                if let Some(session) = request {
                    request_band_operation(cloud::BandOperation::List { session }).await;
                }
            }
        }
    }
    async fn start_save_export() {
        let (auto_save, slots) = {
            let current = state().lock().unwrap_or_else(|error| error.into_inner());
            (current.save_auto.clone(), current.save_slots.clone())
        };
        if auto_save.is_none() && slots.is_empty() {
            set_status(StatusKind::Warn, "手环上没有可导出的存档，先点「刷新」");
            render();
            return;
        }
        let version = state()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .version
            .clone();
        let version_code = plugin_version_code();
        let envelope = saves::SaveFile::new(auto_save, slots, version, version_code);
        let text = match envelope.to_json() {
            Ok(text) => text,
            Err(error) => {
                set_status(StatusKind::Bad, error.message());
                render();
                return;
            }
        };
        let summary = envelope.summary();
        let slot_count = envelope.slots.len() + usize::from(envelope.auto_save.is_some());
        let (bytes, kb) = (text.len(), text.len().div_ceil(1024));
        let hint_name = saves::default_file_name(envelope.exported_at);
        update(|state| {
            state.saves_busy = true;
            state.saves_error.clear();
            state.saves_notice = format!("正在把 {summary} 复制到剪贴板…");
        });
        set_status(StatusKind::Info, "正在复制到剪贴板…");
        render();
        tracing::info!(bytes, slots = slot_count, name = %hint_name, "save export to clipboard started");
        match clipboard::write_envelope(&text).await {
            Ok((bytes, verified)) => {
                tracing::info!(bytes, slots = slot_count, verified, name = %hint_name, "save export to clipboard finished");
                let notice = format!(
                    "已复制 {slot_count} 个存档到剪贴板（约 {kb} KB / {bytes} 字节）{verify}；建议命名 {hint_name}，粘到备忘录等地方保存",
                    verify = if verified { "，已读回核对" } else { "" }
                );
                update(|state| {
                    state.saves_busy = false;
                    state.saves_notice = notice.clone();
                    state.save_export = Some((bytes, slot_count, verified));
                    state.status = if verified {
                        notice
                    } else {
                        format!("{notice}（未能读回核对，但写入是成功的）")
                    };
                    state.status_kind = if verified {
                        StatusKind::Good
                    } else {
                        StatusKind::Warn
                    };
                });
                render();
            }
            Err(error) => {
                tracing::warn!(reason = error.message(), "save export to clipboard failed");
                update(|state| {
                    state.saves_busy = false;
                    state.saves_notice = format!("导出未完成：{}", error.message());
                    state.save_export = None;
                    state.status = state.saves_notice.clone();
                    state.status_kind = StatusKind::Bad;
                });
                render();
            }
        }
    }
    async fn start_save_import() {
        update(|state| {
            state.saves_busy = true;
            state.saves_error.clear();
            state.saves_notice = "正在从剪贴板读取存档…".into();
            state.save_import = None;
        });
        set_status(StatusKind::Info, "正在从剪贴板读取存档…");
        render();
        tracing::info!("save import from clipboard started");
        let text = match clipboard::read_envelope_text().await {
            Ok(text) => text,
            Err(error) => {
                tracing::warn!(
                    reason = error.message(),
                    "save import could not read the clipboard"
                );
                fail_save_import(error.message(), true);
                return;
            }
        };
        let file = match saves::parse_save_text(&text, "剪贴板") {
            Ok(file) => file,
            Err(error) => {
                tracing::warn!(
                    chars = text.len(),
                    reason = error.message(),
                    "clipboard is not an importable save"
                );
                fail_save_import(error.message(), false);
                return;
            }
        };
        let existing = state()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .save_slots
            .clone();
        let merge = saves::merge_slots(&existing, &file.slots);
        let (incoming, duplicates, band_before) =
            (merge.incoming, merge.duplicates, merge.existing);
        let truncated = (incoming > MAX_SAVE_SLOTS).then_some(incoming);
        if let Some(count) = truncated {
            tracing::warn!(
                count,
                kept = MAX_SAVE_SLOTS,
                "clipboard save file has more slots than the band supports"
            );
        }
        let from =
            if file.save_version == saves::SAVE_VERSION && file.app_version == plugin_version() {
                String::new()
            } else {
                format!(
                    "（信封版本 {} · 插件 {}）",
                    file.save_version, file.app_version
                )
            };
        tracing::info!(
            raw_chars = text.len(),
            incoming,
            duplicates,
            band_before,
            auto = file.auto_save.is_some(),
            "clipboard save parsed, writing to band"
        );
        update(|state| {
            state.saves_notice = format!("从剪贴板读到 {incoming} 个存档{from}，正在写入手环…");
            state.save_import = Some((
                incoming,
                duplicates,
                band_before,
                truncated.unwrap_or(incoming),
            ));
        });
        render();
        let mut slots = merge.slots;
        slots.truncate(MAX_SAVE_SLOTS);
        request_save_put("upsert", slots, file.auto_save).await;
    }
    fn fail_save_import(reason: &str, hard: bool) {
        let notice = format!("导入未完成：{reason}");
        update(|state| {
            state.saves_busy = false;
            state.save_import = None;
            state.saves_notice = notice.clone();
            state.status = notice;
            state.status_kind = if hard {
                StatusKind::Warn
            } else {
                StatusKind::Bad
            };
        });
        render();
    }
    fn plugin_version_code() -> u32 {
        fs::read_to_string("manifest.json")
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|value| value.get("versionCode").and_then(Value::as_u64))
            .map_or(0, |code| code as u32)
    }
    struct ImportPlugin;
    impl event::Guest for ImportPlugin {
        async fn on_event(event_type: EventType, payload: String) -> String {
            let is_interconnect = matches!(event_type, EventType::InterconnectMessage);
            if is_interconnect {
                tracing::info!(bytes = payload.len(), "received interconnect message");
            }
            let send_next = is_interconnect && handle_interconnect(&payload).await;
            if send_next {
                send_next_packet().await;
            }
            if matches!(event_type, EventType::Timer) {
                let inner = parse_event_payload(&payload);
                handle_timer(&inner).await;
            }
            if update(|state| std::mem::take(&mut state.restart_transfer)) {
                tracing::info!("restarting transfer after a lost band session");
                start_transfer().await;
            }
            if update(|state| std::mem::take(&mut state.reconnect_pending)) {
                tracing::info!("auto-reconnecting");
                connect_device().await;
            }
            "accepted".into()
        }
        async fn on_ui_event(event_id: String, event: event::UiEvent, _payload: String) -> String {
            dispatch_ui_event(&event_id, event).await;
            "accepted".into()
        }
        async fn on_ui_render(element_id: String) {
            update(|state| state.element_id = Some(element_id));
            render();
        }
        async fn on_card_render(_card_id: String) {}
    }
    impl lifecycle::Guest for ImportPlugin {
        async fn on_load() {
            logger::init();
            tracing::info!("Cafestella pack importer loaded");
            load_persisted();
            load_cloud();
            cloud::restore_if_authorized().await;
            let version = plugin_version();
            update(|state| state.version = version.clone());
            match load_library() {
                Ok(packs) => {
                    tracing::info!(count = packs.len(), summary = %library_summary(&packs), %version, "supplementary resource packs available");
                    update(|state| {
                        state.library = packs;
                        state.library_error.clear();
                        state.status = "点「连接设备」开始：插件已内置补全资源包".into();
                    });
                }
                Err(message) => {
                    tracing::error!(%message, "chapter pack library unavailable");
                    set_error(ErrorCode::BadPack, &message);
                    update(|state| {
                        state.library_error = message;
                        state.status = "插件内的补全资源包不可用".into();
                        state.status_kind = StatusKind::Bad;
                    });
                }
            }
            server::start().await;
        }
    }
    impl wit::exports::astrobox::psys_plugin_v4::http::Guest for ImportPlugin {
        async fn handle(
            server_id: u32,
            request: psys_host::http_server::Request,
        ) -> psys_host::http_server::Response {
            server::handle(server_id, request).await
        }
    }
    wit::export!(ImportPlugin with_types_in crate::host::wit);

    #[cfg(test)]
    mod persistence_tests {
        use super::*;
        use std::sync::Mutex;
        static TEST_STATE_LOCK: Mutex<()> = Mutex::new(());

        #[test]
        fn cloud_baseline_persistence_is_required_for_synced_status() {
            let _guard = TEST_STATE_LOCK
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let root =
                std::env::temp_dir().join(format!("cafestella-cloud-test-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).expect("create isolated cloud test directory");
            let previous = std::env::current_dir().expect("current dir");
            std::env::set_current_dir(&root).expect("enter isolated directory");
            let result = (|| {
                update(|state| {
                    state.session = 7;
                    state.cloud_generation = 3;
                    state.cloud_persisted.local = crate::cloud::LocalState::default();
                });
                let run = cloud::CloudRun {
                    generation: 3,
                    session: 7,
                    account_id: "test".into(),
                    account_name: "test".into(),
                };
                persist_cloud_success(
                    run.clone(),
                    crate::cloud::LocalState::default(),
                    "云端与手环已同步".into(),
                );
                assert_eq!(update(|state| state.cloud_phase), cloud::CloudPhase::Synced);
                std::fs::create_dir("cloud-state.json.tmp").expect("force atomic rename failure");
                persist_cloud_success(
                    run.clone(),
                    crate::cloud::LocalState::default(),
                    "不应进入已同步".into(),
                );
                let failed = update(|state| {
                    (
                        state.cloud_phase,
                        state.cloud_persist_failure,
                        state.cloud_persisted.local.clone(),
                    )
                });
                assert_eq!(failed.0, cloud::CloudPhase::Failed);
                assert!(failed.1, "必须留下基线重试标记");
                assert_eq!(failed.2, crate::cloud::LocalState::default());
                assert!(save_cloud_state().is_err(), "原子替换失败必须向上返回");
                std::fs::remove_dir("cloud-state.json.tmp").expect("remove rename blocker");
                persist_cloud_success(
                    run,
                    crate::cloud::LocalState::default(),
                    "恢复后已同步".into(),
                );
                assert_eq!(update(|state| state.cloud_phase), cloud::CloudPhase::Synced);
            })();
            std::env::set_current_dir(previous).expect("restore current dir");
            let _ = std::fs::remove_dir_all(root);
            result
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::TransferMode;
    use crate::{
        INITIAL_WINDOW, Keepalive, MAX_SAVE_SLOTS, SAVE_PROTOCOL, ack_timeout_ms,
        band_10_chunk_limit, busy_restart_timer_matches, busy_retry_delay_ms,
        effective_chunk_bytes, effective_mode, gap_streak_exhausted, hello_reports_legacy,
        keepalive_action, major_version, mark_first_hello_for_session, negotiated_window,
        pack_commit_verified, pack_manifest_invalid, ready_response_is_expected, saves,
        saves_capability_missing, session_loss_exhausted, wire_limit,
    };

    #[test]
    fn band_10_chunk_limit_preserves_other_models_and_smaller_limits() {
        for name in [
            "小米手环10 NFC版",
            "小米手环10 陶瓷版",
            "Xiaomi Smart Band 10",
            "Xiaomi Smart Band 10 Ceramic Edition",
            "Mi Band 10 NFC",
            "xiaomiband10",
            "mismartband10",
            "miband10",
        ] {
            assert_eq!(band_10_chunk_limit(name, 16384), 4096);
            assert_eq!(band_10_chunk_limit(name, 2048), 2048);
        }
        for name in [
            "小米手环10 Pro",
            "Xiaomi Smart Band 10 Pro",
            "小米手环11",
            "Xiaomi Watch S4",
        ] {
            assert_eq!(band_10_chunk_limit(name, 16384), 16384);
        }
    }

    #[test]
    fn switching_from_band_10_restores_the_preferred_chunk_size() {
        let preferred = 16384;
        let band_limit = band_10_chunk_limit("小米手环10", preferred);
        assert_eq!(effective_chunk_bytes(preferred, band_limit), 4096);
        let pro_limit = band_10_chunk_limit("小米手环10 Pro", preferred);
        assert_eq!(effective_chunk_bytes(preferred, pro_limit), 16384);
    }

    #[test]
    fn 第零包是合法包而缺清单的才是坏包() {
        assert!(!pack_manifest_invalid(
            true,
            "公共资源",
            "公共资源 · 背景与立绘",
            861
        ));
        assert!(pack_manifest_invalid(
            false,
            "公共资源",
            "公共资源 · 背景与立绘",
            861
        ));
        assert!(pack_manifest_invalid(true, "", "公共资源", 1));
        assert!(pack_manifest_invalid(true, "公共资源", "", 1));
        assert!(pack_manifest_invalid(true, "公共资源", "公共资源", 0));
    }
    #[test]
    fn 激进档缺能力时退回正常并说明原因() {
        let turbo = TransferMode::Turbo;
        assert_eq!(effective_mode(turbo, 3, 32768, true).0, TransferMode::Turbo);
        assert_eq!(effective_mode(turbo, 3, 65536, true).1, "");
        assert_eq!(
            effective_mode(turbo, 3, 32768, false).0,
            TransferMode::Steady
        );
        assert!(effective_mode(turbo, 2, 32768, true).1.contains("版本"));
        assert!(effective_mode(turbo, 3, 16384, true).1.contains("16 KB"));
        assert_eq!(
            effective_mode(TransferMode::Steady, 0, 1024, false),
            (TransferMode::Steady, String::new())
        );
    }
    #[test]
    fn keepalive_switches_to_ping_only_when_the_app_supports_it() {
        assert_eq!(keepalive_action(true, 0), Keepalive::Ping);
        assert_eq!(keepalive_action(true, 7), Keepalive::Ping);
        assert_eq!(keepalive_action(false, 0), Keepalive::PackList);
        assert_eq!(keepalive_action(false, 1), Keepalive::Hello);
        assert_eq!(keepalive_action(false, 2), Keepalive::Hello);
        assert_eq!(keepalive_action(false, 3), Keepalive::PackList);
    }
    #[test]
    fn session_loss_budget_stops_at_eight() {
        for stalls in 0..8u8 {
            assert!(!session_loss_exhausted(stalls));
        }
        assert!(session_loss_exhausted(8));
        assert!(session_loss_exhausted(9));
    }

    #[test]
    fn busy_retries_back_off_and_cap_at_eight_seconds() {
        assert_eq!(busy_retry_delay_ms(0), 1000);
        assert_eq!(busy_retry_delay_ms(1), 1000);
        assert_eq!(busy_retry_delay_ms(4), 4000);
        assert_eq!(busy_retry_delay_ms(8), 8000);
        assert_eq!(busy_retry_delay_ms(12), 8000);
    }

    #[test]
    fn busy_restart_timer_only_runs_after_the_current_connection_attempt() {
        assert!(!busy_restart_timer_matches(
            Some(1),
            2,
            "transfer-a",
            "transfer-a",
            false,
            false,
            1000
        ));
        assert!(!busy_restart_timer_matches(
            Some(1),
            1,
            "transfer-a",
            "transfer-a",
            false,
            true,
            1000
        ));
        assert!(busy_restart_timer_matches(
            Some(2),
            2,
            "transfer-a",
            "transfer-a",
            false,
            false,
            1000
        ));
        assert!(!busy_restart_timer_matches(
            Some(2),
            2,
            "transfer-a",
            "transfer-a",
            true,
            false,
            1000
        ));
        assert!(!busy_restart_timer_matches(
            Some(2),
            2,
            "transfer-a",
            "transfer-b",
            false,
            false,
            1000
        ));
        assert!(!busy_restart_timer_matches(
            Some(2),
            2,
            "transfer-a",
            "transfer-a",
            false,
            false,
            0
        ));
    }
    #[test]
    fn gap_streak_has_its_own_budget() {
        assert!(!gap_streak_exhausted(11));
        assert!(gap_streak_exhausted(12));
    }
    #[test]
    fn install_check_requires_this_transfer_commit_or_its_complete_receipt() {
        assert!(pack_commit_verified(
            Some("transfer-a"),
            "transfer-a",
            false
        ));
        assert!(!pack_commit_verified(
            Some("old-transfer"),
            "transfer-a",
            true
        ));
        assert!(!pack_commit_verified(
            Some("old-transfer"),
            "transfer-a",
            false
        ));
        assert!(pack_commit_verified(None, "transfer-a", true));
        assert!(!pack_commit_verified(None, "transfer-a", false));
        assert!(!pack_commit_verified(None, "", true));
    }
    #[test]
    fn duplicate_ready_is_ignored_after_first_acceptance() {
        assert!(ready_response_is_expected(true, false));
        assert!(!ready_response_is_expected(false, false));
        assert!(!ready_response_is_expected(false, true));
    }
    #[test]
    fn 线上尺寸上限是约定值() {
        let steady = TransferMode::Steady.params();
        let turbo = TransferMode::Turbo.params();
        assert_eq!(steady.wire_bytes, 32 * 1024);
        assert_eq!(turbo.wire_bytes, 48 * 1024);
        assert_eq!(wire_limit(steady, 8192), wire_limit(steady, 16384));
        assert!(wire_limit(steady, 32768) > steady.wire_bytes);
    }
    #[test]
    fn 飞行窗口按手环上报的接收窗口协商() {
        let steady = TransferMode::Steady;
        let turbo = TransferMode::Turbo;
        assert_eq!(negotiated_window(steady, None, 2), 1);
        assert_eq!(negotiated_window(steady, Some(4), 2), 1);
        assert_eq!(negotiated_window(steady, Some(64), 2), 1);
        assert_eq!(negotiated_window(steady, None, 3), INITIAL_WINDOW);
        assert_eq!(negotiated_window(steady, Some(12), 3), 1);
        assert_eq!(negotiated_window(steady, Some(4), 3), 1);
        assert_eq!(negotiated_window(steady, Some(1), 3), 1);
        assert_eq!(negotiated_window(steady, Some(64), 3), 1);
        assert_eq!(negotiated_window(turbo, Some(16), 3), 1);
        assert_eq!(negotiated_window(turbo, None, 3), 1);
    }
    #[test]
    fn 累计确认的停滞窗口有上下限() {
        let steady = TransferMode::Steady;
        let turbo = TransferMode::Turbo;
        assert_eq!(ack_timeout_ms(steady, 0), 2500);
        assert_eq!(ack_timeout_ms(steady, 200), 1500);
        assert_eq!(ack_timeout_ms(steady, 3000), 5000);
        assert!(ack_timeout_ms(steady, 1000) > 2500);
        assert!(ack_timeout_ms(turbo, 0) >= turbo.params().ack_ms * 3);
        assert!(ack_timeout_ms(turbo, 200) >= turbo.params().stall_floor_ms);
    }
    #[test]
    fn 应用未醒时的存档超时不算版本或协议不匹配() {
        assert!(!saves_capability_missing(false, None));
        assert!(saves_capability_missing(true, None));
        assert!(!saves_capability_missing(true, Some(SAVE_PROTOCOL)));
        assert!(!saves_capability_missing(false, Some(SAVE_PROTOCOL)));
    }
    #[test]
    fn 主版本号只认开头的数字() {
        assert_eq!(major_version("2.0.0"), Some(2));
        assert_eq!(major_version("2.10.3"), Some(2));
        assert_eq!(major_version("1.6.3"), Some(1));
        assert_eq!(major_version("v2.0.0"), Some(2));
        assert_eq!(major_version("未知"), None);
    }
    #[test]
    fn 游戏代际判定_本作闸门关闭() {
        assert!(!hello_reports_legacy("1.6.3", true));
        assert!(!hello_reports_legacy("0.2.0", true));
        assert!(!hello_reports_legacy("2.0.0", true));
        assert!(!hello_reports_legacy("未知", false));
    }
    #[test]
    fn hello_refresh_is_once_per_session_not_once_per_capability() {
        let mut handled_session = Some(10);
        assert!(mark_first_hello_for_session(11, &mut handled_session));
        assert!(!mark_first_hello_for_session(11, &mut handled_session));
        assert!(mark_first_hello_for_session(12, &mut handled_session));
        assert!(!mark_first_hello_for_session(12, &mut handled_session));
    }
    fn real_capture_rows(installed: &[String]) -> Vec<cafestella_ui::SaveSlotView> {
        let message: serde_json::Value =
            serde_json::from_str(cafestella_ui::BAND_SAVES_FIXTURE).expect("夹具必须是合法 JSON");
        let band = cafestella_ui::band_envelope(&[message]).expect("夹具必须能解包");
        let mut snapshot = cafestella_ui::Snapshot::default();
        snapshot.save_auto = band.auto_save;
        snapshot.save_slots = band.slots;
        snapshot.installed = installed
            .iter()
            .map(|id| cafestella_ui::InstalledView {
                id: id.clone(),
                name: id.clone(),
                bytes: 0,
                files: 0,
                stale: false,
            })
            .collect();
        snapshot.saves()
    }
    #[test]
    fn real_band_reply_becomes_one_auto_save_plus_three_slots() {
        let rows = real_capture_rows(&["共通线".to_string()]);
        assert_eq!(rows.len(), 4);
        assert!(rows[0].is_auto());
        assert_eq!(rows[0].pack_id, "共通线");
        assert_eq!(rows[0].pack_scene, 23);
        assert_eq!(rows[0].scene, 24);
        assert_eq!(rows[0].saved_at, 1_789_196_000_769);
        assert_eq!(rows[1].slot, Some(0));
        assert_eq!(rows[2].pack_scene, 4);
        assert_eq!(rows[3].pack_scene, 26);
        assert!(rows.iter().all(|row| row.readable() && !row.missing));
        assert!(
            real_capture_rows(&[])
                .iter()
                .all(|row| row.missing && !row.readable())
        );
    }
    #[test]
    fn real_capture_export_envelope_keeps_the_slot_objects_verbatim() {
        let message: serde_json::Value =
            serde_json::from_str(cafestella_ui::BAND_SAVES_FIXTURE).expect("夹具必须是合法 JSON");
        let band = cafestella_ui::band_envelope(&[message]).expect("夹具必须能解包");
        let envelope = saves::SaveFile::new(
            band.auto_save.clone(),
            band.slots.clone(),
            "0.1.0".into(),
            65,
        );
        let text = envelope.to_json().expect("导出信封必须能序列化");
        let parsed = saves::parse_save_text(&text, "剪贴板").expect("自己导出的信封必须能读回来");
        assert_eq!(parsed.format, saves::SAVE_FORMAT);
        assert_eq!(parsed.slots, band.slots);
        assert_eq!(parsed.auto_save, band.auto_save);
        assert_eq!(parsed.slots.len(), 3);
        assert!(parsed.slots.len() <= MAX_SAVE_SLOTS);
    }
    #[test]
    fn hello_ok_absence_is_explained_as_an_old_band_app() {
        let snapshot = cafestella_ui::Snapshot::default();
        let hint = snapshot.saves_blocked_hint();
        assert!(hint.contains("手环端应用版本过旧"));
        assert!(hint.contains("更新后才能管理存档"));
        let action = snapshot.saves_blocked_action();
        assert!(action.contains("新版 RPK"));
        assert!(!action.contains("版本过旧"));
    }
    #[test]
    fn save_protocol_and_slot_limit_are_the_documented_numbers() {
        assert_eq!(SAVE_PROTOCOL, 1);
        assert_eq!(MAX_SAVE_SLOTS, 20);
        assert_eq!(cafestella_ui::MAX_SLOTS, MAX_SAVE_SLOTS);
    }
    #[test]
    fn resume_index_maps_bytes_to_the_current_layout() {
        let layout = [(6usize, true), (4, false), (5, true), (3, true)];
        assert_eq!(crate::resume_index_for_bytes(&layout, 0), 0);
        assert_eq!(crate::resume_index_for_bytes(&layout, 10), 2);
        assert_eq!(crate::resume_index_for_bytes(&layout, 15), 3);
        assert_eq!(crate::resume_index_for_bytes(&[], 10), 0);
    }
    #[test]
    fn resume_index_follows_the_cursor_across_a_chunk_size_change() {
        let coarse = [(8192usize, true), (1024, true)];
        let fine = [(4096usize, true), (4096, false), (1024, true)];
        assert_eq!(crate::resume_index_for_bytes(&coarse, 8192), 1);
        assert_eq!(crate::resume_index_for_bytes(&fine, 8192), 2);
    }
    #[test]
    fn import_notice_counts_written_and_skipped_saves() {
        let notice = cafestella_ui::SaveImportView {
            incoming: 5,
            duplicates: 2,
            existing: 3,
        }
        .notice();
        assert_eq!(notice, "导入 3 个存档，跳过 2 个重复（手环上现在有 6 条）");
    }
    #[test]
    fn resume_index_falls_back_to_the_partial_file_path() {
        let layout = [
            ("images/a.png".to_string(), true),
            ("images/a.png".to_string(), false),
            ("images/b.png".to_string(), true),
            ("scripts/x.txt".to_string(), true),
        ];
        assert_eq!(
            crate::resume_index_for_path(&layout, "images/a.png"),
            Some(0)
        );
        assert_eq!(
            crate::resume_index_for_path(&layout, "images/b.png"),
            Some(2)
        );
        assert_eq!(
            crate::resume_index_for_path(&layout, "images/zzz.png"),
            None
        );
        assert_eq!(crate::resume_index_for_path(&layout, ""), None);
    }
    #[test]
    fn auto_resume_budget_is_a_window_not_a_lifetime_cap() {
        let zero = 1_790_000_000_000u64;
        assert_eq!(crate::auto_resume_budget(zero, 0, 0), (1, zero, true));
        assert_eq!(
            crate::auto_resume_budget(zero + 1000, zero, 0),
            (1, zero, true)
        );
        assert_eq!(
            crate::auto_resume_budget(zero + 2000, zero, 1),
            (2, zero, true)
        );
        assert_eq!(
            crate::auto_resume_budget(zero + 3000, zero, 2),
            (3, zero, true)
        );
        assert_eq!(
            crate::auto_resume_budget(zero + 4000, zero, 3),
            (4, zero, false)
        );
        let later = zero + crate::AUTO_RESUME_WINDOW_MS;
        assert_eq!(crate::auto_resume_budget(later, zero, 3), (1, later, true));
    }
    #[test]
    fn transfer_liveness_expires_instead_of_hanging_forever() {
        let zero = 1_790_000_000_000u128;
        let deadline = zero + 11_000;
        assert!(!crate::transfer_live(false, false, deadline, zero, zero));
        assert!(crate::transfer_live(
            true,
            false,
            deadline,
            zero,
            zero + 1_000
        ));
        assert!(crate::transfer_live(true, false, deadline, zero, deadline));
        assert!(!crate::transfer_live(
            true,
            false,
            deadline,
            zero,
            deadline + 1
        ));
        assert!(!crate::transfer_live(true, false, 0, zero, zero));
        let ack = zero + 100_000;
        assert!(crate::transfer_live(true, true, 0, ack, ack + 1_000));
        assert!(crate::transfer_live(
            true,
            true,
            0,
            ack,
            ack + crate::TRANSFER_SILENT_MS
        ));
        assert!(!crate::transfer_live(
            true,
            true,
            0,
            ack,
            ack + crate::TRANSFER_SILENT_MS + 1
        ));
        assert!(!crate::transfer_live(true, true, 0, 0, ack));
    }
}
