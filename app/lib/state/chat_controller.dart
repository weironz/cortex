import 'dart:async';

import 'package:flutter/foundation.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';

import '../api/api_exception.dart';
import '../api/cortex_api.dart';
import '../api/http_cortex_api.dart';
import '../core/local_agent.dart';
import '../core/ulid.dart';
import '../models/attachment.dart';
import '../models/chat_event.dart';
import '../models/chat_message.dart';
import '../models/chat_session.dart';
import '../models/episode.dart';
import '../models/message_persistence.dart';
import '../models/project.dart';
import '../models/tool_call.dart';
import '../models/turn_block.dart';
import '../models/workspace.dart';
import 'app_providers.dart';
import '../models/assistant.dart';
import 'assistant_controller.dart';
import 'auth_controller.dart';
import 'skill_controller.dart';
import 'chat_state.dart';
import 'notify_prefs.dart';
import 'model_controller.dart';
import 'confirm_controller.dart';
import 'project_controller.dart';

/// Owns sessions, transcripts and the in-flight generation.
/// 一条会话正在跑的那一轮所需要的**每轮一份**的机具。
///
/// 2026-09-02 之前这三样（订阅、增量缓冲、两个定时器）都是控制器上的单例，
/// 于是一个客户端同时只跑得了一轮。用户实报：「怎么同时只能运行一个会话，
/// 不合理啊」—— 而服务端那侧的轮次登记簿本来就是按会话分槽的。
///
/// 收成一个对象而不是四张并行的 map：四张表要靠人保证同增同删，漏一张的
/// 表现是一个定时器在它那一轮早就结束之后还在跑，而那没有任何症状 ——
/// 直到它把**另一条**会话判成空转。
class _LiveTurn {
  _LiveTurn(this.sessionId);

  final String sessionId;
  StreamSubscription<ChatEvent>? sub;

  /// 增量攒在这儿，按帧冲。见控制器上那段。
  final StringBuffer pending = StringBuffer();
  Timer? flush;
  Timer? idle;

  void dispose() {
    flush?.cancel();
    idle?.cancel();
    unawaited(sub?.cancel());
    sub = null;
  }
}

/// Owns sessions, transcripts and the in-flight generation.
class ChatController extends Notifier<ChatState> {
  /// 在跑的那些轮次，按会话 id。见 [_LiveTurn]。
  final Map<String, _LiveTurn> _live = {};

  /// 把这一轮写进状态。键取自 `turn.sessionId` —— **不取当前会话**：
  /// 事件是异步到的，人可能已经切走了，按当前会话写就是把 A 的增量画进 B。
  void _putTurn(StreamingTurn turn) {
    state = state.copyWith(
      streamingTurns: {...state.streamingTurns, turn.sessionId: turn},
    );
  }

  /// 这一轮收尾了，从状态里撤掉。
  void _dropTurn(String sessionId) {
    if (!state.streamingTurns.containsKey(sessionId)) return;
    state = state.copyWith(
      streamingTurns: {...state.streamingTurns}..remove(sessionId),
    );
  }

  /// Deltas are coalesced into this buffer and flushed on a timer.
  ///
  /// A backend emitting one event per token can fire well above the display
  /// refresh rate; publishing state per event would schedule a rebuild that
  /// the framework then discards. Batching to one publish per frame keeps the
  /// typing effect visually identical while cutting rebuild count by ~4× on a
  /// fast stream. The buffer is always flushed before any terminal event, so
  /// no token can be dropped.
  static const _flushInterval = Duration(milliseconds: 16);

  /// `/auth/me` 是主体复核而不是业务数据；卡死时不能永远扣住发送按钮。
  static const _subjectLookupTimeout = Duration(seconds: 5);

  /// 空转看门狗：这条流上多久没有任何动静就判它死了。
  ///
  /// # 为什么必须有它（2026-08-29 的案发现场）
  ///
  /// 生产在 IO 风暴里，一条聊天 SSE 挂着**既不吐事件也不报错**。于是
  /// [ChatState.streaming] 永久占线，「一次只跑一轮」那道闸从此拦下所有后续
  /// 发送 —— 用户唯一的出路是重启 app。一条永远不结束也永远不报错的流，
  /// 比一条报错的流坏得多：报错至少能收尾。
  ///
  /// # 判据是**心跳**，不是「多久没有回答」
  ///
  /// 数据帧之间可以合法地静默很久：agent 在跑一条十分钟的命令、这一轮排在
  /// 别人后面、或者停在一个等人点的确认上。拿「多久没有 delta」当判据，
  /// 阈值要放宽到十几分钟才不误杀，而那时它已经救不了人了。
  ///
  /// 服务端每 15 秒发一条 `: ping`（`cortex-local` 的 `routes::sse`），
  /// 那才是「它还在往这条连接上写字节」的直接证据。所以这里等的是
  /// [ChatHeartbeatEvent]。
  ///
  /// # 为什么是 75 秒
  ///
  /// 下界：必须**远大于** 15 秒的 ping 间隔，否则一次 GC 停顿或网络抖动就把
  /// 正在干活的一轮判死（服务端那侧同一条帐算过一遍，见 agentd
  /// `sandbox_proxy` 的 `the_read_timeout_leaves_room_for_the_keepalive_ping`）。
  ///
  /// 上界：要**大于** agentd 那个 60 秒的 `READ_TIMEOUT`。云端那条路上，
  /// 沙箱僵死时先发现的应该是代理，它会把连接断掉并给出一个说得清是谁的
  /// 错的报错。抢在它前面开口，用户拿到的就是一句更含糊的「空转」。
  static const idleTimeout = Duration(seconds: 75);

  /// 作废序号：换后端时 +1，让在飞的请求的结果（尤其是**尸体**）被丢掉。
  int _requestSeq = 0;

  /// 按 API 换代顺序排队解析主体，避免 A 的 `/auth/me` 晚到时把已经切到 B
  /// 的状态当成「首次见到主体」。
  int _nextSubjectEpoch = 0;
  int _nextSubjectEpochToApply = 0;
  final Map<int, ({String? deployment, String? userId})> _subjectResults = {};
  final Map<int, Completer<bool>> _subjectDecisions = {};
  ({String? deployment, String? userId})? _lastSubject;
  CortexApi? _subjectApi;
  Future<void>? _subjectReady;

  /// 这个结果是不是已经过期了 —— 每个 `await` 之后、写 state 之前都要问一次。
  ///
  /// 与 [Ref.mounted] 一起判：整个应用退出与「只是换了后端」是两件事，
  /// 而两者都不该让结果落地。
  bool _stale(int seq) => seq != _requestSeq || !ref.mounted;

  bool _requestStillCurrent(int seq, CortexApi api) =>
      !_stale(seq) && identical(_api, api);

  @override
  ChatState build() {
    ref.onDispose(() {
      for (final live in _live.values) {
        live.dispose();
      }
      _live.clear();
      for (final decision in _subjectDecisions.values) {
        if (!decision.isCompleted) decision.complete(false);
      }
      _subjectDecisions.clear();
    });
    // Re-hydrate whenever the data source flips (mock ↔ live).
    //
    // # 为什么这里要先作废在飞的请求
    //
    // 换后端会 dispose 掉旧的 `HttpCortexApi`，而它的 dispose 是
    // `_client.close()` —— **正在飞的请求当场被掐断**，抛出
    // 「Connection closed before full header was received」。
    //
    // 那个异常在 `_reload()` 把 state 重置成干净的**之后**才落地，于是把
    // `sessionsError` / `Transcript.error` 又写了回去。界面停在
    // 「连不上 cortexd」，而 cortexd 好端端地活着 —— 用户唯一的出路是
    // 手点重试。
    //
    // 这条路径比记忆面板那条命中得更早：会话列表与首个会话的消息是
    // **开机就发**的，凭据一续上（或本地 agent 一就绪）就正好撞上。
    final initialApi = ref.read(cortexApiProvider);
    if (!isGateClosed(initialApi)) {
      unawaited(_startSubjectObservation(initialApi));
    }

    ref.listen(cortexApiProvider, (_, next) {
      _requestSeq++;
      // ★ **凭据没了 ≠ 换了后端。**
      //
      // 这条监听的本意是「数据源翻了（mock ↔ 真后端、换了部署地址）就
      // 重新拉一遍」，而 `_reload()` 的第一件事是 `state = ChatState(...)`
      // —— 把会话列表、当前这条对话的全部消息清成空。
      //
      // 掉回登录门时 `cortexApiProvider` 也会换代（换成 GateClosedApi），
      // 于是同一条监听把用户**正在看的那整段对话**一起清掉了。2026-08-30
      // 用户实报：「我输入会话内容，整个会话丢失，窗口闪一下全部重置了，
      // 需要重新输入重来」—— 那个「全部重置」有一半是在这里发生的
      // （另一半是 AppShell 被登录页整个替换）。
      //
      // 没有凭据时该做的只有一件：把在飞的请求作废（它们必然 401）。
      // 屏幕上的东西原样留着，重新登录之后凭据回来、api 再换一代，
      // 那时才走 `_reload()` 把它们刷新。
      if (isGateClosed(next)) {
        unawaited(_cancelStream());
        return;
      }
      final requestSeq = _requestSeq;
      final subjectReady = _startSubjectObservation(next);
      final transition = _refreshAfterBackendSwap(
        next,
        requestSeq: requestSeq,
        subjectReady: subjectReady,
      );
      // `send()` 也必须等完整的主体切换结束，而不只是身份字段返回：
      // 换账号时 `_reload()` 还要清掉同 session id 的旧缓存；抢在它前面
      // 发出去会把 B 的消息写进 A 的状态，随后又被刷新清掉。
      _subjectReady = transition;
      unawaited(transition);
    });
    Future.microtask(_reload);
    return const ChatState();
  }

  CortexApi get _api => ref.read(cortexApiProvider);

  Future<bool> _startSubjectObservation(CortexApi api) {
    _subjectApi = api;
    final ready = _observeSubject(api);
    _subjectReady = ready;
    unawaited(ready);
    return ready;
  }

  /// 主体不是 API 实例。token 正常续期也会换实例（且旧 HTTP client 会被
  /// dispose），把实例变化当账号变化会把用户刚打的字和项目归属一起清掉。
  ///
  /// 身份由「账号 id + 部署」组成：同号续期保留内存态，换号或换部署清掉
  /// 那些只按 session id 存放、同 id 撞车就会串到另一个主体的缓存。
  Future<bool> _observeSubject(CortexApi api) async {
    final epoch = _nextSubjectEpoch++;
    final backend = api is HttpCortexApiBase
        ? api.computerTraceBackendIdentity
        : null;
    final deployment = (backend?.deployment ?? backend?.endpoint)?.toString();

    String? userId;
    try {
      final account = await api.whoAmI().timeout(_subjectLookupTimeout);
      userId = switch (account?.userId.trim()) {
        final id? when id.isNotEmpty => id,
        _ => null,
      };
    } on Object {
      // 身份服务暂时失败不能证明换了人。部署仍可单独证明主体边界变化。
    }
    if (!ref.mounted) return false;

    _subjectResults[epoch] = (deployment: deployment, userId: userId);
    final decision = Completer<bool>();
    _subjectDecisions[epoch] = decision;
    while (true) {
      final next = _subjectResults.remove(_nextSubjectEpochToApply);
      if (next == null) break;
      final nextDecision = _subjectDecisions.remove(_nextSubjectEpochToApply);
      _nextSubjectEpochToApply++;

      final previous = _lastSubject;
      _lastSubject = next;
      final changed = previous != null && _subjectChanged(previous, next);
      if (changed) _clearSubjectScopedState();
      nextDecision?.complete(changed);
    }
    return decision.future;
  }

