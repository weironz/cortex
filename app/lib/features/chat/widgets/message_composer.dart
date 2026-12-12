import 'package:desktop_drop/desktop_drop.dart';
import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';
import 'package:pasteboard/pasteboard.dart';

import '../../../models/attachment.dart';
import '../../../state/assistant_controller.dart';
import '../../../state/attachment_controller.dart';
import '../../../state/composer_draft.dart';
import '../../../state/file_mention_controller.dart';
import '../../../state/model_controller.dart';
import '../../settings/pages/model_picker.dart';
import '../../settings/settings_sheet.dart';
import '../../workspace/workspace_panel.dart';
import 'attachment_views.dart';
import 'assistant_chip.dart';
import 'model_chip.dart';
import 'message_bubble.dart';
import 'permission_mode_chip.dart';
import 'usage_status_bar.dart';
import '../../../design_system/design_system.dart';

/// Input box.
///
/// Enter sends, Shift+Enter inserts a newline — implemented with a
/// [Shortcuts]/[Actions] override rather than by inspecting raw key events, so
/// IME composition (essential for Chinese input) is not interrupted: while a
/// candidate window is open the framework consumes Enter itself and our action
/// never fires.
///
/// Attachments have two entry points, the button and drag-and-drop, and both
/// converge on [AttachmentQueue]: bytes in, a registered blob hash out. Files
/// upload the moment they arrive rather than on send, so the wait happens while
/// the user is still typing instead of after they press Enter.
class MessageComposer extends ConsumerStatefulWidget {
  const MessageComposer({
    super.key,
    required this.onSend,
    required this.onStop,
    required this.streaming,
    required this.ensureSession,
    this.sessionId,
    this.enabled = true,
    this.centred = false,
    this.focusNode,
  });

  /// 回 `true` = 消息被收下。`false` = 被拒收（原因在 sendError 横幅里），
  /// composer 会把文字**还回输入框** —— 我们是先清空再发的，不还回去，
  /// 拒收就变成「消息静默消失」（2026-08-29 用户报过，正是这个形状）。
  final Future<bool> Function(String text, List<Attachment> attachments) onSend;
  final VoidCallback onStop;
  final bool streaming;

  /// Attachments are per-session, so the tray needs to know which one.
  ///
  /// **`null` 是白纸状态**（还没开口，会话还没建出来），不是「坏了」。
  final String? sessionId;

  /// 把白纸兑现成一条真会话，返回它的 id。
  ///
  /// # ⚠️ 为什么附件入口需要它
  ///
  /// 附件托盘按 sessionId 存，而惰性建会话之后白纸上没有 id。这一处原先
  /// 的做法是**整个禁用**（`enable: … && sessionId != null`），在从前是对的
  /// ——那时无会话意味着「你还没选中任何东西」。现在它意味着「新对话」，
  /// 于是同一段代码变成了「新对话里不能拖图进来」。
  ///
  /// 拖一张图进来**本身就是开口**，所以这里兑现会话是合理的：用户抱怨的
  /// 是「点开又走开留下空壳」，不是这个。
  final String Function() ensureSession;

  final bool enabled;

  /// 会话还是空的 —— 输入框此刻**站在页面中央**，不是钉在底边。
  ///
  /// 差别不只是位置：一个还没开口的会话里，输入框就是整个页面的主体，
  /// 所以它更高、更大，而且不该画那条把它与「上面的对话」隔开的分隔线 ——
  /// 上面根本没有对话。开口之后它退回底边，让位给正文。
  final bool centred;

  /// 从外面借来的焦点节点。`null` = 自己造一个自己管。
  ///
  /// # 为什么要能从外面给
  ///
  /// 「点一下对话区，接着打字」这件事发生在**输入框之外**：对话区里没有
  /// 任何可聚焦的东西，所以点它不会把焦点从别处（尤其是右栏那个终端）
  /// 摘走 —— 用户点完对话区继续敲，字全进了终端。
  ///
  /// 接住那一下的只能是 `ChatPane`（它才知道「对话区」的范围），而它得
  /// 够得着输入框的焦点节点。所以节点的所有权可以上移一层。
  ///
  /// ⚠️ 一个 `FocusNode` 同时只能挂在一处。给了外面的节点，就得保证同一
  /// 时刻只有一个 `MessageComposer` 用它 —— `ChatPane` 的两种形态
  /// （居中 / 钉底）是互斥分支，满足这个条件；画廊那个输入框**不传**，
  /// 它自己造自己的。
  final FocusNode? focusNode;

  @override
  ConsumerState<MessageComposer> createState() => _MessageComposerState();
}

class _MessageComposerState extends ConsumerState<MessageComposer> {
  final TextEditingController _controller = TextEditingController();

  /// 自己造的那个 —— 只在外面没给时才有。
  FocusNode? _owned;
  FocusNode get _focusNode => widget.focusNode ?? (_owned ??= FocusNode());
  bool _hasText = false;
  bool _dragging = false;

  /// 正在打的那个 `@…`：`(起点下标, 已经打了的片段)`。null = 没在引用文件。
  ///
  /// 记起点而不是每次重新扫一遍：插入时要把 `@片段` 整段换掉，
  /// 而用户可能在这中间又移动过光标。
  (int, String)? _mention;

