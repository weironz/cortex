//! 本地 agent 的 HTTP 面。
//!
//! 与 cortexd **同一套协议**：客户端把 base URL 从远端改成 `127.0.0.1:PORT`
//! 就完事了。只有三条路径本地自己答，其余全部反代（见 [`crate::proxy`]）。

use std::convert::Infallible;
use std::path::PathBuf;
use std::time::Duration;

use crate::computer_principal::PrincipalNamespace;
use crate::confirm::AnswerOutcome;
use axum::{
    Json, Router,
    extract::{Path, Query, Request, State},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{
        IntoResponse, Response, Sse,
        sse::{Event, KeepAlive},
    },
    routing::{any, get, post, put},
};
use cortex_proto::dto::{
    ChatEvent, ChatRequest, ConfirmAck, ConfirmDecision, ConfirmReceipt, PendingConfirmations,
    PendingQuery, SessionPatch,
};
use futures::stream::Stream;
use tokio_stream::StreamExt as _;

use crate::local_import;
use crate::local_mcp;
use crate::local_workspace;
use crate::proxy;
use crate::runs::run_principal::{CredentialSnapshot, RunPrincipal};
use crate::state::LocalState;
use crate::ws_proxy;

/// 路由表。
///
/// # 兜底路由（`fallback`）是这里的关键
///
/// 具名路由之外的一切都进反代。**方向是「默认转发」而不是「默认 404」**——
/// 反过来的话，cortexd 每加一个端点，本地 agent 都要跟着加一行，
/// 忘了就是「装了本地 agent 之后某个功能不见了」，而那是个静默的功能缺失。
pub fn router(state: LocalState) -> Router {
    router_with_computer_trace_root(state, crate::computer_traces::configured_root())
}

/// 路由构造的显式 trace 根目录版本。
///
/// 生产入口只从受控环境或 state 目录取根；测试传临时目录，才能在不修改
/// 进程级环境变量的情况下走过真实路由和路径边界。
pub(crate) fn router_with_computer_trace_root(
    state: LocalState,
    trace_root: Option<PathBuf>,
) -> Router {
    let history_root = trace_root;
    Router::new()
        .route("/health", get(health))
        // controller 经**反向隧道**来拉这台机器的名册状态。见 `agent_state`
        .route("/agents/state", get(agent_state))
        .route("/chat", post(chat))
        .route(
            "/confirmations",
            get(list_confirmations).post(answer_confirmation),
        )
        // 工作区绑定要**拦下来**：那个路径在本机上，而 cortexd 会拿它去
        // canonicalize 服务器的文件系统。见 handler 的注释
        .route("/sessions/{id}", any(patch_session))
        .route("/sessions", get(list_sessions))
        // 搜索的权威在远端（消息全在那张库里），这里只是转发。
        //
        // 写成一条显式路由而不是让它落进 `/sessions/{id}`：axum 的匹配
        // 确实是静态段优先，「search」不会被当成 id —— 但那样一来，
        // 搜索能不能用就取决于一个没人写下来的匹配优先级，而 handler
        // 的名字（`patch_session`）会让读代码的人以为这条路不存在
        .route("/sessions/search", get(search_sessions))
        // 绑定的**权威在这台机器**，所以给它一条自己的路，完全不碰网络。
        // 走 PATCH /sessions 的老路子有两个实测到的坏处，见 local_workspace
        .route("/local/workspaces/{session_id}", put(local_workspace::bind))
        // 默认工作空间根目录：**设备本地设置**，与绑定同一族。
        //
        // 放 agent 侧而不是客户端设置里，因为真正建目录、校验路径的是它 ——
        // 放客户端的话 CLI 走不到同一个设置，而同机只有这一个 agent 进程
        .route(
            "/local/workspace-root",
            get(local_workspace::get_root).put(local_workspace::set_root),
        )
        .route("/local/workspaces", post(local_workspace::create))
        // 桌面端的 access token 每 15 分钟轮换一次，而这个进程的出站凭据
        // 原本烧在启动参数里 —— 见 `set_credential` 的文档
        .route("/local/credential", put(set_credential))
        // 远程接入的开关。**入站凭据那一档**，接入钥匙够不到它 ——
        // 够得到的话，接进来的一方就能自己给自己续命。见 `attach_allows`
        .route("/local/attach", get(attach_state).put(set_attach))
        // 「新建会话时没选工作区」那一档：按日期时间开一个文件夹并绑上。
        // 为什么由客户端来要而不是 agent 自己看着办，见 handler
        .route(
            "/local/workspaces/{session_id}/auto",
            post(local_workspace::auto_bind),
        )
        // 导入的文件在**这台机器**上，97MB 的字节一次都不该过网络。
        // preview 只读、run 是 SSE，见 crate::local_import
        .route("/local/import/preview", post(local_import::preview))
        .route("/local/import/run", post(local_import::run))
        // MCP server 也是**设备本地**的：配置文件在这台机器上，子进程也在
        // 这台机器上跑。cortexd 那侧两样都没有，所以 Web 端调到的是 404，
        // 而客户端按「这个后端没有本机 MCP」处理 —— 与 workspace-root 同路数
        .route("/local/mcp", get(local_mcp::list))
        .route(
            "/local/mcp/servers/{name}",
            put(local_mcp::upsert).delete(local_mcp::remove),
        )
        .route("/local/mcp/reload", post(local_mcp::reload))
        // trace 文件在这台机器上。session id 只用于过滤，不参与路径拼接。
        .route(
            "/local/computer-traces/{session_id}",
            get({
                let history_root = history_root.clone();
                move |State(st): State<LocalState>,
                      Path(session_id): Path<String>,
                      Query(query): Query<crate::computer_traces::TraceQuery>| {
                    let history_root = history_root.clone();
                    async move {
                        if let Some(response) =
                            crate::computer_traces::validate_session_id(&session_id)
                        {
                            return response;
                        }
                        let principal = match st
                            .remote
                            .verify_current_existing_session_principal_bound(&session_id)
                            .await
                        {
                            Ok(principal) => principal,
                            Err(error) => {
                                tracing::warn!(
                                    error = %error,
                                    session = %session_id,
                                    "Computer Use trace 读取被严格主体检查拒绝"
                                );
                                return computer_trace_principal_error(error);
                            }
                        };
                        let Ok(namespace) = principal.verified_namespace().cloned() else {
                            return computer_trace_principal_error(
                                cortex_core::CortexError::Unauthorized(
                                    "当前运行没有可读取本机 trace 的账号主体".into(),
                                ),
                            );
                        };
                        let trace_session_id = session_id.clone();
                        let response = crate::computer_traces::history_base(
                            history_root,
                            namespace.clone(),
                            session_id,
                            query.include_denials,
                        )
                        .await;
                        match st.remote.with_bound_principal(
                            &namespace,
                            principal.credential().principal_epoch(),
                            || (),
                        ) {
                            Ok(()) => response,
                            Err(error) => {
                                tracing::warn!(
                                    session = %trace_session_id,
                                    %error,
                                    "Computer Use trace 读取期间账号已切换，拒绝返回旧主体结果"
                                );
                                computer_trace_principal_error(error)
                            }
                        }
                    }
                }
            }),
        )
        // 解析与落盘刻意分成两条：加一台 server = 在这台机器上跑任意进程，
        // 中间必须有一屏让用户看到那条命令行原文。见 local_mcp::parse
        .route("/local/mcp/parse", post(local_mcp::parse))
        .route("/local/mcp/registry", get(local_mcp::registry))
        // 正在跑的轮次。**不带 `/local` 前缀**：容器里的这个进程也要答它，
        // 而那一侧对外的名字是 `/sandbox/runs/...`（agentd 转进来）——
        // 两处指的是同一件事，路径前缀由各自的宿主决定
        .route("/runs", get(list_runs))
        .route("/runs/{session_id}", get(attach_run).delete(stop_run))
        // 交互终端（右栏「终端」页签）。**设备本地能力**：shell 起在这台
        // 机器上。认证走完整那把（桌面端的 dart:io WS 能带 Authorization
        // 头），远程接入那把够不到 —— 见 attach_allows 与 crate::terminal
        .route("/local/terminal/{session_id}", get(crate::terminal::ws))
        // WebSocket 升级走不了普通反代（那条路把 `upgrade` 头当逐跳首部剥了）。
        // 见 [`crate::ws_proxy`]
        .route("/ws", get(ws_proxy::handler))
        .merge(computer_recovery_routes())
        .fallback(any(proxy::forward))
        .layer(middleware::from_fn_with_state(state.clone(), require_auth))
        // **在认证外面**：不认证的那种形态（`CORTEX_AUTH=disabled` 的本机
        // 开发）恰恰是最需要它的，而 `/health` 也在认证豁免名单里
        .layer(middleware::from_fn_with_state(
            state.clone(),
            deny_browser_origin,
        ))
        .with_state(state)
}

fn computer_recovery_routes() -> Router<LocalState> {
    #[cfg(windows)]
    {
        crate::computer_recovery::router()
    }
    #[cfg(not(windows))]
    {
        Router::new()
    }
}

fn computer_trace_principal_error(error: cortex_core::CortexError) -> Response {
    let (status, message) = match error {
        cortex_core::CortexError::Unauthorized(_) => (
            StatusCode::UNAUTHORIZED,
            "无法证明当前账号拥有这个 Computer Use trace",
        ),
        cortex_core::CortexError::Invalid(_) => {
            (StatusCode::BAD_REQUEST, "Computer Use trace 请求主体不合法")
        }
        cortex_core::CortexError::NotFound { .. } => (
            StatusCode::NOT_FOUND,
            "找不到这个 Computer Use trace 对应的会话",
        ),
        cortex_core::CortexError::Unavailable(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            "暂时无法验证 Computer Use trace 的账号主体",
        ),
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Computer Use trace 账号检查失败",
        ),
    };
    let mut response = (
        status,
        Json(cortex_proto::dto::ErrorBody::deterministic(message)),
    )
        .into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    response
}

/// 带 `Origin` 的请求一律拒 —— **只在本机形态上**。
///
/// # 防的是 DNS rebinding
///
/// 这个进程绑 `127.0.0.1`、能跑 shell，而且本机开发形态下可能**根本不认证**。
/// 攻击者让自己域名的 A 记录指向 `127.0.0.1`，用户浏览器上那个页面就能
/// 同源地打进来 —— 端口是内核随机分的，但一个页面几秒钟就能把几万个端口
/// 扫完，而「随机端口」从来不是一道认证。
///
/// 判据用 `Origin` 而不是 `Host`：浏览器**一定**会带 `Origin`
/// （跨源请求、以及任何非 GET/HEAD 的请求都带），而且它是浏览器自己填的、
/// 页面脚本改不了。我们真正的客户端 —— 桌面端（`dart:io`）、CLI（reqwest）、
/// `--attach` 进来的那些 —— 一个都不带。
///
/// # 为什么容器里不能拒
///
/// **这一条是实测出来的，不是设计出来的：** 沙箱里的这个进程前面站着 agentd，
/// 而 `sandbox_proxy::is_credential` / `is_hop_by_hop` 都不剥 `Origin`，
/// 于是浏览器那个 `Origin: https://<部署域名>` 会被原样带进来。
/// 而 Web 端打 `/chat` 是 POST —— **同源 POST 照样带 Origin**。
/// 一刀切拒的话，整条云端会话路当场 403，而单测里全绿（测试不带这个头）。
///
/// 容器里也不需要它：那个监听口不在用户的 loopback 上，够得着它的只有 agentd，
/// 而 agentd 自己有认证。
async fn deny_browser_origin(State(st): State<LocalState>, req: Request, next: Next) -> Response {
    if st.engine.exec_env == cortex_agent::ExecEnvironment::LocalMachine
        && req.headers().contains_key(header::ORIGIN)
    {
        // 403 而不是 401：换一把凭据也没用，这条路本身就不对。
        // 说清「浏览器该去打部署入口」—— 万一哪天真有人这么连，
        // 他要的是下一步怎么做，不是一个空白的拒绝
        return (
            StatusCode::FORBIDDEN,
            "本机 agent 不接受浏览器直连（防 DNS rebinding）。请打部署入口地址",
        )
            .into_response();
    }
    next.run(req).await
}