  /// API 换代后的刷新分成两条路。
  ///
  /// 同账号 token 续期只换了 HTTP 客户端；会话、当前选中项和历史都没有
  /// 换主体。把整份 `ChatState` 重置会让用户眼前的对话闪空，并且会把已经
  /// 收到的半截回答丢掉。这里只撤掉旧客户端的订阅，再从新客户端重挂仍在
  /// 运行的轮次。账号或部署变化仍走完整 `_reload()`，这是隔离边界。
  Future<void> _refreshAfterBackendSwap(
    CortexApi api, {
    required int requestSeq,
    required Future<bool> subjectReady,
  }) async {
    final changed = await subjectReady;
    if (_stale(requestSeq) || !identical(_api, api)) return;
    if (changed) {
      await _reload();
      return;
    }

    final running = state.streamingTurns.keys.toList(growable: false);
    final interruptedTranscripts = state.transcripts.entries
        .where(
          (entry) =>
              entry.value.loading ||
              entry.value.loadingEarlier ||
              entry.value.error != null,
        )
        .map((entry) => entry.key)
        .toList(growable: false);
    await _cancelStream();
    if (_stale(requestSeq) || !identical(_api, api)) return;
    for (final sessionId in interruptedTranscripts) {
      final transcript = state.transcripts[sessionId];
      if (transcript != null) {
        _putTranscript(
          sessionId,
          transcript.copyWith(
            loading: false,
            loadingEarlier: false,
            error: null,
          ),
        );
      }
    }
    await loadSessions();
    if (_stale(requestSeq) || !identical(_api, api)) return;
    for (final sessionId in interruptedTranscripts) {
      unawaited(loadTranscript(sessionId));
    }
    for (final sessionId in running) {
      if (state.streamingTurns.containsKey(sessionId)) {
        unawaited(_tryAttach(sessionId, recovering: true));
      }
    }
  }

  bool _subjectChanged(
    ({String? deployment, String? userId}) previous,
    ({String? deployment, String? userId}) next,
  ) {
    // 已经从旧 API 证明过主体，新一代却答不出同一份身份时不能继续沿用
    // 那些裸 session id 缓存。只有「同账号」被成功证明才叫续期。
    final userChanged =
        previous.userId != null && previous.userId != next.userId;
    final deploymentChanged =
        previous.deployment != null && previous.deployment != next.deployment;
    return userChanged || deploymentChanged;
  }

  void _clearSubjectScopedState() {
    _pendingProjectAssignment.clear();
    _cloudByChoice.clear();
    ref.read(sessionAssistantProvider.notifier).clear();
    if (state.pendingNewChat != null) {
      state = state.copyWith(pendingNewChat: null);
    }
  }

  // -------------------------------------------------------------- lifecycle

  Future<void> _reload() async {
    await _cancelStream();
    if (!ref.mounted) return;
    state = ChatState(
      sessionsLoading: true,
      // The toggle is a view preference, not backend data — a source swap
      // should not silently re-hide what the user asked to see.
      showArchived: state.showArchived,
      // ⚠️ 同一个道理，而且这一条是**实测撞出来的**：`build()` 末尾排了一个
      // `Future.microtask(_reload)`，所以「首次读到这个 controller」与
      // 「用户点新对话」之间只隔着一个 microtask —— 从智能体卡片点进来时
      // 正好是这个顺序（那一下同时创建 controller 并 startNewChat）。
      // 不带上它的话，刚开的白纸会被这次重置抹掉，用户被扔回上一条会话，
      // 而他挑的人设也一起没了，全程无报错。
      //
      // 换后端时同理：「我正要开一条新对话」是用户的意图，不是后端数据。
      pendingNewChat: state.pendingNewChat,
    );
    await loadSessions();
  }

  /// Every `state =` below sits behind a [Ref.mounted] check.
  ///
  /// Not defensive noise: this runs after an `await`, and the provider can be
  /// gone by then. Two ways in — the app shutting down while the first load is
  /// still in flight, and (much more likely now) `SyncController` calling this
  /// from a WebSocket bump at a moment it does not control. Writing to a
  /// disposed `Ref` throws out of a future nobody awaits, which surfaces as an
  /// unhandled async error rather than anything the UI can act on.
  Future<void> loadSessions() async {
    if (!ref.mounted) return;
    final seq = _requestSeq;
    state = state.copyWith(sessionsLoading: true, sessionsError: null);
    try {
      final remote = await _api.sessions(includeArchived: state.showArchived);
      if (_stale(seq)) return;
      final merged = _mergeSessions(remote);
      // ⚠️ **白纸不能被自动选中顶掉。**
      //
      // 这里原先是 `activeSessionId ?? merged.first.id`：没有当前会话就挑
      // 第一条。惰性建会话之后「没有当前会话」多了第二种含义 —— 用户刚点了
      // 新对话 —— 于是任何一次刷新（WebSocket 推一下、别的设备改了什么）
      // 都会把他**拉回上一条会话**，而他正打字打到一半。
      //
      // `pendingNewChat` 就是用来分辨这两种 null 的：它非空 = 这是一张
      // 用户要的白纸，别动它。
      final onBlankPage = state.pendingNewChat != null;
      final active =
          state.activeSessionId ??
          (onBlankPage || merged.isEmpty ? null : merged.first.id);
      state = state.copyWith(
        sessions: merged,
        sessionsLoading: false,
        activeSessionId: active,
      );
      if (active != null) unawaited(_ensureTranscript(active));
      unawaited(_refreshRunningSessions(seq, _api));
    } on CortexApiException catch (e) {
      if (_stale(seq)) return;
      state = state.copyWith(
        sessionsLoading: false,
        sessionsError: e.message,
        // Drafts only exist on this device; dropping them because the daemon
        // is momentarily unreachable would destroy work the user can still see.
        sessions: state.sessions.where((s) => s.isLocalDraft).toList(),
      );
    } on Object catch (e) {
      if (_stale(seq)) return;
      state = state.copyWith(sessionsLoading: false, sessionsError: '$e');
    }
  }

  /// 拉取服务端跨设备运行中会话列表，合并到 [ChatState.unfinished]。
  ///
  /// 返回 `null`（老后端 404 / 网络失败 / 测试替身）时不动本地 `unfinished`；
  /// 返回权威快照时同步增删，并始终保留本客户端当前仍在流式接收的会话。
  Future<void> _refreshRunningSessions(int seq, CortexApi api) async {
    final remoteRunning = await api.runningSessions();
    if (remoteRunning == null || !_requestStillCurrent(seq, api)) return;
    final next = {...remoteRunning, ...state.streamingTurns.keys};
    if (setEquals(next, state.unfinished)) return;
    state = state.copyWith(unfinished: next);
  }

  /// Reconciles the daemon's list with what is on screen.
  ///
  /// A plain replace loses three things:
  ///
  /// * **Local drafts.** [createSession] mints a ULID client-side and shows the
  ///   session immediately; the daemon only learns of it when the first turn
  ///   commits. Before that, a refresh — now triggered by any WebSocket bump,
  ///   including one caused by somebody else's device — would make the session
  ///   the user is typing in vanish.
  /// * **The "未同步" flag.** When the draft's id does come back from the
  ///   server, that *is* the write receipt: the remote row carries
  ///   `isLocalDraft == false`, so the badge clears itself.
  /// * **Local-only edits.** A rename against a daemon without
  ///   `PATCH /sessions/{id}` lives only here. Letting the next refresh
  ///   overwrite it would make the rename appear to work and then silently
  ///   undo itself a second later — worse than refusing outright.
  List<ChatSession> _mergeSessions(List<ChatSession> remote) {
    final remoteIds = remote.map((s) => s.id).toSet();
    final unconfirmed = state.sessions.where(
      (s) => s.isLocalDraft && !remoteIds.contains(s.id),
    );
    final overrides = {
      for (final s in state.sessions)
        if (s.hasLocalOverrides) s.id: s,
    };
    final reconciled = [
      for (final s in remote)
        if (overrides[s.id] case final local?)
          s.copyWith(
            title: local.title,
            titleIsCustom: local.titleIsCustom,
            archived: local.archived,
            workspace: local.workspace,
            projectId: local.projectId,
            hasLocalOverrides: true,
          )
        else
          s,
    ];
    return [...unconfirmed, ...reconciled];
  }

  // ---------------------------------------------------------------- sessions

  void selectSession(String id) {
    if (state.activeSessionId == id) return;
    // An in-flight generation belongs to the session that started it; keep it
    // running and just look away. Cancelling on every sidebar click would lose
    // work the user did not ask to discard.
    state = state.copyWith(
      activeSessionId: id,
      sendError: null,
      // 点开了别的会话 = 那张白纸不要了。攒着的项目/人设跟着作废，
      // 否则它们会在下一次「新对话」时莫名其妙地生效
      pendingNewChat: null,
      // 打开它就等于「看过了」。留着的话，那个「跑完了」的标记会一直挂在
      // 一个用户正盯着的会话上
      finished: state.finished.contains(id)
          ? ({...state.finished}..remove(id))
          : state.finished,
    );
    unawaited(_ensureTranscript(id));
    unawaited(_tryAttach(id));
  }