  /// 候选列表里高亮的那一条。
  int _mentionAt = 0;

  @override
  void initState() {
    super.initState();
    _controller.addListener(() {
      final has = _controller.text.trim().isNotEmpty;
      if (has != _hasText) setState(() => _hasText = has);
      _syncMention();
    });
    // The container draws a focus ring, so focus changes must repaint it.
    _focusNode.addListener(() {
      if (mounted) setState(() {});
    });
    // 「改一改再发一次」把原话塞进来。用 listenManual 而不是在 build 里
    // watch：写 `_controller.text = …` 属于副作用，放 build 里会在每次
    // 重建时把用户正在打的字冲掉
    ref.listenManual(composerDraftProvider, (_, draft) {
      if (draft == null || !mounted) return;
      _controller.text = draft.text;
      // 光标停在末尾。默认停在开头的话，用户接着敲的字会插在最前面 ——
      // 而他要做的通常是在后面补一句
      _controller.selection = TextSelection.collapsed(
        offset: draft.text.length,
      );
      _focusNode.requestFocus();
      ref.read(composerDraftProvider.notifier).consume();
    });
  }

  @override
  void dispose() {
    _controller.dispose();
    // 只销毁自己造的那个。借来的节点归出借方管 —— 在这儿销毁它，
    // 下一次这个部件重建（切居中 / 钉底形态就会）就拿到一个已经死掉的
    // 节点，症状是输入框从此点不亮
    _owned?.dispose();
    super.dispose();
  }

  /// 光标前面那段有没有正在打的 `@…`。
  ///
  /// 只认**词首**的 `@`（行首或前面是空白）：邮箱地址、`user@host`、
  /// Dart 里的注解都带 `@`，把它们都弹出一个文件列表来会让输入框没法用。
  void _syncMention() {
    final sel = _controller.selection;
    if (!sel.isValid || !sel.isCollapsed) {
      _setMention(null);
      return;
    }
    final text = _controller.text;
    final caret = sel.baseOffset.clamp(0, text.length);
    var i = caret - 1;
    while (i >= 0) {
      final c = text[i];
      if (c == '@') break;
      // 片段里不允许空白：`@` 之后敲了空格就当这次引用结束了
      if (c.trim().isEmpty) {
        _setMention(null);
        return;
      }
      i--;
    }
    if (i < 0) {
      _setMention(null);
      return;
    }
    if (i > 0 && text[i - 1].trim().isNotEmpty) {
      // 前面粘着别的字符 —— 那是 `a@b`，不是一次引用
      _setMention(null);
      return;
    }
    _setMention((i, text.substring(i + 1, caret)));
  }

  void _setMention((int, String)? next) {
    final changed = next?.$1 != _mention?.$1 || next?.$2 != _mention?.$2;
    if (!changed) return;
    setState(() {
      _mention = next;
      _mentionAt = 0;
    });
    // 第一次弹出来才去扫。开着对话就预扫的话，一个几百文件的工作区会在
    // 用户还没打算引用任何东西的时候先卡一下
    if (next != null) {
      unawaited(ref.read(fileMentionProvider.notifier).ensure());
    }
  }

  /// 把 `@片段` 换成 `@完整路径 `。
  void _insertMention(String path) {
    final m = _mention;
    if (m == null) return;
    final text = _controller.text;
    final end = (m.$1 + 1 + m.$2.length).clamp(0, text.length);
    // 末尾补一个空格：不补的话用户接着打的字会粘在路径后面，
    // 而模型看到的是一个不存在的文件名
    final inserted = '@$path ';
    final next = text.replaceRange(m.$1, end, inserted);
    _controller.value = TextEditingValue(
      text: next,
      selection: TextSelection.collapsed(offset: m.$1 + inserted.length),
    );
    _setMention(null);
    _focusNode.requestFocus();
  }

  /// 候选列表当前显示的那几条。
  List<String> _candidates() {
    final m = _mention;
    if (m == null) return const [];
    return ref.read(fileMentionProvider).filter(m.$2).take(8).toList();
  }

