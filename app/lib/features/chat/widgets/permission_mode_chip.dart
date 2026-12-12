/// 输入框底部那个权限档位开关。
///
/// 形态照 Claude Code：一个 chip 显示当前档，点开弹三档。
///
/// # 为什么「完全放行」要单独确认一次
///
/// 另外两档改变的是**打扰频率**，选错了下一次弹窗就知道了。这一档改变的是
/// **有没有人在把关**：在没有内核沙箱的机器上（Windows 就是），
/// agent 的每条命令都是裸跑的，而这件事在界面上没有任何别的症状。
///
/// 确认之后 chip 一直是警示色 —— 不让它看起来像个已经忘掉的普通设置。
library;

import 'package:flutter/material.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';

import '../../../core/permission_mode.dart';
import '../../../state/app_providers.dart';
import '../../../core/theme.dart';
import '../../../widgets/permission_confirmation.dart';

class PermissionModeChip extends ConsumerWidget {
  const PermissionModeChip({super.key});

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    final theme = Theme.of(context);
    final scheme = theme.colorScheme;
    final mode = ref.watch(permissionModeProvider);
    final danger = mode == PermissionMode.bypass;
    final planning = mode == PermissionMode.plan;
    final tint = danger
        ? scheme.error
        : planning
        ? scheme.primary
        : scheme.onSurfaceVariant;

    return Tooltip(
      message: mode.blurb,
      child: InkWell(
        borderRadius: BorderRadius.circular(CortexTokens.radiusSm),
        onTap: () => _open(context, ref, mode),
        child: Padding(
          padding: const EdgeInsets.symmetric(horizontal: 6, vertical: 3),
          child: Row(
            mainAxisSize: MainAxisSize.min,
            children: [
              Icon(_iconFor(mode), size: 13, color: tint),
              const SizedBox(width: 4),
              Text(
                mode.label,
                style: theme.textTheme.labelSmall?.copyWith(
                  color: tint,
                  fontWeight: (danger || planning) ? FontWeight.w700 : null,
                ),
              ),
              Icon(Icons.arrow_drop_up_rounded, size: 15, color: tint),
            ],
          ),
        ),
      ),
    );
  }

  static IconData _iconFor(PermissionMode mode) => switch (mode) {
    PermissionMode.bypass => Icons.lock_open_rounded,
    PermissionMode.plan => Icons.edit_off_outlined,
    PermissionMode.ask || PermissionMode.acceptEdits => Icons.shield_outlined,
  };

  Future<void> _open(
    BuildContext context,
    WidgetRef ref,
    PermissionMode current,
  ) async {
    final picked = await showModalBottomSheet<PermissionMode>(
      context: context,
      isScrollControlled: true,
      showDragHandle: true,
      builder: (ctx) => SafeArea(
        child: SingleChildScrollView(
          child: Column(
            mainAxisSize: MainAxisSize.min,
            children: [
              for (final m in PermissionMode.values)
                ListTile(
                  leading: Icon(
                    _iconFor(m),
                    color: m == PermissionMode.bypass
                        ? Theme.of(ctx).colorScheme.error
                        : m == PermissionMode.plan
                        ? Theme.of(ctx).colorScheme.primary
                        : null,
                  ),
                  title: Text(m.label),
                  subtitle: Text(m.blurb),
                  trailing: m == current
                      ? const Icon(Icons.check_rounded)
                      : null,
                  onTap: () => Navigator.of(ctx).pop(m),
                ),
            ],
          ),
        ),
      ),
    );
    if (picked == null || picked == current) return;
    if (!context.mounted) return;

    if (!await confirmPermissionChange(context, current, picked)) {
      return;
    }
    if (!context.mounted) return;
    ref.read(permissionModeProvider.notifier).set(picked);
  }
}

/// 处于「只读规划（Plan）」模式时在输入框上方展示的轻量提示条。
///
/// 审阅完规划方案后，用户可以直接一键切回「逐条确认」或「自动改文件」，
/// 不必每次再点开底部权限弹层；不提供一键切到「完全放行」（那一档必须走危险确认）。
class PlanModeBanner extends ConsumerWidget {
  const PlanModeBanner({super.key});

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    final mode = ref.watch(permissionModeProvider);
    if (mode != PermissionMode.plan) return const SizedBox.shrink();

    final theme = Theme.of(context);
    final scheme = theme.colorScheme;
    final notifier = ref.read(permissionModeProvider.notifier);

    return Padding(
      padding: const EdgeInsets.only(bottom: 8),
      child: Container(
        key: const ValueKey('plan_mode_banner'),
        padding: const EdgeInsets.fromLTRB(12, 8, 8, 8),
        decoration: BoxDecoration(
          color: scheme.primaryContainer.withValues(alpha: 0.45),
          borderRadius: BorderRadius.circular(CortexTokens.radiusMd),
          border: Border.all(
            color: scheme.primary.withValues(alpha: 0.25),
            width: 0.5,
          ),
        ),
        child: Wrap(
          spacing: 8,
          runSpacing: 6,
          crossAxisAlignment: WrapCrossAlignment.center,
          alignment: WrapAlignment.spaceBetween,
          children: [
            Row(
              mainAxisSize: MainAxisSize.min,
              children: [
                Icon(
                  Icons.edit_off_outlined,
                  size: 15,
                  color: scheme.primary,
                ),
                const SizedBox(width: 6),
                Flexible(
                  child: Text(
                    '当前为只读规划模式：不会修改文件或执行命令',
                    style: theme.textTheme.bodySmall?.copyWith(
                      color: scheme.onSurface,
                    ),
                  ),
                ),
              ],
            ),
            Wrap(
              spacing: 6,
              runSpacing: 4,
              children: [
                TextButton(
                  style: TextButton.styleFrom(
                    visualDensity: VisualDensity.compact,
                    padding: const EdgeInsets.symmetric(
                      horizontal: 10,
                      vertical: 4,
                    ),
                    minimumSize: Size.zero,
                    tapTargetSize: MaterialTapTargetSize.shrinkWrap,
                  ),
                  onPressed: () => notifier.set(PermissionMode.ask),
                  child: const Text('切回逐条确认'),
                ),
                FilledButton.tonal(
                  style: FilledButton.styleFrom(
                    visualDensity: VisualDensity.compact,
                    padding: const EdgeInsets.symmetric(
                      horizontal: 10,
                      vertical: 4,
                    ),
                    minimumSize: Size.zero,
                    tapTargetSize: MaterialTapTargetSize.shrinkWrap,
                  ),
                  onPressed: () => notifier.set(PermissionMode.acceptEdits),
                  child: const Text('切到自动改文件'),
                ),
              ],
            ),
          ],
        ),
      ),
    );
  }
}
