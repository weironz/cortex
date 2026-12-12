//! Windows Native daemon 的实际进程所有权。配置标志只选择模式，不能充当关闭证明。
//! 健康检查只发起一次后台启动并读取快照；daemon 由原 Job 保管，实际 RPC 同句柄验身。

use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::computer_cua::CuaSidecarConfig;
use crate::computer_owned_job::OwnedJob;

const STARTUP_BUDGET: Duration = Duration::from_secs(4);
const PROBE_BUDGET: Duration = Duration::from_millis(500);
/// 默认连续完成多少次托管调用后，在下一个静默边界安全换代 Cua daemon。
///
/// 上游 0.38.0（乃至 0.73.7）的 Windows UIA 路径存在缓慢的 COM 内存正趋势。
/// 在保留官方签名 0.38.0 pin 的前提下，按静默边界排空原 Job 并切到新 generation，
/// 既能把长跑内存封顶，也不按内存数值强杀在途 PID。
const DEFAULT_ROTATE_AFTER_CALLS: u64 = 256;
const ROTATE_AFTER_CALLS_ENV: &str = "CORTEX_CUA_ROTATE_AFTER_CALLS";
const QUIET_DRAIN_BUDGET: Duration = Duration::from_secs(3);

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
struct Key {
    driver: PathBuf,
    socket: String,
    manifest: PathBuf,
    manifest_hash: String,
    driver_hash: String,
}
impl Key {
    fn from_config(config: &CuaSidecarConfig) -> io::Result<Self> {
        if !config.agent_owned() || !config.actions_enabled() {
            return Err(io::Error::other("托管模式需要完整 pin/bounded 配置"));
        }
        validate_owned_socket(config.socket())?;
        let generation = crate::computer_input::runtime_generation().map_err(io::Error::other)?;
        // 旧原 Job 已密封后不能在同一 endpoint 复活；新代数仅选新实例，不授予输入权限。
        let socket = if generation == 0 {
            config.socket().to_owned()
        } else {
            format!("{}-recovered-{generation}", config.socket())
        };
        if socket.len() > 240 {
            return Err(io::Error::other("恢复后的本机 pipe 名称超过预算"));
        }
        Ok(Self {
            driver: config.driver_path().to_owned(),
            socket,
            manifest: config
                .manifest_path()
                .ok_or_else(|| io::Error::other("缺少托管 manifest"))?
                .to_owned(),
            manifest_hash: config
                .manifest_sha256()
                .ok_or_else(|| io::Error::other("托管 manifest 摘要不可用"))?,
            driver_hash: config
                .driver_sha256()
                .ok_or_else(|| io::Error::other("缺少托管 driver pin"))?
                .to_owned(),
        })
    }
}