  /// Ctrl/⌘+V：剪贴板里是图就当附件收下，是文字就照常粘。
  ///
  /// # ⚠️ 文字优先，而且这不是随手定的
  ///
  /// 从网页复制一段带插图的内容，剪贴板里**两样都有**。十次里九次用户要的
  /// 是文字 —— 反过来的话，他会得到一张莫名其妙的图而正文没了，
  /// 还得手动删掉那张图再重新复制。
  ///
  /// # 为什么要自己插入文字，而不是「放行让 TextField 自己粘」
  ///
  /// 快捷键一旦被 `Shortcuts` 接住就不会再往下走，没有「我不处理」这个
  /// 返回值可用（判据是异步的 —— 得先读一次剪贴板才知道里面是什么，
  /// 而 `Action.isEnabled` 是同步的）。所以文字这条路要手动补上替换选区
  /// 与移动光标，与原生粘贴逐字对齐。
  Future<void> _paste() async {
    if (!widget.enabled) return;

    final text = await Pasteboard.text;
    if (!mounted) return;
    // 先只读文字：有文字就不必再去问图片（那一步在某些平台上会弹权限）
    if (choosePaste(text: text, hasImage: false) == PasteChoice.text) {
      final sel = _controller.selection;
      final old = _controller.text;
      // 选区可能是「无效」的（从没聚焦过）—— 那时按插到末尾处理，
      // 直接用 sel.start 会是 -1 并抛 RangeError
      final start = sel.start < 0 ? old.length : sel.start;
      final end = sel.end < 0 ? old.length : sel.end;
      _controller.value = TextEditingValue(
        text: old.replaceRange(start, end, text!),
        selection: TextSelection.collapsed(offset: start + text.length),
      );
      return;
    }

    final bytes = await Pasteboard.image;
    if (!mounted) return;
    if (bytes == null ||
        choosePaste(text: null, hasImage: bytes.isNotEmpty) !=
            PasteChoice.image) {
      return;
    }
    // 粘一张图**就是开口** —— 白纸在这里兑现成一条真会话
    final id = widget.sessionId ?? widget.ensureSession();
    await ref
        .read(attachmentQueueProvider.notifier)
        .addBytes(
          id,
          // 剪贴板里的图没有文件名。带上时间戳而不是固定名字：同一轮里粘
          // 两张的话，两个「粘贴的图片.png」在托盘里分不出谁是谁。
          // ⚠️ 一律 .png —— `Pasteboard.image` 在各平台上给的都是 PNG 字节，
          // 而真正的判据在服务端（登记 blob 时从字节头嗅探，不信这个名字）
          filename: '粘贴的图片-${DateTime.now().millisecondsSinceEpoch}.png',
          bytes: bytes,
          mime: 'image/png',
        );
  }

  void _submit() {
    if (widget.streaming || !widget.enabled) return;
    final sessionId = widget.sessionId;
    final queue = ref.read(attachmentQueueProvider.notifier);
    final attachments = queue.readyFor(sessionId);
    final text = _controller.text.trim();
    if (text.isEmpty && attachments.isEmpty) return;
    // ⚠️ 判据要在**这里**也判一次，不能只靠按钮灰掉：Enter 直接走到这条路，
    // 绕开了按钮。这正是「判据两处只落一处」的形状 —— 而漏掉的那一处
    // （回车发送）恰恰是绝大多数人真正用的那个
    if (attachments.any((a) => a.isImage) &&
        ref.read(selectedModelIsBlindProvider)) {
      return;
    }

    _controller.clear();
    if (sessionId != null) queue.clear(sessionId);
    // 先清再发（发送要走网络，清空不能等它）；**拒收就还回去** ——
    // 只在用户还没接着打新内容时还，别把人家刚敲的半句顶掉
    unawaited(
      widget.onSend(text, attachments).then((accepted) {
        if (!accepted && mounted && _controller.text.trim().isEmpty) {
          _controller.value = TextEditingValue(
            text: text,
            selection: TextSelection.collapsed(offset: text.length),
          );
        }
      }),
    );
    _focusNode.requestFocus();
  }

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final scheme = theme.colorScheme;
    final sessionId = widget.sessionId;

    // Watched, not read: the send button must light up when an upload finishes
    // even if the text field has not been touched since.
    final tray = ref.watch(attachmentQueueProvider);
    final pending = sessionId == null
        ? const <PendingAttachment>[]
        : (tray[sessionId] ?? const <PendingAttachment>[]);
    final uploading = pending.any((p) => p.status == UploadStatus.uploading);
    final hasReady = pending.any((p) => p.status == UploadStatus.ready);
    // ── 贴了图，而这一轮的模型已知看不懂图 ──
    //
    // 拦在**发送之前**。不拦的话这一轮必然失败，而失败要等一次完整往返，
    // 且报错来自服务端 —— 用户看到的是一条红字，看不出是自己选错了模型。
    //
    // **禁用并说明，不是把附件入口藏起来**：Jan 把它从置灰改成隐藏之后，
    // 直接多出一类「你们根本不支持贴图吧」的 issue（jan#8176 / #6972）。
    // 藏起来的东西用户没法判断是不支持还是自己没找到。
    //
    // 也**不清空已经贴好的图**（NextChat 是那么做的）：那会丢掉用户已经
    // 选好的文件，而他真正要做的只是换个模型。拦住 + 指路即可。
    final blocked =
        pending.any((p) => p.isImage) &&
        ref.watch(selectedModelIsBlindProvider);
    // An upload still in flight blocks send: the daemon rejects a hash it has
    // not registered, so sending now would fail the whole turn rather than just
    // drop the attachment.
    final canSend =
        widget.enabled && !uploading && !blocked && (_hasText || hasReady);