  /// 打开一个会话时，看看它是不是还有一轮在跑；在就挂上去接着看。
  ///
  /// # 这是「关掉浏览器活还在干」唯一看得见的出口
  ///
  /// 轮次跑在服务端一个独立的 task 里，客户端断开不会中止它。缺的一直是
  /// 回来的路 —— 在这条之前，人回来只能等 episode 落库。
  ///
  /// # 三种「不挂」都要静悄悄
  ///
  /// 没在跑（404）、这个后端答不了这条路由（旧 agent）、网络不好 —— 三种
  /// 都是常态而非故障。任何一种弹出错误框，代价是**每打开一个旧会话都弹
  /// 一次**，而它本来什么都不该发生。
  Future<void> _tryAttach(String sessionId, {bool recovering = false}) async {
    // **这个会话**本地已经有一条流在跑就别再挂一次 —— 会收到两份同样的事件。
    //
    // ⚠️ 判据是「这条会话」，不是「有没有任何流」。后者在多会话并跑之后
    // （2026-09-02）会把一条真的需要挂上去的会话挡在门外：另一条会话正在跑，
    // 而这条刚被打开、服务端那一轮还在跑着 —— 用户看到的是一片静止的历史，
    // 而它其实正在长
    if (_live.containsKey(sessionId)) return;

    final Stream<ChatEvent> stream;
    try {
      stream = _api.attachChat(sessionId);
    } on Object catch (error, stackTrace) {
      if (recovering && state.streamingTurns.containsKey(sessionId)) {
        _recoverInterruptedAttach(sessionId, error, stackTrace);
      }
      return;
    }

    // 先挂上再建 streaming 状态：反过来的话，挂失败会在界面上留下一个
    // 永远转圈的「正在生成」
    late final StreamSubscription<ChatEvent> sub;
    var started = false;
    // 连上了却一个字节都不回的重挂，也要有个尽头。
    //
    // 这一段还没有 streaming 状态可占，所以它不会像发送那条一样把界面卡住
    // ——漏掉的是一条永远挂着的连接。**静悄悄地收掉**：挂不上本来就是常态，
    // 见方法文档那三种。第一条事件到了之后交给全局那条看门狗
    Timer? firstEvent;
    firstEvent = Timer(idleTimeout, () {
      if (!started) {
        unawaited(sub.cancel());
        if (recovering && state.streamingTurns.containsKey(sessionId)) {
          _recoverInterruptedAttach(
            sessionId,
            CortexApiException('断线后重挂没有收到这一轮的任何事件，已经停止等待。'),
            StackTrace.current,
          );
        }
      }
    });
    sub = stream.listen(
      (event) {
        // ⚠️ **心跳不算「它确实在跑」。**
        //
        // 心跳现在会浮到这一层（判活要它），而它只说明连接开着 —— 说明不了
        // 这一轮有内容。拿它提升 `started` 的话：重挂到一条「已注册但永不
        // 产出」的 run 时，界面会转圈，流结束时 `_commit` 还会落一条空的
        // 助手气泡（那一层没有空内容保护）。
        //
        // 让心跳直接落到下面的 `_onEvent`：`streaming` 还是 null，那里会
        // 直接返回，纯 ping 的连接于是被 `firstEvent` 那条定时器静悄悄收掉
        // —— 正是这条路本来的设计（挂不上是常态，不该弹错）。
        if (!started && (recovering || event is! ChatHeartbeatEvent)) {
          started = true;
          firstEvent?.cancel();
          firstEvent = null;
          // 重挂拿到的第一条事件就意味着「它确实在跑」。这时才建 streaming
          // 状态，`_onEvent` 后面那一串才有东西可改
          _live[sessionId] = _LiveTurn(sessionId)..sub = sub;
          final previous = state.streamingTurns[sessionId];
          state = state.copyWith(
            streamingTurns: {
              ...state.streamingTurns,
              sessionId: StreamingTurn(
                messageId: previous?.messageId ?? Ulid.generate(),
                sessionId: sessionId,
                startedAt: previous?.startedAt ?? DateTime.now(),
              ),
            },
            sendError: null,
          );
        }
        _onEvent(sessionId, event);
      },
      // 挂不上（404 / 旧后端 / 断网）一律当成「没在跑」，见方法文档
      onError: (Object e, StackTrace st) {
        firstEvent?.cancel();
        if (started) {
          _onError(sessionId, e, st);
        } else if (recovering && state.streamingTurns.containsKey(sessionId)) {
          _recoverInterruptedAttach(sessionId, e, st);
        }
      },
      onDone: () {
        firstEvent?.cancel();
        if (started) {
          _onDone(sessionId);
        } else if (recovering && state.streamingTurns.containsKey(sessionId)) {
          _recoverInterruptedAttach(
            sessionId,
            const CortexApiException('断线后重挂在本轮的终态前结束。'),
            StackTrace.current,
          );
        }
      },
      cancelOnError: true,
    );
  }

  /// 重挂失败时把本地那一轮收成一个明确结果。
  ///
  /// 404 表示服务端已经没有这轮可挂：它可能刚完成，于是清掉转圈状态并
  /// 重新拉服务端历史。其它错误保留已经收到的文字，按普通连接中断收尾，
  /// 文案会说明服务端那一轮可能仍在运行。两条路都不能让旧 spinner 永久
  /// 占住输入框。
  void _recoverInterruptedAttach(
    String sessionId,
    Object error,
    StackTrace stackTrace,
  ) {
    if (!ref.mounted || !state.streamingTurns.containsKey(sessionId)) return;
    if (error is CortexApiException && error.statusCode == 404) {
      _live.remove(sessionId)?.dispose();
      _dropTurn(sessionId);
      state = state.copyWith(
        unfinished: {...state.unfinished}..remove(sessionId),
      );
      unawaited(loadTranscript(sessionId));
      return;
    }
    _onError(sessionId, error, stackTrace);
  }

  /// 新建一个本地草稿会话。[projectId] 非空时它属于那个项目。
  ///
  /// ## 分组是**在第一轮结束之后**才补到服务端的
  ///
  /// 草稿只活在这台设备上，服务端要到第一次 `POST /chat` 才知道有这个 id。
  /// 而 `POST /chat` 的请求体里没有 `project_id`（也不该有：那是会话的属性，
  /// 不是这一句话的属性）。所以这里只记下待办，等 [_commit] 看到这一轮真的
  /// 落了地，再补一次 `PATCH /sessions/{id}`。
  ///
  /// 反过来先 PATCH 是不行的：那时服务端上还没有这一行，只会拿回 404。
  /// 开一张**白纸** —— 不建会话，只把当前选中清空。
  ///
  /// # 为什么这不是 [createSession]
  ///
  /// 从前点「新对话」就立刻 mint 一条草稿塞进左栏。于是每一次「我看看能干
  /// 什么」都留下一行「新会话」，用户回头看见一列自己从没说过话的对话。
  /// 2026-08-23 用户报的正是这个。
  ///
  /// 惰性化的落点在 [send]：那里本来就有 `?? createSession()` 的兜底，
  /// 所以「真的开口才建」几乎是白送的 —— 唯一要接住的是**上下文**
  /// （从哪个项目、哪个智能体点进来的），那就是 [PendingNewChat]。
  ///
  /// # ⚠️ 附件入口也要走 [materializeSession]
  ///
  /// 粘贴/拖一张图进来同样算「开口」（[`AttachmentController`] 需要一个真实
  /// 的 sessionId 才能挂上传）。少了那一处，白纸状态下拖文件会静默落进一个
  /// 不存在的会话桶里 —— 上传成功、界面上什么都没有。
  void startNewChat({String? projectId, String? assistantId}) {
    state = state.copyWith(
      activeSessionId: null,
      pendingNewChat: PendingNewChat(
        projectId: projectId,
        assistantId: assistantId,
      ),
      sendError: null,
    );
  }

  /// 在白纸上换人设 —— 只动攒着的那份，不碰项目归属。
  ///
  /// 有会话时什么都不做：那种情况该走
  /// [`SessionAssistantNotifier.bind`]，它按 sessionId 存。
  ///
  /// ⚠️ 不能用 [startNewChat] 代替：那个会把 [PendingNewChat] 整个换掉，
  /// 于是「在某个项目里点新对话、再挑一个人设」会**悄悄丢掉项目归属** ——
  /// 对话建出来落在项目外面，而用户什么都没看见。
  void setPendingAssistant(String? assistantId) {
    if (state.activeSessionId != null) return;
    state = state.copyWith(
      pendingNewChat: PendingNewChat(
        projectId: state.pendingNewChat?.projectId,
        assistantId: assistantId,
      ),
    );
  }

  /// 把白纸兑现成一条真的会话，连同它攒着的项目与人设。
  ///
  /// 幂等地只在 `activeSessionId == null` 时有意义；已经有会话时直接返回它。
  String materializeSession() {
    final existing = state.activeSessionId;
    if (existing != null) return existing;

    final pending = state.pendingNewChat;
    final id = createSession(projectId: pending?.projectId);

    // 人设要在会话真的存在之后才绑得上（绑定是按 sessionId 存的）。
    // ⚠️ 这一步漏掉的表现极其隐蔽：模型照常回答，只是用的是默认人设，
    // 而用户以为自己选过了 —— `assistants_page.dart` 那段注释也写着同一件事
    final assistantId = pending?.assistantId;
    if (assistantId != null) {
      ref.read(sessionAssistantProvider.notifier).bind(id, assistantId);
    }
    return id;
  }

  String createSession({String? projectId}) {
    // 白纸已经兑现（或者被显式建会话覆盖）——攒着的上下文不能留到下一次
    final session = ChatSession(
      id: Ulid.generate(),
      title: '新会话',
      updatedAt: DateTime.now(),
      projectId: projectId,
      isLocalDraft: true,
    );
    if (projectId != null) _pendingProjectAssignment[session.id] = projectId;
    state = state.copyWith(
      sessions: [session, ...state.sessions],
      activeSessionId: session.id,
      // Marked loaded so the transcript view does not try to fetch a session
      // the daemon has never heard of and render a 404 as a failure.
      transcripts: {
        ...state.transcripts,
        session.id: const Transcript(loadedFromServer: true),
      },
      sendError: null,
      // 白纸没了 —— 留着的话下一次 `materializeSession` 会把这一次的项目
      // 归属安到另一条会话头上
      pendingNewChat: null,
    );
    return session.id;
  }

  void setShowArchived(bool value) {
    if (state.showArchived == value) return;
    state = state.copyWith(showArchived: value);
    // Refetch rather than filter locally: archived sessions were never sent,
    // so there is nothing local to reveal.
    unawaited(loadSessions());
  }

  /// Renames a session.
  ///
  /// Rethrows a genuine failure so the dialog can show it; an *unsupported*
  /// endpoint is not a failure the user can act on, so the change is kept
  /// locally and flagged instead.
  Future<void> renameSession(String id, String title) async {
    final trimmed = title.trim();
    if (trimmed.isEmpty) return;
    await _patch(
      id,
      call: () => _api.updateSession(id, title: trimmed),
      local: (s) => s.copyWith(
        title: trimmed,
        titleIsCustom: true,
        hasLocalOverrides: true,
      ),
    );
  }

  /// Archives or restores. **Not** deletion: episodes, attachments and the
  /// memory extracted from them are untouched, which is why no confirmation
  /// dialog threatens permanence.
  Future<void> setArchived(String id, bool archived) async {
    await _patch(
      id,
      call: () => _api.updateSession(id, archived: archived),
      local: (s) => s.copyWith(archived: archived, hasLocalOverrides: true),
    );
    // An archived session that is still selected would leave the transcript on
    // screen with no matching row in the list.
    if (archived && !state.showArchived && state.activeSessionId == id) {
      final next = state.visibleSessions.where((s) => s.id != id).firstOrNull;
      state = state.copyWith(activeSessionId: next?.id);
      if (next != null) unawaited(_ensureTranscript(next.id));
    }
  }