fn validate_owned_socket(socket: &str) -> io::Result<()> {
    // peer 身份只对本机 named pipe 有意义，不能把这个检查变成 UNC/远端文件访问。
    let prefix = r"\\.\pipe\";
    if !socket.to_ascii_lowercase().starts_with(prefix) || socket.len() <= prefix.len() {
        return Err(io::Error::other(
            "agent-owned runtime 只接受本机专用 named pipe",
        ));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Idle,
    Starting,
    Ready,
    /// 静默边界换代期间密封新调用准入，等待在途调用自然结束。
    Draining,
    Failed,
    Closed,
}

struct Resources {
    job: Arc<OwnedJob>,
    child: Child,
    _driver: File,
    _manifest: File,
}
struct State {
    phase: Phase,
    job: Option<Arc<OwnedJob>>,
    resources: Option<Resources>,
    error: Option<String>,
    drained: bool,
    last_valid: Option<Instant>,
}
struct Runtime {
    key: Key,
    state: Mutex<State>,
    /// 读写屏障：每次托管 RPC 持读锁，静默换代持写锁以证明在途调用全部离开。
    calls: Arc<tokio::sync::RwLock<()>>,
    completed_calls: AtomicU64,
}

impl Runtime {
    fn new(key: Key) -> Self {
        Self {
            key,
            state: Mutex::new(State {
                phase: Phase::Idle,
                job: None,
                resources: None,
                error: None,
                drained: false,
                last_valid: None,
            }),
            calls: Arc::new(tokio::sync::RwLock::new(())),
            completed_calls: AtomicU64::new(0),
        }
    }

    fn start(self: &Arc<Self>, config: CuaSidecarConfig) -> io::Result<()> {
        {
            let mut state = self
                .state
                .lock()
                .map_err(|_| io::Error::other("托管状态锁不可用"))?;
            if state.phase != Phase::Idle {
                return Ok(());
            }
            state.phase = Phase::Starting;
        }
        let owner = Arc::clone(self);
        let started = std::thread::Builder::new()
            .name("cua-owned-startup".into())
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    owner.launch(&config)
                }))
                .unwrap_or_else(|_| Err(io::Error::other("托管启动线程异常")));
                if let Err(error) = result {
                    let job = if let Ok(mut state) = owner.state.lock() {
                        if state.phase != Phase::Closed {
                            state.phase = Phase::Failed;
                            state.error = Some(error.to_string());
                        }
                        state.job.clone()
                    } else {
                        None
                    };
                    // 启动失败后也保管并结束原 Job；不能把后台 Child 丢给静态 registry。
                    if let Some(job) = job {
                        let drained = job
                            .terminate_and_drain(Duration::from_secs(3))
                            .and_then(|proof| job.accept_drained(proof))
                            .is_ok();
                        if drained && let Ok(mut state) = owner.state.lock() {
                            state.drained = true;
                            let released = state.resources.take();
                            drop(state);
                            drop(released);
                        }
                    }
                }
            });
        if let Err(error) = started {
            if let Ok(mut state) = self.state.lock() {
                state.phase = Phase::Failed;
                state.error = Some("无法创建托管启动线程".into());
            }
            return Err(error);
        }
        Ok(())
    }

    fn launch(&self, config: &CuaSidecarConfig) -> io::Result<()> {
        let deadline = Instant::now() + STARTUP_BUDGET;
        let (driver, manifest) = config
            .lock_managed_launch()
            .map_err(|error| io::Error::other(error.to_string()))?;
        let job = Arc::new(OwnedJob::new()?);
        let startup = crate::computer_ledger::starting_input_job(&job).map_err(io::Error::other)?;
        {
            let mut state = self
                .state
                .lock()
                .map_err(|_| io::Error::other("托管状态锁不可用"))?;
            if state.phase != Phase::Starting {
                return Err(io::Error::other("启动已被关闭"));
            }
            state.job = Some(Arc::clone(&job));
        }
        let mut command = Command::new(&self.key.driver);
        command
            .args([
                "serve",
                "--permission-mode",
                "bounded",
                "--capability-manifest",
            ])
            .arg(&self.key.manifest)
            .args([
                "--approve-capability-manifest",
                "--socket",
                &self.key.socket,
                "--no-overlay",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        driver_environment(&mut command);
        let mut child = job.spawn_contained(&mut command)?;
        drop(startup);
        let executor = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        loop {
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "托管 Cua 在 4 秒内未就绪",
                ));
            }
            if child.try_wait()?.is_some() {
                return Err(io::Error::other("自有 Cua daemon 提前退出"));
            }
            {
                let state = self
                    .state
                    .lock()
                    .map_err(|_| io::Error::other("托管状态锁不可用"))?;
                if state.phase != Phase::Starting {
                    return Err(io::Error::other("启动期间已关闭"));
                }
            }
            let remaining = deadline
                .saturating_duration_since(Instant::now())
                .min(PROBE_BUDGET);
            let valid = executor.block_on(status(&job, &self.key, remaining));
            if valid {
                let mut state = self
                    .state
                    .lock()
                    .map_err(|_| io::Error::other("托管状态锁不可用"))?;
                if state.phase != Phase::Starting {
                    return Err(io::Error::other("就绪前已关闭"));
                }
                state.resources = Some(Resources {
                    job: Arc::clone(&job),
                    child,
                    _driver: driver,
                    _manifest: manifest,
                });
                state.phase = Phase::Ready;
                state.last_valid = Some(Instant::now());
                drop(state);
                return self.monitor(&executor, &job);
            }
            std::thread::sleep(
                Duration::from_millis(25).min(deadline.saturating_duration_since(Instant::now())),
            );
        }
    }

    fn ready(&self) -> bool {
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        if state.phase != Phase::Ready {
            return false;
        }
        let Some(resources) = state.resources.as_mut() else {
            return false;
        };
        if !matches!(resources.child.try_wait(), Ok(None)) {
            state.phase = Phase::Failed;
            state.error = Some("自有 daemon 已退出或无法查询".into());
            return false;
        }
        state
            .last_valid
            .is_some_and(|at| at.elapsed() < Duration::from_millis(1500))
    }

    fn admission(&self) -> io::Result<Arc<OwnedJob>> {
        let state = self
            .state
            .lock()
            .map_err(|_| io::Error::other("托管状态锁不可用"))?;
        if state.phase != Phase::Ready
            || !state
                .last_valid
                .is_some_and(|at| at.elapsed() < Duration::from_millis(1500))
        {
            return Err(io::Error::other("自有 daemon 未就绪或已密封"));
        }
        let resources = state
            .resources
            .as_ref()
            .ok_or_else(|| io::Error::other("自有 Job custody 缺失"))?;
        Ok(Arc::clone(&resources.job))
    }

    fn monitor(&self, executor: &tokio::runtime::Runtime, job: &OwnedJob) -> io::Result<()> {
        let mut failures = 0;
        loop {
            std::thread::sleep(Duration::from_millis(500));
            match self
                .state
                .lock()
                .map_err(|_| io::Error::other("状态锁中毒"))?
                .phase
            {
                Phase::Ready => {}
                Phase::Draining => continue,
                Phase::Closed => return Ok(()),
                _ => return Err(io::Error::other("daemon状态失败，必须清理原Job")),
            }
            let valid = executor.block_on(status(job, &self.key, PROBE_BUDGET));
            if valid {
                failures = 0;
                let mut state = self
                    .state
                    .lock()
                    .map_err(|_| io::Error::other("状态锁中毒"))?;
                if state.phase == Phase::Ready {
                    state.last_valid = Some(Instant::now());
                }
            } else {
                failures += 1;
            }
            if failures >= 3 {
                return Err(io::Error::other(
                    "托管 daemon 活性或 bounded 租约未通过复核",
                ));
            }
        }
    }

    fn quiesce(&self) -> io::Result<()> {
        self.quiesce_with_proof().map(|_| ())
    }

    fn quiesce_with_proof(&self) -> io::Result<Arc<OwnedJob>> {
        let job = {
            let mut state = self
                .state
                .lock()
                .map_err(|_| io::Error::other("托管状态锁不可用"))?;
            if state.drained {
                let job = state
                    .job
                    .clone()
                    .ok_or_else(|| io::Error::other("没有原 Job custody，不能声称已排空"))?;
                let released = state.resources.take();
                drop(state);
                drop(released);
                return Ok(job);
            }
            state.phase = Phase::Closed;
            state
                .job
                .clone()
                .ok_or_else(|| io::Error::other("没有原 Job custody，不能声称已排空"))?
        };
        // 授权恢复可先消费同一个原 Job 的排空证明；关闭仍须幂等，但不能重签第二份。
        if !job.is_confirmed_drained() {
            let proof = job.terminate_and_drain(Duration::from_secs(3))?;
            job.accept_drained(proof)?;
        }
        let released = {
            let mut state = self
                .state
                .lock()
                .map_err(|_| io::Error::other("托管关闭状态不可用"))?;
            state.drained = true;
            // 原 Job 已确认排空，释放 Child 与 driver/manifest 文件句柄，避免句柄泄漏。
            if let Some(resources) = state.resources.as_mut() {
                let _ = resources.child.try_wait();
            }
            state.resources.take()
        };
        drop(released);
        Ok(job)
    }
}