    return DropTarget(
      // ⚠️ 不再要求 `sessionId != null`：白纸上拖图进来是合法的，
      // 会话在那一刻兑现（见 [MessageComposer.ensureSession]）
      enable: widget.enabled,
      onDragEntered: (_) => setState(() => _dragging = true),
      onDragExited: (_) => setState(() => _dragging = false),
      onDragDone: (detail) {
        setState(() => _dragging = false);
        if (detail.files.isEmpty) return;
        ref
            .read(attachmentQueueProvider.notifier)
            .addDropped(sessionId ?? widget.ensureSession(), detail.files);
      },
      child: Container(
        // 钉底形态也是**悬浮式浮条**：不再画那条把输入区与上面的对话
        // 隔开的顶线 —— 分隔由浮条自身的发丝框与投影承担。一条横贯的
        // 线把输入框钉成「底栏」，而浮起的胶囊读作「随时可以打字的地方」
        decoration: BoxDecoration(
          color: widget.centred ? Colors.transparent : scheme.surface,
        ),
        padding: widget.centred
            ? const EdgeInsets.fromLTRB(
                CortexSpace.xl,
                CortexSpace.xs,
                CortexSpace.xl,
                CortexSpace.xs,
              )
            : const EdgeInsets.fromLTRB(
                CortexSpace.xl,
                CortexSpace.md,
                CortexSpace.xl,
                CortexSpace.lg,
              ),
        child: Center(
          child: ConstrainedBox(
            // 与消息列同宽。两条边落在同一条竖线上，是「这些东西属于一起」
            // 最省力的表达 —— 差 4px 反而比差 100px 更难看
            constraints: const BoxConstraints(maxWidth: kConversationWidth),
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.stretch,
              mainAxisSize: MainAxisSize.min,
              children: [
                if (sessionId != null)
                  PendingAttachmentTray(sessionId: sessionId),
                if (blocked) const _BlindModelNotice(),
                const PlanModeBanner(),
                if (_mention != null)
                  _MentionList(
                    index: ref.watch(fileMentionProvider),
                    options: _candidates(),
                    selected: _mentionAt,
                    onPick: _insertMention,
                  ),
                AnimatedContainer(
                  // 焦点环的过渡：从发丝线到品牌色是一次**状态切换**，
                  // 而状态切换要看得见它发生了 —— 直接换色会像闪了一下
                  duration: CortexMotion.resolve(context, CortexMotion.fast),
                  curve: CortexMotion.enter,
                  decoration: BoxDecoration(
                    color: _dragging
                        ? scheme.primary.withValues(alpha: 0.06)
                        : theme.brightness == Brightness.light
                        ? scheme.surfaceContainerLow
                        : scheme.surfaceContainerHigh,
                    borderRadius: BorderRadius.circular(CortexRadius.card),
                    // 常态发丝线 → 焦点/拖拽时品牌色。焦点环是整屏唯一
                    // 需要被一眼找到的东西，所以只有它允许用彩色边框
                    border: Border.all(
                      color: _dragging || _focusNode.hasFocus
                          ? scheme.primary
                          : scheme.outlineVariant,
                      // 焦点环收到与拖拽同一档：两者都是「这里此刻是动作
                      // 发生处」，不应该一粗一细；常态就退回发丝线
                      width: _dragging || _focusNode.hasFocus ? 1.5 : 1,
                    ),
                    // 浮起的输入区从画布上轻轻托起，承担桌面端的层级感。
                    boxShadow: theme.cortex.shadow2,
                  ),
                  padding: const EdgeInsets.fromLTRB(14, 8, 14, 12),
                  child: Column(
                    mainAxisSize: MainAxisSize.min,
                    crossAxisAlignment: CrossAxisAlignment.stretch,
                    children: [
                      Shortcuts(
                        shortcuts: const {
                          SingleActivator(LogicalKeyboardKey.enter):
                              _SendIntent(),
                          SingleActivator(LogicalKeyboardKey.arrowDown):
                              _MentionMoveIntent(1),
                          SingleActivator(LogicalKeyboardKey.arrowUp):
                              _MentionMoveIntent(-1),
                          SingleActivator(LogicalKeyboardKey.escape):
                              _MentionDismissIntent(),
                          // 粘贴要自己接管，因为 TextField 的原生粘贴只认
                          // 文本 —— 剪贴板里那张图它当作「什么都没有」。
                          // 两个键位都列上：Windows/Linux 是 Ctrl，macOS 是 ⌘
                          SingleActivator(
                            LogicalKeyboardKey.keyV,
                            control: true,
                          ): _PasteIntent(),
                          SingleActivator(LogicalKeyboardKey.keyV, meta: true):
                              _PasteIntent(),
                        },
                        child: Actions(
                          actions: {
                            _SendIntent: CallbackAction<_SendIntent>(
                              onInvoke: (_) {
                                // 引用列表开着时，Enter 是「选中这一条」，
                                // 不是「发出去」—— 直接发的话，用户刚打了
                                // 一半的路径会被当成正文送走
                                final options = _candidates();
                                if (_mention != null && options.isNotEmpty) {
                                  _insertMention(
                                    options[_mentionAt % options.length],
                                  );
                                  return null;
                                }
                                _submit();
                                return null;
                              },
                            ),
                            _PasteIntent: CallbackAction<_PasteIntent>(
                              onInvoke: (_) {
                                unawaited(_paste());
                                return null;
                              },
                            ),
                            _MentionMoveIntent:
                                CallbackAction<_MentionMoveIntent>(
                                  onInvoke: (intent) {
                                    final options = _candidates();
                                    if (_mention == null || options.isEmpty) {
                                      return null;
                                    }
                                    setState(() {
                                      _mentionAt =
                                          (_mentionAt + intent.delta) %
                                          options.length;
                                      if (_mentionAt < 0) {
                                        _mentionAt += options.length;
                                      }
                                    });
                                    return null;
                                  },
                                ),
                            _MentionDismissIntent:
                                CallbackAction<_MentionDismissIntent>(
                                  onInvoke: (_) {
                                    _setMention(null);
                                    return null;
                                  },
                                ),
                          },
                          child: TextField(
                            controller: _controller,
                            focusNode: _focusNode,
                            enabled: widget.enabled,
                            maxLines: 8,
                            // 两行留白容纳输入，避免窄成单行工具条。
                            minLines: 1,
                            keyboardType: TextInputType.multiline,
                            textInputAction: TextInputAction.newline,
                            style: theme.textTheme.bodyLarge,
                            onTapOutside: (_) {},
                            decoration: InputDecoration(
                              filled: false,
                              border: InputBorder.none,
                              enabledBorder: InputBorder.none,
                              focusedBorder: InputBorder.none,
                              contentPadding: const EdgeInsets.symmetric(
                                vertical: CortexSpace.lg,
                              ),
                              hintText: widget.enabled
                                  ? _dragging
                                        ? '松手即可添加附件'
                                        : '有什么可以帮你的？'
                                  : '先选择或新建一个会话',
                            ),
                          ),
                        ),
                      ),
                      Row(
                        children: [
                          CortexIconButton(
                            onPressed: widget.enabled
                                ? () => ref
                                      .read(attachmentQueueProvider.notifier)
                                      .pickAndUpload(
                                        sessionId ?? widget.ensureSession(),
                                      )
                                : null,
                            icon: Icons.attach_file_rounded,
                            size: 19,
                            box: 32,
                            tooltip: '添加附件（也可以直接拖进来或粘贴）',
                          ),
                          CortexIconButton(
                            onPressed: widget.enabled
                                ? () {
                                    final value = _controller.value;
                                    final start = value.selection.isValid
                                        ? value.selection.start
                                        : value.text.length;
                                    final end = value.selection.isValid
                                        ? value.selection.end
                                        : value.text.length;
                                    _controller.value = value.copyWith(
                                      text: value.text.replaceRange(
                                        start,
                                        end,
                                        '@',
                                      ),
                                      selection: TextSelection.collapsed(
                                        offset: start + 1,
                                      ),
                                      composing: TextRange.empty,
                                    );
                                    _focusNode.requestFocus();
                                  }
                                : null,
                            icon: Icons.alternate_email_rounded,
                            size: 19,
                            box: 32,
                            tooltip: '引用工作区文件',
                          ),
                          const Spacer(),
                          widget.streaming
                              ? _RoundButton(
                                  onPressed: widget.onStop,
                                  tooltip: '停止生成',
                                  icon: Icons.stop_rounded,
                                  background: scheme.surfaceContainerHighest,
                                  foreground: scheme.onSurface,
                                )
                              : _RoundButton(
                                  onPressed: canSend ? _submit : null,
                                  tooltip: uploading ? '附件还在上传' : '发送',
                                  icon: Icons.arrow_upward_rounded,
                                  // 可发送时带品牌渐变 —— 全产品唯一的一处
                                  accent: canSend,
                                  background: canSend
                                      ? scheme.primary
                                      : scheme.surfaceContainerHighest,
                                  foreground: canSend
                                      ? scheme.onPrimary
                                      : scheme.onSurfaceVariant,
                                ),
                        ],
                      ),
                      const SizedBox(height: 4),
                      LayoutBuilder(
                        builder: (context, cons) {
                          // 四颗 chip 摊开约 460px。窄过它就收：从前是固定
                          // flex，放不下直接溢出报黄条
                          final narrow = cons.maxWidth < 460;
                          return Row(
                            children: [
                              // 「这轮的文件去哪儿」与「谁来把关」是同一类东西：
                              // 发出去**之前**要定的事。所以它们贴着输入框，而
                              // 不是挂在顶栏 —— 顶栏那一排是应用级的显示开关
                              _BeforeSendChips(narrow: narrow),
                              // 居中于**剩下的那段**，而不是整行。
                              //
                              // 这里原本在右边挂一个透明的等宽占位，好让那句话
                              // 相对整行严格居中。两个 chip 之后那个代价变实了：
                              // 占位是一份**真的 widget**，读屏会念两遍。
                              // 只在**还没开始聊**的那一屏说 —— 常驻的无动作
                              // 文案会训练人忽略那一整片区域
                              //
                              // **居中形态下它照旧占满中间**：白纸状态没有状态栏
                              // （还没开口，任何数字都是空的），那句话继续独占；
                              // 开口之后换到钉底形态，这里就让位给右端的状态栏
                              Expanded(
                                child: widget.centred && !narrow
                                    ? Text(
                                        'Cortex 会把这轮对话归档，之后还能搜得到。',
                                        textAlign: TextAlign.center,
                                        style: theme.textTheme.labelSmall,
                                      )
                                    : const SizedBox.shrink(),
                              ),
                              // 这一轮花了多少 —— 贴在右端，与左边那排「发之前要
                              // 定的事」在同一条基线上：它们都是这一屏的**元信息**，
                              // 单独占一行会把输入区顶高一截而什么都不多给。
                              //
                              // ⚠️ **白纸上不画**：还没开口时任何数字都是空的，
                              // 而居中那句归档提示与它**共用中间那段** —— 它俩同时
                              // 在，窄一点的窗口上会把 chip 行顶溢出（黄条）。
                              // 嘴一开（会话建出来）就换到钉底形态，从那时起常驻
                              if (!widget.centred)
                                UsageStatusBar(
                                  sessionId: sessionId,
                                  // **量了再画**：Row 不截断溢出，画多了是黄条。
                                  // 行宽喂进去，由它按「chips 之外还剩多少」收档
                                  availableWidth: cons.maxWidth,
                                ),
                            ],
                          );
                        },
                      ),
                    ],
                  ),
                ),
              ],
            ),
          ),
        ),
      ),
    );
  }
}

