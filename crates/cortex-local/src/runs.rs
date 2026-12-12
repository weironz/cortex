//! 正在跑的那些轮次。**让「关掉浏览器活还在干」这件事看得见。**
//!
//! # 之前缺的是哪一半
//!
//! 执行侧一直是对的：轮次跑在一个独立的 `tokio::spawn` 里，客户端断开只让
//! 转发那一层 `break`，轮次继续跑、episode 照常落库。
//!
//! **观测侧一格都没有。** 事件发往一个已经被丢弃的 channel，人回来只能等
//! episode 落库之后重新拉会话 —— 也就是说「派出去干活」这个能力存在，
//! 但用户看不见它在干，也接不回去。
//!
//! # 重放缓冲：保序 + 合并相邻 Delta
//!
//! 不是环形缓冲。丢掉最老的 delta 等于把回答开头截掉，而那正是用户回来时
//! 最想看的部分。
//!
//! 也不是「文本全攒成一坨、工具事件另存一列」：那样重放出来的顺序是
//! 「所有文字，然后所有工具」，而真实顺序是交替的 —— 用户看到的会是一段
//! 与当时完全不同的过程。
//!
//! 做法是**按原顺序存，只把相邻的 `Delta` 并成一条**。一轮里 delta 成千上万
//! 但工具调用只有几个，于是缓冲的条数是「工具调用数 + 1」量级，
//! 而内容体量就是这一轮回答本身 —— 它本来就要全部发给客户端。
//!
//! # `Confirm` 不进缓冲
//!
//! 那是一次性凭据，重放一个已经被答复过的 token 只会让客户端弹一个点了
//! 就 404 的框。补拉确认本来就有自己的路（`GET /confirmations`），
//! 客户端重挂时走那条 —— 两条路各司其职，比在这里复制一份状态可靠。

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

#[cfg(test)]
use cortex_core::Id;
use cortex_proto::dto::ChatEvent;
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore, broadcast};

#[path = "run_principal.rs"]
pub(crate) mod run_principal;

use run_principal::{RunPrincipal, RunPrincipalKey};

use crate::confirm::ConfirmationLease;
use crate::remote::Remote;

/// 跑完之后这条记录还留多久。
///
/// # 为什么不是「跑完就删」
///
/// 客户端在 `done` 到达前一瞬间断开是常事（关标签页、切网络）。立刻删掉
/// 的话它回来时既 attach 不上、episode 也可能还没落库 —— 于是那一轮的
/// 结果在两个来源之间的缝里消失了几秒，表现为「刚才那条回答呢」。
///
/// 留一会儿，重挂就能立刻拿到完整的重放加一条 `done`。
const KEEP_FINISHED: Duration = Duration::from_secs(300);

/// 广播通道的容量。
///
/// 满了之后**慢的订阅者会丢事件**（`RecvError::Lagged`），而不是把发送方
/// 堵住 —— 这正是要的：一个卡住的浏览器标签页不该让 agent 停下来。
/// 丢了的那一段靠客户端重新 attach 补（重放缓冲是完整的）。
const BROADCAST_CAP: usize = 256;

/// 一轮的实时状态。
pub struct Run {
    /// 这条 run 从入队起固定的主体 key。
    principal_key: RunPrincipalKey,
    /// 这条 run 所属的登录作用域。A→B→A 的账号名虽然相同，代际不同；
    /// 旧 run 可以继续收尾，却不能重新挂到新登录的 A 上。
    principal_epoch: u64,
    /// 这轮稳定 id。Computer Use trace 与确认租约必须共用它，避免同一轮在
    /// 两套审计里出现无法关联的两个随机标识。
    run_id: String,
    /// 本机确认租约。停止或 task 结束时主动撤销，不能让一个已结束的 run
    /// 继续留下可批准的待办。
    confirmation_lease: Mutex<Option<ConfirmationLease>>,
    /// 开始时间。界面拿它显示「已经跑了 3 分钟」。
    pub started_at: chrono::DateTime<chrono::Utc>,
    /// 跑完的时间。`None` = 还在跑。
    finished_at: Mutex<Option<Instant>>,
    /// 保序的重放缓冲，见模块文档。
    replay: Mutex<Vec<ChatEvent>>,
    tx: broadcast::Sender<ChatEvent>,
    /// 掐掉这一轮的把手。见 [`Runs::stop`]。
    ///
    /// `None` = 这一轮的 task 还没起来（`chat` 是先建 Run 再 spawn 的），
    /// 那种情况极短，且此时也没什么可停的。
    abort: Mutex<Option<tokio::task::AbortHandle>>,
}

impl Run {
    fn new(principal_key: RunPrincipalKey, principal_epoch: u64, run_id: String) -> Self {
        let (tx, _) = broadcast::channel(BROADCAST_CAP);
        Self {
            principal_key,
            principal_epoch,
            run_id,
            confirmation_lease: Mutex::new(None),
            started_at: chrono::Utc::now(),
            finished_at: Mutex::new(None),
            replay: Mutex::new(Vec::new()),
            tx,
            abort: Mutex::new(None),
        }
    }

    #[must_use]
    pub fn principal_key(&self) -> &RunPrincipalKey {
        &self.principal_key
    }

    #[must_use]
    pub fn principal_epoch(&self) -> u64 {
        self.principal_epoch
    }

    #[must_use]
    pub fn run_id(&self) -> &str {
        &self.run_id
    }

    pub async fn set_confirmation_lease(&self, lease: ConfirmationLease) {
        *self.confirmation_lease.lock().await = Some(lease);
    }

    pub async fn confirmation_lease(&self) -> Option<ConfirmationLease> {
        self.confirmation_lease.lock().await.clone()
    }

    pub async fn clear_confirmation_lease(&self) {
        self.confirmation_lease.lock().await.take();
    }