static RUNTIMES: OnceLock<Mutex<HashMap<Key, Arc<Runtime>>>> = OnceLock::new();
static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);
/// 静默边界换代递增的 frame 代数，用于让所有仍握着旧 frame/ref 的 CuaRuntime 立即失效。
static FRAME_GENERATION: AtomicU64 = AtomicU64::new(0);

pub(crate) fn frame_generation() -> u64 {
    FRAME_GENERATION.load(Ordering::Acquire)
}

fn rotate_call_threshold() -> u64 {
    std::env::var(ROTATE_AFTER_CALLS_ENV)
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_ROTATE_AFTER_CALLS)
}

fn runtime(config: &CuaSidecarConfig) -> io::Result<Arc<Runtime>> {
    let key = Key::from_config(config)?;
    lookup(
        RUNTIMES.get_or_init(|| Mutex::new(HashMap::new())),
        &SHUTTING_DOWN,
        key,
    )
}

fn find_runtime(config: &CuaSidecarConfig) -> io::Result<Option<(Key, Arc<Runtime>)>> {
    let key = Key::from_config(config)?;
    let Some(registry) = RUNTIMES.get() else {
        return Ok(None);
    };
    let registry = registry
        .lock()
        .map_err(|_| io::Error::other("托管 registry 不可用"))?;
    Ok(registry.get(&key).cloned().map(|owner| (key, owner)))
}

fn remove_runtime(key: &Key, owner: &Arc<Runtime>) {
    if let Some(registry) = RUNTIMES.get()
        && let Ok(mut map) = registry.lock()
        && map
            .get(key)
            .is_some_and(|existing| Arc::ptr_eq(existing, owner))
    {
        map.remove(key);
    }
}

fn lookup(
    registry: &Mutex<HashMap<Key, Arc<Runtime>>>,
    closing: &AtomicBool,
    key: Key,
) -> io::Result<Arc<Runtime>> {
    let mut registry = registry
        .lock()
        .map_err(|_| io::Error::other("托管 registry 不可用"))?;
    if closing.load(Ordering::Acquire) {
        return Err(io::Error::other("agent已关闭托管运行时admission"));
    }
    Ok(Arc::clone(
        registry
            .entry(key.clone())
            .or_insert_with(|| Arc::new(Runtime::new(key))),
    ))
}

pub(crate) fn ready(config: &CuaSidecarConfig) -> bool {
    let Ok(owner) = runtime(config) else {
        return false;
    };
    if owner.start(config.clone()).is_err() {
        return false;
    }
    owner.ready()
}