  /// 置顶 / 取消置顶。
  ///
  /// # ⚠️ 要核对回来的那条真的变了
  ///
  /// 老服务端不认得 `pinned`：它**不会报错**，只是静默忽略这个字段并回
  /// 200 带着原样的会话。走 [_patch] 的话那条原样的记录会被写回状态，
  /// 于是界面上那一行当场跳回原位 —— 用户看到的是「点了一下，它抖了一下
  /// 又回来了」，而没有任何地方说得清为什么。
  ///
  /// 所以这里不走 [_patch]，自己核对一次。返回一句要说给用户的话；
  /// `null` = 一切正常，不必打扰他。
  Future<String?> setPinned(String id, bool pinned) async {
    try {
      final updated = await _api.updateSession(id, pinned: pinned);
      if (!ref.mounted) return null;
      if (updated.pinned != pinned) {
        return '这个部署还不支持置顶会话 —— 它是个老版本的服务端。';
      }
      _replaceSession(
        id,
        (s) => updated.copyWith(isLocalDraft: s.isLocalDraft),
      );
      return null;
    } on CortexApiException catch (e) {
      if (!ref.mounted) return null;
      // 这一次请求体里**只有 `pinned`**，而 `pinned` 是个 bool，没有别的
      // 校验会失败。所以老服务端那句「请求体里没有任何要改的字段」
      // 与 404「没有这条路由」是同一件事：它不认识这个字段
      if (e.isUnsupported || e.statusCode == 400) {
        return '这个部署还不支持置顶会话 —— 它是个老版本的服务端。';
      }
      return e.message;
    } on Object catch (e) {
      if (!ref.mounted) return null;
      return '$e';
    }
  }

  /// 分叉：带着历史开一条新会话并切过去。**旧会话不动。**
  ///
  /// [upToEpisodeId] 给了就截到那条消息（含）——「从这里分叉」。
  ///
  /// 与 [setPinned] 同款地返回一句要说给用户的话（`null` = 成功，不打扰）：
  /// 分叉入口有两处（会话菜单、消息动作），异常在这里收敛成一句话，
  /// 两处就不必各自写一遍 catch —— 判据只算一处。
  ///
  /// 新会话**整条插进列表再选中**，不等下一次 `loadSessions`：等的话，
  /// 切过去的那一瞬列表里没有这一行，侧栏会闪一下「选中了一个不存在的会话」。
  Future<String?> forkSession(String id, {String? upToEpisodeId}) async {
    try {
      final forked = await _api.forkSession(id, upToEpisodeId: upToEpisodeId);
      if (!ref.mounted) return null;
      state = state.copyWith(sessions: [forked, ...state.sessions]);
      selectSession(forked.id);
      return null;
    } on CortexApiException catch (e) {
      if (!ref.mounted) return null;
      return e.message;
    } on Object catch (e) {
      if (!ref.mounted) return null;
      return '$e';
    }
  }

  /// 移入项目，[projectId] 为 null 表示移出（变未分组）。
  ///
  /// 项目里的会话数变了，所以顺手让项目列表重拉一次 —— 那个数字会出现在
  /// 删除确认里（「里面的 N 个会话不会被删除」），而一个说错数的确认框
  /// 正好摧毁它唯一的作用。
  Future<void> moveSessionToProject(String id, String? projectId) async {
    _pendingProjectAssignment.remove(id);
    await _patch(
      id,
      call: () => _api.moveSessionToProject(id, projectId),
      local: (s) => s.copyWith(projectId: projectId, hasLocalOverrides: true),
    );
    if (!ref.mounted) return;
    unawaited(ref.read(projectControllerProvider.notifier).load());
  }

  /// 建在项目里、但服务端还不知道的草稿：会话 id → 项目 id。
  ///
  /// 只在内存里，重启即忘 —— 一个从没发过消息的草稿本来也不会留下。
  final Map<String, String> _pendingProjectAssignment = {};

  @visibleForTesting
  String? pendingProjectForTest(String sessionId) =>
      _pendingProjectAssignment[sessionId];

  /// 把建会话时选的项目补给服务端。**在这一轮开始之前，而且要等它。**
  ///
  /// # 为什么不能等第一轮跑完
  ///
  /// 沙箱容器与工作区卷按「owner + 项目」分（服务端 `DelegatedScope::key`）。
  /// 服务端是在**收到 /chat 的那一刻**去库里读这个会话属于哪个项目的 ——
  /// 那时项目还没补上的话，这一轮就落进**未分组**那个容器，而它是所有
  /// 没分组会话共用的。
  ///
  /// 真机上就是这么表现的：新建项目、发第一句、让它写个文件，文件进了默认
  /// 沙箱；第二轮起才进项目沙箱，于是**第一轮写的东西再也看不见**。
  /// 生产上留下的证据是同一个 owner 名下并排两套容器与两个卷。
  ///
  /// 这与紧邻的 [`_ensureLocalWorkspace`] 是同一条道理，它的注释写着
  /// 「等 turn 造好再绑就晚了」—— 项目也一样晚。
  ///
  /// # 原来的理由（「服务端现在才确实有这一行会话」）是错的
  ///
  /// `PATCH /sessions/{id}` **不要求会话已经存在**：它只是往事件流里追加
  /// 一条，状态行随之物化。实测对一个从未出现过的 id PATCH 回 200，
  /// 响应里带着 `project_id`。404 的是 `GET`（它要有消息才有 transcript），
  /// 两者被混为一谈了。
  ///
  /// # 失败就不发这一轮
  ///
  /// 与 [`_ensureLocalWorkspace`] 同样的取舍：分组没存上就发出去，等于把
  /// 文件写进一个用户没打算用的工作区 —— 而那件事**没有任何提示**，
  /// 等他发现时东西已经在另一个卷里了。宁可当场说「没发出去，再试一次」。
  Future<bool> _flushPendingProject(
    String sessionId, {
    required CortexApi api,
    required int requestSeq,
  }) async {
    final projectId = _pendingProjectAssignment[sessionId];
    if (projectId == null) return true;
    try {
      final updated = await api.moveSessionToProject(sessionId, projectId);
      if (!_requestStillCurrent(requestSeq, api)) return false;
      _pendingProjectAssignment.remove(sessionId);
      _replaceSession(
        sessionId,
        (s) => updated.copyWith(isLocalDraft: s.isLocalDraft),
      );
      return true;
    } on Object catch (e) {
      if (!_requestStillCurrent(requestSeq, api)) return false;
      state = state.copyWith(
        sendError:
            '这个会话还没归到项目里，先发消息会让文件落进默认工作区。'
            '请再试一次（$e）',
      );
      return false;
    }
  }

  /// Binds a workspace. The daemon validates the path and its rejection message
  /// is written to be read by the user, so it is allowed to propagate.
  Future<void> bindWorkspace(String id, String root) async {
    final trimmed = root.trim();
    if (trimmed.isEmpty) return;
    await _bindWorkspace(id, trimmed);
  }

  Future<void> unbindWorkspace(String id) async => _bindWorkspace(id, null);

  /// 换云沙箱卷里的子目录。[name] 为 null = 回到卷根。
  ///
  /// # 为什么不走 [_patch] 那条「服务端不认就本地记着」的回落
  ///
  /// 那条回落是给「改名 / 归档」这类**纯客户端也说得通**的东西准备的：
  /// 服务端没这条路由时，本地留一份带标记的改动仍然对用户有意义。
  ///
  /// 这一条不一样：它决定的是**容器里 agent 的根目录**，而那个判断只在
  /// 服务端做。本地记一份「我选了 client-a」而服务端不知道，界面会显示
  /// 那个名字，agent 却仍然在卷根上写文件 —— 一个不报错的谎。
  /// 所以失败就让它失败，由调用方把服务端那句话原样显示出来。
  Future<void> setContainerWorkspace(String id, String? name) async {
    final updated = await _api.setContainerWorkspace(id, name);
    if (!ref.mounted) return;
    // 用服务端回来的那份，而不是把 `name` 直接写进状态：服务端才是权威，
    // 而它可能规范化过（比如去掉首尾空白）
    _replaceSession(
      id,
      (s) => s.copyWith(containerWorkspace: updated.containerWorkspace),
    );
  }

  /// 用户对这个会话显式选了「云端」。见 [_ensureLocalWorkspace]。
  final Set<String> _cloudByChoice = {};

  bool isCloudByChoice(String id) => _cloudByChoice.contains(id);

  /// 「云端」：这一轮交给远端 agent 跑，本机不落地任何目录。
  Future<void> chooseCloud(String id) async {
    _cloudByChoice.add(id);
    await unbindWorkspace(id);
  }

  /// 绑一个本机目录。会**取消**之前选的「云端」——两者互斥，
  /// 而让一个会话同时带着「用户要云端」和「绑着本机目录」两个事实，
  /// 下一次读到的人必然要在某处再判一遍谁赢。
  Future<void> chooseLocalWorkspace(String id, String path) async {
    _cloudByChoice.remove(id);
    await bindWorkspace(id, path);
  }

  /// 在默认根目录下开一个命名工作空间并绑上。
  ///
  /// [projectId] 给「这个工作空间就是那个项目在本机的落地目录」用：带上它，
  /// 项目改名之后不会再建第二个文件夹。
  Future<void> createLocalWorkspace(
    String id,
    String name, {
    String? projectId,
  }) async {
    final path = await _api.createLocalWorkspace(
      name: name,
      projectId: projectId,
    );
    await chooseLocalWorkspace(id, path);
  }

  /// 首轮之前，为没选工作区的**新建**会话在默认根目录下开一个按日期时间
  /// 命名的文件夹。
  ///
  /// # 三个前提缺一不可
  ///
  /// - `kLocalAgentSupported` —— Web 上没有本机可落。
  /// - `isLocalDraft` —— **这个会话是刚在这台机器上新建的**。少了它，一个在
  ///   浏览器里建、正在云端跑的会话只要在桌面端发过一句话，就被劫持到本机，
  ///   而两边指着完全不同的文件系统（那正是 `session.runtime` 要防的事）。
  /// - 没绑过、也没选过云端。
  ///
  /// # 为什么失败要挡住这一轮
  ///
  /// 桌面端的默认是「跑在本机」。落不下来还照发的话，这一轮会静默跑到云端 ——
  /// 文件写去了另一个文件系统，而界面上什么都没说。唯一的例外是**后端根本
  /// 没有这条路由**（对着一个纯 cortexd）：那种情况下「没有本机」是事实，
  /// 不是故障。
  Future<bool> _ensureLocalWorkspace(
    String id, {
    required CortexApi api,
    required int requestSeq,
  }) async {
    if (!kLocalAgentSupported || _cloudByChoice.contains(id)) return true;
    final session = state.sessions.firstWhereOrNull((s) => s.id == id);
    if (session == null || !session.isLocalDraft) return true;
    if (session.workspace != null) return true;
    try {
      // 归属了项目就落在**那个项目的本机目录**里，而不是一个按时间命名的
      // 新文件夹 —— 「工作空间就是项目在本机的落地目录」，一个概念两个身体：
      // 项目 P 在云端是卷 cortex-ws-<owner>--p-<hash>，在这台机器上是 <根>/P。
      //
      // 带上 project_id，于是项目改名之后不会再建第二个文件夹（agent 那侧
      // 按 id 记账、按名字建）
      final project = _projectOf(session.projectId);
      final bound = project == null
          ? await api.autoBindLocalWorkspace(id)
          : await _bindProjectDir(
              id,
              project,
              api: api,
              requestSeq: requestSeq,
            );
      if (!_requestStillCurrent(requestSeq, api)) return false;
      if (bound != null) {
        _replaceSession(
          id,
          (s) => s.copyWith(workspace: Workspace(root: bound)),
        );
      }
      return true;
    } on CortexApiException catch (e) {
      if (!_requestStillCurrent(requestSeq, api)) return false;
      if (e.isUnsupported) return true;
      state = state.copyWith(sendError: '开不出这次对话的工作目录：${e.message}');
      return false;
    }
  }