/// 入站认证：要求出示**启动时**那把 token。
///
/// 本地 agent 本来就持有它去调 cortexd，所以不引入第二个秘密。
///
/// # 它与出站那把从此会分开
///
/// 出站凭据可以热替换（见 [`set_credential`]）—— 桌面端的 access token
/// 每 15 分钟轮换一次。入站这把**刻意钉死在启动时那个值**：它回答的是
/// 「你是不是拉起我的那个桌面端」，与用户会话什么时候续期无关。跟着换的
/// 后果是每次轮换都有一个「客户端已用新的、这个进程还只认旧的」的窗口。
///
/// # 为什么绑在 loopback 上也要认证
///
/// 它能跑 shell。同机上任意一个进程（浏览器里的一段脚本、另一个用户的
/// 会话、一个装错的开发工具）都够得着 `127.0.0.1`，而「本机 = 可信」
/// 在多用户机器与容器上都不成立。
///
/// `/health` 例外，理由与 cortexd 一致：它的消费者是探针，配不了凭据。
///
/// # `/ws` 的例外不一样，它是**转交**而不是豁免
///
/// WebSocket 握手只能把凭据放进查询串（`?ticket=`）：跨平台的
/// `WebSocketChannel.connect` 没有 headers 参数，浏览器则是根本不允许
/// 给握手加请求头。而那张票是**远端**签发的，本地 agent 手里没有那本簿子。
///
/// 所以带票的 `/ws` 在这里放行，由远端验票。这不构成豁免的关键在
/// [`crate::ws_proxy::connect_upstream`]：**本地 agent 不给它补凭据**，
/// 票是假的就在远端那里 401。
///
/// 一张票都不带则照样拦下 —— 那必然不是真客户端，没必要为它跟远端建一条
/// 注定失败的连接。
async fn require_auth(State(st): State<LocalState>, mut req: Request, next: Next) -> Response {
    if req.uri().path() == "/health" {
        return next.run(req).await;
    }
    let Some(expected) = st.inbound_token.as_deref() else {
        if st.remote.local_authority().is_some() {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        return next.run(req).await;
    };
    let bearer = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    // 入站那把：全套权限（换凭据、绑目录、改 MCP……）
    let full = bearer.is_some_and(|t| bytes_eq(t.as_bytes(), expected.as_bytes()));
    // 远程接入那把：**只在接入面上有效**。见 `attach_allows`
    let attach = if attach_allows(req.method(), req.uri().path()) {
        bearer.and_then(|key| st.attach.admit(key))
    } else {
        None
    };
    let ok = full
        || attach.is_some()
        || (req.uri().path() == "/ws" && carries_ticket(req.uri().query()));
    if ok {
        if full && let Some(authority) = st.remote.local_authority() {
            let caller = match authority.authenticate(bearer.expect("完整入站校验已通过"))
            {
                Ok(caller) => caller,
                Err(error) => return cortex_error_response(error),
            };
            req.extensions_mut().insert(caller.clone());
            return crate::local_owner::with_caller(caller, next.run(req)).await;
        }
        if let Some(admission) = attach
            && let Some(authority) = st.remote.local_authority()
        {
            // 只在上面允许的接入端点传递本次准入，不把 attach key 当成本机控制 key。
            let caller = match authority.attach_caller(admission) {
                Ok(caller) => caller,
                Err(error) => return cortex_error_response(error),
            };
            req.extensions_mut().insert(caller.clone());
            return crate::local_owner::with_caller(caller, next.run(req)).await;
        }
        next.run(req).await
    } else {
        // ── 这个头是给客户端分辨「谁拒的」用的，**不能省** ──
        //
        // 客户端收到 401 时面对两种完全不同的处境：**这里**拒的（入站凭据
        // 错位 —— 重启 agent 能治）；**远端**经反代转回来的（用户凭据在
        // 服务端已失效 —— 重启 agent 永远治不了）。此前客户端分不出来，
        // 「agent 在跑就重启 agent」把远端 401 也当成了本机错位 ——
        // 2026-08-21 实测后果：凭据在服务端死掉之后，confirmations 的
        // 1 秒轮询每次 401 都触发一次重启，**agent 被杀了 639+ 次**，
        // 用户看到的是「总是连不上 agent、看不到会话」。
        //
        // 反代回来的响应不会带这个头（远端没有理由自称 local-agent），
        // 所以「带 = 我拒的，不带 = 别人拒的」成立。
        (
            StatusCode::UNAUTHORIZED,
            [("x-cortex-denied-by", "local-agent")],
            "缺少或无效的凭据",
        )
            .into_response()
    }
}

/// `GET /agents/state` —— 「我是谁、我手上有哪些会话的绑定」。
///
/// # 为什么要有这条路，而不是继续只靠出站心跳
///
/// 心跳是这台机器**主动打出去**的 HTTP（每 30 秒一条），带的是同样两样东西。
/// 它有一个躲不掉的失败模式：**用户凭据每 15 分钟轮换**，而心跳用的正是它 ——
/// 一旦它短暂失效（服务端发版、轮换的缝），心跳连着 401，名册里这台机器
/// 在 90 秒后过期，于是**隧道好端端连着，会话却被判成「没有任何在线的
/// agent 持有它」**。
///
/// 经隧道拉就没有这个问题：那条连接自己就是「这台机器在线」的证据，
/// 而它认的是接入钥匙，不是每 15 分钟换一次的用户凭据。
///
/// 出站心跳**留着**：没有隧道的部署（灰度期的老 worker、只走直拨的内网）
/// 仍然靠它。两条路都写进名册的同一张表，后到的覆盖先到的。
async fn agent_state(State(st): State<LocalState>) -> Response {
    let state = match verified_agent_roster(&st).await {
        Ok(state) => state,
        Err(error) => {
            tracing::warn!(
                error = %error,
                "严格账号验证失败，拒绝返回本机 agent 名册"
            );
            return agent_roster_error_response(error);
        }
    };

    let mut response = Json(cortex_proto::presence::AgentState {
        machine_hint: crate::state::hostname_or_fallback(),
        sessions: state.sessions().to_vec(),
    })
    .into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    response
}

/// 一份已经和当前严格验证主体绑定的本机名册。
///
/// `sessions` 只从复合主体 key 中筛选，不再经过只接收裸 session id 的
/// 旧接口。凭据快照用于心跳发送时固定 token，避免验证的是 A、发送却读到
/// 刚切过去的 B。
#[derive(Clone, Debug)]
pub(crate) struct VerifiedAgentRoster {
    credential: CredentialSnapshot,
    sessions: Vec<String>,
}

impl VerifiedAgentRoster {
    pub(crate) fn credential(&self) -> &CredentialSnapshot {
        &self.credential
    }

    pub(crate) fn sessions(&self) -> &[String] {
        &self.sessions
    }
}

/// 严格验证当前账号，并生成只属于它的本机绑定名册。
///
/// 这张名册既供隧道 controller 拉取，也供出站心跳使用。返回前必须再次核对
/// 凭据代际；验证期间发生 A→B 切换时，即使远端已经回了 A，也不能把这份
/// A 名册交给当前调用方。旧版裸 `bound_sessions()` 和 `bound_scoped_sessions()`
/// 都没有这个原子边界，因此这里不经过它们。
pub(crate) async fn verified_agent_roster(
    st: &LocalState,
) -> cortex_core::Result<VerifiedAgentRoster> {
    let (namespace, credential) = st.remote.verify_current_namespace_snapshot().await?;

    let sessions =
        bound_session_ids_for_namespace(st.engine.workspaces.bound_scoped_sessions(), &namespace);
    ensure_roster_credential_unchanged(st, &credential)?;

    Ok(VerifiedAgentRoster {
        credential,
        sessions,
    })
}

fn bound_session_ids_for_namespace(
    mut bindings: Vec<crate::workspaces::principal_key::SessionPrincipalKey>,
    namespace: &PrincipalNamespace,
) -> Vec<String> {
    bindings.retain(|binding| {
        binding.deployment_id() == Some(namespace.deployment_id())
            && binding.user_id() == Some(namespace.user_id())
    });
    let mut sessions: Vec<_> = bindings
        .into_iter()
        .map(|binding| binding.session_id().to_owned())
        .collect();
    sessions.sort_unstable();
    sessions.dedup();
    sessions
}

fn ensure_roster_credential_unchanged(
    st: &LocalState,
    credential: &CredentialSnapshot,
) -> cortex_core::Result<()> {
    if st.remote.current_credential_generation() != credential.generation() {
        return Err(cortex_core::CortexError::Unauthorized(
            "本机 agent 名册验证期间账号凭据已切换，请重试".into(),
        ));
    }
    Ok(())
}

fn agent_roster_error_response(error: cortex_core::CortexError) -> Response {
    let status =
        StatusCode::from_u16(error.http_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut response = (
        status,
        Json(serde_json::json!({
            "error": "无法验证当前账号，本机 agent 名册已关闭"
        })),
    )
        .into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    response
}

/// 远程接入那把钥匙够得到哪些路由。**白名单 + 默认拒绝。**
///
/// # 为什么是白名单
///
/// 与沙箱那侧的 `delegated_token::allows` 同一个论证：黑名单漏掉一条新路由 =
/// 云端悄悄多了一样能力（静默、危险）；白名单漏掉一条 = 远程接入少一样能力
/// （响亮、当场可见）。**失败方向不同，选会往安全那边倒的那个。**
///
/// # 名单外面那些为什么必须在外面
///
/// `PUT /local/credential` 能换掉这个 agent 的出站身份；
/// `/local/workspaces/*` 能把 agent 指向这台机器上任意一个目录；
/// `/local/mcp/*` 能改它连哪些外部 server。这三样都是「机器主人」的权限，
/// 而远程接入的授权只到「继续这段对话」——**开放远程接入不等于交出机器**。
///
/// `/sessions*` 也不在名单里：那几条是本地 agent 反手去问远端的，云端自己
/// 就有，绕一圈毫无意义。
fn attach_allows(method: &axum::http::Method, path: &str) -> bool {
    use axum::http::Method;
    match (method, path) {
        (&Method::GET, "/health") => true,
        // controller 拉名册状态。只读、只回机器名与绑定的会话 id ——
        // 那两样它经心跳本来就拿得到，这条只是换了个方向
        (&Method::GET, "/agents/state") => true,
        (&Method::POST, "/chat") => true,
        // 断线重连要能接回正在跑的那一轮
        (&Method::GET, p) if p.starts_with("/runs") => true,
        // 停得掉。不放行的话，远程接入的人能看着 agent 在自己机器上跑，
        // 却按不下那个停止按钮 —— 而它跑的是**他的**文件
        (&Method::DELETE, p) if p.starts_with("/runs/") => true,
        // 工具确认：不放行的话，一个需要确认的工具会把远程那一轮永久挂住
        (&Method::POST, "/confirmations") => true,
        // 补拉待确认列表。重放缓冲**刻意不存** Confirm 事件（一次性凭据，
        // 重放会弹一个点了就 404 的框，见 runs.rs），所以断线重连后客户端
        // 只能现拉 —— 不放行的话，web 端重挂桌面会话时确认框永远补不回来，
        // 那一轮看起来就是「挂住了」。只读，不消费任何凭据
        (&Method::GET, "/confirmations") => true,
        _ => false,
    }
}

/// `PUT /local/credential` —— 换一把出站凭据，不重启这个进程。
///
/// # 为什么需要它
///
/// 桌面端手里的 access token 只活 15 分钟。凭据烧在启动参数里的时候，
/// 换它的唯一办法是**重启整个 agent**，代价是每 15 分钟一次：跑着的
/// 轮次被拦腰砍断、监听端口换一个、旧进程咽气前用一把已经退位的凭据
/// 答 401 —— 而客户端把那个 401 读成「你的登录失效了」，把刚续过期的
/// 用户踢回登录页。
///
/// # 为什么换的只是**出站**那一把
///
/// 入站认证（[`require_auth`] 比对的 `inbound_token`）**刻意不跟着换**：
/// 客户端换凭据是同步的、推送是异步的，两边一起换必然有一个窗口——
/// 客户端已经在用新的、这个进程还只认旧的，于是每次轮换都稳定地 401
/// 一次。入站那把的职责只是「证明你是拉起我的那个桌面端」，它没有
/// 跟着用户会话轮换的理由，钉死一整个 agent 生命周期反而更准。
///
/// 谁能调它：能出示当前入站凭据的人 —— 也就是本来就能让这个 agent
/// 执行命令的那一个。不新增任何暴露面。
async fn set_credential(
    State(st): State<LocalState>,
    Json(body): Json<CredentialUpdate>,
) -> Result<StatusCode, StatusCode> {
    let Some(token) = body.token.filter(|token| !token.trim().is_empty()) else {
        // 登出/撤掉凭据时不能继续沿用旧账号绑定；正在跑的任务会收到代际
        // 变化并失败关闭。
        if let Some(principal) = st.remote.current_principal() {
            st.engine.confirms.revoke_principal(&principal);
        }
        st.remote.set_token(None);
        return Ok(StatusCode::NO_CONTENT);
    };
    let verified = st
        .remote
        .verify_identity_token(token)
        .await
        .map_err(|error| {
            tracing::warn!(error = %error, "新 access token 未通过严格账号验证，保留原凭据");
            match error {
                cortex_core::CortexError::Unauthorized(_) => StatusCode::UNAUTHORIZED,
                cortex_core::CortexError::Unavailable(_) => StatusCode::BAD_GATEWAY,
                cortex_core::CortexError::Invalid(_) => StatusCode::BAD_REQUEST,
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            }
        })?;
    st.remote
        .commit_verified_identity_token(verified)
        .map_err(|error| {
            tracing::warn!(error = %error, "拒绝提交迟到的凭据验证结果");
            StatusCode::CONFLICT
        })?;
    st.remote
        .remember_current_account()
        .await
        .map_err(|error| {
            tracing::warn!(error = %error, "凭据已更新，但可信离线绑定未保存");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    // 不回声任何凭据内容：这条响应会进代理日志
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /local/attach` —— 现在开着没有。
///
/// **不回钥匙**，只回一个布尔：钥匙是给云端名册的，不是给界面的
/// （与 `AgentPresenceDto` 只回一个布尔同一条纪律）。界面要显示的就是
/// 开关的位置，多给一个字符串只会多一个可能泄露的地方。
async fn attach_state(State(st): State<LocalState>) -> Json<AttachState> {
    Json(AttachState::of(&st))
}

/// `PUT /local/attach` —— 拨动远程接入，**不重启这个进程**。
///
/// # 为什么必须是热的
///
/// 重启换来的代价这个仓库已经付过一次（见 `Remote::set_token`）：跑着的
/// 轮次被拦腰砍断、监听端口换一个、旧进程用退位的凭据答 401 把用户踢回
/// 登录页。一次拨开关不该有这些。
///
/// # 谁能调它
///
/// 能出示**入站凭据**的人 —— 也就是拉起这个 agent 的那个桌面端。
/// 接入钥匙够不到（`attach_allows` 里没有这条），否则接进来的一方
/// 就能自己保证自己接得进来，而机器主人关不掉。
///
/// # 关掉是当场生效的
///
/// 钥匙立刻作废（此后经隧道来的请求 401）、在飞的那条隧道当场断开
/// （见 [`crate::tunnel`]）、下一拍心跳不再带 offer。三处都要，
/// 少一处就是一个假开关。
async fn set_attach(
    State(st): State<LocalState>,
    Json(body): Json<AttachUpdate>,
) -> Json<AttachState> {
    if body.enabled {
        st.attach.turn_on();
        tracing::info!("远程接入已打开 —— 云端可经模型在这台机器上执行命令");
    } else {
        st.attach.turn_off();
        tracing::info!("远程接入已关闭");
    }
    Json(AttachState::of(&st))
}

#[derive(serde::Serialize)]
struct AttachState {
    enabled: bool,
    /// 这台机器叫什么 —— **只为让界面上那张卡片认得出自己**。
    ///
    /// 「我的机器」那一页同时画着这张卡片和整张在线名册，而名册里也有这一台。
    /// 不报名字的话，卡片写「这台机器」、名册里写「WILLOPTPC」，用户看不出
    /// 它们是同一台（实机上看了一眼才发现的）。
    ///
    /// ⚠️ **不拿它去认名册里的哪一行。** `machine_hint` 是提示不是身份
    /// （见 `cortex_proto::presence` 模块头）—— 两台机器重名时那种「标记
    /// 出是哪一行」的做法会指错，而它指错的时候没有任何征兆。
    /// 这里只把名字印在卡片上，由人自己对上。
    machine_hint: String,
}

impl AttachState {
    fn of(st: &LocalState) -> Self {
        Self {
            enabled: st.attach.is_on(),
            machine_hint: crate::state::hostname_or_fallback(),
        }
    }
}

#[derive(serde::Deserialize)]
struct AttachUpdate {
    enabled: bool,
}

#[derive(serde::Deserialize)]
struct CredentialUpdate {
    /// 新的出站凭据。`null` 或空串 = 清掉（登出后仍在跑的那一小段）。
    #[serde(default)]
    token: Option<String>,
}

/// 查询串里有没有 `ticket=`。**只看有没有，不看内容** —— 内容归远端管。
///
/// 逐参数比对而不是 `query.contains("ticket=")`：后者会被
/// `?myticket=x` 与 `?x=ticket=y` 骗过去。
fn carries_ticket(query: Option<&str>) -> bool {
    query.is_some_and(|q| {
        q.split('&').any(|kv| {
            kv.split_once('=')
                .is_some_and(|(k, v)| k == "ticket" && !v.is_empty())
        })
    })
}

/// 定长时间比较。
///
/// 朴素的 `==` 在第一个不同的字节处就返回，逐字节的耗时差异理论上可被
/// 用来一位一位地把 token 试出来。本机 loopback 上噪声极大、实际不可行，
/// 但这是一行代码的事，而「实际不可行」是个会随环境变化的判断。
pub(crate) fn bytes_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// 本地这个进程的状态。
///
/// **不转发给远端** —— 那样报的是远端的状态，而客户端问的是
/// 「我连着的这个东西还好吗」。`server` 一节说的才是远端。
///
/// 这一节从前叫 `memory`（那时远端就是记忆服务）。2026-08-17 记忆整条拆掉
/// 之后它改成了 `server`，而**改名时漏了两处断言**：`local_agent_test.dart`
/// 与部署流水线各拿旧名字判了一次。前者只在有编好的二进制的开发机上跑
/// （CI 上那条用例自己跳过），所以它红了一版都没人看见。
async fn health(State(st): State<LocalState>) -> Json<cortex_proto::dto::Health> {
    let local_desktop = st.engine.exec_env == cortex_agent::ExecEnvironment::LocalMachine;
    let (reachable, (cua_configured, cua_actions, browser_ready), write_readiness) =
        health_probes(st.remote.is_reachable(), local_desktop).await;
    let computer_capabilities =
        declared_computer_capabilities(cua_configured, cua_actions, browser_ready, write_readiness);
    let computer_available = computer_capabilities.is_some();
    Json(cortex_proto::dto::Health {
        status: "ok".into(),
        version: cortex_core::VERSION.into(),
        commit: Some(cortex_core::BUILD_SHA.into()),
        role: "local-agent".into(),
        // 协议握手只在启动那一刻做过一次。之后远端可能被升级到一个
        // 不再支持本端的版本 —— 那时**不该**把这个进程杀掉（用户正聊到一半），
        // 但要能看出来。这两个数字就是排查时的第一现场
        // 「我在直连还是代理」的唯一观测点 —— 见 DTO 字段上的注释
        llm: Some(
            if st.engine.llm.provider_id() == crate::llm::PROXY_PROVIDER_ID {
                format!("proxy:{}", st.remote.base())
            } else {
                format!(
                    "direct:{}/{}",
                    st.engine.llm.provider_id(),
                    st.engine.llm.model().model_name
                )
            },
        ),
        protocol: cortex_proto::PROTOCOL_VERSION,
        min_peer_protocol: cortex_proto::MIN_PEER_PROTOCOL,
        // 本地 agent 没有数据库、没有对象存储、不管认证形态
        database: None,
        blob_backend: None,
        auth: None,
        embedding: None,
        // 这一行是「这个进程到底受什么保护」的**唯一观测点**，容器化之后
        // 尤其如此：landlock 在容器里是否可用（Docker ≥23.0 的默认 seccomp
        // 放行了它，但内核未必编了）只有跑起来才知道，而知道的方式就是这里。
        // 所以 attended 必须跟着真实执行环境走，不能恒为 Yes —— 容器里没有
        // 「用户当场批准」这回事，印出来就是假话。
        sandbox: Some(cortex_agent::status_line_for(
            if st.engine.exec_env == cortex_agent::ExecEnvironment::LocalMachine {
                cortex_agent::Attended::Yes
            } else {
                cortex_agent::Attended::No
            },
        )),
        server: Some(cortex_proto::dto::ServerHealth {
            remote: st.remote.base().to_string(),
            reachable,
            backlog: st.outbox.backlog(),
        }),
        // **照实报，别乐观。** 界面据此决定摆不摆那个开关，而摆一个打开也
        // 没用的开关比没有它更糟。两个条件缺一不可：这个构建编进了那一组
        //（Linux 上没有），以及跑在桌面端（容器里没有屏幕）
        computer_use: Some(computer_available),
        // 逐项报真实能力。Cua C1 只允许窗口枚举与观察，写操作仍为 false。
        // legacy xcap/enigo 写路径尚未经过统一 Gateway，因此不进入生产能力表。
        computer_capabilities,
    })
}

pub(crate) async fn health_probes(
    remote: impl std::future::Future<Output = bool>,
    local_desktop: bool,
) -> (
    bool,
    (bool, bool, bool),
    cortex_proto::dto::ComputerWriteReadiness,
) {
    tokio::join!(
        remote,
        computer_surface(local_desktop),
        computer_write_readiness(local_desktop)
    )
}

fn declared_computer_capabilities(
    cua_configured: bool,
    cua_actions: bool,
    browser_ready: bool,
    write_readiness: cortex_proto::dto::ComputerWriteReadiness,
) -> Option<cortex_proto::dto::ComputerCapabilities> {
    (cua_configured || browser_ready).then_some(cortex_proto::dto::ComputerCapabilities {
        list_apps: false,
        list_windows: cua_configured,
        observe: cua_configured || browser_ready,
        accessibility_only: cua_configured || browser_ready,
        act: (cua_actions || browser_ready) && write_readiness.is_ready(),
        browser: browser_ready && write_readiness.is_ready(),
        background_input: cua_actions && write_readiness.is_ready(),
        // 桌面路径现在直接读取 Windows UIA `IsPassword`；浏览器快照也会做
        // DOM type/autocomplete/label 的正向与保守联合判断。
        secure_input_detection: cua_configured || browser_ready,
        write_readiness: Some(write_readiness),
    })
}

pub(crate) async fn computer_write_readiness(
    local_desktop: bool,
) -> cortex_proto::dto::ComputerWriteReadiness {
    if !local_desktop {
        return cortex_proto::dto::ComputerWriteReadiness::Unsupported;
    }
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    {
        crate::computer_ledger::readiness().await
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        cortex_proto::dto::ComputerWriteReadiness::Unsupported
    }
}

/// 目录只在一轮开始时构造，不能让正常的冷盘检查被 health 的短等待截成
/// 整轮不可输入。等待仍复用同一探针，且与驱动准备并行；输入时另取 Permit。
pub(crate) async fn computer_catalog_write_readiness(
    local_desktop: bool,
) -> cortex_proto::dto::ComputerWriteReadiness {
    use cortex_proto::dto::ComputerWriteReadiness;
    if !local_desktop {
        return ComputerWriteReadiness::Unsupported;
    }
    tokio::time::timeout(std::time::Duration::from_millis(500), async {
        loop {
            let status = computer_write_readiness(local_desktop).await;
            if status != ComputerWriteReadiness::ProbeUnavailable {
                return status;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or(ComputerWriteReadiness::ProbeUnavailable)
}

#[cfg(test)]
tokio::task_local! {pub(crate) static TEST_COMPUTER_SURFACE:(bool,bool,bool);}
async fn computer_surface(local_desktop: bool) -> (bool, bool, bool) {
    #[cfg(test)]
    if let Ok(surface) = TEST_COMPUTER_SURFACE.try_with(|value| *value) {
        return surface;
    }
    if !local_desktop {
        return (false, false, false);
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        (false, false, false)
    }
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    {
        // 已有的 Cua status 探针也包含签名/文件 IO；放在阻塞线程的独立 runtime，
        // health 所在线程只等待结果。这里不增加任何 driver 探测种类。
        static SURFACE: std::sync::OnceLock<
            std::sync::Arc<crate::read_only_probe::ReadOnlyProbe<(bool, bool, bool)>>,
        > = std::sync::OnceLock::new();
        SURFACE
            .get_or_init(|| std::sync::Arc::new(crate::read_only_probe::ReadOnlyProbe::new()))
            .read(|| {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(_) => return (false, false, false),
                };
                runtime.block_on(async {
                    let configured = crate::computer_cua::runtime_ready().await
                        && crate::computer_cua::configured();
                    (
                        configured,
                        configured && crate::computer_cua::actions_enabled(),
                        crate::computer_browser::runtime_ready(),
                    )
                })
            })
            .await
            .unwrap_or_default()
    }
}

/// 流式对话。**循环与工具跑在本机。**
/// 一轮对话。**先决定它该在哪儿跑。**
///
/// # 判据是「这台机器有没有这个会话的绑定」
///
/// 绑定存在 `workspaces.json`，天然只在那一台机器上 —— 于是它同时回答了
/// 两件事：这个会话钉在本机吗、钉的是不是**这一台**。用一个设备 id 反而更弱：
/// id 在重装 / 克隆之后会骗人，而绑定不会。
///
/// 容器里 `--default-workspace=/workspace` 让 `get()` 恒为 `Some`，
/// 所以沙箱里这条判断恒真、永远本地跑 —— 那正是对的：它就是执行现场。
///
/// # 没绑定就转发给 cortexd，而不是本地跑一个封闭沙箱
///
/// 这是这次改动的全部意义。上一版在这里走 `Turn::sealed()`：一个文件工具
/// 都没有，而且**不报错**。于是在 Web 端写了文件的会话，换到桌面端接着聊，
/// agent 说「我没有文件工具」——用户看到的是它突然变笨了。
///
/// 现在这种会话的执行现场在云端，就把这一轮**送回云端**：同一个会话始终
/// 只有一个文件系统。代价是桌面端一次纯聊天也要过一趟网络 —— 那是这条
/// 不变式的价格，而它换掉的是一整类「同一个会话在两端各跑各的」。
async fn chat(State(st): State<LocalState>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let bytes = match axum::body::to_bytes(body, MAX_CHAT_BODY).await {
        Ok(b) => b,
        Err(e) => return bad_request(format!("读请求体失败：{e}")),
    };
    let parsed: ChatRequest = match serde_json::from_slice(&bytes) {
        Ok(r) => r,
        Err(e) => return bad_request(format!("请求体不是合法的 ChatRequest：{e}")),
    };

    // 离线形态（`--llm-route=direct`，key 在本地）**不转发**。
    //
    // 那时 cortexd 压根不参与这一轮，转发必然失败 —— 把一个确定的失败做成
    // 一次超时是纯粹的浪费。本地跑（未绑定就是封闭沙箱、没有文件工具）是
    // 离线唯一能给的东西，而用户是**显式**选进这个模式的：他已经接受了
    // 「这段时间不会有记忆」，「也够不到云端工作区」是同一个代价，
    // 由界面上那条常驻横幅统一说明，不逐轮重复。
    let verified_principal = if st.engine.exec_env == cortex_agent::ExecEnvironment::LocalMachine {
        let result = st
            .remote
            .principal_for_chat(&parsed.session_id, parsed.computer_use)
            .await;
        match result {
            Ok(principal) => Some(principal),
            Err(error) => return cortex_error_response(error),
        }
    } else {
        None
    };
    let has_local_workspace = verified_principal.as_ref().is_some_and(|principal| {
        principal
            .session_key()
            .ok()
            .and_then(|key| st.engine.workspaces.get_scoped(&key))
            .is_some()
    });
    if let Some(ref principal) = verified_principal
        && !principal.key().is_local()
        && !st.standalone_llm
        && !has_local_workspace
    {
        // 这个会话不在这台机器上。把原样的请求送回**部署入口** —— 那边知道
        // 该进哪个沙箱（或者告诉我们这个会话钉在别处）。
        //
        // ⚠️ 「那边」是**边缘**（dev 的 nginx / prod 的 traefik），不是记忆服务。
        // 拆成 cortexd + agentd 之后 `/chat` 归 agentd，而只有边缘知道这件事。
        let mut fwd = Request::from_parts(parts, axum::body::Body::from(bytes));
        *fwd.uri_mut() = "/chat".parse().expect("常量路径可解析");
        let resp = proxy::forward_for_principal(State(st.clone()), fwd, principal.clone()).await;

        // ── 404 = 数据源指错了地方，不是「会话不存在」──
        //
        // 真机上撞到过一次，症状极难归因：在浏览器里聊过的会话，切到桌面端
        // 一发消息就失败，界面只有一句「POST /chat 失败」，本地 agent 的日志
        // 里**一行都没有**（请求根本没进 handler，是转发出去之后回来的）。
        //
        // 原因是数据源填成了记忆服务本身（`http://…:8080`）。它拆分前确实
        // 提供 `/chat`，拆分后不再提供，于是回一个**空 body 的 404** ——
        // 一个不含任何线索的状态码，原样透给客户端就成了那句没用的提示。
        //
        // 这里把它翻译成人话。判据只用状态码：body 是空的，没有别的可依据；
        // 而 `/chat` 这条路上，404 除了「对端没有这条路由」没有第二种含义
        // （会话不存在时那边回的是 4xx 带正文，或者干脆新建）。
        if resp.status() == StatusCode::NOT_FOUND {
            return (
                StatusCode::BAD_GATEWAY,
                Json(serde_json::json!({
                    "error": format!(
                        "这一轮要在云端跑，但数据源 {} 上没有 /chat。\
                         多半是它指向了记忆服务本身 —— 云端对话由 agent 编排服务提供，\
                         只有部署入口知道该转给谁。请把数据源改成部署入口\
                         （本机开发是 http://127.0.0.1:5173，线上是 https://<域名>/api）。",
                        st.remote.base()
                    )
                })),
            )
                .into_response();
        }
        return resp;
    }

    chat_here(st, parsed, verified_principal)
        .await
        .into_response()
}

/// 请求体上限。**与 cortexd 那侧无关**：这里挡的是「本地 agent 被同机某个
/// 进程灌爆内存」，而一轮对话的正常体量是几十 KB。
const MAX_CHAT_BODY: usize = 4 * 1024 * 1024;

fn bad_request(message: String) -> Response {
    (
        axum::http::StatusCode::BAD_REQUEST,
        Json(serde_json::json!({ "error": message })),
    )
        .into_response()
}

async fn verify_principal(st: &LocalState, session_id: &str) -> cortex_core::Result<RunPrincipal> {
    st.remote.ordinary_principal(session_id).await
}

/// 验证一个远端已经存在的 session，并把验证出的账号固定到本进程。
///
/// 回放、停止和确认历史都不能走允许 404 后按 identity 新建的入口。否则
/// 同一个 session id 在新账号下会被误认为“新会话”，进而读取或操作旧账号
/// 留在本机同一路径名下的状态。
async fn verify_existing_principal(
    st: &LocalState,
    session_id: &str,
) -> cortex_core::Result<RunPrincipal> {
    st.remote.control_principal(session_id).await
}

async fn verify_current_namespace(
    st: &LocalState,
) -> cortex_core::Result<(PrincipalNamespace, CredentialSnapshot)> {
    st.remote.verify_current_namespace_snapshot().await
}

fn cortex_error_response(error: cortex_core::CortexError) -> Response {
    let status =
        StatusCode::from_u16(error.http_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (
        status,
        Json(serde_json::json!({ "error": error.to_string() })),
    )
        .into_response()
}

/// 在这台机器上跑这一轮。
async fn chat_here(st: LocalState, req: ChatRequest, principal: Option<RunPrincipal>) -> Response {
    let guard_principal = principal.clone();
    let result = match principal {
        Some(principal) => st.engine.chat_with_verified_principal(req, principal).await,
        None => st.engine.chat(req).await,
    };
    match result {
        Ok((replay, rx)) => match guard_principal {
            Some(principal) => {
                sse_guarded(replay, rx, owner_guard_stream(st.remote.clone(), principal))
                    .into_response()
            }
            None => sse(replay, rx).into_response(),
        },
        // 409 而不是 400：请求本身没问题，是**这个会话此刻的状态**不允许。
        //
        // 「已经有一轮在跑」现在不再走到这里 —— 它排队（见 `runs::Runs::enqueue`）。
        // 剩下的只有排到上限这一档，而那时拒绝是对的：再收下去就是攒着一串
        // 十分钟前的指令，等前面跑完一口气全放出来改同一份文件
        Err(crate::runs::QueueFull { queued }) => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": format!(
                    "这个会话已经排了 {queued} 条还没跑，先等一等。\
                     挂上去（GET /runs/{{session_id}}）能看到正在跑的那一轮到哪儿了。"
                )
            })),
        )
            .into_response(),
    }
}