    /// 记一条事件并广播出去。
    ///
    /// **两件事在同一把锁下做**：先写缓冲再发广播，中间不放锁。
    /// 放开的话，一个正在 attach 的订阅者可能拿到一份还没写进这条事件的
    /// 快照，同时又错过这次广播 —— 那条事件就凭空消失了。
    async fn record(&self, ev: &ChatEvent) {
        // ⚠️ **锁要罩住两步，不只是写缓冲那一步。** 放开的话，一个正好在
        // 「缓冲写完、广播还没发」之间 `attach` 的订阅者会拿到**含这条事件
        // 的快照**，然后**再收到这次广播** —— 同一条事件到两遍。Delta 是
        // 屏幕上重复一段正文，Usage 是 token 数翻倍（而它看起来只是
        // 「这一轮花得有点多」）。窗口很窄，但不是不存在
        let mut buf = self.replay.lock().await;
        // 确认是一次性凭据，不进缓冲（见模块文档），但**要广播** ——
        // 正连着的客户端就靠它弹确认框
        if !matches!(ev, ChatEvent::Confirm { .. }) {
            match (buf.last_mut(), ev) {
                // 相邻的 Delta 并成一条
                (Some(ChatEvent::Delta { text: acc }), ChatEvent::Delta { text }) => {
                    acc.push_str(text);
                }
                _ => buf.push(ev.clone()),
            }
        }
        // 没有订阅者时 `send` 回 Err，那是正常的（用户关掉了页面）。
        // `broadcast::Sender::send` 是同步的，锁里调它不产生 await 点
        self.tx.send(ev.clone()).ok();
        drop(buf);
    }

    /// 快照 + 订阅，**在同一把锁下**。见 [`Self::record`]。
    pub async fn attach(&self) -> (Vec<ChatEvent>, broadcast::Receiver<ChatEvent>) {
        let buf = self.replay.lock().await;
        let rx = self.tx.subscribe();
        (buf.clone(), rx)
    }

    /// 登记这一轮的 task 把手。`Engine::chat` spawn 完就调。
    pub async fn set_abort(&self, handle: tokio::task::AbortHandle) {
        *self.abort.lock().await = Some(handle);
    }

    async fn finish(&self) {
        *self.finished_at.lock().await = Some(Instant::now());
    }

    pub async fn is_running(&self) -> bool {
        self.finished_at.lock().await.is_none()
    }
}

/// 一个会话最多有几条消息在排队等着跑（不含正在跑的那一条）。
///
/// # 为什么有个上限
///
/// 不设的话，一轮卡住 + 一个反复点发送的用户 = 内存无界，而且等它终于跑完
/// 之后会**一口气连跑十几轮** —— 每一轮都在改同一个工作区的文件，用户看着
/// 自己十分钟前那句话正在动今天的代码。
///
/// 4 足够覆盖真实的「手快连发两三条」，而第 5 条被明确拒掉比悄悄排上去好。
const MAX_QUEUED: usize = 4;

/// 一个会话在这个进程上的排队状态。
struct Slot {
    /// `GET /runs/{id}` 该挂哪一个：**正在跑的那个**，或者刚跑完还没被清掉的。
    ///
    /// 排在后面的那些**不在这里** —— 它们还没开始，重挂上去只会看到一片空白，
    /// 而用户想看的是此刻真的在动的那一轮。
    latest: Arc<Run>,
    /// 一次一轮的闸门，1 个许可。
    ///
    /// 用 `Semaphore` 而不是手写队列：**tokio 的 Semaphore 是 FIFO 公平的**，
    /// 于是「谁先到谁先跑」这条性质由它保证，我们不必自己维护一个
    /// `VecDeque` 加唤醒逻辑 —— 那正是最容易写出「偶尔插队」的地方。
    gate: Arc<Semaphore>,
    /// 正在等闸门的条数。**只用于报给用户看**（`ahead`）与限流。
    ///
    /// 不能从 `Semaphore` 问出来（它不暴露等待者数量），所以单独记一个。
    waiting: Arc<AtomicUsize>,
}

/// 这个进程上所有轮次。
#[derive(Clone, Default)]
pub struct Runs {
    inner: Arc<Mutex<HashMap<RunPrincipalKey, Slot>>>,
    /// 生产路径由 `Engine::chat` 在首次入队前绑定。Attach/stop 只拿到
    /// session id，必须先用这个 Remote 的当前 token 快照向远端验证主体。
    remote: Arc<Mutex<Option<Remote>>>,
}

/// 这个会话排队的已经太多了。
#[derive(Debug)]
pub struct QueueFull {
    /// 当前排着几条，拼给用户看的那句话用。
    pub queued: usize,
}

/// 排队的凭据：**流已经可以给客户端了，但轮次还没开始。**
///
/// 分成两步是这条路的关键：`POST /chat` 必须**立刻**返回一条 SSE，
/// 哪怕前面还有一轮在跑。把 HTTP 请求按住等前面跑完的话，中间那些反代
/// （dev 的 nginx、生产的 traefik）会在读超时上先把它掐掉，而客户端看到的
/// 是「网络错误」——一次本该成功的排队变成一次失败。
pub struct Ticket {
    /// 这一轮自己的 `Run`。客户端马上挂上它，然后收 keepalive 直到轮到自己。
    pub run: Arc<Run>,
    /// 前面还有几轮。0 = 立刻就能跑。
    pub ahead: usize,
    principal: RunPrincipal,
    gate: Arc<Semaphore>,
    waiting: Arc<AtomicUsize>,
    runs: Runs,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum RunFenceError {
    CredentialChanged,
    PrincipalMissing,
}

impl Ticket {
    #[must_use]
    pub fn principal(&self) -> &RunPrincipal {
        &self.principal
    }

    /// 等到轮到自己，然后把这一轮登记成「当前在跑的」。
    ///
    /// 返回的许可**必须一直持有到这一轮彻底结束**（包括 episode 落库）——
    /// 提前 drop 等于放下一轮进来，而它读历史时会读不到上一轮的结果。
    ///
    /// 拿到闸门之后**再**检查凭据代号。检查必须放在 acquire 后面：一条票
    /// 可能排几十分钟，入队时正确不代表轮到它时仍正确。代号变过时，只有共享
    /// 状态仍由严格入口绑定到票据同一账号才允许继续；切到另一个账号或清空
    /// 账号租约都必须失败关闭。
    pub async fn begin_checked(&self) -> std::result::Result<OwnedSemaphorePermit, RunFenceError> {
        let permit = Arc::clone(&self.gate)
            .acquire_owned()
            .await
            .expect("闸门不会被 close —— 没有任何地方调 Semaphore::close");
        self.waiting.fetch_sub(1, Ordering::SeqCst);
        if let Some(remote) = self.runs.remote().await
            && remote.current_credential_generation() != self.principal.credential().generation()
        {
            let same_account = self
                .principal
                .key()
                .verified_namespace()
                .is_some_and(|expected| {
                    remote.principal_is_current(
                        expected,
                        self.principal.credential().principal_epoch(),
                    )
                });
            if !same_account {
                return Err(RunFenceError::CredentialChanged);
            }
        }
        if self.principal.key().is_local()
            && let Some(remote) = self.runs.remote().await
            && !remote.run_is_current(&self.principal)
        {
            return Err(RunFenceError::CredentialChanged);
        }
        // 轮到自己了才成为「当前在跑的」，见 `Slot::latest` 的文档
        let mut map = self.runs.inner.lock().await;
        let Some(slot) = map.get_mut(self.principal.key()) else {
            return Err(RunFenceError::PrincipalMissing);
        };
        debug_assert_eq!(
            slot.latest.principal_key(),
            self.principal.key(),
            "map key 与 Run 内置主体漂移会让 attach/stop 看错账号"
        );
        slot.latest = Arc::clone(&self.run);
        Ok(permit)
    }