  Project? _projectOf(String? id) => id == null
      ? null
      : ref
            .read(projectControllerProvider)
            .projects
            .firstWhereOrNull((p) => p.id == id);

  /// 建（或找回）项目的本机目录并绑上，回绑定后的规范化路径。
  Future<String?> _bindProjectDir(
    String sessionId,
    Project project, {
    required CortexApi api,
    required int requestSeq,
  }) async {
    final dir = await api.createLocalWorkspace(
      name: project.name,
      projectId: project.id,
    );
    if (!_requestStillCurrent(requestSeq, api)) return null;
    return api.bindLocalWorkspace(sessionId, dir);
  }

  /// The local agent owns this binding, so ask it first.
  ///
  /// `PUT /local/workspaces/{id}` never touches the network — which is exactly
  /// why it exists. Binding used to ride `PATCH /sessions/{id}`, and that broke
  /// twice over: offline the forward 502'd *after* the binding had already been
  /// written to disk, and online the daemon answered `workspace: null` (the
  /// local agent nulls it on the way out) so [_patch]'s wholesale session
  /// replacement put the UI straight back to "unbound".
  ///
  /// Only the workspace field is merged here — everything else in the session
  /// (title, message count) still comes from the daemon, and this route
  /// deliberately does not return those.
  ///
  /// Against a plain cortexd the route is absent and the old `PATCH` path takes
  /// over — but **binding there is now refused**, deliberately. The server has
  /// no execution environment: its file tools would touch the *server's* disk,
  /// which is neither your machine nor a throwaway container. The daemon
  /// answers 400 with a message naming the two paths that do work (desktop app,
  /// or `cortex-local` on this machine), and that message is what the user sees.
  ///
  /// Unbinding still goes through: an old session may carry a server-side
  /// binding from before this change, and refusing to clear it would weld it on.
  Future<void> _bindWorkspace(String id, String? path) async {
    try {
      final bound = await _api.bindLocalWorkspace(id, path);
      if (!ref.mounted) return;
      _replaceSession(
        id,
        // `copyWith` takes a sentinel default, so an explicit `null` here
        // really does clear the binding rather than leaving it alone
        (s) => s.copyWith(
          workspace: bound == null ? null : Workspace(root: bound),
        ),
      );
      return;
    } on CortexApiException catch (e) {
      if (!e.isUnsupported) rethrow;
    }
    await _patch(
      id,
      call: () => path == null
          ? _api.updateSession(id, clearWorkspace: true)
          : _api.updateSession(id, workspace: path),
      local: (s) => s.copyWith(
        workspace: path == null ? null : Workspace(root: path),
        hasLocalOverrides: true,
      ),
    );
  }

  /// One shape for all four mutations: try the server, fall back to a flagged
  /// local edit **only** when the endpoint does not exist.
  ///
  /// The distinction matters. A 400 from the workspace validator ("整台机器不是
  /// 工作区") must reach the user unchanged — swallowing it and applying the
  /// binding locally would show a workspace that the agent will never honour.
  Future<void> _patch(
    String id, {
    required Future<ChatSession> Function() call,
    required ChatSession Function(ChatSession) local,
  }) async {
    try {
      final updated = await call();
      if (!ref.mounted) return;
      _replaceSession(
        id,
        (s) => updated.copyWith(isLocalDraft: s.isLocalDraft),
      );
    } on CortexApiException catch (e) {
      if (!ref.mounted) return;
      if (!e.isUnsupported) rethrow;
      _replaceSession(id, local);
    }
  }

  void _replaceSession(String id, ChatSession Function(ChatSession) update) {
    final sessions = [...state.sessions];
    final index = sessions.indexWhere((s) => s.id == id);
    if (index == -1) return;
    sessions[index] = update(sessions[index]);
    state = state.copyWith(sessions: sessions);
  }

  // ------------------------------------------------------------ history replay

  /// Fetches a session's messages the first time it is opened.
  ///
  /// Only ever runs when nothing is held for the session yet. A session the
  /// user has already talked in this run has its turns in memory, and merging a
  /// server replay into them would need identity for the *user* message too —
  /// which the client does not have, because it never learns the episode id of
  /// its own prompt. Refetching would therefore duplicate every user turn.
  Future<void> _ensureTranscript(String id) async {
    if (state.transcripts.containsKey(id)) return;
    final session = state.sessions.firstWhereOrNull((s) => s.id == id);
    if (session != null && session.isLocalDraft) return;
    await loadTranscript(id);
  }

  /// Fetches the **newest** page of a session.
  ///
  /// # ⚠️ 尾部是一轮**失败**时整个不重载
  ///
  /// 这个函数会拿服务端那份**整份替换**本地的 messages。绝大多数时候这是
  /// 对的（服务端是会话的权威），但有一种东西服务端**永远不会有**：
  /// 一轮失败的对话。
  ///
  /// 具体地：`/chat` 回 409（会话钉在一台关着的机器上）时，那个请求根本
  /// 没到任何 worker，于是**用户刚敲的那句话与那条报错都没有 episode**。
  /// 而同步信号一来（`sync_controller` 收到 bump 就重载活跃会话），
  /// 替换把两者一起抹掉 —— 用户看到的是「我刚发的话没了，报错也没了」。
  ///
  /// 那边本来有一道守卫（`streaming?.sessionId != active`），护的是**在飞**
  /// 的那一轮；而失败的一轮已经把 streaming 清空了，护不到。2026-08-27
  /// 实测复现：`[user, assistant/err]` 重载之后变成 `[]`。
  ///
  /// 判据**直接推导**（最后一条带不带 error），不新存一个字段：存下来的
  /// 状态迟早与真相漂开，而这里推导得出来。
  ///
  /// 代价写在明处：这条会话在用户再发一句话之前**不会跟着别的设备刷新**。
  /// 换来的是「他刚敲的那句话还在屏幕上」—— 两者之中后者重得多。
  /// 用户下一次 `send` 会把尾部换成一条正常的用户消息，重载随即恢复。
  Future<void> loadTranscript(String id) async {
    if (!ref.mounted) return;
    final current = state.transcripts[id] ?? const Transcript();
    if (current.loading) return;
    if (current.messages.lastOrNull?.error != null) {
      // debug 不 warn：这是正常的守卫命中，不是故障。而每次 bump 一条 WARN
      // 会把日志淹掉
      debugPrint('[chat] 尾部是一轮失败，跳过重载（$id）—— 那一轮服务端没有 episode');
      return;
    }
    final seq = _requestSeq;
    _putTranscript(id, current.copyWith(loading: true, error: null));

    try {
      final detail = await _api.sessionDetail(id, limit: kEpisodePage);
      if (_stale(seq)) return;
      _putTranscript(
        id,
        Transcript(
          messages: _messagesFromEpisodes(
            detail.episodes,
            persistence: detail.session.persistence,
          ),
          loadedFromServer: true,
          hasEarlier: detail.hasMore,
          cursor: detail.nextCursor,
        ),
      );
      // The detail response carries a fresher overview than the list did.
      _replaceSession(
        id,
        (s) => s.hasLocalOverrides
            ? s
            : detail.session.copyWith(isLocalDraft: s.isLocalDraft),
      );
    } on CortexApiException catch (e) {
      if (_stale(seq)) return;
      _putTranscript(
        id,
        (state.transcripts[id] ?? const Transcript()).copyWith(
          loading: false,
          // A session with no episodes yet is a 404 here, not a failure.
          error: e.statusCode == 404 ? null : e.message,
          loadedFromServer: e.statusCode == 404,
        ),
      );
    } on Object catch (e) {
      if (_stale(seq)) return;
      _putTranscript(
        id,
        (state.transcripts[id] ?? const Transcript()).copyWith(
          loading: false,
          error: '$e',
        ),
      );
    }
  }

  /// Fetches the page **before** what is held and prepends it.
  ///
  /// A failure here deliberately does not touch [Transcript.error]: that field
  /// drives a full-screen "拉不到这个会话" state, and blanking a conversation the
  /// user is already reading because one page up failed is a worse outcome than
  /// the button simply staying available to try again.
  Future<void> loadEarlier(String id) async {
    final current = state.transcripts[id];
    final cursor = current?.cursor;
    if (current == null || cursor == null) return;
    if (current.loading || current.loadingEarlier) return;
    final seq = _requestSeq;
    _putTranscript(id, current.copyWith(loadingEarlier: true));

    try {
      final page = await _api.sessionDetail(
        id,
        limit: kEpisodePage,
        before: cursor,
      );
      // 这里作废得比别处更要紧：这一页来自**旧后端**，而 prepend 是把它拼进
      // 新后端的正文里。换的若是账号，那就是两个人的消息混在同一屏上 ——
      // 比报一个错要糟得多。
      if (_stale(seq)) return;
      final held = state.transcripts[id] ?? const Transcript();
      _putTranscript(
        id,
        held.copyWith(
          // Prepend: the page is older than everything already on screen, and
          // each page is itself oldest-first.
          messages: [
            ..._messagesFromEpisodes(
              page.episodes,
              persistence: page.session.persistence,
            ),
            ...held.messages,
          ],
          loadingEarlier: false,
          hasEarlier: page.hasMore,
          cursor: page.nextCursor,
        ),
      );
    } on Object {
      if (_stale(seq)) return;
      _putTranscript(
        id,
        (state.transcripts[id] ?? const Transcript()).copyWith(
          loadingEarlier: false,
        ),
      );
    }
  }