/// 把「重放 + 后续」拼成一条 SSE。
///
/// **两段拼接而不是两个端点**：客户端只处理一种流，重挂与新发一模一样 ——
/// 两条路各写一遍解析的话，其中一条必然少处理一种事件。
fn sse(
    replay: Vec<ChatEvent>,
    rx: tokio::sync::broadcast::Receiver<ChatEvent>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    sse_guarded(replay, rx, futures::stream::empty())
}

fn sse_guarded<G>(
    replay: Vec<ChatEvent>,
    rx: tokio::sync::broadcast::Receiver<ChatEvent>,
    account_guard: G,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>>
where
    G: Stream<Item = ChatEvent> + Send + 'static,
{
    use tokio_stream::wrappers::BroadcastStream;

    let live = BroadcastStream::new(rx).filter_map(|r| match r {
        Ok(ev) => Some(ev),
        // 这个订阅者太慢，中间那段被覆盖了。**照实说** —— 客户端据此
        // 重新 attach（重放缓冲是完整的），而静默跳过会让它显示一段
        // 缺了中间的回答，且看不出缺了
        Err(tokio_stream::wrappers::errors::BroadcastStreamRecvError::Lagged(n)) => {
            Some(ChatEvent::Error {
                message: format!("跟不上这一轮的输出，漏了 {n} 条事件。重新打开这个会话可以补齐。"),
                needs_reauth: false,
            })
        }
    });
    let events = futures::stream::iter(replay).chain(live);
    // guard 必须优先轮询。普通 `select` 在两个分支同时 ready 时的顺序不
    // 稳定；账号已经切到 B 时，一条尚未发出的 A replay 可能抢在 guard 的
    // Error 前面进入 HTTP body。总是先 poll guard，切号时才有确定顺序。
    let guarded = futures::stream::select_with_strategy(account_guard, events, |_: &mut ()| {
        futures::stream::PollNext::Left
    });

    // ── 终态事件之后**把流关掉** ──
    //
    // 广播那一端的发送者活在 `Runs` 的表里，跑完之后还留 `KEEP_FINISHED`
    // （5 分钟，为的是让断线的客户端回来还挂得上）。于是这条流在 `done`
    // 之后**不会自己结束**，只剩每 15 秒一个 ping。
    //
    // 对界面无所谓（它收到 `done` 就收尾），但对任何「等流结束」的调用方是
    // 致命的，而那正是两个真实调用方：
    //   * `cortex chat` —— 实测答案和 episode id 都打出来了，然后**卡住**，
    //     直到 5 分钟后那条记录被清掉
    //   * Flutter 那份 live 测试 —— `await for` 永远等不到结尾，30 秒超时
    //
    // 所以要在这里收：`done` / `error` 之后不再往下走。判据与
    // `RunSink::send` 里那个「终态」是同一个，别各写一份。
    // 用 `unfold`，**不是** `take_while` 也不是 `scan`：那两个都要等**下一条**
    // 事件到来才判得出该停，而 `done` 之后根本没有下一条 —— 那正是这个 bug
    // 本身。第一版写的就是 `scan`，被下面那条测试当场抓住。
    //
    // `unfold` 的状态是「内层流还在不在」：发完终态那条就把它丢掉，
    // 于是下一次 poll 立刻结束，一次都不会再去等广播。
    let inner = Box::pin(guarded);
    let stopping = futures::stream::unfold(Some(inner), |state| async move {
        let mut inner = state?;
        let ev = futures::StreamExt::next(&mut inner).await?;
        let terminal = matches!(ev, ChatEvent::Done { .. } | ChatEvent::Error { .. });
        // 终态那条本身要发出去，只是**它之后**不再有
        Some((ev, if terminal { None } else { Some(inner) }))
    });
    let stream = stopping.map(|ev| {
        let json = serde_json::to_string(&ev).unwrap_or_else(|e| {
            serde_json::to_string(&ChatEvent::Error {
                message: format!("事件序列化失败：{e}"),
                needs_reauth: false,
            })
            .unwrap_or_else(|_| r#"{"type":"error","message":"internal"}"#.to_string())
        });
        Ok(Event::default().data(json))
    });
    Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("ping"),
    )
}

/// 重挂中的流在账号切换时必须结束，不能继续把 A 的后续事件交给已经登入 B
/// 的 HTTP 连接。同账号 token 续期保持同一个 principal，因此不会误伤正常轮换。
#[cfg(test)]
fn principal_guard_stream(
    remote: crate::remote::Remote,
    expected: PrincipalNamespace,
    expected_epoch: u64,
) -> impl Stream<Item = ChatEvent> + Send + 'static {
    let changes = remote.token_generation();
    futures::stream::unfold(false, move |finished| {
        let remote = remote.clone();
        let mut changes = changes.clone();
        let expected = expected.clone();
        async move {
            if finished {
                return None;
            }
            loop {
                if !remote.principal_is_current(&expected, expected_epoch) {
                    return Some((
                        ChatEvent::Error {
                            message: "登录账号在挂载期间已经切换，旧账号的事件流已关闭。".into(),
                            needs_reauth: true,
                        },
                        true,
                    ));
                }
                if changes.changed().await.is_err() {
                    return Some((
                        ChatEvent::Error {
                            message: "本机凭据通道已经关闭，事件流已结束。".into(),
                            needs_reauth: true,
                        },
                        true,
                    ));
                }
            }
        }
    })
}