    /// 旧单元测试和少数不需要凭据围栏的纯队列测试使用。
    ///
    /// 生产调用必须走 [`Self::begin_checked`]；`expect` 在这里只是把
    /// 「Runs 内部状态损坏」明确暴露成测试失败，不能掩盖成成功。
    #[cfg(test)]
    pub async fn begin(&self) -> OwnedSemaphorePermit {
        self.begin_checked().await.expect("测试队列的凭据围栏一致")
    }
}

impl Runs {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn bind_remote(&self, remote: Remote) {
        *self.remote.lock().await = Some(remote);
    }

    async fn remote(&self) -> Option<Remote> {
        self.remote.lock().await.clone()
    }

    /// 排一轮。**同一个会话已经在跑就排到它后面，而不是拒绝。**
    ///
    /// # 为什么是排队而不是拒绝
    ///
    /// 两轮同时跑一个会话，它们写同一个工作区的文件、往同一段历史里追加
    /// 消息，谁覆盖谁取决于时序 —— 所以**不能并跑**这条不变量没变。变的是
    /// 撞上的那一条怎么办：原先回 409，代价是**用户敲的那句话就此消失**，
    /// 而他往往正是因为看到「还在跑」才补了一句。
    ///
    /// 排队之后那句话不丢，只是晚一点被回答。OpenHands 在同一个问题上也
    /// 从「拒绝第二个客户端」改成了 FIFO 排队（见 references.md）。
    ///
    /// # Errors
    /// 排队的已经到 [`MAX_QUEUED`] 条。
    #[cfg(test)]
    pub async fn enqueue_verified(&self, principal: RunPrincipal) -> Result<Ticket, QueueFull> {
        let run_id = Id::new().to_string();
        self.enqueue_verified_with_run_id(principal, run_id).await
    }

    /// 使用调用方已经签发的稳定 run id 入队。
    ///
    /// 本机确认租约需要在把 task 放进队列之前绑定同一个 run id；分两次
    /// 生成会让 Computer Use trace、确认记录和停止目标各指向不同的轮次。
    pub async fn enqueue_verified_with_run_id(
        &self,
        principal: RunPrincipal,
        run_id: String,
    ) -> Result<Ticket, QueueFull> {
        let mut map = self.inner.lock().await;
        self.sweep(&mut map);
        let run = Arc::new(Run::new(
            principal.key().clone(),
            principal.credential().principal_epoch(),
            run_id,
        ));
        // 这个会话第一次出现：开一把满的闸门，于是下面那段对「第一条」和
        // 「第五条」是同一段代码 —— 两条分支各算一次 `ahead` 的话，
        // 其中一条迟早算错，而算错的表现只是界面上多写/少写一个数字，
        // 不会有任何测试红
        if !map.contains_key(principal.key()) {
            map.insert(
                principal.key().clone(),
                Slot {
                    latest: Arc::clone(&run),
                    gate: Arc::new(Semaphore::new(1)),
                    waiting: Arc::new(AtomicUsize::new(0)),
                },
            );
        }
        let slot = &map[principal.key()];

        // 前面还有几轮：正在跑的那一个（许可被占着）+ 已经在等的那些。
        //
        // 用 `available_permits` 而不是「latest 还在跑吗」：一轮的 `Done` 事件
        // 发出之后到那个 task 真的结束之间有一小段时间，许可还没放开。
        // 按 `latest` 判会在那一瞬间说「前面没人」，而 `begin` 实际还要等。
        let running = usize::from(slot.gate.available_permits() == 0);
        let waiting = slot.waiting.load(Ordering::SeqCst);
        if waiting >= MAX_QUEUED {
            return Err(QueueFull { queued: waiting });
        }
        slot.waiting.fetch_add(1, Ordering::SeqCst);
        Ok(Ticket {
            run,
            ahead: running + waiting,
            principal,
            gate: Arc::clone(&slot.gate),
            waiting: Arc::clone(&slot.waiting),
            runs: self.clone(),
        })
    }

    /// 纯队列测试的兼容入口。生产 `Engine::chat` 必须走
    /// [`Self::enqueue_verified`]，不能从 session id 猜账号。
    #[cfg(test)]
    pub async fn enqueue(&self, session_id: &str) -> Result<Ticket, QueueFull> {
        let principal =
            RunPrincipal::for_test("test-deployment", "test-user", session_id, "test-token", 0);
        self.enqueue_verified(principal).await
    }

    /// 挂上一个还在跑（或刚跑完不久）的轮次。
    ///
    /// 生产路由必须用 [`Self::attach_verified`]；这个按 session 猜主体的入口
    /// 只保留给单元测试。
    #[cfg(test)]
    pub async fn attach(
        &self,
        session_id: &str,
    ) -> Option<(Vec<ChatEvent>, broadcast::Receiver<ChatEvent>, bool)> {
        let (key, principal_epoch) = match self.resolve_current_key(session_id).await {
            Some(value) => value,
            None => return None,
        };
        self.attach_verified(&key, principal_epoch).await
    }

    pub async fn attach_verified(
        &self,
        key: &RunPrincipalKey,
        principal_epoch: u64,
    ) -> Option<(Vec<ChatEvent>, broadcast::Receiver<ChatEvent>, bool)> {
        let run = {
            let mut map = self.inner.lock().await;
            self.sweep(&mut map);
            Arc::clone(&map.get(key)?.latest)
        };
        if run.principal_epoch() != principal_epoch {
            return None;
        }
        let running = run.is_running().await;
        let (replay, rx) = run.attach().await;
        Some((replay, rx, running))
    }