/// `@` 之后那张候选文件列表。
///
/// # 为什么画在输入框**上方**，而不是用 Overlay 悬浮
///
/// 悬浮层要自己算位置、跟着窗口缩放走、还要在滚动时重定位。而这里的输入框
/// 本来就贴在底部，正上方那块地方是空的 —— 直接占用它，没有任何定位逻辑
/// 可以出错。
class _MentionList extends StatelessWidget {
  const _MentionList({
    required this.index,
    required this.options,
    required this.selected,
    required this.onPick,
  });

  final MentionIndex index;
  final List<String> options;
  final int selected;
  final void Function(String) onPick;

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final scheme = theme.colorScheme;

    // 没绑工作区就整个不出现。一个引用了文件的问题发给一个没有文件工具的
    // agent，得到的回答会一本正经地跑偏 —— 而用户看不出哪里错了
    if (!index.available) return const SizedBox.shrink();

    final Widget body;
    if (index.loading) {
      body = const Padding(
        padding: EdgeInsets.symmetric(horizontal: 12, vertical: 10),
        child: Row(
          children: [
            SizedBox(
              width: 12,
              height: 12,
              child: CircularProgressIndicator(strokeWidth: 2),
            ),
            SizedBox(width: 8),
            Text('正在看工作区里有什么…'),
          ],
        ),
      );
    } else if (index.error != null) {
      body = Padding(
        padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 10),
        child: Text(
          index.error!,
          style: theme.textTheme.bodySmall?.copyWith(color: scheme.error),
        ),
      );
    } else if (options.isEmpty) {
      body = Padding(
        padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 10),
        child: Text(
          '没有匹配的文件',
          style: theme.textTheme.bodySmall?.copyWith(
            color: scheme.onSurfaceVariant,
          ),
        ),
      );
    } else {
      body = Column(
        mainAxisSize: MainAxisSize.min,
        children: [
          for (var i = 0; i < options.length; i++)
            _MentionRow(
              path: options[i],
              highlighted: i == selected,
              onTap: () => onPick(options[i]),
            ),
          // 清单不完整这件事要说。不说的话，用户打了个名字搜不到，
          // 会以为那个文件不存在
          if (index.truncated)
            Padding(
              padding: const EdgeInsets.fromLTRB(12, 4, 12, 8),
              child: Text(
                '工作区文件很多，这里只收了前 $kMentionScanLimit 个',
                style: theme.textTheme.labelSmall?.copyWith(
                  color: scheme.onSurfaceVariant,
                ),
              ),
            ),
        ],
      );
    }

    return Container(
      margin: const EdgeInsets.only(bottom: 6),
      decoration: BoxDecoration(
        color: scheme.surfaceContainerHigh,
        borderRadius: BorderRadius.circular(CortexTokens.radiusLg),
        border: Border.all(color: scheme.outlineVariant),
      ),
      clipBehavior: Clip.antiAlias,
      child: body,
    );
  }
}