fn owner_guard_stream(
    remote: crate::remote::Remote,
    principal: RunPrincipal,
) -> impl Stream<Item = ChatEvent> {
    let changes = remote.token_generation();
    futures::stream::unfold(
        (remote, principal, changes, false),
        |(remote, principal, mut changes, finished)| async move {
            if finished {
                return None;
            }
            loop {
                if !remote.run_is_current(&principal) || changes.has_changed().is_err() {
                    return Some((
                        ChatEvent::Error {
                            message: "本机 owner 或账号代际已变化，事件流已关闭".into(),
                            needs_reauth: true,
                        },
                        (remote, principal, changes, true),
                    ));
                }
                if changes.changed().await.is_err() {
                    continue;
                }
            }
        },
    )
}

/// `DELETE /runs/{session_id}` —— 掐掉这个会话正在跑的那一轮。
///
/// # 为什么必须有这条
///
/// 界面上那个「停止生成」从前只 cancel 了客户端的 SSE 订阅 —— 服务端那一轮
/// **照跑**：继续烧 token、继续按模型的意思改文件，而屏幕上写着「已停止生成」。
/// 一个说了假话的按钮比没有按钮更糟。
///
/// 404 = 这个会话现在没有在跑的轮次。**不是错误**：用户点得快一点、或者那一轮
/// 刚好自己结束了，都会走到这里，客户端按「已经停了」处理即可。
async fn stop_run(State(st): State<LocalState>, Path(session_id): Path<String>) -> Response {
    let principal = match verify_existing_principal(&st, &session_id).await {
        Ok(principal) => principal,
        Err(error) => return cortex_error_response(error),
    };
    // 验证返回、真正 abort 之前仍可能切号。这里操作的两个 Tokio mutex
    // 都只做内存状态变更、不等待 I/O；用 blocking executor 把它们压进同一次
    // 账号读锁，确保 B 的写入不能插在“确认还是 A”和“abort A”之间。
    let (stopped, confirmation_lease) = match st.remote.with_owned_principal(&principal, || {
        futures::executor::block_on(async {
            let key = principal.key();
            let principal_epoch = principal.credential().principal_epoch();
            let lease = st
                .engine
                .runs
                .confirmation_lease(key, principal_epoch)
                .await;
            let stopped = st.engine.runs.stop_verified(key, principal_epoch).await;
            (stopped, lease)
        })
    }) {
        Ok(result) => result,
        Err(error) => return cortex_error_response(error),
    };
    if stopped {
        if let Some(lease) = &confirmation_lease {
            st.engine.confirms.revoke_lease(lease);
        }
        StatusCode::NO_CONTENT.into_response()
    } else {
        (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "这个会话现在没有正在跑的轮次。" })),
        )
            .into_response()
    }
}