    pub async fn confirmation_lease(
        &self,
        key: &RunPrincipalKey,
        principal_epoch: u64,
    ) -> Option<ConfirmationLease> {
        let run = {
            let map = self.inner.lock().await;
            Arc::clone(&map.get(key)?.latest)
        };
        if run.principal_epoch() != principal_epoch {
            return None;
        }
        run.confirmation_lease().await
    }

    /// 掐掉这个会话正在跑的那一轮。返回 `false` = 本来就没有在跑的。
    ///
    /// # 为什么是 `abort` 而不是往循环里塞一个取消信号
    ///
    /// 取消信号要穿过 `Turn::run`（在 `cortex-agent` 里，两个宿主共用），
    /// 而它买到的额外好处只有「在两步之间干净地停」—— 可 `abort` 停在下一个
    /// await 点，粒度已经足够，且**一行都不用改共用的那个 crate**。
    ///
    /// 两者都停不掉的是**已经派出去的子进程**：一条正在跑的 shell 不会因为
    /// 谁被取消而消失。那是另一件事，别在这里假装解决了。
    ///
    /// # 半截回答不落库
    ///
    /// 与「模型中途出错」走同一条既有规矩（见 `turn.rs` 那句注释：
    /// 半截回答下一轮会被当成事实抽取）。所以这里只发一条终态事件，
    /// 不去把重放缓冲里那半段文字补写成 episode。
    ///
    /// # 许可跟着 task 一起没
    ///
    /// 闸门的许可被那个 task 持有，`abort` 之后它被 drop —— 于是排在后面的
    /// 下一轮自动开始。这正是想要的：用户停掉的是**这一条**，不是整个队列。
    ///
    /// 生产路由必须用 [`Self::stop_verified`]；这个按 session 猜主体的入口
    /// 只保留给单元测试。
    #[cfg(test)]
    pub async fn stop(&self, session_id: &str) -> bool {
        let Some((key, principal_epoch)) = self.resolve_current_key(session_id).await else {
            return false;
        };
        self.stop_verified(&key, principal_epoch).await
    }

    pub async fn stop_verified(&self, key: &RunPrincipalKey, principal_epoch: u64) -> bool {
        let run = {
            let map = self.inner.lock().await;
            match map.get(key) {
                Some(slot) => Arc::clone(&slot.latest),
                None => return false,
            }
        };
        if run.principal_epoch() != principal_epoch {
            return false;
        }
        if !run.is_running().await {
            return false;
        }
        if let Some(handle) = run.abort.lock().await.take() {
            handle.abort();
        }
        // 终态事件由**这里**发：那个 task 已经没了，没人再替它收尾。
        // 用 Error 而不是 Done —— 什么都没落库，报成正常完成是句假话
        RunSink::new(run)
            .send(ChatEvent::Error {
                message: concat!(
                    "已请求停止。这一轮没有写进历史 —— 半截回答留着会被当成事实。",
                    "已经发出的操作可能仍在执行，已经改过的文件不会退回去。",
                )
                .into(),
                needs_reauth: false,
            })
            .await;
        true
    }

    /// 只列出已经由调用方严格验证过的主体名下的轮次。
    ///
    /// 路由会先取得一次不可分割的 `(主体, 凭据)` 快照，再把这里的结果和
    /// 当前绑定放在同一道身份复核之后返回。这里**不能再次验证当前 token**：
    /// 两次网络验证之间若发生 A→B→A，第二次可能返回 B 的列表，而最终校验
    /// 又看到 A，形成跨账号泄漏。
    pub async fn running_for(
        &self,
        namespace: &impl crate::workspaces::principal_key::WorkspaceOwner,
        principal_epoch: u64,
    ) -> Vec<RunSummary> {
        let Ok(owner) = namespace.workspace_owner() else {
            return Vec::new();
        };
        let map = self.inner.lock().await;
        let mut out = Vec::new();
        for (id, slot) in map.iter() {
            if !id.belongs_to_owner(&owner) {
                continue;
            }
            if slot.latest.principal_epoch() == principal_epoch && slot.latest.is_running().await {
                out.push(RunSummary {
                    session_id: id.session_id().to_owned(),
                    started_at: slot.latest.started_at.to_rfc3339(),
                });
            }
        }
        out.sort_by(|a, b| a.session_id.cmp(&b.session_id));
        out
    }

    /// 测试便利入口：先按当前 token 验证主体，再走生产同款筛选。
    #[cfg(test)]
    pub async fn running(&self) -> Vec<RunSummary> {
        let namespace = match self.remote().await {
            Some(remote) => match remote.verify_current_identity().await {
                Ok(identity) => identity,
                Err(error) => {
                    tracing::warn!(error = %error, "无法验证当前 Computer Use 主体，运行列表按空返回");
                    return Vec::new();
                }
            },
            None => return Vec::new(),
        };
        let Some(principal_epoch) = self
            .remote()
            .await
            .and_then(|remote| remote.principal_epoch_for(&namespace))
        else {
            return Vec::new();
        };
        self.running_for(&namespace, principal_epoch).await
    }

    /// 清掉留够了时间的已完成记录。
    ///
    /// 顺手做，不开后台任务：这张表只在有人开轮次 / 重挂 / 列表时被碰，
    /// 而一个专门的定时器意味着多一个要管生命周期的东西，换来的只是
    /// 「没人用的时候内存早几分钟释放」。
    ///
    /// # 有人在排队时**一格都不能清**
    ///
    /// 清掉整个 slot 等于扔掉那把闸门，于是下一条消息会新建一把空的 ——
    /// 两轮就此并跑，而这正是这个模块存在的理由。所以先看闸门和等待数，
    /// 再看时间。
    fn sweep(&self, map: &mut HashMap<RunPrincipalKey, Slot>) {
        map.retain(|_, slot| {
            if slot.gate.available_permits() == 0 || slot.waiting.load(Ordering::SeqCst) > 0 {
                return true;
            }
            // `try_lock` 失败 = 正被别人用着，那它显然还活着
            slot.latest
                .finished_at
                .try_lock()
                .is_ok_and(|f| f.is_none_or(|t| t.elapsed() < KEEP_FINISHED))
        });
    }