class _MentionRow extends StatelessWidget {
  const _MentionRow({
    required this.path,
    required this.highlighted,
    required this.onTap,
  });

  final String path;
  final bool highlighted;
  final VoidCallback onTap;

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final scheme = theme.colorScheme;
    final slash = path.lastIndexOf('/');
    final dir = slash < 0 ? '' : path.substring(0, slash + 1);
    final name = slash < 0 ? path : path.substring(slash + 1);

    return InkWell(
      onTap: onTap,
      child: Container(
        width: double.infinity,
        // **中性**（规范第九节）：这是键盘光标停在哪一条，是位置不是动作。
        //
        // 与下面那个拖放高亮（`_dragging` 用 primary）分得开是有意的 ——
        // 那个表达的是「松手就会发生一件事」，这个只表达「我现在在这一行」
        color: highlighted ? theme.cortex.sidebarAccent : null,
        padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 7),
        child: Row(
          children: [
            Icon(
              Icons.insert_drive_file_outlined,
              size: 14,
              color: scheme.onSurfaceVariant,
            ),
            const SizedBox(width: 8),
            Flexible(
              child: Text.rich(
                TextSpan(
                  children: [
                    // 目录淡一点、文件名正常：一屏八条路径全同色的话，
                    // 眼睛得逐条从右往左找文件名
                    if (dir.isNotEmpty)
                      TextSpan(
                        text: dir,
                        style: theme.textTheme.bodySmall?.copyWith(
                          color: scheme.onSurfaceVariant,
                        ),
                      ),
                    TextSpan(text: name, style: theme.textTheme.bodyMedium),
                  ],
                ),
                maxLines: 1,
                overflow: TextOverflow.ellipsis,
              ),
            ),
          ],
        ),
      ),
    );
  }
}