#[derive(Debug, Default, serde::Deserialize)]
struct ListRunsQuery {
    /// 由 `agentd` 扇出查询本机 / 容器时携带，避免本机再反过来调 `agentd /runs` 造成循环。
    #[serde(default)]
    local_only: bool,
}

/// `GET /runs` —— 这个进程（以及桌面端连着的远端跨设备）还在跑的那些轮次。
async fn list_runs(State(st): State<LocalState>, Query(q): Query<ListRunsQuery>) -> Response {
    let (namespace, credential) = match st.remote.owner_snapshot().await {
        Ok(values) => values,
        Err(error) => return cortex_error_response(error),
    };
    let mut runs = st
        .engine
        .runs
        .running_for(&namespace, credential.principal_epoch())
        .await;
    // 桌面端面向本机 UI 时合并远端跨设备运行中会话；容器内或显式 `?local_only=1`
    //（由 agentd 经隧道/内网扇出）绝不向外扇出，避免递归。
    if !q.local_only && !st.engine.exec_env.is_container() {
        let remote_runs = st.remote.list_runs_with(&credential).await;
        for item in remote_runs {
            if !runs.iter().any(|r| r.session_id == item.session_id) {
                runs.push(item);
            }
        }
    }
    if let Err(error) = st
        .remote
        .with_owner_snapshot(&namespace, &credential, || ())
    {
        return cortex_error_response(error);
    }
    Json(serde_json::json!({ "runs": runs })).into_response()
}

/// `GET /runs/{session_id}` —— 挂上一个正在跑（或刚跑完）的轮次。
///
/// # 这条路是「关掉浏览器活还在干」唯一看得见的出口
///
/// 轮次本来就跑在一个独立的 task 里，客户端断开不影响它。缺的一直是
/// **回来的路**：事件发往一个被丢弃的 channel，人回来只能等 episode 落库。
///
/// 404 = 这个会话此刻没有轮次（没跑、或者跑完超过保留期）。那不是错误，
/// 客户端按「照常拉历史」处理。
async fn attach_run(State(st): State<LocalState>, Path(session_id): Path<String>) -> Response {
    let principal = match verify_existing_principal(&st, &session_id).await {
        Ok(principal) => principal,
        Err(error) => return cortex_error_response(error),
    };
    // attach 会复制 replay 快照。复制本身没有任何网络 await，把主体复核和
    // 快照放在同一把账号读锁内，A→B 切换不能插进这两步。快照随后交给
    // guard 优先的 SSE；若在响应开始前又切号，guard 会先发 Error 并丢弃
    // 尚未轮询的 replay。
    let attached = match st.remote.with_owned_principal(&principal, || {
        futures::executor::block_on(
            st.engine
                .runs
                .attach_verified(principal.key(), principal.credential().principal_epoch()),
        )
    }) {
        Ok(attached) => attached,
        Err(error) => return cortex_error_response(error),
    };
    match attached {
        Some((replay, rx, _running)) => {
            sse_guarded(replay, rx, owner_guard_stream(st.remote.clone(), principal))
                .into_response()
        }
        None => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "这个会话现在没有正在跑的轮次。" })),
        )
            .into_response(),
    }
}