    #[cfg(test)]
    async fn resolve_current_key(&self, session_id: &str) -> Option<(RunPrincipalKey, u64)> {
        if let Some(remote) = self.remote().await {
            return remote
                .verify_current_session_principal(session_id)
                .await
                .map(|principal| {
                    (
                        principal.key().clone(),
                        principal.credential().principal_epoch(),
                    )
                })
                .map_err(|error| {
                    tracing::warn!(
                        error = %error,
                        session = session_id,
                        "当前凭据无法严格验证这个会话，拒绝 attach/stop"
                    );
                })
                .ok();
        }

        // 单元测试里没有远端。只在「这个 session 恰好只有一个主体」时
        // 回退；出现 A/B 同 session 后必须显式走 attach_verified，绝不猜。
        #[cfg(test)]
        {
            let map = self.inner.lock().await;
            let mut matches = map.keys().filter(|key| key.session_id() == session_id);
            let first = matches.next()?.clone();
            if matches.next().is_none() {
                let slot = map.get(&first)?;
                return Some((first, slot.latest.principal_epoch()));
            }
        }
        None
    }
}

/// `GET /runs` 里的一条。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RunSummary {
    pub session_id: String,
    /// RFC3339。界面拿它算「已经跑了多久」。
    pub started_at: String,
}

/// 把一轮的事件同时送进重放缓冲与广播。
///
/// `Engine::chat` 用它替代原先那个裸 `mpsc::Sender` —— 于是**发起的那条
/// 连接与后来重挂的连接走的是同一份数据**，不存在「实时那条看得见、
/// 重挂那条看不见」的字段。
pub struct RunSink {
    run: Arc<Run>,
}

impl RunSink {
    #[must_use]
    pub fn new(run: Arc<Run>) -> Self {
        Self { run }
    }