  /// Turns one page of archival records into view-models.
  ///
  /// ## The audit drawer moves from the question to the answer
  ///
  /// Server-side, `episode_memories` and `episode_tool_calls` are anchored on
  /// the **user** episode: that row is the turn's anchor and always exists,
  /// whereas the assistant episode is never written when the model errors.
  /// Drawing the drawer there would leave a replayed conversation looking
  /// different from the live one it just was — the drawer under the question
  /// instead of under the answer.
  ///
  /// So a user turn's attribution is carried onto the assistant turn that
  /// follows it. When none follows (the failed-turn case the server's anchoring
  /// exists for) it stays on the user message, where the drawer is still
  /// rendered — that turn is the one an audit most wants to look at.
  static List<ChatMessage> _messagesFromEpisodes(
    List<Episode> episodes, {
    MessagePersistence? persistence,
  }) {
    final out = <ChatMessage>[];
    for (var i = 0; i < episodes.length; i++) {
      final e = episodes[i];
      final isUser = e.role != 'assistant';
      final carriesAttribution = e.toolCalls.isNotEmpty;
      // Only forward across a user → assistant boundary. Two user messages in a
      // row are two turns, and the second one's assistant answer is not this
      // one's.
      final handOff =
          isUser &&
          carriesAttribution &&
          i + 1 < episodes.length &&
          episodes[i + 1].role == 'assistant';

      out.add(
        ChatMessage(
          id: e.id,
          role: isUser ? MessageRole.user : MessageRole.assistant,
          text: e.text,
          createdAt: e.occurredAt ?? DateTime.now(),
          attachments: e.attachments,
          toolCalls: handOff ? const [] : e.toolCalls,
          episodeId: e.id,
          persistence: persistence,
          models: e.models,
        ),
      );

      if (handOff) {
        final answer = episodes[i + 1];
        out.add(
          ChatMessage(
            id: answer.id,
            role: MessageRole.assistant,
            text: answer.text,
            createdAt: answer.occurredAt ?? DateTime.now(),
            attachments: answer.attachments,
            toolCalls: [...e.toolCalls, ...answer.toolCalls],
            // ⚠️ **拼过工具列表就不能用骨架了。**
            //
            // 块里的序号是按 `answer.toolCalls` 数的，而这里在它前面接了
            // `e.toolCalls`（那是「一轮失败时工具挂在用户消息上」那种情形）
            // —— 一拼，每个序号都偏了 `e.toolCalls.length`。
            //
            // 偏了的表现不是报错，是**气泡里插错了工具**：读 A 文件的那一行
            // 出现在讲 B 的那段话中间。宁可退回从前的画法（工具挂底下），
            // 那至少没有说错话
            blocks: e.toolCalls.isEmpty ? answer.blocks : const [],
            episodeId: answer.id,
            persistence: persistence,
            // **取 answer 那条的，不是 e 的** —— e 是用户说的话，
            // 它永远没有模型名
            models: answer.models,
          ),
        );
        i++;
      }
    }
    return out.toList(growable: false);
  }

  void _putTranscript(String id, Transcript transcript) {
    state = state.copyWith(transcripts: {...state.transcripts, id: transcript});
  }

  // -------------------------------------------------------------------- send

  /// 回 `true` = 这条消息真的上路了（进了转录、流已挂上）。
  ///
  /// `false` = **被拒收**，且原因已写进 `sendError`。调用方（composer）靠它
  /// 把用户的文字还回输入框 —— composer 是先清空再调 send 的，拒收路径不
  /// 还回去，症状就是 2026-08-29 用户报的那个：「发都发不出去，直接静默
  /// 消失」。当时的组合是：另一条会话的流没收尾（生产恰好在 IO 风暴里，
  /// SSE 挂着不吐事件），composer 的闸只看**当前会话**（isStreamingActive，
  /// 白纸上恒 false）、这里的闸看**全局** —— 两处判据不一致，中间那条缝
  /// 就是用户的消息无声消失的地方。
  Future<bool> send(
    String rawText, {
    List<Attachment> attachments = const [],
  }) async {
    final text = rawText.trim();
    // An attachment with no words is a legitimate message ("看这张图")…
    if (text.isEmpty && attachments.isEmpty) return false;
    final apiAtStart = _api;
    final requestSeq = _requestSeq;
    if (identical(_subjectApi, apiAtStart)) {
      final subjectReady = _subjectReady;
      if (subjectReady != null) await subjectReady;
      if (!_requestStillCurrent(requestSeq, apiAtStart)) return false;
    }
    // **只拦这一条会话自己的那一轮。**
    //
    // 2026-09-02 之前这道闸看的是全局：只要**任何**一条会话在跑，别的会话
    // 连发都发不出去。用户实报：「怎么同时只能运行一个会话，不合理啊」——
    // 他是对的，而且这纯粹是客户端自己加的限制：服务端那侧的轮次登记簿
    // (`cortex-local` 的 `runs.rs`) 本来就是 `HashMap<session_id, Slot>`，
    // 两条会话并跑一直是允许的。
    //
    // 同一条会话内部仍然不许并跑，那条不变量没变：两轮往同一段历史里追加
    // 消息、写同一个工作区的文件，谁覆盖谁取决于时序。
    //
    // ⚠️ **拒收必须出声。** 这一支从前是静默 return，症状是 2026-08-29 报的
    // 「发都发不出去，直接静默消失」。现在它只在**当前这条**会话在跑时触发，
    // 而那时用户眼前就有转圈，话也说得出口。
    final activeId = state.activeSessionId;
    if (activeId != null && state.streamingTurns.containsKey(activeId)) {
      state = state.copyWith(sendError: '这条会话的上一条回答还在生成 —— 等它结束，或先停掉它。');
      return false;
    }

    // **白纸状态在这里落地成一条真的会话。**
    //
    // 「点新对话」不再立刻建会话（见 [startNewChat]），所以绝大多数情况下
    // 走的是这一支。`materializeSession` 会把攒着的项目/人设一起兑现
    final sessionId = state.activeSessionId ?? materializeSession();

    // 工作目录要在**这一轮开始之前**定下来：`routes::chat` 拿「有没有本地
    // 绑定」分流，等 turn 造好再绑就晚了，那一轮已经送去云端了
    if (!await _ensureLocalWorkspace(
      sessionId,
      api: apiAtStart,
      requestSeq: requestSeq,
    )) {
      return false;
    }
    if (!_requestStillCurrent(requestSeq, apiAtStart)) return false;
    // 同上：项目决定沙箱容器与工作区卷，服务端在收到 /chat 那一刻就要读到它
    if (!await _flushPendingProject(
      sessionId,
      api: apiAtStart,
      requestSeq: requestSeq,
    )) {
      return false;
    }
    if (!_requestStillCurrent(requestSeq, apiAtStart)) return false;

    final userMessage = ChatMessage(
      id: Ulid.generate(),
      role: MessageRole.user,
      text: text,
      createdAt: DateTime.now(),
      attachments: attachments,
    );
    _appendMessage(sessionId, userMessage);
    _touchSession(sessionId, titleFrom: text.isEmpty ? null : text);

    final turn = StreamingTurn(
      messageId: Ulid.generate(),
      sessionId: sessionId,
      startedAt: DateTime.now(),
    );
    // 记下「我发出去了，还没见到收尾」。用于侧栏徽章 —— 用户关掉这个会话
    // 去别处逛的时候，那一格是他唯一的线索。见 `ChatState.unfinished`
    _live[sessionId] = _LiveTurn(sessionId);
    state = state.copyWith(
      streamingTurns: {...state.streamingTurns, sessionId: turn},
      sendError: null,
      unfinished: {...state.unfinished, sessionId},
    );

    final stream = apiAtStart.chat(
      sessionId: sessionId,
      message: text,
      attachments: attachments,
      // 逐轮读，不缓存：用户在输入框底部随时能改，改完这一句就该按新档位走
      permissionMode: ref.read(permissionModeProvider),
      // 模型同理 —— 在设置里换完，**下一句**就该按新的走
      model: ref.read(selectedModelProvider).model,
      source: ref.read(selectedModelProvider).source,
      // 这条会话当初是用哪个智能体开的。
      //
      // ⚠️ 读的是**这条会话**绑的那个，不是一个全局「当前智能体」：
      // 后者的表现是「用大厨聊了半天，切回一条旧的技术会话，那条也变成
      // 大厨了」—— 而它的历史里模型一直自称 Cortex
      //
      // ⚠️ **空人设在这儿就滤掉**，而不是留给某一条传输去挡：空的
      // instructions 拿去替换默认那句身份描述，模型得到的是一段没有身份的
      // 提示词 —— 比默认那句更糟。挡在传输层的话，换一条传输就漏
      assistant: _assistantFor(sessionId),
      // 技能目录 —— **开着的那些，全局的，不按会话**。
      //
      // 与人设不同：人设回答「你是谁」（换掉会让历史前后不一致，所以按
      // 会话绑），技能回答「这件事怎么做」（多一条可用的做法不会让模型
      // 改口）。理由写在 `skill_controller.dart` 的文件注释里
      skills: ref.read(skillControllerProvider).listable,
      // 电脑操作。逐轮带，与 `permissionMode` 同一路数：用户在设置里关掉，
      // **下一句**就该关上。
      //
      // ⚠️ 这里只答「用户准了」。够不够得着由 agent 那侧再判一次
      //（容器里没有屏幕）—— 两处各管一半是有意的：客户端答不了「你跑在哪」
      computerUse: ref.read(computerUseEffectiveProvider),
      // 生图规格同理。**兜底不覆盖** —— 模型在工具参数里自己填了尺寸就
      // 听模型的，见服务端 `resolve_image_spec`
      imagePrefs: ref.read(imagePrefsProvider),
    );
    _live[sessionId]?.sub = stream.listen(
      // ★ 会话 id 由**这一刻**捕获，不在事件到达时去问「当前是谁」——
      // 那是这次改动里唯一会静默出错的地方（A 的增量画进 B 的气泡）
      (event) => _onEvent(sessionId, event),
      onError: (Object e, StackTrace st) => _onError(sessionId, e, st),
      onDone: () => _onDone(sessionId),
      cancelOnError: true,
    );
    // 从**发出去**那一刻开始算，不是从第一条事件开始算：一条连上了却一个
    // 字节都不回的流，正是 2026-08-29 那次占线的样子
    _armIdleWatchdog(sessionId);
    return true;
  }

  /// 这条会话要带的人设。
  ///
  /// ⚠️ **空人设在这儿就滤掉**，而不是留给某一条传输去挡：空的
  /// instructions 拿去替换默认那句身份描述，模型得到的是一段没有身份的
  /// 提示词 —— 比默认那句更糟。挡在传输层的话，换一条传输就漏一次。
  /// （服务端 `AssistantBrief::is_meaningful` 是最后一道闸，不是唯一一道。）
  Assistant? _assistantFor(String sessionId) {
    final a = ref
        .read(assistantControllerProvider)
        .byId(ref.read(sessionAssistantProvider.notifier).of(sessionId));
    return a != null && a.isMeaningful ? a : null;
  }

  /// 把某一条用户消息**再发一次**。
  ///
  /// # 为什么是「再发一次」而不是「改写那一轮」
  ///
  /// 这个项目的历史是 append-only —— `UPDATE` / `DELETE` 只在 redact/purge
  /// 里被允许。别家那种「编辑后重发把旧的那一轮换掉」在这里做不到，
  /// 而假装做到了（只在客户端把它藏起来）更糟：换一台设备回放，
  /// 那条「已经改掉」的消息原样还在，而用户以为它没了。
  ///
  /// 所以重发就是重发：新的一轮追加在末尾，旧的那一轮留在历史里。
  /// 界面上的文案必须把这件事说清楚，别叫「编辑」。
  ///
  /// 附件跟着一起带上 —— 一条「看这张图」重发时丢了图，那一轮必然答非所问。
  /// 它们是已登记的 blob（哈希在服务端），重发不需要再传一遍字节。
  /// 「一轮只跑一次」那道闸**在 [send] 里**，这里不再写一遍：写了的话
  /// 两处都得对，而删掉其中任何一处都没有测试会红 —— 那种防御只是让人
  /// 以为这里做了检查。
  Future<void> resend(String messageId) async {
    final sessionId = state.activeSessionId;
    if (sessionId == null) return;
    final messages = state.activeTranscript;
    final source = messages.where((m) => m.id == messageId).firstOrNull;
    if (source == null || source.role != MessageRole.user) return;
    await send(source.text, attachments: source.attachments);
  }