pub(crate) async fn call<G: Send>(
    config: &CuaSidecarConfig,
    tool: &str,
    args: serde_json::Value,
    is_input: bool,
    before_write: impl FnOnce() -> io::Result<G> + Send,
) -> io::Result<serde_json::Value> {
    let owner = runtime(config)?;
    // 持读锁覆盖整次 RPC，使静默边界换代可确定性等待在途调用离开后再排空原 Job。
    let _inflight = Arc::clone(&owner.calls)
        .try_read_owned()
        .map_err(|_| io::Error::other("自有 daemon 正在静默换代，拒绝新调用"))?;
    let job = owner.admission()?;
    let request = crate::computer_cua_transport::call_request(tool, args);
    let result = crate::computer_cua_transport::send(&owner.key.socket, &job, request, || {
        owner.admission()?;
        if is_input {
            crate::computer_input::bind_owned_send_job(&job).map_err(io::Error::other)?;
        }
        before_write()
    })
    .await?;
    owner.completed_calls.fetch_add(1, Ordering::Relaxed);
    crate::computer_cua_transport::tool_result(result)
}

/// 在静默边界安全换代当前托管 Cua daemon。
///
/// 顺序不可颠倒（见 `docs/computer-use/36-cua-c3-four-hour-audit-2026-11-10.md`）：
/// 1. 密封新调用准入（`Phase::Draining`）；
/// 2. 等待既有调用自然离开（`owner.calls` 写锁）；
/// 3. 在同一同步边界核对 `InputSupervisor` 无在途输入/未决 custody/Unknown 隔离；
/// 4. 废弃旧 frame/ref（递增 `FRAME_GENERATION` + 回调）；
/// 5. 取得原 Job 的实例绑定排空证明、释放句柄并从 `RUNTIMES` 移除退役条目；
/// 6. 仅在排空确认后推进 `generation`，放行新 generation。
pub(crate) async fn rotate_at_quiet_boundary<F>(
    config: &CuaSidecarConfig,
    drain_timeout: Duration,
    invalidate_frames: F,
) -> Result<u64, String>
where
    F: FnOnce() + Send,
{
    if SHUTTING_DOWN.load(Ordering::Acquire) {
        return Err("agent 正在关闭，禁止静默换代".into());
    }
    let Some((key, owner)) = find_runtime(config).map_err(|error| error.to_string())? else {
        return Err("当前没有可换代的托管 Cua daemon".into());
    };
    let gate = rotate_owner_with_gate(
        &owner,
        drain_timeout,
        crate::computer_ledger::begin_quiet_runtime_rotation,
        invalidate_frames,
    )
    .await?;
    remove_runtime(&key, &owner);
    Ok(gate)
}

/// 轮次干净收尾后的静默换代触发口：只有累计调用达到阈值时才尝试换代，
/// 遇到在途调用、Unknown 隔离或未就绪状态时安全跳过，不影响当前轮次收尾。
pub(crate) async fn maybe_rotate_at_quiet_boundary(
    config: &CuaSidecarConfig,
) -> Result<Option<u64>, String> {
    let threshold = rotate_call_threshold();
    if threshold == 0 || SHUTTING_DOWN.load(Ordering::Acquire) {
        return Ok(None);
    }
    let Some((_, owner)) = find_runtime(config).map_err(|error| error.to_string())? else {
        return Ok(None);
    };
    if owner.completed_calls.load(Ordering::Acquire) < threshold {
        return Ok(None);
    }
    rotate_at_quiet_boundary(config, QUIET_DRAIN_BUDGET, || {})
        .await
        .map(Some)
}

async fn rotate_owner_with_gate<G, F>(
    owner: &Arc<Runtime>,
    drain_timeout: Duration,
    acquire_input_gate: G,
    invalidate_frames: F,
) -> Result<u64, String>
where
    G: FnOnce() -> Result<crate::computer_input::QuietRotationGate, String>,
    F: FnOnce() + Send,
{
    {
        let mut state = owner
            .state
            .lock()
            .map_err(|_| "托管状态锁不可用".to_owned())?;
        if state.phase != Phase::Ready {
            return Err("托管 daemon 不在 Ready 状态，不能执行静默换代".into());
        }
        state.phase = Phase::Draining;
    }

    let restore_if_draining = |owner: &Runtime| {
        if let Ok(mut state) = owner.state.lock()
            && state.phase == Phase::Draining
        {
            state.phase = Phase::Ready;
        }
    };

    let _inflight_barrier =
        match tokio::time::timeout(drain_timeout, Arc::clone(&owner.calls).write_owned()).await {
            Ok(guard) => guard,
            Err(_) => {
                restore_if_draining(owner);
                return Err("既有托管调用未在静默预算内结束，放弃本次换代".into());
            }
        };

    let input_gate = match acquire_input_gate() {
        Ok(gate) => gate,
        Err(error) => {
            restore_if_draining(owner);
            return Err(error);
        }
    };

    // 通过所有前置边界检查后，立即作废旧 frame/ref，再排空原 Job。
    FRAME_GENERATION.fetch_add(1, Ordering::AcqRel);
    invalidate_frames();

    let quiesce_owner = Arc::clone(owner);
    let drained_job = tokio::task::spawn_blocking(move || quiesce_owner.quiesce_with_proof())
        .await
        .map_err(|_| "静默换代排空任务异常中止".to_owned())?
        .map_err(|error| format!("原 Job 排空失败，保留封印且不推进 generation：{error}"))?;

    input_gate.commit(&[drained_job])
}