    pub async fn send(&self, ev: ChatEvent) {
        let terminal = matches!(ev, ChatEvent::Done { .. } | ChatEvent::Error { .. });
        self.run.record(&ev).await;
        if terminal {
            tracing::info!(
                run_id = self.run.run_id(),
                "轮次进入终态，释放关联的确认租约"
            );
            self.run.clear_confirmation_lease().await;
            self.run.finish().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::computer_principal::PrincipalNamespace;
    use axum::Router;
    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode, header::AUTHORIZATION};
    use axum::routing::post;
    use serde_json::{Value, json};
    use tokio::net::TcpListener;

    #[derive(Clone)]
    struct PrincipalServer;

    async fn principal_for_token(
        State(_): State<PrincipalServer>,
        headers: HeaderMap,
        axum::Json(body): axum::Json<Value>,
    ) -> (StatusCode, axum::Json<Value>) {
        let authorization = headers
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        let user_id = if authorization == "Bearer account-a-token" {
            "user-a"
        } else if authorization == "Bearer account-b-token" {
            "user-b"
        } else {
            return (
                StatusCode::UNAUTHORIZED,
                axum::Json(json!({"error": "未知 token"})),
            );
        };
        let session_id = body.get("session_id").cloned().unwrap_or(Value::Null);
        let binding = if session_id.is_null() {
            "identity"
        } else {
            "existing"
        };
        (
            StatusCode::OK,
            axum::Json(json!({
                "deployment_id": "deployment",
                "deployment_url": "https://cortex.test/api",
                "user_id": user_id,
                "session_id": session_id,
                "credential_kind": "access_token",
                "expires_in_secs": 899,
                "session_binding": binding
            })),
        )
    }

    async fn serve_principal() -> (String, tokio::task::JoinHandle<()>) {
        let app = Router::new()
            .route("/auth/computer-use-principal", post(principal_for_token))
            .with_state(PrincipalServer);
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("principal 替身可以监听本机端口");
        let addr = listener.local_addr().expect("principal 替身地址");
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("principal 替身可运行");
        });
        (format!("http://{addr}"), server)
    }

    fn delta(s: &str) -> ChatEvent {
        ChatEvent::Delta { text: s.into() }
    }

    fn tool(name: &str) -> ChatEvent {
        ChatEvent::Tool {
            name: name.into(),
            summary: String::new(),
            path: None,
            diff: None,
            output: None,
            phase: cortex_proto::dto::ToolPhase::Result,
            subagent: None,
        }
    }

    /// 排一轮并等到它真的开跑。
    ///
    /// 返回的许可**必须接住**（`let (_run, _permit) = ...`）：drop 掉就等于告诉
    /// 闸门这一轮结束了，于是排在后面的立刻插进来 —— 一个 `let _ = ` 会让
    /// 「不许并跑」那几条测试无声地失去意义。
    async fn start(runs: &Runs, sid: &str) -> (Arc<Run>, OwnedSemaphorePermit) {
        let t = runs.enqueue(sid).await.expect("第一轮总排得进");
        let permit = t.begin().await;
        (Arc::clone(&t.run), permit)
    }

    /// **顺序要保住，相邻的 delta 要合并。**
    ///
    /// 合并是为了让缓冲的条数与工具调用数同阶（delta 一轮上万条）；
    /// 保序是因为「所有文字然后所有工具」重放出来是一个与当时完全不同的
    /// 过程 —— 用户会看到 agent 先写完再干活。
    #[tokio::test]
    async fn the_replay_keeps_order_and_folds_adjacent_deltas() {
        let runs = Runs::new();
        let (run, _permit) = start(&runs, "s1").await;
        let sink = RunSink::new(Arc::clone(&run));

        sink.send(delta("你")).await;
        sink.send(delta("好")).await;
        sink.send(tool("read_file")).await;
        sink.send(delta("看")).await;
        sink.send(delta("完了")).await;

        let (replay, _rx, running) = runs.attach("s1").await.expect("挂得上");
        assert!(running);
        assert_eq!(replay.len(), 3, "两段文字 + 一个工具，实际：{replay:?}");
        assert!(matches!(&replay[0], ChatEvent::Delta { text } if text == "你好"));
        assert!(matches!(&replay[1], ChatEvent::Tool { name, .. } if name == "read_file"));
        assert!(matches!(&replay[2], ChatEvent::Delta { text } if text == "看完了"));
    }

    /// 重挂之后**接着**收得到新事件，而且不重不漏。
    ///
    /// 这条钉的是 `attach` 里「快照与订阅在同一把锁下」那一句：分开做的话
    /// 中间那几条事件既不在快照里、也不在订阅里，凭空消失。
    #[tokio::test]
    async fn attaching_then_receives_the_events_that_follow() {
        let runs = Runs::new();
        let (run, _permit) = start(&runs, "s1").await;
        let sink = RunSink::new(Arc::clone(&run));

        sink.send(delta("前半")).await;
        let (replay, mut rx, _) = runs.attach("s1").await.expect("挂得上");
        sink.send(delta("后半")).await;

        assert_eq!(replay.len(), 1);
        let next = rx.recv().await.expect("挂上之后的事件要收得到");
        assert!(matches!(next, ChatEvent::Delta { text } if text == "后半"));
    }

    /// 确认事件**广播但不进缓冲**。
    ///
    /// 重放一个已经被答复过的 token，客户端会弹一个点了就 404 的框。
    #[tokio::test]
    async fn a_confirm_is_broadcast_but_never_replayed() {
        let runs = Runs::new();
        let (run, _permit) = start(&runs, "s1").await;
        let sink = RunSink::new(Arc::clone(&run));
        let (_, mut rx, _) = runs.attach("s1").await.expect("挂得上");

        sink.send(ChatEvent::Confirm {
            token: "t".into(),
            tool: "shell".into(),
            risk: "execute".into(),
            preview: "rm -rf /".into(),
            timeout_secs: 60,
            scope: None,
            diff: None,
        })
        .await;

        assert!(
            matches!(rx.recv().await, Ok(ChatEvent::Confirm { .. })),
            "正连着的客户端要收到它 —— 确认框就靠这条"
        );
        let (replay, _, _) = runs.attach("s1").await.expect("挂得上");
        assert!(
            replay.is_empty(),
            "但它不该进重放缓冲，否则重挂会弹一个已经作废的确认框：{replay:?}"
        );
    }

    /// 同一个会话仍然不许并跑 —— 但第二条是**排队**，不是被拒。
    ///
    /// 并跑那条不变量没变（两轮写同一个工作区、往同一段历史追加，谁覆盖谁
    /// 取决于时序）。变的是撞上的那一条怎么办：原先回 409，也就是用户敲的
    /// 那句话直接丢了。
    #[tokio::test]
    async fn a_second_turn_waits_instead_of_being_refused() {
        let runs = Runs::new();
        let (first, permit) = start(&runs, "s1").await;

        let second = runs.enqueue("s1").await.expect("第二条该排得进，不该被拒");
        assert_eq!(second.ahead, 1, "它前面有一轮在跑");

        // 前面还占着闸门，`begin` 必须等
        assert!(
            tokio::time::timeout(Duration::from_millis(50), second.begin())
                .await
                .is_err(),
            "第一轮还没结束，第二轮就开跑了 —— 这正是并跑"
        );

        // 第一轮结束（发 done 只是让 `is_running` 转假；真正放开闸门的是 drop 许可）
        RunSink::new(first)
            .send(ChatEvent::Done {
                persistence: None,
                episode_id: "e1".into(),
                models: Vec::new(),
                attachments: Vec::new(),
            })
            .await;
        drop(permit);

        let _permit2 = tokio::time::timeout(Duration::from_secs(1), second.begin())
            .await
            .expect("上一轮放开之后，排着的这一轮就该开跑");
    }

    /// **先到先跑。** 排队的顺序就是到达的顺序。
    ///
    /// 钉这条是因为它是「用 Semaphore 而不是手写队列」的全部理由：tokio 的
    /// 信号量本身 FIFO 公平。哪天有人为了「顺手」把它换成 `Notify` + 一个
    /// 布尔，这条会红 —— 那时的症状否则是「偶尔有一句话被插队，看起来像
    /// 模型答错了上一个问题」。
    #[tokio::test]
    async fn the_queue_runs_in_arrival_order() {
        let runs = Runs::new();
        let (_first, permit) = start(&runs, "s1").await;

        let order = Arc::new(Mutex::new(Vec::new()));
        let mut handles = Vec::new();
        for i in 0..3u8 {
            let t = runs.enqueue("s1").await.expect("排得进");
            assert_eq!(
                t.ahead,
                usize::from(i) + 1,
                "第 {i} 条前面该有 {} 轮",
                i + 1
            );
            let order = Arc::clone(&order);
            handles.push(tokio::spawn(async move {
                let _p = t.begin().await;
                order.lock().await.push(i);
            }));
            // 让这个 task 真的跑到 `acquire` 上排队再放下一个 —— 否则三个
            // spawn 到达闸门的先后是调度顺序，测的就不是队列了
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        drop(permit);
        for h in handles {
            h.await.expect("排队的 task 不该 panic");
        }
        assert_eq!(*order.lock().await, vec![0, 1, 2], "跑的顺序必须是到达顺序");
    }

    /// 排到上限就明确拒掉，而不是继续收。
    ///
    /// 继续收的代价不是内存 —— 是等前面跑完之后**一口气连跑一串**十分钟前的
    /// 指令，每一条都在改同一份文件。
    #[tokio::test]
    async fn the_queue_is_bounded() {
        let runs = Runs::new();
        let (_first, _permit) = start(&runs, "s1").await;

        let mut tickets = Vec::new();
        for i in 0..MAX_QUEUED {
            tickets.push(
                runs.enqueue("s1")
                    .await
                    .unwrap_or_else(|_| panic!("第 {i} 条还在上限内，该排得进")),
            );
        }
        let full = runs.enqueue("s1").await;
        assert!(full.is_err(), "排满之后必须拒，否则就是无限攒指令");
        assert_eq!(
            full.err().expect("上面刚断言过是 Err").queued,
            MAX_QUEUED,
            "拒的时候要如实说排着几条 —— 那句话直接给用户看"
        );
    }

    /// 排队期间 `GET /runs/{id}` 挂到的是**正在跑的**那一轮，不是排在后面的。
    ///
    /// 反过来的话，一个回来重挂的用户会看到一片空白（排队的那轮还没发过任何
    /// 事件），而屏幕上明明有一轮在动。
    #[tokio::test]
    async fn attaching_while_queued_lands_on_the_running_turn() {
        let runs = Runs::new();
        let (first, _permit) = start(&runs, "s1").await;
        RunSink::new(first).send(delta("我是正在跑的那轮")).await;

        let _queued = runs.enqueue("s1").await.expect("排得进");

        let (replay, _, running) = runs.attach("s1").await.expect("挂得上");
        assert!(running, "挂到的该是还在跑的那一轮");
        assert!(
            matches!(&replay[..], [ChatEvent::Delta { text }] if text == "我是正在跑的那轮"),
            "挂到了排队那一轮（空的），而不是正在跑的：{replay:?}"
        );
    }

    /// 跑完的那条**留一会儿**，重挂还挂得上（只是 running=false）。
    ///
    /// 客户端在 `done` 到达前一瞬间断开是常事。立刻删掉的话它回来时
    /// 既挂不上、episode 也可能还没落库 —— 结果在两个来源的缝里消失几秒。
    #[tokio::test]
    async fn a_finished_run_is_still_attachable_for_a_while() {
        let runs = Runs::new();
        let (run, _permit) = start(&runs, "s1").await;
        let sink = RunSink::new(run);
        sink.send(delta("答完了")).await;
        sink.send(ChatEvent::Done {
            persistence: None,
            episode_id: "e1".into(),
            models: Vec::new(),
            attachments: Vec::new(),
        })
        .await;

        let (replay, _, running) = runs.attach("s1").await.expect("跑完之后仍该挂得上");
        assert!(!running, "但要如实说它已经跑完了");
        assert_eq!(replay.len(), 2, "文字与 done 都在：{replay:?}");
        assert!(
            runs.running().await.is_empty(),
            "「正在跑」的列表里不该有它"
        );
    }

    #[tokio::test]
    async fn account_a_and_b_can_reuse_one_session_id_without_crossing_runs() {
        let runs = Runs::new();
        let a = RunPrincipal::for_test("deployment", "user-a", "same-session", "token-a", 1);
        let b = RunPrincipal::for_test("deployment", "user-b", "same-session", "token-b", 1);
        let ticket_a = runs.enqueue_verified(a.clone()).await.expect("A 可入队");
        let ticket_b = runs.enqueue_verified(b.clone()).await.expect("B 可入队");

        assert_eq!(ticket_a.ahead, 0);
        assert_eq!(
            ticket_b.ahead, 0,
            "主体不同即使 session 相同也不能互相排队或共享闸门"
        );
        assert!(
            runs.attach_verified(a.key(), a.credential().principal_epoch())
                .await
                .is_some(),
            "A 必须能挂到自己的 run"
        );
        assert!(
            runs.attach_verified(b.key(), b.credential().principal_epoch())
                .await
                .is_some(),
            "B 必须能挂到自己的 run"
        );
        assert!(
            !Arc::ptr_eq(&ticket_a.run, &ticket_b.run),
            "同 session 的两个账号绝不能挂到同一个 Run"
        );
    }

    #[tokio::test]
    async fn a_new_a_login_cannot_attach_stop_or_list_the_previous_a_run() {
        let runs = Runs::new();
        let old = RunPrincipal::for_test_with_epoch(
            "deployment",
            "user-a",
            "same-session",
            "old-a-token",
            0,
            1,
        );
        let ticket = runs
            .enqueue_verified(old.clone())
            .await
            .expect("旧 A 可入队");
        let permit = ticket.begin_checked().await.expect("旧 A 可起跑");
        let task = tokio::spawn(async move {
            let _permit = permit;
            std::future::pending::<()>().await;
        });
        ticket.run.set_abort(task.abort_handle()).await;

        let new_a_epoch = old.credential().principal_epoch() + 2;
        let namespace = old.verified_namespace().expect("旧 A 有主体");
        assert!(
            runs.attach_verified(old.key(), new_a_epoch).await.is_none(),
            "同名 A 的新登录作用域不能挂到旧登录的 run"
        );
        assert!(
            !runs.stop_verified(old.key(), new_a_epoch).await,
            "同名 A 的新登录作用域不能停止旧登录的 run"
        );
        assert!(
            runs.running_for(namespace, new_a_epoch).await.is_empty(),
            "新的 A 登录作用域不能从运行列表看到旧登录的 run"
        );
        assert!(
            runs.attach_verified(old.key(), old.credential().principal_epoch())
                .await
                .is_some(),
            "测试中的旧 run 本身仍应存在，失败结果不能来自记录已丢失"
        );

        assert!(
            runs.stop_verified(old.key(), old.credential().principal_epoch())
                .await,
            "测试结束时应通过原 epoch 正常回收旧 run"
        );
        task.await.expect_err("旧 A 的占位 task 应被 abort");
    }

    #[tokio::test]
    async fn public_attach_stop_and_running_follow_the_verified_principal() {
        let (base, server) = serve_principal().await;
        let remote = Remote::new(base, Some("account-a-token".into())).unwrap();
        let runs = Runs::new();
        runs.bind_remote(remote.clone()).await;
        let namespace_a =
            PrincipalNamespace::from_verified("deployment", "user-a").expect("A 主体合法");
        remote.bind_principal(&namespace_a).expect("绑定 A");
        let credential_a = remote.credential_snapshot().expect("读取 A 凭据快照");
        let a = RunPrincipal::for_test_with_epoch(
            "deployment",
            "user-a",
            "same-session",
            "account-a-token",
            credential_a.generation(),
            credential_a.principal_epoch(),
        );
        let ticket_a = runs.enqueue_verified(a).await.expect("A 可入队");
        let permit_a = ticket_a.begin_checked().await.expect("A 可起跑");
        let task_a = tokio::spawn(async move {
            let _permit = permit_a;
            std::future::pending::<()>().await;
        });
        ticket_a.run.set_abort(task_a.abort_handle()).await;
        RunSink::new(Arc::clone(&ticket_a.run))
            .send(delta("A 的内容"))
            .await;

        // 公共路由只给 session id；先绑定 A 后，它必须用当前严格主体收窄，
        // 不能因为 A/B 用了同一个 id 就挑中任意一条。
        let (replay_a, _, running_a) = runs
            .attach("same-session")
            .await
            .expect("A 应挂到自己的 run");
        assert!(running_a);
        assert!(
            matches!(&replay_a[..], [ChatEvent::Delta { text }] if text == "A 的内容"),
            "A 的 attach 拿到了 B: {replay_a:?}"
        );
        assert_eq!(
            runs.running().await.len(),
            1,
            "运行列表也只能包含当前 A 的那一条，不能暴露 B"
        );
        assert!(runs.stop("same-session").await, "A 应能停止自己的 run");
        task_a.await.expect_err("A 的占位 task 应被 abort");

        remote.set_token(Some("account-b-token".into()));
        let namespace_b = remote
            .verify_current_identity()
            .await
            .expect("B token 应验证出新主体");
        assert_eq!(namespace_b.user_id(), "user-b");
        let credential_b = remote.credential_snapshot().expect("读取 B 凭据快照");
        let b = RunPrincipal::for_test_with_epoch(
            "deployment",
            "user-b",
            "same-session",
            "account-b-token",
            credential_b.generation(),
            credential_b.principal_epoch(),
        );
        let ticket_b = runs.enqueue_verified(b).await.expect("B 可入队");
        let permit_b = ticket_b.begin_checked().await.expect("B 可起跑");
        let task_b = tokio::spawn(async move {
            let _permit = permit_b;
            std::future::pending::<()>().await;
        });
        ticket_b.run.set_abort(task_b.abort_handle()).await;
        RunSink::new(Arc::clone(&ticket_b.run))
            .send(delta("B 的内容"))
            .await;
        let (replay_b, _, running_b) = runs
            .attach("same-session")
            .await
            .expect("切到 B 后应挂到 B 的 run");
        assert!(running_b);
        assert!(
            matches!(&replay_b[..], [ChatEvent::Delta { text }] if text == "B 的内容"),
            "B 的 attach 拿到了 A: {replay_b:?}"
        );
        assert!(runs.stop("same-session").await, "B 应能停止自己的 run");
        task_b.await.expect_err("B 的占位 task 应被 abort");
        server.abort();
    }

    #[tokio::test]
    async fn a_queued_run_fails_closed_when_the_shared_credential_changes() {
        let remote = Remote::new("http://127.0.0.1:1", Some("account-a-token".into())).unwrap();
        let runs = Runs::new();
        runs.bind_remote(remote.clone()).await;
        let a = RunPrincipal::for_test(
            "deployment",
            "user-a",
            "session",
            "account-a-token",
            remote.current_credential_generation(),
        );
        let ticket = runs.enqueue_verified(a).await.expect("A 可入队");

        remote.set_token(Some("account-b-token".into()));

        assert!(
            matches!(
                ticket.begin_checked().await,
                Err(RunFenceError::CredentialChanged)
            ),
            "A 排队期间切到 B 后，旧 ticket 不能再开始"
        );
    }

    #[tokio::test]
    async fn an_unbound_token_rotation_fails_closed() {
        let remote = Remote::new("http://127.0.0.1:1", Some("account-a-old".into())).unwrap();
        let runs = Runs::new();
        runs.bind_remote(remote.clone()).await;
        let a = RunPrincipal::for_test(
            "deployment",
            "user-a",
            "session",
            "account-a-old",
            remote.current_credential_generation(),
        );
        let ticket = runs.enqueue_verified(a).await.expect("A 可入队");

        remote.set_token(Some("account-a-renewed".into()));

        assert!(
            matches!(
                ticket.begin_checked().await,
                Err(RunFenceError::CredentialChanged)
            ),
            "绕过严格账号验证、清掉主体租约的 token 替换不能被旧票据继承"
        );
    }

    #[tokio::test]
    async fn a_verified_same_account_rotation_can_start_the_queued_ticket() {
        let remote = Remote::new("http://127.0.0.1:1", Some("account-a-old".into())).unwrap();
        let account = PrincipalNamespace::from_verified("deployment", "user-a").unwrap();
        remote.bind_principal(&account).unwrap();
        let runs = Runs::new();
        runs.bind_remote(remote.clone()).await;
        let credential = remote.credential_snapshot().expect("读取 A 凭据快照");
        let a = RunPrincipal::for_test_with_epoch(
            "deployment",
            "user-a",
            "session",
            "account-a-old",
            credential.generation(),
            credential.principal_epoch(),
        );
        let ticket = runs.enqueue_verified(a).await.expect("A 可入队");

        remote
            .set_token_for_principal("account-a-renewed".into(), &account)
            .expect("同账号续期应被接受");

        let _permit = ticket
            .begin_checked()
            .await
            .expect("严格验证过的同账号续期不应误杀排队中的 A 任务");
    }
}