  /// 找到「这条回答是回应哪句话的」。
  ///
  /// 失败那一轮上的「重试」要它：屏幕上出错的是 assistant 那一块，
  /// 而要重发的是它**前面**那条用户消息。
  ///
  /// 往前找而不是按下标减一：工具行、被打断的轮次都可能插在中间，
  /// 而「上一条用户消息」这个说法在任何排布下都成立。
  String? userMessageBefore(String assistantMessageId) {
    final sessionId = state.activeSessionId;
    if (sessionId == null) return null;
    final messages = state.activeTranscript;
    final at = messages.indexWhere((m) => m.id == assistantMessageId);
    if (at < 0) return null;
    for (var i = at - 1; i >= 0; i--) {
      if (messages[i].role == MessageRole.user) return messages[i].id;
    }
    return null;
  }

  /// [sid] 是**这条流属于哪个会话** —— 由订阅那一刻的闭包捕获，不看
  /// 当前选中的是谁。事件是异步到的，人完全可能已经切走了；按当前会话
  /// 取轮次的话，A 的增量会画进 B 的气泡，不报错，只是内容错了。
  void _onEvent(String sid, ChatEvent event) {
    final turn = state.streamingTurns[sid];
    if (turn == null) return;
    // 收到**任何**东西就把看门狗的表拨回去 —— 包括心跳，那正是长命令期间
    // 唯一会到的东西。放在 switch 之前：终态那两条也会走到这里，而它们
    // 后面的 `_commit` 会把表撤掉，多拨这一次不花钱
    _armIdleWatchdog(sid);

    switch (event) {
      // 心跳。判活用完就丢 —— 它不进转录，也不改任何状态
      case ChatHeartbeatEvent():
        break;

      // 排在别人后面。**不是终态** —— 同一条流接着会送这一轮自己的内容。
      // 记下来只为在气泡里说一句话：排队期间流上除了 keepalive 什么都没有，
      // 不说的话屏幕上就是一个转了几分钟的圈
      case ChatQueuedEvent(:final ahead):
        _putTurn(turn.copyWith(queuedAhead: ahead));

      case ChatDeltaEvent(:final text):
        if (text.isEmpty) return;
        // 有自己的内容了 = 闸门已经放开。不清的话整轮都挂着「排队中」
        _leaveQueue(sid);
        _live[sid]?.pending.write(text);
        // 这一段的第一滴字 —— 实时速度的计时起点。
        //
        // **只写一次**：每滴都写的话，那个速度永远算成「刚刚才开始」，而
        // 它本该是「这一段到目前为止有多快」。
        final started = state.streamingTurns[sid];
        if (started != null && started.roundStartedAt == null) {
          _putTurn(started.copyWith(roundStartedAt: DateTime.now()));
        }
        _scheduleFlush(sid);

      // 一次模型调用跑完了。**它合上刚才那一段**：字数对上了 token 数，
      // 速度才有真值可言（供应商要到这一刻才报数）
      case ChatUsageEvent():
        _leaveQueue(sid);
        // 先把攒着的增量冲出去 —— 否则 `text.length` 比线上少一截，
        // 学到的「字 / token」比会系统性偏小
        _flushPending(sid);
        final current = state.streamingTurns[sid];
        if (current == null) return;
        // 子 agent 的用量只进总数。它的字数不在这条正文里、计时起点也不是
        // 这一段的 —— 跟着它推进 `roundBaseChars`、把 `roundStartedAt` 清掉，
        // 主 agent 那一段的实时速度会被凭空清零重计，而界面上只是「数字变小」
        final byMain = event.subagent == null;
        _putTurn(
          byMain
              ? current.copyWith(
                  usage: current.usage.add(
                    event,
                    chars: current.text.length - current.roundBaseChars,
                  ),
                  roundBaseChars: current.text.length,
                  roundStartedAt: null,
                )
              : current.copyWith(usage: current.usage.add(event)),
        );

      case ChatToolEvent(
        :final name,
        :final summary,
        :final path,
        :final diff,
        :final output,
        :final phase,
        :final subagent,
      ):
        _leaveQueue(sid);
        _flushPending(sid);
        // Call and result arrive as two events; [ToolCall.merge] folds them
        // into a single row instead of printing the same tool twice.
        final current = state.streamingTurns[sid];
        if (current == null) return;
        final merged = ToolCall.merge(
          current.toolCalls,
          name,
          summary,
          path: path,
          diff: diff,
          output: output,
          phase: phase,
          subagent: subagent,
        );
        // **列表变长了才是「新的一次调用」。** 结果那一半是折进已有那条的
        // （见 `ToolCall.merge`），不该在骨架里再占一块 —— 占了的话同一次
        // 调用会在气泡里出现两次
        final blocks = merged.length > current.toolCalls.length
            ? [...current.blocks, ToolBlock(merged.length - 1)]
            : current.blocks;
        _putTurn(current.copyWith(blocks: blocks, toolCalls: merged));

      case ChatConfirmEvent(:final request):
        // Flushed first so any text produced before the agent reached the tool
        // is on screen while the user decides — the prompt asks them to judge a
        // command, and the model's own reasoning about it is part of the
        // evidence.
        _flushPending(sid);
        // **Not** terminal. The turn is suspended, not finished: deltas resume
        // once a receipt lands (or the timeout fires and the agent is told
        // nobody answered). Committing here would drop the live bubble and make
        // the resumed output look like a second, unprompted reply.
        ref
            .read(confirmControllerProvider.notifier)
            .offer(request, sessionId: turn.sessionId);

      case ChatDoneEvent(
        :final episodeId,
        :final models,
        :final attachments,
        :final persistence,
      ):
        _commit(
          sid,
          episodeId: episodeId,
          models: models,
          attachments: attachments,
          persistence: persistence,
        );

      case ChatErrorEvent(:final message, :final needsReauth):
        // ★ 凭据被拒 —— **摇过期那个铃**，否则没人会去续期。
        //
        // 续期成功会换出一把新的 access token，而 `localAgentOriginProvider`
        // 里那个 `ref.listen` 会把它热推给本机 agent（`PUT /local/credential`）。
        // 这一轮**不自动重发**：401 可能发生在这一轮的任何位置，工具也许
        // 已经建过文件了，重发会把副作用再做一遍。修好凭据之后红框上的
        // 「重试」才是用户自己决定的那一次。
        if (needsReauth) {
          unawaited(ref.read(authControllerProvider.notifier).onUnauthorized());
        }
        _commit(sid, error: message);

      case ChatUnknownEvent():
        // Forward compatibility: ignore quietly rather than break the turn.
        break;
    }
  }

  /// 把空转看门狗的表拨回 [idleTimeout]。发流时上一次，之后每条事件一次。
  void _armIdleWatchdog(String sid) {
    final live = _live[sid];
    if (live == null) return;
    live.idle?.cancel();
    live.idle = Timer(idleTimeout, () => _onIdleTimeout(sid));
  }

  /// 这条流空转到期了。**当成一次连接失败收尾**，不是当成这一轮出错。
  ///
  /// 措辞要如实：断的只是「看着它跑」这条线，服务端那一轮照跑照存档 ——
  /// 剩下那半话由 [_onError] 的 `isUnreachable` 分支补上（它同时会说清
  /// 「已经流回来的文字保留在下面」），所以这里造的异常**不带状态码**。
  void _onIdleTimeout(String sid) {
    _live[sid]?.idle = null;
    // 没有在跑的轮次 = 表该撤而没撤干净。什么都不做，别凭空造一条错误
    if (state.streamingTurns[sid] == null) return;
    _onError(
      sid,
      CortexApiException(
        '连接空转 —— 已经 ${idleTimeout.inSeconds} 秒没收到任何东西，'
        '连服务端每 15 秒一次的心跳都没有，先把这条流断开。',
      ),
      StackTrace.current,
    );
  }

  /// 收到本轮自己的第一条内容就不再是「排队中」了。
  ///
  /// 幂等且便宜（已经清过就不动状态，免掉一次无谓的重建）—— 所以每条 delta
  /// 都可以无脑调它，不必额外记一个「清过没有」的布尔。
  void _leaveQueue(String sid) {
    final turn = state.streamingTurns[sid];
    if (turn == null || turn.queuedAhead == null) return;
    _putTurn(turn.copyWith(queuedAhead: null));
  }

  void _scheduleFlush(String sid) {
    final live = _live[sid];
    if (live == null) return;
    live.flush ??= Timer(_flushInterval, () {
      _live[sid]?.flush = null;
      _flushPending(sid);
    });
  }

  void _flushPending(String sid) {
    final live = _live[sid];
    if (live == null || live.pending.isEmpty) return;
    final chunk = live.pending.toString();
    live.pending.clear();
    final turn = state.streamingTurns[sid];
    if (turn == null) return;
    // Append, never replace — this is what makes the bubble grow instead of
    // re-laying-out from scratch.
    //
    // 骨架同步长：相邻的增量并进**最后一个文本块**，碰到工具调用才另起。
    // 顺序只在事件到达这一刻成立 —— 往下任何一层看到的都只是「一段正文」
    // 和「一个列表」，那正是从前把它丢掉的地方
    final blocks = [...turn.blocks];
    if (blocks.isNotEmpty && blocks.last is TextBlock) {
      blocks[blocks.length - 1] = TextBlock(
        (blocks.last as TextBlock).text + chunk,
      );
    } else {
      blocks.add(TextBlock(chunk));
    }
    _putTurn(
      turn.copyWith(
        text: turn.text + chunk,
        blocks: blocks,
        awaitingFirstToken: false,
      ),
    );
  }

  void _onError(String sid, Object error, StackTrace _) {
    var message = error is CortexApiException ? error.message : '$error';
    // 连接断了要**说清哪几步已落盘**，光报「连不上」会让人以为这一轮
    // 整个丢了。事实是：已经流回来的文字就在眼前（_commit 会把它进历史），
    // 服务端那一轮还在自己跑并照常入库 —— 断的只是「看着它跑」这条线。
    // 不说的代价是用户重发一遍，得到两份回答
    if (error is CortexApiException && error.isUnreachable) {
      final turn = state.streamingTurns[sid];
      final got = turn != null && turn.text.isNotEmpty;
      message =
          '$message\n'
          '${got ? '已收到的回答保留在下面；' : ''}'
          '服务端那一轮仍在继续并会正常存档 —— 连上之后刷新这条会话就能看到全部，'
          '不用重发。';
    }
    // ⚠️ 这一位要跟着走到气泡上。丢了的话红框仍会摆出两个点了没用的按钮，
    // 而这次失败明说了「重发不会有不同结果」
    _commit(
      sid,
      error: message,
      errorIsDeterministic:
          error is CortexApiException && error.isDeterministic,
    );
  }