/// 确认回执。**只问本地这本簿子** —— 现在没有第二本了。
///
/// 曾经本地查不到时会转给 cortexd，因为那时 cortexd 自己也跑 agent，
/// 浏览器发起的那条会话的确认挂在服务端。cortexd 不再跑 agent 之后，
/// 确认要么在这个进程里（桌面端自己发起的），要么在某个容器里
/// （云端那条，而容器里的 agent 压根不问 —— 越界路径直接拒绝）。
/// 转发只会变成一次每轮都白打、每次都 404 的网络往返。
///
/// 查不到一律 404，且**不加区分**：伪造、已被答过、超时作废三种混在一起。
/// 分开报会让「猜一个 token 试试」变成一个可用的探测口。
async fn confirmation_owner_snapshot(
    st: &LocalState,
    session: Option<&str>,
) -> cortex_core::Result<(crate::local_owner::OwnerKey, CredentialSnapshot)> {
    if st.remote.local_authority().is_none()
        && let Some(session) = session
    {
        let principal = verify_existing_principal(st, session).await?;
        return Ok((principal.key().owner()?, principal.credential().clone()));
    }
    st.remote.owner_snapshot().await
}

async fn answer_confirmation(
    State(st): State<LocalState>,
    Query(q): Query<PendingQuery>,
    Json(receipt): Json<ConfirmReceipt>,
) -> Response {
    let (owner, credential) = match confirmation_owner_snapshot(&st, q.session_id.as_deref()).await
    {
        Ok(v) => v,
        Err(e) => return cortex_error_response(e),
    };
    let epoch = credential.principal_epoch();
    let approval = match receipt.decision {
        ConfirmDecision::Allow => cortex_agent::Approval::Allow,
        ConfirmDecision::Deny => cortex_agent::Approval::Denied,
    };
    if matches!(approval, cortex_agent::Approval::Allow) {
        let pending = st
            .engine
            .confirms
            .pending_for_owner(&owner, epoch, q.session_id.as_deref());
        if let Some(item) = pending.iter().find(|p| p.token == receipt.token)
            && (item.tool.starts_with("computer")
                || item.tool.starts_with("browser")
                || item.tool.starts_with("cua"))
        {
            let proof = match st
                .remote
                .verify_current_existing_session_principal_bound(&item.session_id)
                .await
            {
                Ok(v) => v,
                Err(e) => return cortex_error_response(e),
            };
            if proof.key().owner().ok().as_ref() != Some(&owner)
                || proof.credential().principal_epoch() != epoch
            {
                return cortex_error_response(cortex_core::CortexError::Unauthorized(
                    "CU Allow 不属于当前严格账号租约".into(),
                ));
            }
        }
    }
    match st.remote.with_owner_snapshot(&owner, &credential, || {
        st.engine.confirms.answer_for_owner(
            &owner,
            epoch,
            q.session_id.as_deref(),
            &receipt.token,
            approval,
        )
    }) {
        Ok(AnswerOutcome::Accepted) => Json(ConfirmAck { accepted: true }).into_response(),
        Ok(AnswerOutcome::Unknown) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error":"没有这条待确认项"})),
        )
            .into_response(),
        Err(e) => cortex_error_response(e),
    }
}

/// 待确认项 —— **只有本地这一份**。
///
/// 曾经还合并一份远端的，理由是「别的客户端发起的会话，agent 循环挂在
/// 服务端」。cortexd 不再跑 agent 之后那一份就不存在了：确认只会由这个
/// 进程里的 agent 提出。云端那条会话跑在容器里，而容器里的 agent 不问
///（越界路径直接拒绝，见 `cortex_agent::ExecEnvironment::Container`）。
///
/// 于是这里也不再需要「远端拉不到就只报本地的」那条降级 —— 没有远端了。
async fn list_confirmations(
    State(st): State<LocalState>,
    Query(q): Query<PendingQuery>,
) -> Response {
    let (owner, credential) = match confirmation_owner_snapshot(&st, q.session_id.as_deref()).await
    {
        Ok(v) => v,
        Err(e) => return cortex_error_response(e),
    };
    match st.remote.with_owner_snapshot(&owner, &credential, || {
        st.engine.confirms.pending_for_owner(
            &owner,
            credential.principal_epoch(),
            q.session_id.as_deref(),
        )
    }) {
        Ok(pending) => Json(PendingConfirmations { pending }).into_response(),
        Err(e) => cortex_error_response(e),
    }
}

/// `GET /sessions` —— 原样转发，但把每条的 `workspace` 换成本地绑定。
///
/// 不走兜底反代的唯一原因就是这个注入：那条路是流式的，改不了响应体。
/// 见 [`crate::local_workspace`]。
async fn list_sessions(State(st): State<LocalState>, req: Request) -> Response {
    let (parts, _) = req.into_parts();
    if st.remote.local_authority().is_some() {
        let (owner, credential) = match st.remote.owner_snapshot().await {
            Ok(v) => v,
            Err(e) => return cortex_error_response(e),
        };
        if matches!(owner, crate::local_owner::OwnerKey::Local { .. })
            || st.remote.auth_state() == crate::remote::RemoteAuthState::OfflineBound
        {
            let authority = st.remote.local_authority().expect("已检查 owner");
            return match st.remote.with_owner_snapshot(&owner, &credential, || {
                authority.journal.sessions_json(&owner)
            }) {
                Ok(mut body) => {
                    if let Some(query) = parts.uri.query() {
                        let terms: Vec<_> = url::form_urlencoded::parse(query.as_bytes())
                            .filter(|(k, _)| k == "q" || k == "query")
                            .map(|(_, v)| v.into_owned())
                            .collect();
                        if let Some(items) = body["sessions"].as_array_mut() {
                            items.retain(|item| terms.iter().all(|q| item.to_string().contains(q)));
                        }
                    }
                    Json(body).into_response()
                }
                Err(e) => cortex_error_response(e),
            };
        }
    }
    let (namespace, credential) = match verify_current_namespace(&st).await {
        Ok(values) => values,
        Err(error) => return cortex_error_response(error),
    };
    proxy::forward_json_for_namespace(
        &st,
        &namespace,
        &credential,
        reqwest::Method::GET,
        &parts.uri,
        Vec::new(),
    )
    .await
}

/// `GET /sessions/search` —— 原样转给远端，连查询串一起。
async fn search_sessions(State(st): State<LocalState>, req: Request) -> Response {
    let (parts, _) = req.into_parts();
    if st.remote.local_authority().is_some() {
        let (owner, credential) = match st.remote.owner_snapshot().await {
            Ok(v) => v,
            Err(e) => return cortex_error_response(e),
        };
        if matches!(owner, crate::local_owner::OwnerKey::Local { .. })
            || st.remote.auth_state() == crate::remote::RemoteAuthState::OfflineBound
        {
            let authority = st.remote.local_authority().expect("已检查 owner");
            return match st.remote.with_owner_snapshot(&owner, &credential, || {
                let query = parts
                    .uri
                    .query()
                    .and_then(|q| {
                        url::form_urlencoded::parse(q.as_bytes())
                            .find(|(k, _)| k == "q")
                            .map(|(_, v)| v.into_owned())
                    })
                    .unwrap_or_default();
                authority.journal.search_json(&owner, &query)
            }) {
                Ok(mut body) => {
                    if let Some(query) = parts.uri.query() {
                        let terms: Vec<_> = url::form_urlencoded::parse(query.as_bytes())
                            .filter(|(k, _)| k == "q" || k == "query")
                            .map(|(_, v)| v.into_owned())
                            .collect();
                        if let Some(items) = body["sessions"].as_array_mut() {
                            items.retain(|item| terms.iter().all(|q| item.to_string().contains(q)));
                        }
                    }
                    Json(body).into_response()
                }
                Err(e) => cortex_error_response(e),
            };
        }
    }
    let (namespace, credential) = match verify_current_namespace(&st).await {
        Ok(values) => values,
        Err(error) => return cortex_error_response(error),
    };
    proxy::forward_json_for_namespace(
        &st,
        &namespace,
        &credential,
        reqwest::Method::GET,
        &parts.uri,
        Vec::new(),
    )
    .await
}

/// `PATCH /sessions/{id}` —— 把 `workspace` 那一项**拦在本地**。
///
/// # 为什么必须拦
///
/// 用户点的目录在**这台机器**上。原样转给 cortexd 的话，
/// `workspace::validate` 会拿 `D:\codes\myproject` 去 canonicalize
/// 服务器的文件系统 —— 必然失败，而失败的表现是「绑定不上，也说不清为什么」。
///
/// 更根本的：一个本地路径在别的设备上没有意义（见 [`crate::workspaces`]）。
///
/// 其余字段（标题、归档）照常转发 —— 那些是真正跨设备的会话属性。
async fn patch_session(State(st): State<LocalState>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let Some(session_id) = parts.uri.path().rsplit('/').next().map(ToString::to_string) else {
        return (StatusCode::BAD_REQUEST, "路径里没有会话 id").into_response();
    };
    if st.remote.local_authority().is_some() {
        let principal = match st.remote.control_principal(&session_id).await {
            Ok(v) => v,
            Err(e) => return cortex_error_response(e),
        };
        if principal.key().is_local()
            || st.remote.auth_state() == crate::remote::RemoteAuthState::OfflineBound
        {
            let authority = st.remote.local_authority().expect("已检查 owner");
            let owner = match principal.key().owner() {
                Ok(v) => v,
                Err(e) => return cortex_error_response(e),
            };
            if parts.method == axum::http::Method::GET {
                return match st.remote.with_owned_principal(&principal, || {
                    authority.journal.session_json(&owner, &session_id)
                }) {
                    Ok(Ok(mut value)) => {
                        value["workspace"] = serde_json::json!(
                            principal
                                .session_key()
                                .ok()
                                .and_then(|key| st.engine.workspaces.get_scoped(&key))
                        );
                        Json(value).into_response()
                    }
                    Ok(Err(e)) | Err(e) => cortex_error_response(e),
                };
            }
            if parts.method != axum::http::Method::PATCH {
                return StatusCode::METHOD_NOT_ALLOWED.into_response();
            }
        }
    }
    if parts.method != axum::http::Method::PATCH {
        // GET /sessions/{id} 是回放，权威在远端 —— 但**除了 workspace**。
        // 走带缓冲的那条转发，好在回来的路上把绑定换成本地的值
        // （`proxy::forward` 是流式的，注入不了）
        if parts.method == axum::http::Method::GET {
            let principal = match verify_existing_principal(&st, &session_id).await {
                Ok(principal) => principal,
                Err(error) => return cortex_error_response(error),
            };
            return proxy::forward_json_for_principal(
                &st,
                &principal,
                reqwest::Method::GET,
                &parts.uri,
                Vec::new(),
            )
            .await;
        }
        return proxy::forward(State(st), Request::from_parts(parts, body)).await;
    }

    let principal = match verify_principal(&st, &session_id).await {
        Ok(principal) => principal,
        Err(error) => return cortex_error_response(error),
    };
    let session_key = match principal.session_key() {
        Ok(key) => key,
        Err(error) => return cortex_error_response(error),
    };

    let bytes = match axum::body::to_bytes(body, 64 * 1024).await {
        Ok(b) => b,
        Err(e) => return (StatusCode::BAD_REQUEST, format!("读请求体失败：{e}")).into_response(),
    };
    let patch: SessionPatch = match serde_json::from_slice(&bytes) {
        Ok(p) => p,
        Err(e) => return (StatusCode::BAD_REQUEST, format!("请求体不合法：{e}")).into_response(),
    };

    // 先处理工作区。失败就整条请求失败 —— 用户点了个目录，
    // 结果标题改成功了而目录没绑上，界面上没有任何地方能反映这件事
    if let Some(workspace) = &patch.workspace {
        let ws = st.engine.workspaces.clone();
        let grants = st.engine.grants.clone();
        let target = workspace.clone();
        let key = session_key.clone();
        let result = st
            .remote
            .commit_owned(principal.clone(), move || {
                match target {
                    Some(raw) => {
                        ws.bind_scoped(&key, &raw)?;
                    }
                    None => ws.unbind_scoped(&key)?,
                }
                grants.forget_scoped(&key);
                Ok(())
            })
            .await;
        if let Err(e) = result {
            return cortex_error_response(e);
        }
    }

    if principal.key().is_local() {
        if patch.workspace.is_none() {
            return bad_request("本机最小会话当前只支持工作区 PATCH".into());
        }
        return Json(serde_json::json!({"id":session_id,"workspace":st.engine.workspaces.get_scoped(&session_key),"runtime":"local"})).into_response();
    }
    // 转发时把 workspace 改写成 **null**，而不是删掉它。
    //
    // 删掉的话，一次「只绑目录」的请求转过去就是个空 patch，cortexd 会回
    // 400「没有任何要改的字段」—— 于是绑定明明成功了，用户看到的却是失败。
    // 这是实测撞到的，不是假想。
    //
    // 改成 null 同时也是**语义上正确**的：本地 agent 在场时工具跑在这台机器上，
    // 服务端那侧的工作区就该是空的。留一个陈旧的服务器路径，会让直连 cortexd
    // 的 Web 客户端以为它能在那个目录里执行东西。
    proxy::forward_json_for_principal(
        &st,
        &principal,
        reqwest::Method::PATCH,
        &parts.uri,
        forwarded_patch_body(&bytes),
    )
    .await
}