#[cfg(test)]
mod stop_tests {
    use super::*;

    /// **停止要真的把那个 task 掐掉，而不只是标记一下。**
    ///
    /// 起一个永远不结束的 task 当「正在跑的一轮」，停掉它，然后断言：
    /// 它真的不再跑了、闸门放开了（排在后面的能开始）、并且流上收到了终态。
    ///
    /// 从前界面上那个「停止生成」只 cancel 了客户端的订阅 —— 服务端照跑。
    #[tokio::test]
    async fn stopping_actually_kills_the_task_and_frees_the_gate() {
        let runs = Runs::new();
        let ticket = runs.enqueue("s1").await.expect("排得进");
        let permit = ticket.begin().await;
        let run = Arc::clone(&ticket.run);

        // 一个永不结束的 task，持有许可 —— 与真实的一轮同形。
        // 它只能被 abort 结束，所以「它结束了」就等价于「abort 生效了」
        let handle = tokio::spawn(async move {
            let _permit = permit;
            loop {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        run.set_abort(handle.abort_handle()).await;

        let (_, mut rx) = run.attach().await;
        assert!(runs.stop("s1").await, "有在跑的轮次，该报停掉了");

        assert!(
            handle
                .await
                .expect_err("被 abort 的 task 该是 cancelled")
                .is_cancelled(),
            "task 必须真的被掐掉 —— 只标记的话它继续烧 token、继续改文件"
        );
        assert!(
            matches!(rx.recv().await, Ok(ChatEvent::Error { .. })),
            "流上要有终态，否则挂着的客户端会一直转圈"
        );
        assert!(!run.is_running().await, "登记簿里也该是「跑完了」");

        // 闸门放开：排在后面的那一轮能开始
        let next = runs.enqueue("s1").await.expect("排得进");
        let _p = tokio::time::timeout(Duration::from_secs(1), next.begin())
            .await
            .expect("许可跟着被掐的 task 一起释放，下一轮该能开跑");
    }

    /// 没在跑的时候要如实说「没有」，而不是假装停了一个。
    #[tokio::test]
    async fn stopping_nothing_says_so() {
        let runs = Runs::new();
        assert!(!runs.stop("从没跑过").await, "没有这个会话");

        let ticket = runs.enqueue("s1").await.expect("排得进");
        let permit = ticket.begin().await;
        RunSink::new(Arc::clone(&ticket.run))
            .send(ChatEvent::Done {
                persistence: None,
                episode_id: "e1".into(),
                models: Vec::new(),
                attachments: Vec::new(),
            })
            .await;
        drop(permit);
        assert!(
            !runs.stop("s1").await,
            "已经跑完的那一轮不该被报成「刚被你停掉」—— 客户端会据此写一条误导的消息"
        );
    }
}