/// 发送**之前**要定的那几件事：这轮跑在哪个目录、谁来把关、用哪个模型。
///
/// 单开一个 widget 是因为宽窄两套排法要并排读得出差别 —— 收哪几颗、
/// 留哪几颗是一个需要解释的决定（见 [narrow]），散在 build 里没地方写。
class _BeforeSendChips extends ConsumerWidget {
  const _BeforeSendChips({required this.narrow});

  /// 窄到摊不开四颗时收成「目录 + 权限档 + …」。
  ///
  /// # 为什么留下的是这两颗
  ///
  /// 判据是**改错的代价**，不是使用频率：工作区决定文件落在哪、权限档
  /// 决定命令有没有人把关 —— 这两个选错了是真损失，而且难在事后发现。
  /// 模型与智能体改错了只影响这一轮答得好不好，收进「…」里翻一下够用。
  final bool narrow;

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    if (!narrow) {
      return const Row(
        mainAxisSize: MainAxisSize.min,
        children: [
          // 工作区在前：它决定文件落在哪，是两者里更容易选错、
          // 也更难在事后发现选错了的那一个
          WorkspaceChip(),
          SizedBox(width: 6),
          PermissionModeChip(),
          SizedBox(width: 6),
          // 模型排最后：它是三者里唯一**改错了也不会造成损失**的一个
          // （只影响这一轮答得好不好、花多少钱），而前两个改错了是
          // 文件写错地方、命令没人把关
          ModelChip(),
          // 智能体单独排在最后，且大多数时候**根本不出现**（没建过智能体、
          // 或这条对话用的是默认人设）—— 它不是逐轮的决定，与左边三个不同类
          SizedBox(width: 6),
          AssistantChip(),
        ],
      );
    }
    // 「…」里只有模型与智能体两颗，而它们在老服务端上会**双双自隐藏**
    // （ModelChip 判 /llm/models 不存在、AssistantChip 判 /assistants
    // 不存在）。这里 watch 的是它们各自内部**同一份**判据 —— 不这样的话
    // 菜单按钮照常画着，点开却是空的，用户只会当它坏了
    final modelGone = ref.watch(
      modelLabelProvider.select((l) => l.unsupported),
    );
    final assistantGone = ref.watch(
      assistantControllerProvider.select((s) => s.unsupported),
    );

    return Row(
      mainAxisSize: MainAxisSize.min,
      children: [
        const WorkspaceChip(),
        const SizedBox(width: 6),
        const PermissionModeChip(),
        if (!(modelGone && assistantGone)) ...[
          const SizedBox(width: 2),
          // 收进来的 chip **原样**放进菜单，不是重画一份菜单项：
          // 它们各自的弹层、锁定态、不可用时自隐藏的逻辑都在 chip 里，
          // 抄成菜单项等于那些行为都要再维护一份
          MenuAnchor(
            menuChildren: const [
              Padding(
                padding: EdgeInsets.fromLTRB(10, 8, 10, 4),
                child: ModelChip(),
              ),
              Padding(
                padding: EdgeInsets.fromLTRB(10, 4, 10, 8),
                child: AssistantChip(),
              ),
            ],
            builder: (context, controller, _) => IconButton(
              onPressed: () =>
                  controller.isOpen ? controller.close() : controller.open(),
              iconSize: 16,
              visualDensity: VisualDensity.compact,
              tooltip: '模型与智能体',
              icon: const Icon(Icons.more_horiz_rounded),
            ),
          ),
        ],
      ],
    );
  }
}

/// 在候选列表里上下移动。
class _MentionMoveIntent extends Intent {
  const _MentionMoveIntent(this.delta);
  final int delta;
}

/// 关掉候选列表。
class _MentionDismissIntent extends Intent {
  const _MentionDismissIntent();
}

class _SendIntent extends Intent {
  const _SendIntent();
}

/// Ctrl/⌘+V。见 [`_MessageComposerState._paste`]。
class _PasteIntent extends Intent {
  const _PasteIntent();
}

/// 一次粘贴该收下什么。
enum PasteChoice { text, image, nothing }

/// 剪贴板里两样都有时取哪一样。
///
/// 拆成纯函数是为了可测：真正的调用点在一段异步 IO 里
/// （`Pasteboard.text` / `Pasteboard.image` 都走 platform channel），
/// 从测试里够不着 —— 与 `app_providers.dart` 的 `shouldForwardUnauthorized`
/// 同一个理由。
///
/// ⚠️ **文字优先。** 从网页复制一段带插图的内容，剪贴板里两样都有，
/// 而十次里九次用户要的是文字。反过来的话他会得到一张莫名其妙的图、
/// 正文没了，还得手动删掉再重新复制一次。
///
/// 局限说清楚：这里只钉住判据，钉不住「接线有没有接对」。
@visibleForTesting
PasteChoice choosePaste({required String? text, required bool hasImage}) {
  if (text != null && text.isNotEmpty) return PasteChoice.text;
  return hasImage ? PasteChoice.image : PasteChoice.nothing;
}