/// 仅原 Job 的可验证关闭；这不是 Ledger 恢复授权，Unknown 不因此解封。
pub(crate) async fn shutdown_all() -> Result<(), String> {
    SHUTTING_DOWN.store(true, Ordering::Release);
    let owners = match RUNTIMES.get() {
        None => Vec::new(),
        Some(registry) => registry
            .lock()
            .map_err(|_| "托管 registry 中毒，不能声明已关闭")?
            .values()
            .cloned()
            .collect::<Vec<_>>(),
    };
    let mut failures = 0;
    for owner in owners {
        let result = tokio::task::spawn_blocking(move || owner.quiesce()).await;
        if !matches!(result, Ok(Ok(()))) {
            failures += 1;
        }
    }
    if failures == 0 {
        Ok(())
    } else {
        Err(format!("{failures} 个 Native owned runtime 未取得关闭证明"))
    }
}

#[cfg(test)]
pub(crate) fn test_snapshot() -> Vec<serde_json::Value> {
    RUNTIMES
        .get()
        .and_then(|registry| {
            registry.lock().ok().map(|map| {
                map.values()
                    .filter_map(|owner| {
                        owner.state.lock().ok().map(|state| {
                            serde_json::json!({
                                "phase":format!("{:?}",state.phase),"drained":state.drained,
                                "has_job":state.job.is_some(),"error":state.error,
                            })
                        })
                    })
                    .collect()
            })
        })
        .unwrap_or_default()
}

pub(crate) fn driver_environment(command: &mut Command) {
    // 第三方 driver 不需要 agent 的模型/远端凭据；只继承 Windows 和独立 driver-home。
    command.env_clear();
    for name in [
        "SystemRoot",
        "WINDIR",
        "SystemDrive",
        "PATH",
        "LOCALAPPDATA",
        "APPDATA",
        "TEMP",
        "TMP",
        "USERPROFILE",
        "HOME",
        "CUA_DRIVER_RS_HOME",
    ] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command
        .env("DO_NOT_TRACK", "1")
        .env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "false")
        .env("CUA_TELEMETRY_ENABLED", "false")
        .env("CUA_TELEMETRY", "0")
        .env("CUA_TELEMETRY_FORBID_NETWORK", "1");
}

async fn status(job: &OwnedJob, key: &Key, budget: Duration) -> bool {
    let request = serde_json::json!({"method":"authorization_status"});
    let Ok(Ok(value)) = tokio::time::timeout(
        budget,
        crate::computer_cua_transport::send(&key.socket, job, request, || Ok(())),
    )
    .await
    else {
        return false;
    };
    valid_authorization(&value, key)
}