/// 转发给 cortexd 的请求体：**原样透传，只把 `workspace` 改写成 null**。
///
/// # 为什么不是一份允许清单
///
/// 这里从前是三行 `if`（title / archived / workspace 各一行），于是每加一个
/// 会话字段都要记得回来补一行 —— 而**漏掉的那一个不会报错**：它被静默丢掉，
/// 转过去成了个空 patch，cortexd 回 400「没有任何要改的字段」，客户端把那个
/// 400 读成「这个部署还不支持…，**它是个老版本的服务端**」。服务端是好的，
/// 字段是在这一跳被吃掉的 —— 而那句话把人送去查完全错的地方。
///
/// 2026-08-30 实报：`pinned` 就这么漏了（置顶一按就说服务端太老），而同一份
/// 清单里 `project_id` 也漏着 —— 一个坑同时开着两个口，且都没有任何症状。
///
/// 透传之后新字段自动跟着走。多转几个 cortexd 不认识的键是安全的：那侧按
/// `SessionPatch` 反序列化，不认识的键本来就忽略。
///
/// 剩下的唯一改写是 `workspace` → `null`。**是改写而不是删掉**：删掉的话，
/// 一次「只绑目录」的请求转过去就是个空 patch，于是绑定明明成功了，用户看到
/// 的却是失败（这也是实测撞到的）。
fn forwarded_patch_body(raw: &[u8]) -> Vec<u8> {
    let mut forwarded: serde_json::Map<String, serde_json::Value> =
        serde_json::from_slice(raw).unwrap_or_default();
    if forwarded.contains_key("workspace") {
        forwarded.insert("workspace".into(), serde_json::Value::Null);
    }
    serde_json::to_vec(&forwarded).unwrap_or_else(|_| b"{}".to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_never_reports_legacy_computer_write_as_supported() {
        assert!(
            declared_computer_capabilities(
                false,
                false,
                false,
                cortex_proto::dto::ComputerWriteReadiness::Ready
            )
            .is_none(),
            "未配置 Cua sidecar 时，legacy xcap/enigo 写路径不能继续以 computer_use 能力暴露"
        );
        let cua = declared_computer_capabilities(
            true,
            false,
            false,
            cortex_proto::dto::ComputerWriteReadiness::Ready,
        )
        .expect("Cua 配置成立时应有能力表");
        assert!(
            cua.list_windows && cua.observe && !cua.act,
            "C1 必须如实报 list/observe=true、act=false"
        );
        let writable = declared_computer_capabilities(
            true,
            true,
            false,
            cortex_proto::dto::ComputerWriteReadiness::Ready,
        )
        .expect("写配置成立时应有能力表");
        assert!(
            writable.list_windows && writable.observe && writable.act && writable.background_input,
            "显式写配置必须把 act=true 报到 health，让界面与模型看到同一能力"
        );
        assert!(
            !cua.browser && !cua.background_input && cua.secure_input_detection,
            "Cua ready 时必须报告 Windows UIA 敏感字段检测；浏览器与输入仍分开报告"
        );
        let browser = declared_computer_capabilities(
            false,
            false,
            true,
            cortex_proto::dto::ComputerWriteReadiness::Ready,
        )
        .expect("只启用隔离浏览器时也必须报告 computer_use");
        assert!(
            browser.browser
                && browser.observe
                && browser.act
                && browser.secure_input_detection
                && !browser.list_windows
                && !browser.background_input,
            "浏览器能力必须与 Cua 窗口能力分开报告，不能靠一个 bool 冒充"
        );
    }

    /// **会话字段不许在这一跳被吃掉。**
    ///
    /// 2026-08-30 实报：点置顶 → 「这个部署还不支持置顶会话 —— 它是个老版本
    /// 的服务端」。而服务端是好的：本机 agent 用一份允许清单重建请求体，
    /// `pinned` 不在清单里，于是转过去是个空 patch，cortexd 回 400，
    /// 客户端把那个 400 读成「服务端太老」。
    #[test]
    fn 转发的会话补丁不丢字段() {
        let body = |v: serde_json::Value| {
            let out = super::forwarded_patch_body(v.to_string().as_bytes());
            serde_json::from_slice::<serde_json::Value>(&out).expect("转发的是合法 JSON")
        };

        assert_eq!(
            body(serde_json::json!({"pinned": true})),
            serde_json::json!({"pinned": true}),
            "pinned 被吃掉了 —— 转过去是空 patch，cortexd 回 400，             而客户端会把它说成「老版本的服务端」"
        );
        assert_eq!(
            body(serde_json::json!({"project_id": "01J"})),
            serde_json::json!({"project_id": "01J"}),
            "project_id 被吃掉了 —— 把会话移进项目会静默失败"
        );
        assert_eq!(
            body(serde_json::json!({"title": "新标题", "archived": true})),
            serde_json::json!({"title": "新标题", "archived": true}),
            "标题与归档这两个老字段也得照旧过去"
        );
    }

    /// **`workspace` 是唯一被改写的那一项，而且是改写不是删掉。**
    ///
    /// 删掉的话，一次「只绑目录」的请求转过去就是个空 patch —— 绑定明明成功
    /// 了，用户看到的却是 400。改成 null 同时也是语义正确的：本地 agent 在场
    /// 时工具跑在这台机器上，服务端那侧的工作区就该是空的。
    #[test]
    fn 工作区被改写成null而不是删掉() {
        let out = super::forwarded_patch_body(
            serde_json::json!({"workspace": "D:/codes/x"})
                .to_string()
                .as_bytes(),
        );
        let v: serde_json::Value = serde_json::from_slice(&out).expect("合法 JSON");
        assert_eq!(
            v,
            serde_json::json!({"workspace": null}),
            "本地路径原样转给了服务端，或者整条被删成了空 patch"
        );

        // 与别的字段同时出现时，别的字段不受影响
        let out = super::forwarded_patch_body(
            serde_json::json!({"title": "t", "workspace": null})
                .to_string()
                .as_bytes(),
        );
        let v: serde_json::Value = serde_json::from_slice(&out).expect("合法 JSON");
        assert_eq!(v, serde_json::json!({"title": "t", "workspace": null}));
    }

    /// `?ticket=` 的识别必须逐参数比对，不能拿整串做子串匹配。
    ///
    /// 朴素的 `query.contains("ticket=")` 会把 `?myticket=x` 也放行。
    /// 那不是理论问题：放行之后这条请求会去跟远端建一条注定 401 的连接，
    /// 而客户端拿到的仍然是「连不上」—— 与真正的凭据错误无从区分。
    #[test]
    fn only_a_real_ticket_parameter_opens_the_ws_gate() {
        assert!(carries_ticket(Some("ticket=abc")));
        assert!(carries_ticket(Some("since=3&ticket=abc&limit=5")));

        assert!(!carries_ticket(None), "没有查询串就是没带票");
        assert!(!carries_ticket(Some("since=3")), "别的参数不算票");
        assert!(
            !carries_ticket(Some("myticket=abc")),
            "`myticket` 不是 `ticket` —— 子串匹配会在这里放行"
        );
        assert!(
            !carries_ticket(Some("x=ticket=y")),
            "值里出现 `ticket=` 不算带票 —— 同样是子串匹配的坑"
        );
        assert!(
            !carries_ticket(Some("ticket=")),
            "空票等于没票，没必要为它跟远端建一条连接"
        );
    }

    /// 定长比较对「长度相同但内容不同」与「长度不同」都要判否。
    #[test]
    fn constant_time_compare_is_actually_correct() {
        assert!(bytes_eq(b"abc", b"abc"));
        assert!(!bytes_eq(b"abc", b"abd"), "内容不同必须判否");
        assert!(!bytes_eq(b"abc", b"abcd"), "长度不同必须判否");
        assert!(!bytes_eq(b"", b"x"));
        assert!(bytes_eq(b"", b""));
    }

    /// 空串**不算**一把 token。
    ///
    /// # 这是这个仓库第五次撞上同一个坑
    ///
    /// clap 的 `env` 对一个设成空串的变量给出 `Some("")`。于是本地 agent
    /// 认为自己有 token —— 「入站请求不做认证」那条警告一次都不打 ——
    /// 而唯一能通过的凭据是空串本身。
    ///
    /// 桌面端离线模式一度传的正是 `token ?? ''`：结果是它被自己拉起的
    /// agent 全程 401，而日志里没有任何一行说明为什么。实测过：
    /// 带空 Bearer 401、不带 401、警告 0 行。
    ///
    /// 修法**不是**「空串放行」—— 那样这个能执行命令的进程就对同机所有
    /// 进程敞开了。空串按「没配」处理让警告响起来，而离线模式改为由桌面端
    /// 生成一把随机的一次性凭据。
    #[test]
    fn an_empty_token_is_not_a_token() {
        let cleaned = |t: Option<&str>| t.map(str::to_owned).filter(|t| !t.trim().is_empty());
        assert_eq!(cleaned(Some("")), None, "空串必须等同于没配");
        assert_eq!(cleaned(Some("   ")), None, "纯空白同理");
        assert_eq!(cleaned(None), None);
        assert_eq!(
            cleaned(Some("real-token")).as_deref(),
            Some("real-token"),
            "真凭据不能被这道清洗吃掉"
        );
    }
}

#[cfg(test)]
mod attach_tests {
    use super::attach_allows;
    use axum::http::Method;

    /// **远程接入那把钥匙够不到「机器主人」的那几条路。**
    ///
    /// 挡不住的话，开放远程接入就等于交出机器：`PUT /local/credential` 能换掉
    /// 这个 agent 的出站身份，`/local/workspaces/*` 能把它指向本机任意目录，
    /// `/local/mcp/*` 能改它连哪些外部 server。
    ///
    /// 这三样都不报错 —— 它们会**成功**，而用户以为自己只是允许了「继续那段
    /// 对话」。所以这条测试逐条钉住，而不是只测一个代表。
    #[test]
    fn the_attach_key_cannot_touch_machine_owner_routes() {
        for (m, p) in [
            (Method::PUT, "/local/credential"),
            (Method::PUT, "/local/workspaces/01ABC"),
            (Method::POST, "/local/workspaces"),
            (Method::GET, "/local/mcp"),
            (Method::POST, "/local/mcp/reload"),
            (Method::POST, "/local/import/run"),
            (Method::GET, "/local/workspace-root"),
            (Method::GET, "/local/computer-traces/01ABC"),
            // 在别人机器上开一个任意 shell —— 比上面哪一条都更是机器主人的权限
            (Method::GET, "/local/terminal/01ABC"),
        ] {
            assert!(
                !attach_allows(&m, p),
                concat!(
                    "{m} {p} 被远程接入那把钥匙放过了 —— 那不是「继续对话」，",
                    "那是机器主人的权限",
                ),
                m = m,
                p = p,
            );
        }
    }

    /// 接入面本身要够用，否则远程那一轮会挂在某一步上。
    ///
    /// `/confirmations` 尤其不能漏：一个需要确认的工具会把那一轮**永久挂住**，
    /// 而用户看到的是「它不动了」。
    #[test]
    fn the_attach_surface_is_enough_to_finish_a_turn() {
        for (m, p) in [
            (Method::GET, "/health"),
            (Method::POST, "/chat"),
            (Method::GET, "/runs"),
            (Method::GET, "/runs/01ABC"),
            (Method::POST, "/confirmations"),
            // 重连后的补拉：重放缓冲刻意不存 Confirm 事件，只能现拉
            (Method::GET, "/confirmations"),
            // controller 经隧道拉名册。漏了它的症状最难查：隧道好端端连着，
            // 轮询一路 401，名册 90 秒后过期，于是这台机器被说成「离线」——
            // 而它正连着，且直拨也不一定有
            (Method::GET, "/agents/state"),
        ] {
            assert!(attach_allows(&m, p), "{m} {p} 是远程那一轮要用的");
        }
    }

    /// 方法也要判 —— 白名单是 (方法, 路径) 的**对**，不是两张独立的表。
    ///
    /// `DELETE /runs/{id}` 从前在这条里被断言**不放行**，那时是对的（还没有
    /// 中止那条路）。它现在放行，理由写在 `attach_allows` 上：远程接入的人
    /// 看着 agent 在自己机器上跑，却按不下停止键是说不通的。
    /// 所以这里换成另外三个仍然该被拒的组合。
    #[test]
    fn the_method_matters_too() {
        assert!(!attach_allows(&Method::POST, "/health"));
        assert!(!attach_allows(&Method::GET, "/chat"));
        // 中止是 `DELETE /runs/{id}`，**不是**整张列表
        assert!(!attach_allows(&Method::DELETE, "/runs"));
        // 换凭据、绑目录、改 MCP 那三样永远在名单外，方法换成什么都一样
        assert!(!attach_allows(&Method::DELETE, "/local/credential"));
        // 开关本身：接进来的一方不许给自己续命，也不许替机器主人关掉
        assert!(!attach_allows(&Method::PUT, "/local/attach"));
        assert!(!attach_allows(&Method::GET, "/local/attach"));
        assert!(!attach_allows(&Method::PUT, "/local/workspaces/01ABC"));
        // 名册那条是只读的。写方法进白名单等于凭空多一个可写面
        assert!(!attach_allows(&Method::POST, "/agents/state"));
    }
}

#[cfg(test)]
mod sse_tests {
    use super::*;
    use cortex_proto::dto::ChatEvent;

    /// 空闲的聊天流必须一直发 `: ping`。**那是客户端判活的唯一证据。**
    ///
    /// # 为什么值得单独一条
    ///
    /// 桌面端 2026-08-29 之后按心跳判这条流的死活
    /// （`ChatController.idleTimeout`，75 秒）。判据只能是心跳：数据帧之间
    /// 可以合法地静默十分钟 —— agent 在跑一条长命令、这一轮排在别人后面、
    /// 或者停在一个等人点的确认上。
    ///
    /// 于是 `.keep_alive()` 从「一个防反代读超时的好习惯」变成了**契约的
    /// 一部分**：谁哪天顺手把它删了或者把间隔调大，这里一个字都不会报，
    /// 症状是用户那侧「跑长命令跑到一半，回答凭空断掉」。
    #[tokio::test(start_paused = true)]
    async fn an_idle_chat_stream_keeps_pinging() {
        // 发送端拿在手里不放：这一轮**在跑**，只是此刻一个字都没有 ——
        // 丢掉它的话流会因为广播端关闭而结束，测的就成了另一回事
        let (_tx, rx) = tokio::sync::broadcast::channel::<ChatEvent>(4);
        let mut body = sse(Vec::new(), rx)
            .into_response()
            .into_body()
            .into_data_stream();

        // 连着要三条：只验第一条的话，「发一次就不发了」照样绿
        for nth in 1..=3 {
            let frame =
                tokio::time::timeout(Duration::from_secs(60), futures::StreamExt::next(&mut body))
                    .await
                    .unwrap_or_else(|_| {
                        panic!("第 {nth} 条心跳 60 秒还没到 —— 客户端 75 秒就断线了")
                    })
                    .expect("流不该在这里结束：这一轮还在跑")
                    .expect("读心跳出错");
            let text = String::from_utf8_lossy(&frame);
            assert!(
                text.starts_with(':'),
                "心跳必须是 SSE 注释行（`:` 开头），否则客户端会把它当成一个数据帧，\
                 拿到的却是 {text:?}"
            );
        }
    }

    /// **`done` 之后这条流必须自己结束。**
    ///
    /// 广播的发送端活在 `Runs` 的表里，跑完还留 5 分钟（为的是断线重挂）。
    /// 不在这里收的话，流在 `done` 之后只剩 ping，而两个真实调用方都是
    /// 「等流结束」：`cortex chat` 实测答完之后卡住五分钟，Flutter 那份 live
    /// 测试 30 秒超时。界面看不出问题（它收到 `done` 就收尾）—— 这正是它
    /// 能活这么久的原因。
    #[tokio::test]
    async fn the_stream_ends_right_after_a_terminal_event() {
        let runs = crate::runs::Runs::new();
        let ticket = runs.enqueue("s1").await.expect("排得进");
        let permit = ticket.begin().await;
        let sink = crate::runs::RunSink::new(std::sync::Arc::clone(&ticket.run));

        sink.send(ChatEvent::Delta { text: "好".into() }).await;
        sink.send(ChatEvent::Done {
            persistence: None,
            episode_id: "e1".into(),
            models: Vec::new(),
            attachments: Vec::new(),
        })
        .await;
        // 轮次结束了，但那条记录还在表里 —— 也就是发送端还活着，
        // 这正是这个 bug 成立的前提
        drop(permit);

        let (replay, rx, _) = runs.attach("s1").await.expect("挂得上");
        let body = sse(replay, rx).into_response().into_body();
        // 流真的结束了，`collect` 才回得来。没结束的话这里挂到测试超时 ——
        // 而那正是 `cortex chat` 的症状
        let bytes = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            axum::body::to_bytes(body, 64 * 1024),
        )
        .await
        .expect("`done` 之后流没有结束 —— 客户端会一直等下去")
        .expect("读流失败");

        let text = String::from_utf8_lossy(&bytes);
        assert!(
            text.contains(r#""type":"done""#),
            "终态那条本身必须发出去，不能连它一起截掉：{text}"
        );
    }

    /// 账号在响应开始前切走时，guard 必须先于 replay 发出终态。
    ///
    /// 真正的 attach 已经复制了 A 的 replay 快照；如果普通 `select` 先
    /// 轮询数据分支，A 的第一段正文会进入 HTTP body，之后才出现切号错误。
    /// 这里把切号卡在 `sse_guarded` 第一次 poll 之前，钉住“零条旧账号内容”。
    #[tokio::test]
    async fn an_account_switch_wins_over_queued_replay() {
        let remote =
            crate::remote::Remote::new("http://127.0.0.1:1", Some("account-a-token".into()))
                .expect("构造 Remote");
        let namespace =
            PrincipalNamespace::from_verified("deployment", "user-a").expect("测试主体合法");
        remote
            .bind_principal(&namespace)
            .expect("测试账号可以原子绑定");
        let expected_epoch = remote
            .credential_snapshot()
            .expect("已绑定账号应能读取凭据快照")
            .principal_epoch();
        let guard = principal_guard_stream(remote.clone(), namespace, expected_epoch);

        // 订阅已经建立后再切号。guard 的第一次 poll 必须看到当前主体不是 A。
        remote.set_token(Some("account-b-token".into()));
        let (_tx, rx) = tokio::sync::broadcast::channel::<ChatEvent>(4);
        let body = sse_guarded(
            vec![ChatEvent::Delta {
                text: "账号 A 的私有回放".into(),
            }],
            rx,
            guard,
        )
        .into_response()
        .into_body();
        let bytes = tokio::time::timeout(
            Duration::from_secs(2),
            axum::body::to_bytes(body, 64 * 1024),
        )
        .await
        .expect("切号后 SSE 必须立刻结束")
        .expect("读取 SSE 失败");
        let text = String::from_utf8_lossy(&bytes);

        text.find("登录账号在挂载期间已经切换")
            .expect("切号终态必须进入 SSE");
        assert!(
            !text.contains("账号 A 的私有回放"),
            "账号切走之后仍发出了旧账号 replay：{text}"
        );
        assert!(
            text.starts_with("data:"),
            "SSE body 的第一段必须就是切号终态数据帧：{text}"
        );
    }

    #[tokio::test]
    async fn a_to_b_to_a_cannot_replay_the_previous_login_scope() {
        let remote =
            crate::remote::Remote::new("http://127.0.0.1:1", Some("account-a-token".into()))
                .expect("构造 Remote");
        let account_a =
            PrincipalNamespace::from_verified("deployment", "user-a").expect("测试主体合法");
        let account_b =
            PrincipalNamespace::from_verified("deployment", "user-b").expect("测试主体合法");
        remote
            .bind_principal(&account_a)
            .expect("测试账号可以原子绑定");
        let expected_epoch = remote
            .credential_snapshot()
            .expect("已绑定账号应能读取凭据快照")
            .principal_epoch();
        let guard = principal_guard_stream(remote.clone(), account_a.clone(), expected_epoch);

        remote.set_token(Some("account-b-token".into()));
        remote.bind_principal(&account_b).expect("绑定 B");
        remote.set_token(Some("account-a-new-token".into()));
        remote.bind_principal(&account_a).expect("重新绑定 A");

        let (_tx, rx) = tokio::sync::broadcast::channel::<ChatEvent>(4);
        let body = sse_guarded(
            vec![ChatEvent::Delta {
                text: "旧 A 登录作用域的私有回放".into(),
            }],
            rx,
            guard,
        )
        .into_response()
        .into_body();
        let bytes = tokio::time::timeout(
            Duration::from_secs(2),
            axum::body::to_bytes(body, 64 * 1024),
        )
        .await
        .expect("A→B→A 后 SSE 必须立刻结束")
        .expect("读取 SSE 失败");
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            text.contains("登录账号在挂载期间已经切换"),
            "旧登录作用域必须收到错误终态：{text}"
        );
        assert!(
            !text.contains("旧 A 登录作用域的私有回放"),
            "A→B→A 后仍发出了旧 replay：{text}"
        );
    }
}