/// 「你贴了图，可这个模型看不懂图」那一行。
///
/// # 为什么是一行提示 + 一个按钮，而不是一句红字
///
/// 用户此刻要做的是一个**具体动作**（换个模型），而不是知道自己错了。
/// 只写「当前模型不支持图片」等于把找模型这件事整个丢回给他 —— 而他
/// 未必知道哪些模型看得懂图，那正是我们手上有目录、他没有的东西。
class _BlindModelNotice extends ConsumerWidget {
  const _BlindModelNotice();

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    final theme = Theme.of(context);
    final scheme = theme.colorScheme;
    // 一个**可能**看得懂图的模型都没有时，「换一个」是死路 ——
    // 开一个空弹层比不给按钮更糟，那时该指的是设置页
    final hasCandidate = ref.watch(anySeeingModelProvider);

    return Padding(
      padding: const EdgeInsets.only(bottom: 8),
      child: Container(
        padding: const EdgeInsets.fromLTRB(12, 8, 8, 8),
        decoration: BoxDecoration(
          // 中性提示底，不用 error：这不是失败，是「换个模型就能走」
          color: scheme.surfaceContainerHigh,
          borderRadius: BorderRadius.circular(CortexTokens.radiusMd),
        ),
        child: Row(
          children: [
            Icon(
              Icons.visibility_off_outlined,
              size: 16,
              color: scheme.onSurfaceVariant,
            ),
            const SizedBox(width: 8),
            Expanded(
              child: Text(
                hasCandidate
                    ? '这个模型看不懂图。换一个能看图的，再发。'
                    : '这个模型看不懂图，而你配的来源里没有能看图的 —— 去设置里加一条。',
                style: theme.textTheme.bodySmall?.copyWith(
                  color: scheme.onSurfaceVariant,
                ),
              ),
            ),
            const SizedBox(width: 8),
            TextButton(
              onPressed: () {
                if (hasCandidate) {
                  // ⚠️ 预筛用 `vision != false`（不是已知瞎的），**不是**
                  // 选择器那个「视觉」chip 的 `== true`：刚发布的模型能力
                  // 是 null，按 `== true` 筛会把唯一能解决问题的那个藏起来。
                  // 判据与服务端 `ensure_can_see` 同一条
                  showModelPicker(
                    context,
                    ref,
                    where: (m) => m.vision != false,
                  );
                } else {
                  showSettingsSheet(context);
                }
              },
              child: Text(hasCandidate ? '换模型' : '去设置'),
            ),
          ],
        ),
      ),
    );
  }
}

class _RoundButton extends StatelessWidget {
  const _RoundButton({
    required this.onPressed,
    required this.tooltip,
    required this.icon,
    required this.background,
    required this.foreground,
    this.accent = false,
  });

  final VoidCallback? onPressed;
  final String tooltip;
  final IconData icon;
  final Color background;
  final Color foreground;

  /// 画成品牌渐变（acc → acc2，180°）。**整个产品里只有可发送状态的
  /// 发送键是 true** —— 设计稿的原话是「渐变只留发送键一处」：渐变一多，
  /// 「主要动作」就不再突出，这一处的辨识度正是靠别处都没有换来的。
  ///
  /// 终点从前取 `accentInk`（#4348DE，同一支靛蓝压深），出来是「靛蓝到
  /// 更暗的靛蓝」—— 看着像纯色没渲染完。设计稿的 `--acc2` 是**往紫偏**
  /// 的 #8A62F4，两色拉得开，渐变才有分量。
  final bool accent;

  @override
  Widget build(BuildContext context) {
    final tokens = Theme.of(context).cortex;
    final enabled = onPressed != null;
    return Tooltip(
      message: tooltip,
      child: MouseRegion(
        cursor: enabled ? SystemMouseCursors.click : SystemMouseCursors.basic,
        child: GestureDetector(
          behavior: HitTestBehavior.opaque,
          onTap: onPressed,
          child: AnimatedContainer(
            duration: CortexMotion.resolve(context, CortexMotion.instant),
            width: 32,
            height: 32,
            decoration: BoxDecoration(
              // 可发送时：品牌渐变（全产品唯一的一处）。不可发送时：
              // 中性面板色 + 发丝线 —— 它仍然占着位置，仍然读得出
              // 「这里是发送键」，只是按不动
              color: accent ? null : background,
              gradient: accent
                  ? LinearGradient(
                      begin: Alignment.topCenter,
                      end: Alignment.bottomCenter,
                      colors: [background, tokens.accentGradientEnd],
                    )
                  : null,
              shape: BoxShape.circle,
              border: accent
                  ? null
                  : Border.all(
                      color: Theme.of(context).colorScheme.outlineVariant,
                    ),
            ),
            child: Icon(icon, size: 17, color: foreground),
          ),
        ),
      ),
    );
  }
}