fn valid_authorization(value: &serde_json::Value, key: &Key) -> bool {
    value["permission_mode"] == "bounded"
        && value["capability_manifest_approved_at_startup"] == true
        && value["capability_manifest_valid"] == true
        && value["capability_manifest"]["expired"] == false
        && value["capability_manifest"]["idle_expired"] == false
        && value["capability_manifest"]["sha256"] == key.manifest_hash
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(socket: String) -> Key {
        Key {
            driver: PathBuf::from("unused.exe"),
            socket,
            manifest: PathBuf::from("unused.json"),
            manifest_hash: "a".repeat(64),
            driver_hash: "b".repeat(64),
        }
    }

    #[test]
    fn shutdown_accepts_an_original_job_already_consumed_by_authorized_recovery() {
        let runtime = Runtime::new(key(r"\\.\pipe\unused-recovery-test".into()));
        let job = Arc::new(OwnedJob::new().expect("创建真实空 Job"));
        {
            let mut state = runtime.state.lock().unwrap();
            state.phase = Phase::Ready;
            state.job = Some(Arc::clone(&job));
        }
        let proof = job
            .terminate_and_drain(Duration::from_secs(1))
            .expect("原空 Job 必须实际排空");
        job.accept_drained(proof).expect("模拟恢复消费原证明");
        runtime
            .quiesce()
            .expect("最终关闭必须复用同一原对象的已确认状态，不重签证明");
        runtime.quiesce().expect("重复关闭保持幂等");
        let state = runtime.state.lock().unwrap();
        assert_eq!(state.phase, Phase::Closed, "旧 runtime 不得重新 ready");
        assert!(state.drained, "只能报告实际原 Job 已确认排空");
        assert!(
            job.spawn_contained(&mut Command::new("unused.exe"))
                .is_err(),
            "旧原 Job 永远不能重新启动执行者"
        );
    }

    #[tokio::test]
    #[ignore = "真实签名Cua owned daemon元数据/原Job关闭；不创建GUI会话或输入"]
    async fn real_owned_daemon_metadata_and_quiescence_without_gui() {
        assert_eq!(
            std::env::var("CORTEX_NATIVE_RUNTIME_SMOKE").as_deref(),
            Ok("owned-runtime-only")
        );
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(std::path::Path::parent)
            .expect("工作区")
            .join("target")
            .join(format!("native-owned-runtime-{}", cortex_core::Id::new()));
        std::fs::create_dir(&root).expect("独立证据目录");
        let home =
            PathBuf::from(std::env::var_os("CUA_DRIVER_RS_HOME").expect("必须显式隔离driver home"));
        assert!(
            home.is_absolute() && home.starts_with(root.parent().expect("target")),
            "不能使用用户Cua默认目录"
        );
        let target = std::env::current_exe().expect("只允许自有测试exe");
        let manifest = root.join("manifest.json");
        std::fs::write(&manifest,serde_json::to_vec_pretty(&serde_json::json!({
            "version":3,"expires_after":"8h","idle_timeout":"30m",
            "resources":{"apps":[{"executable":target,"windows":"all","terminate":"deny"}]},
            "allow":{"tools":["start_session","get_window_state","click","type_text","set_value","press_key","scroll","end_session"]}
        })).expect("manifest JSON")).expect("只写测试manifest");
        let config = CuaSidecarConfig::owned_fixture_config(
            PathBuf::from(std::env::var_os("CORTEX_CUA_DRIVER_PATH").expect("真实driver路径")),
            format!(r"\\.\pipe\cortex-owned-metadata-{}", cortex_core::Id::new()),
            vec![target],
            manifest,
            std::env::var("CORTEX_CUA_DRIVER_SHA256").expect("显式pin"),
        )
        .expect("与生产相同的签名/pin/manifest检查");
        let deadline = Instant::now() + Duration::from_secs(8);
        while !ready(&config) {
            assert!(
                Instant::now() < deadline,
                "owned daemon未就绪：{:?}",
                test_snapshot()
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let owner = runtime(&config).expect("已登记真实runtime");
        let job = owner.admission().expect("真实admission");
        let metadata = crate::computer_cua_transport::send(
            config.socket(),
            &job,
            serde_json::json!({"method":"metadata"}),
            || {
                owner.admission()?;
                Ok(())
            },
        )
        .await
        .expect("核对实际RPC peer并读元数据");
        assert_eq!(metadata["driver_version"], "0.38.0", "冻结真实driver版本");
        shutdown_all().await.expect("实际原Job有界关闭");
        let snapshot = test_snapshot();
        assert!(
            snapshot.iter().all(|item| item["drained"] == true),
            "不能用配置/根PID消失代替证明"
        );
        assert!(!ready(&config), "shutdown不能重新登记或启动");
        std::fs::write(
            root.join("result.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "scope":"real_owned_daemon_metadata_only_no_gui_no_input","metadata":metadata,
                "shutdown":snapshot,"actual_rpc_peer_verified":true,
            }))
            .expect("证据JSON"),
        )
        .expect("持久保存证明");
        println!("native_owned_artifacts={}", root.display());
    }

    #[test]
    fn owned_peer_query_never_opens_remote_or_filesystem_endpoints() {
        assert!(validate_owned_socket(r"\\.\pipe\cortex-owned-test").is_ok());
        for socket in [
            r"\\remote\pipe\cortex",
            r"C:\private\file",
            "tcp://localhost:9000",
            r"\\.\pipe\",
        ] {
            assert!(
                validate_owned_socket(socket).is_err(),
                "非本机pipe不能进入peer查询：{socket}"
            );
        }
    }

    #[test]
    fn shutdown_registry_rejects_new_configuration_keys() {
        let registry = Mutex::new(HashMap::new());
        let closing = AtomicBool::new(false);
        lookup(&registry, &closing, key("first".into())).expect("开放时可登记");
        closing.store(true, Ordering::Release);
        assert!(
            lookup(&registry, &closing, key("different".into())).is_err(),
            "关闭后换配置不能创建新runtime"
        );
        assert_eq!(registry.lock().expect("测试锁").len(), 1, "不能迟到登记");
    }

    #[test]
    fn authorization_refresh_rejects_expired_or_different_manifest() {
        let key = key("unused".into());
        let mut value = serde_json::json!({"permission_mode":"bounded","capability_manifest_approved_at_startup":true,
            "capability_manifest_valid":true,"capability_manifest":{"sha256":key.manifest_hash,"expired":false,"idle_expired":false}});
        assert!(valid_authorization(&value, &key));
        value["capability_manifest"]["expired"] = serde_json::json!(true);
        assert!(
            !valid_authorization(&value, &key),
            "valid=true也不能放行已过期manifest"
        );
        value["capability_manifest"]["expired"] = serde_json::json!(false);
        value["capability_manifest_valid"] = serde_json::json!(false);
        assert!(!valid_authorization(&value, &key), "存活不能替代租约有效性");
        value["capability_manifest_valid"] = serde_json::json!(true);
        value["capability_manifest"]["sha256"] = serde_json::json!("different");
        assert!(!valid_authorization(&value, &key), "不能接管其他manifest");
    }

    #[test]
    fn configured_but_unstarted_runtime_never_grants_cli_or_quiescence() {
        let owner = Runtime::new(key("unused".into()));
        assert!(!owner.ready(), "模式/配置不是实际 owned 证明");

        assert!(owner.admission().is_err(), "未启动不能发 CLI");
        assert!(owner.quiesce().is_err(), "缺原 Job custody 不能声称排空");
        assert_eq!(owner.state.lock().expect("测试锁").phase, Phase::Closed);
    }

    #[test]
    fn closed_or_failed_runtime_does_not_start_another_job() {
        let owner = Runtime::new(key("unused".into()));
        for phase in [Phase::Failed, Phase::Closed] {
            owner.state.lock().expect("测试锁").phase = phase;
            assert!(!owner.ready());

            assert!(owner.admission().is_err(), "旧状态不能晚派发");
        }
    }

    #[tokio::test]
    async fn quiet_rotation_seals_drains_invalidates_frames_and_advances_generation() {
        let owner = Arc::new(Runtime::new(key(r"\\.\pipe\quiet-rotate-ok".into())));
        let job = Arc::new(OwnedJob::new().expect("创建真实空 Job"));
        {
            let mut state = owner.state.lock().expect("测试锁");
            state.phase = Phase::Ready;
            state.job = Some(Arc::clone(&job));
            state.last_valid = Some(Instant::now());
        }
        let supervisor = crate::computer_input::InputSupervisor::new();
        assert_eq!(supervisor.generation(), 0, "初始 generation 必须为 0");
        let before_frame_gen = frame_generation();
        let invalidated = Arc::new(AtomicBool::new(false));
        let invalidated_flag = Arc::clone(&invalidated);

        let next_gen = rotate_owner_with_gate(
            &owner,
            Duration::from_secs(1),
            || supervisor.begin_quiet_rotation(),
            move || invalidated_flag.store(true, Ordering::Release),
        )
        .await
        .expect("空闲边界下的静默换代必须成功");

        assert_eq!(next_gen, 1, "排空原 Job 后 generation 必须递增到 1");
        assert_eq!(
            supervisor.generation(),
            1,
            "InputSupervisor generation 必须同步更新"
        );
        assert!(
            frame_generation() > before_frame_gen,
            "静默换代必须递增全局 FRAME_GENERATION 以作废旧 frame/ref"
        );
        assert!(
            invalidated.load(Ordering::Acquire),
            "静默换代必须触发调用方 frame 作废回调"
        );
        assert!(
            job.is_confirmed_drained(),
            "原 Job 必须持有实例绑定排空证明"
        );
        let state = owner.state.lock().expect("测试锁");
        assert_eq!(state.phase, Phase::Closed, "退役 runtime 必须保持 Closed");
        assert!(state.drained, "退役 runtime 必须标记 drained");
        assert!(state.resources.is_none(), "排空后必须释放资源句柄");
    }

    #[tokio::test]
    async fn quiet_rotation_rejects_and_restores_ready_when_inflight_call_does_not_drain() {
        let owner = Arc::new(Runtime::new(key(r"\\.\pipe\quiet-rotate-busy".into())));
        let job = Arc::new(OwnedJob::new().expect("创建真实空 Job"));
        {
            let mut state = owner.state.lock().expect("测试锁");
            state.phase = Phase::Ready;
            state.job = Some(Arc::clone(&job));
            state.last_valid = Some(Instant::now());
        }
        let supervisor = crate::computer_input::InputSupervisor::new();
        let inflight = Arc::clone(&owner.calls).read_owned().await;
        let invalidated = Arc::new(AtomicBool::new(false));
        let invalidated_flag = Arc::clone(&invalidated);

        let err = rotate_owner_with_gate(
            &owner,
            Duration::from_millis(50),
            || supervisor.begin_quiet_rotation(),
            move || invalidated_flag.store(true, Ordering::Release),
        )
        .await
        .expect_err("存在未结束在途调用时必须拒绝换代");
        assert!(
            err.contains("静默预算"),
            "拒绝原因必须明确指出在途调用未在静默预算内结束：{err}"
        );
        drop(inflight);
        assert_eq!(supervisor.generation(), 0, "失败换代不得推进 generation");
        assert!(
            !invalidated.load(Ordering::Acquire),
            "未过静默屏障前不得提前作废 frame"
        );
        assert!(!job.is_confirmed_drained(), "不得按超时强杀在途原 Job");
        assert_eq!(
            owner.state.lock().expect("测试锁").phase,
            Phase::Ready,
            "放弃本次换代后应恢复 Ready"
        );
    }

    #[tokio::test]
    async fn quiet_rotation_rejects_when_input_supervisor_has_unresolved_unknown_custody() {
        use computer_dispatch_ledger::{
            ActionDigest, ApprovalId, InputEpoch, Intent, OperationId, ResourceDigest,
            SubjectNamespace,
        };
        let owner = Arc::new(Runtime::new(key(r"\\.\pipe\quiet-rotate-unknown".into())));
        let job = Arc::new(OwnedJob::new().expect("创建真实空 Job"));
        {
            let mut state = owner.state.lock().expect("测试锁");
            state.phase = Phase::Ready;
            state.job = Some(Arc::clone(&job));
            state.last_valid = Some(Instant::now());
        }
        let (_tmp, lease) = crate::computer_ledger::input_lease_fixture();
        let supervisor = crate::computer_input::InputSupervisor::new();
        let epoch = InputEpoch::from_u64(1).expect("合法 epoch");
        let ticket = supervisor
            .reserve(epoch, Arc::new(lease))
            .expect("预约输入租约");
        let operation = crate::computer_input::InputOperation {
            window_recovery: None,
            subject: crate::computer_principal::PrincipalNamespace::from_verified(
                "quiet-rotate-test",
                "user",
            )
            .expect("主体"),
            operation: [9; 16],
            intent: Intent::new(
                SubjectNamespace::from_verified_digest([1; 32]),
                OperationId::from_bytes([1; 16]),
                ApprovalId::from_bytes([2; 16]),
                ResourceDigest::from_bytes([3; 32]),
                ActionDigest::from_bytes([4; 32]),
            ),
            pending: vec![7; 32],
        };
        supervisor
            .persisting(&ticket, operation, None)
            .expect("进入 persisting");
        supervisor.prepared(&ticket).expect("进入 prepared");
        // 模拟派发后失联 / Unknown：释放 ticket 使监督器收敛到 Quarantined。
        drop(ticket);
        assert!(
            supervisor.has_unresolved_custody(),
            "测试前置：监督器必须处于未决 Unknown 隔离"
        );

        let invalidated = Arc::new(AtomicBool::new(false));
        let invalidated_flag = Arc::clone(&invalidated);
        let err = rotate_owner_with_gate(
            &owner,
            Duration::from_secs(1),
            || supervisor.begin_quiet_rotation(),
            move || invalidated_flag.store(true, Ordering::Release),
        )
        .await
        .expect_err("存在未决 Unknown 隔离时必须拒绝静默换代");
        assert!(
            err.contains("Unknown"),
            "错误必须明确要求走用户两步恢复：{err}"
        );
        assert!(
            supervisor.has_unresolved_custody(),
            "静默换代失败后必须继续保留 Unknown 隔离，不能解封"
        );
        assert_eq!(
            supervisor.generation(),
            0,
            "存在 Unknown 时不得推进 generation"
        );
        assert!(
            !invalidated.load(Ordering::Acquire),
            "被 Unknown 拦截时不得作废 frame"
        );
        assert!(
            !job.is_confirmed_drained(),
            "不得借静默换代绕过恢复去杀原 Job"
        );
    }

    #[tokio::test]
    async fn quiet_rotation_does_not_advance_generation_if_job_drain_fails() {
        let owner = Arc::new(Runtime::new(key(r"\\.\pipe\quiet-rotate-nojob".into())));
        {
            let mut state = owner.state.lock().expect("测试锁");
            state.phase = Phase::Ready;
            state.job = None;
            state.last_valid = Some(Instant::now());
        }
        let supervisor = crate::computer_input::InputSupervisor::new();
        let err = rotate_owner_with_gate(
            &owner,
            Duration::from_secs(1),
            || supervisor.begin_quiet_rotation(),
            || {},
        )
        .await
        .expect_err("缺少原 Job 排空证明时必须失败");
        assert!(
            err.contains("排空失败"),
            "错误信息应说明原 Job 排空失败：{err}"
        );
        assert_eq!(
            supervisor.generation(),
            0,
            "排空证明缺失时绝不能推进 generation"
        );
        assert_eq!(
            owner.state.lock().expect("测试锁").phase,
            Phase::Closed,
            "进入排空后失败的旧 runtime 必须保持封印"
        );
    }

    #[test]
    fn quiet_rotation_commit_rejects_unconfirmed_open_job() {
        let supervisor = crate::computer_input::InputSupervisor::new();
        let open_job = Arc::new(OwnedJob::new().expect("创建未排空 Job"));
        let gate = supervisor
            .begin_quiet_rotation()
            .expect("空闲状态应可拿到静默换代闸");
        assert!(
            gate.commit(&[open_job]).is_err(),
            "未取得排空证明的 open Job 不能提交 generation 推进"
        );
        assert_eq!(
            supervisor.generation(),
            0,
            "提交失败后 generation 必须保持 0"
        );
    }
}