  void _onDone(String sid) {
    // A stream that closes without an explicit `done` still has usable text.
    if (state.streamingTurns[sid] != null) _commit(sid);
  }

  /// Moves the in-flight turn into the transcript and clears streaming state.
  void _commit(
    String sid, {
    String? episodeId,
    MessagePersistence? persistence,
    String? error,
    bool errorIsDeterministic = false,
    List<String> models = const [],
    List<Attachment> attachments = const [],
  }) {
    _live[sid]?.flush?.cancel();
    _live[sid]?.flush = null;
    _live[sid]?.idle?.cancel();
    _live[sid]?.idle = null;
    _flushPending(sid);

    final turn = state.streamingTurns[sid];
    if (turn == null) return;

    _live.remove(sid)?.dispose();

    final message = ChatMessage(
      id: turn.messageId,
      role: MessageRole.assistant,
      text: turn.text,
      createdAt: turn.startedAt,
      toolCalls: turn.toolCalls,
      // 在线攒的那份骨架跟着进历史 —— 这一轮跑完之后不刷新页面时，
      // 气泡不该从「交错」变回「一段长文 + 工具挂底下」
      blocks: turn.blocks,
      // 这一轮工具画出来的图。**服务端在终帧上带过来的** —— 不带的话
      // 用户看到「画好啦」而屏幕上一张图都没有，要重新拉一次这条会话
      // 才出现（见 `ChatDoneEvent.attachments`）
      attachments: attachments,
      episodeId: episodeId,
      persistence: persistence,
      error: error,
      errorIsDeterministic: errorIsDeterministic,
      models: models,
    );

    // 人不在这个会话上时，记一笔「跑完了、你还没看」。
    //
    // 在这一句之前，跑完的表现是徽章从「在跑」变成**什么都没有** ——
    // 而「什么都没有」与「从来没跑过」长得一模一样。于是「派出去干活」
    // 这个能力在观测侧缺最后一格：活干完了没人告诉你。
    final away = turn.sessionId != state.activeSessionId;
    // 跑完了、而人在别处 —— 响一声把他叫回来。**盯着看的人不响**：
    // 那会变成每轮一响的噪音（判据与上面那个 `finished` 徽章同源，
    // 各判一次的话会出现「响了但没徽章」这种说不通的组合）
    if (away && ref.read(notifyPrefsProvider).onFinish) {
      unawaited(playAlert());
    }
    // 这一轮的用量记在**会话上**，不挂在消息上：历史消息是从服务端重放的，
    // 那边的 episode 里没有用量（见 `ChatState.turnUsages`）。收尾之后
    // 状态栏还在，它读的就是这一份
    final usage = turn.usage.withSteps(turn.toolCalls.length);
    _dropTurn(sid);
    state = state.copyWith(
      // 这一轮一条用量都没报（供应商不说，或者压根没跑起来）——
      // **把上一轮那份撤掉**，而不是留着它。留着的话界面顶着一句
      // 「上一轮的生成速度」，显示的却是更早那一轮的数字：读者没有
      // 任何办法看出它差了一轮
      turnUsages: usage.isEmpty
          ? ({...state.turnUsages}..remove(turn.sessionId))
          : {...state.turnUsages, turn.sessionId: usage},
      // ⚠️ **不再同时写 `sendError`。**
      //
      // 这个 `error` 上一行已经挂在 `message` 上了，会画成气泡里那条错误行。
      // 再写一份进 `sendError`，底部横幅会把**同一句话**再画一遍 —— 用户
      // 得比对两处才敢确定它们说的是一件事（见用户 2026-08-26 的截图：
      // 一条 vision 报错在屏幕上出现了两次）。
      //
      // `sendError` 留给**没有归属轮次**的失败（开不出工作目录、会话建不
      // 出来这类）：那些没有气泡可挂，横幅是它们唯一的去处。
      //
      // 横幅上那个「换模型」跟着搬进了气泡里那条错误行 —— 撤掉重复的
      // 呈现不该顺手撤掉一条出路。
      sendError: null,
      // 见到收尾了就把徽章撤掉。**出错那一轮也撤** —— 它同样不再跑了，
      // 而一个撤不掉的「正在跑」比没有徽章更糟
      unfinished: {...state.unfinished}..remove(turn.sessionId),
      finished: away ? {...state.finished, turn.sessionId} : state.finished,
    );
    _appendMessage(turn.sessionId, message);
    _touchSession(turn.sessionId);
  }

  /// User-initiated abort. Keeps whatever text already arrived.
  /// 停止这一轮。**先掐服务端，再收界面。**
  ///
  /// # 从前这里只取消了订阅
  ///
  /// 那只是「不看了」：服务端那一轮照跑，继续烧 token、继续按模型的意思改
  /// 文件，而屏幕上写着「已停止生成」。一个说了假话的按钮比没有按钮更糟。
  ///
  /// # 顺序：先服务端，后本地
  ///
  /// 反过来的话，取消订阅会让 `_subscription` 变 null，而中间那次网络往返
  /// 期间用户看到的是「已经停了」——若那次请求失败，他得到的仍是一个谎。
  /// 先等服务端确认，界面才敢说停了。
  ///
  /// # 服务端掐不掉时**照样收界面**
  ///
  /// 网断了、后端是个不认这条路由的旧版本 —— 那时最不该做的是把用户按在
  /// 一个转着圈的界面上。收掉本地这一半，并把原因如实写进那条消息里：
  /// 「界面停了，但服务端那一轮可能还在跑」比一句「已停止」诚实。
  Future<void> stopGeneration() async {
    final turn = state.streaming;
    if (turn == null) return;
    final apiAtStart = _api;
    final requestSeq = _requestSeq;
    final liveAtStart = _live[turn.sessionId];

    bool stillSameTurn() =>
        _requestStillCurrent(requestSeq, apiAtStart) &&
        identical(_live[turn.sessionId], liveAtStart) &&
        state.streamingTurns[turn.sessionId]?.messageId == turn.messageId;

    String? warning;
    try {
      await apiAtStart.stopRun(turn.sessionId);
    } on Object catch (e) {
      warning = '（服务端没能确认停止：$e —— 那一轮可能还在跑）';
    }
    if (!stillSameTurn()) return;

    final subscription = liveAtStart?.sub;
    if (subscription != null) await subscription.cancel();
    if (!stillSameTurn()) return;

    liveAtStart?.sub = null;
    _commit(turn.sessionId, error: '已停止生成${warning ?? ''}');
  }

  /// 撤掉在跑的轮次。`sessionId` 为 null = **全部**（换后端、登出那种）。
  Future<void> _cancelStream([String? sessionId]) async {
    final ids = sessionId == null ? _live.keys.toList() : [sessionId];
    for (final id in ids) {
      _live.remove(id)?.dispose();
    }
  }

  void clearSendError() {
    if (state.sendError != null) state = state.copyWith(sendError: null);
  }

  /// 顶部那条错误横幅上的「重试」：把最后那句用户消息再发一次。
  ///
  /// # 它以前会把失败那一轮从屏幕上抹掉，那是骗人的
  ///
  /// 原来的实现先把本地 transcript 里的 assistant 与 user 两条删掉再重发，
  /// 于是屏幕上看起来「那一轮没发生过」。**服务端两条都在** —— 历史是
  /// append-only，客户端删的只是自己内存里那一份。换台设备、或者刷新一次
  /// 页面回放，两条原样回来，而用户以为它们没了。
  ///
  /// 现在与气泡上那个「重试」走同一条路：**追加**，不改写。
  Future<void> retryLast() async {
    final transcript = state.activeTranscript;
    if (transcript.isEmpty) return;
    final last = transcript.lastWhere(
      (m) => m.role == MessageRole.user,
      orElse: () => transcript.first,
    );
    if (last.role != MessageRole.user) return;
    state = state.copyWith(sendError: null);
    await resend(last.id);
  }

  // ----------------------------------------------------------------- helpers

  void _appendMessage(String sessionId, ChatMessage message) {
    final existing = state.transcripts[sessionId] ?? const Transcript();
    _putTranscript(
      sessionId,
      existing.copyWith(messages: [...existing.messages, message]),
    );
  }

  /// Bumps `updated_at` and, for a fresh draft, derives a title from the first
  /// user message so the sidebar is not a wall of "新会话".
  void _touchSession(String sessionId, {String? titleFrom}) {
    final sessions = [...state.sessions];
    final index = sessions.indexWhere((s) => s.id == sessionId);
    if (index == -1) return;

    final current = sessions[index];
    // A title the user set explicitly is never overwritten by a derived one.
    final shouldRename =
        titleFrom != null &&
        !current.titleIsCustom &&
        (current.isLocalDraft || current.title == '新会话');

    sessions[index] = current.copyWith(
      updatedAt: DateTime.now(),
      title: shouldRename ? _deriveTitle(titleFrom) : current.title,
      isLocalDraft: current.isLocalDraft && titleFrom == null,
    );
    state = state.copyWith(sessions: sessions);
  }

  static String _deriveTitle(String message) {
    final single = message.replaceAll(RegExp(r'\s+'), ' ').trim();
    if (single.length <= 24) return single;
    return '${single.substring(0, 24)}…';
  }
}

extension _FirstWhereOrNull<E> on Iterable<E> {
  E? firstWhereOrNull(bool Function(E) test) {
    for (final e in this) {
      if (test(e)) return e;
    }
    return null;
  }
}

final chatControllerProvider = NotifierProvider<ChatController, ChatState>(
  ChatController.new,
);

/// 会话列表这一屏的**门**：加载 / 错误 / 数据折回一个 `AsyncValue`。
///
/// 这是 `async_gate.dart` 约定的第一个落地实例。存储真相仍是
/// [ChatState] 里那三个裸字段（[ChatState.sessionsLoading] /
/// [ChatState.sessionsError] / [ChatState.sessions]）—— 读侧门先行，
/// 界面从此只认 `gate.when(...)`，不再各自对三个字段做合取；等没有
/// 人再直接读裸字段，存储真相才换形状。
///
/// 「有数据时的刷新与报错」**不进门**：手里有列表时又一次刷新失败不该
/// 把整屏换成报错页（那是比「按钮还可以再点」更糟的体验），所以 loading
/// 与 error 只在**列表还是空的**时占住门。
final sessionListGateProvider = Provider<AsyncValue<List<ChatSession>>>((ref) {
  final state = ref.watch(
    chatControllerProvider.select(
      (s) => (s.sessionsLoading, s.sessionsError, s.sessions),
    ),
  );
  if (state.$1 && state.$3.isEmpty) return const AsyncLoading();
  final error = state.$2;
  if (error != null && state.$3.isEmpty) {
    // 错误本来就带着一句话，没有更值的栈可指 —— Riverpod 自己也这么兜
    return AsyncError(error, StackTrace.current);
  }
  return AsyncData(state.$3);
});
