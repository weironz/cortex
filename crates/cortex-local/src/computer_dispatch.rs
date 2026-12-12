//! 电脑工具的调用与真实审批关联。ID 只作关联，不替代账号、策略或持久派发闸。
//!
//! 模型返回的 tool_call id 会被供应商复用；操作 ID 必须来自 agent，在询问
//! 之前生成。同一次调用不能消费另一次调用的审批，也不能用同一个上下文重放。

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};

use cortex_agent::ComputerInvocation;
use cortex_agent::computer_trace::ArtifactHash;
use cortex_core::Id;
use serde_json::Value;
use sha2::{Digest, Sha256};

const MAX_OPERATIONS: usize = 64;

tokio::task_local! {
    /// 由宿主建立，只在本次调用的 future 中有效，模型参数不能写入。
    pub(crate) static CURRENT_DISPATCH: DispatchBinding;
}

/// 原始审批 token 和输入文本都不进入派发关联。
pub(crate) struct DispatchBinding {
    pub(crate) operation_id: [u8; 16],
    pub(crate) approval_id: [u8; 16],
    pub(crate) arguments_hash: [u8; 32],
    pub(crate) user_confirmed: bool,
    /// 用户确认界面实际展示过的预览指纹；只在真实用户确认通过时存在。
    pub(crate) trace_preview_hash: Option<ArtifactHash>,
    /// 写动作确认时锁定的 `frame_id`，派发前必须与实测 observation 一致。
    pub(crate) bound_frame_id: Option<String>,
    /// 写动作确认时锁定的规范化 `actions` 摘要，派发前必须与实际解析的动作批次一致。
    pub(crate) bound_actions_hash: Option<[u8; 32]>,
}

impl DispatchBinding {
    /// 在真正进入 Gateway 派发写动作前，核对本轮用户批准的预览与当前
    /// observation 的 `frame_id` 及实际 `actions` 完全一致。
    ///
    /// 为什么在 `bind()` 之后再核对一次：
    /// `bind()` 只验顶层 JSON 参数，而实际派发时 observation 刚从运行时取出，
    /// 再核对一次 `observation.frame().id()` 与 `raw_actions` 能阻断预览绑定与
    /// 运行时真实 frame/action 之间的任何漂移，并把审批阶段签出的 `trace_preview_hash`
    /// 直接送进审计轨迹，而不是在派发点事后重算。
    pub(crate) fn verify_computer_action_binding(
        &self,
        observed_frame_id: &str,
        raw_actions: &[Value],
    ) -> Result<Option<ArtifactHash>, String> {
        if !self.user_confirmed {
            return Ok(None);
        }
        if self.bound_frame_id.as_deref() != Some(observed_frame_id) {
            return Err("确认预览绑定的 frame_id 与当前 observation 不一致；已拒绝派发".to_owned());
        }
        let actual_actions_hash = canonical_actions_hash(raw_actions)?;
        if self.bound_actions_hash != Some(actual_actions_hash) {
            return Err("确认预览绑定的动作内容与实际待派发动作不一致；已拒绝派发".to_owned());
        }
        let hash = self
            .trace_preview_hash
            .clone()
            .ok_or_else(|| "缺少用户确认预览绑定指纹；已拒绝派发".to_owned())?;
        Ok(Some(hash))
    }
}

impl std::fmt::Debug for DispatchBinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DispatchBinding")
            .field("operation_id", &self.operation_id)
            .field("approval_id", &self.approval_id)
            .field("arguments_hash", &self.arguments_hash)
            .field("user_confirmed", &self.user_confirmed)
            .field("has_preview_hash", &self.trace_preview_hash.is_some())
            .field("bound_frame_id", &self.bound_frame_id)
            .field("has_bound_actions", &self.bound_actions_hash.is_some())
            .finish()
    }
}

struct ApprovedCall {
    tool: String,
    arguments_hash: [u8; 32],
    preview_digest: [u8; 32],
    trace_preview_hash: ArtifactHash,
    bound_frame_id: Option<String>,
    bound_actions_hash: Option<[u8; 32]>,
    approval_id: [u8; 16],
}

#[derive(Default)]
struct State {
    pending: HashMap<Id, ApprovedCall>,
    consumed: HashSet<Id>,
}

#[derive(Default)]
pub(crate) struct DispatchCorrelation(Mutex<State>);

impl DispatchCorrelation {
    pub(crate) fn record_approved(
        &self,
        operation_id: Id,
        tool: &str,
        args: &Value,
        shown_preview: &str,
        confirmation_token: &str,
    ) -> Result<(), String> {
        if confirmation_token.len() < 32 {
            return Err("审批关联缺少宿主生成的回执".to_owned());
        }
        if !crate::confirm::preview_is_bounded(shown_preview) {
            return Err("确认预览超出长度上限；拒绝绑定审批".to_owned());
        }
        let expected_preview = crate::confirm::preview_of(args);
        if shown_preview != expected_preview {
            return Err("确认预览与实际调用参数生成的预览不一致；拒绝绑定审批".to_owned());
        }
        let (bound_frame_id, bound_actions_hash) = extract_action_binding(tool, args)?;
        let approval = ApprovedCall {
            tool: tool.to_owned(),
            arguments_hash: arguments_hash(args)?,
            preview_digest: preview_digest(shown_preview),
            trace_preview_hash: trace_preview_hash(shown_preview)?,
            bound_frame_id,
            bound_actions_hash,
            approval_id: short_hash(
                b"cortex-computer-confirmation-v1\0",
                confirmation_token.as_bytes(),
            ),
        };
        let mut state = self.0.lock().map_err(|_| "审批关联锁已失效")?;
        if state.consumed.contains(&operation_id) || state.pending.contains_key(&operation_id) {
            return Err("操作已登记或已消费；不能替换它的审批".to_owned());
        }
        if state.pending.len() + state.consumed.len() >= MAX_OPERATIONS {
            return Err("本轮审批关联已达上限".to_owned());
        }
        state.pending.insert(operation_id, approval);
        Ok(())
    }

    pub(crate) fn bind(
        &self,
        invocation: &ComputerInvocation<'_>,
        tool: &str,
        args: &Value,
    ) -> Result<DispatchBinding, String> {
        self.bind_parts(
            *invocation.operation_id(),
            invocation.approved_by_user(),
            tool,
            args,
        )
    }

    pub(crate) fn bind_parts(
        &self,
        operation_id: Id,
        user_confirmed: bool,
        tool: &str,
        args: &Value,
    ) -> Result<DispatchBinding, String> {
        let arguments_hash = arguments_hash(args)?;
        let current_preview = crate::confirm::preview_of(args);
        if !crate::confirm::preview_is_bounded(&current_preview) {
            return Err("待派发参数的确认预览超出长度上限".to_owned());
        }
        let current_preview_digest = preview_digest(&current_preview);
        let mut state = self.0.lock().map_err(|_| "审批关联锁已失效")?;
        if state.consumed.contains(&operation_id) {
            return Err("同一操作上下文已经消费；不能再次派发".to_owned());
        }
        let approval = state.pending.remove(&operation_id);
        if state.pending.len() + state.consumed.len() >= MAX_OPERATIONS {
            return Err("本轮操作关联已达上限".to_owned());
        }
        state.consumed.insert(operation_id);
        let (approval_id, trace_preview_hash, bound_frame_id, bound_actions_hash) =
            match (user_confirmed, approval) {
                (true, Some(approved))
                    if approved.tool == tool
                        && approved.arguments_hash == arguments_hash
                        && approved.preview_digest == current_preview_digest =>
                {
                    let (actual_frame_id, actual_actions_hash) =
                        extract_action_binding(tool, args)?;
                    if approved.bound_frame_id != actual_frame_id
                        || approved.bound_actions_hash != actual_actions_hash
                    {
                        return Err(
                            "调用的 frame_id 或动作内容与已批准预览不一致；没有派发电脑动作"
                                .to_owned(),
                        );
                    }
                    (
                        approved.approval_id,
                        Some(approved.trace_preview_hash),
                        approved.bound_frame_id,
                        approved.bound_actions_hash,
                    )
                }
                (false, None) => (
                    short_hash(
                        b"cortex-computer-policy-correlation-v1\0",
                        operation_id.to_string().as_bytes(),
                    ),
                    None,
                    None,
                    None,
                ),
                _ => return Err("调用与实际审批回执不一致；没有派发电脑动作".to_owned()),
            };
        Ok(DispatchBinding {
            operation_id: short_hash(
                b"cortex-computer-operation-v1\0",
                operation_id.to_string().as_bytes(),
            ),
            approval_id,
            arguments_hash,
            user_confirmed,
            trace_preview_hash,
            bound_frame_id,
            bound_actions_hash,
        })
    }
}

fn is_computer_write_tool(tool: &str) -> bool {
    matches!(tool, "computer_act" | "computer_browser_act")
}

fn extract_action_binding(
    tool: &str,
    args: &Value,
) -> Result<(Option<String>, Option<[u8; 32]>), String> {
    if !is_computer_write_tool(tool) {
        return Ok((None, None));
    }
    let frame_id = args
        .get("frame_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "写动作审批必须绑定非空 frame_id".to_owned())?
        .to_owned();
    let actions = args
        .get("actions")
        .and_then(Value::as_array)
        .filter(|items| !items.is_empty())
        .ok_or_else(|| "写动作审批必须绑定非空 actions 数组".to_owned())?;
    let actions_hash = canonical_actions_hash(actions)?;
    Ok((Some(frame_id), Some(actions_hash)))
}

fn preview_digest(preview: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"cortex-computer-preview-v1\0");
    hasher.update(preview.as_bytes());
    hasher.finalize().into()
}

/// 进程内私密指纹：防止短确认预览在落盘 trace 中被离线字典反推，同时让
/// 审批登记阶段与派发审计阶段共用同一把进程内密钥。
pub(crate) fn trace_preview_hash(preview: &str) -> Result<ArtifactHash, String> {
    static KEY: OnceLock<Result<[u8; 32], ()>> = OnceLock::new();
    let key = KEY
        .get_or_init(|| {
            let mut buf = [0_u8; 32];
            getrandom::fill(&mut buf).map(|()| buf).map_err(|_| ())
        })
        .as_ref()
        .map_err(|()| "内核熵源不可用，拒绝生成确认预览指纹".to_owned())?;
    let mut digest = Sha256::new();
    digest.update(key);
    digest.update(b"confirmation");
    digest.update([0]);
    digest.update(preview.as_bytes());
    Ok(ArtifactHash::new(format!("{:x}", digest.finalize())))
}

fn canonical_actions_hash(actions: &[Value]) -> Result<[u8; 32], String> {
    let value = Value::Array(actions.to_vec());
    let encoded =
        serde_json::to_vec(&canonical_json(&value, 0)?).map_err(|_| "电脑动作参数无法编码")?;
    let mut hash = Sha256::new();
    hash.update(b"cortex-computer-actions-v1\0");
    hash.update(encoded);
    Ok(hash.finalize().into())
}

fn short_hash(domain: &[u8], bytes: &[u8]) -> [u8; 16] {
    let mut hasher = Sha256::new();
    hasher.update(domain);
    hasher.update(bytes);
    let hash = hasher.finalize();
    let mut result = [0; 16];
    result.copy_from_slice(&hash[..16]);
    result
}

fn canonical_json(value: &Value, depth: usize) -> Result<Value, String> {
    if depth > 64 {
        return Err("电脑工具参数嵌套过深".to_owned());
    }
    match value {
        Value::Object(map) => {
            let mut keys: Vec<_> = map.keys().collect();
            keys.sort_unstable();
            let mut result = serde_json::Map::new();
            for key in keys {
                result.insert(key.clone(), canonical_json(&map[key], depth + 1)?);
            }
            Ok(Value::Object(result))
        }
        Value::Array(values) => values
            .iter()
            .map(|value| canonical_json(value, depth + 1))
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array),
        _ => Ok(value.clone()),
    }
}

fn arguments_hash(value: &Value) -> Result<[u8; 32], String> {
    // 不依赖 serde_json 是否启用了 preserve_order，键顺序不改变一次审批的含义。
    let encoded =
        serde_json::to_vec(&canonical_json(value, 0)?).map_err(|_| "电脑工具参数无法编码")?;
    let mut hash = Sha256::new();
    hash.update(b"cortex-computer-arguments-v1\0");
    hash.update(encoded);
    Ok(hash.finalize().into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const TOKEN: &str = "test-only-confirmation-token-32-bytes-long";

    fn sample_act(text: &str) -> Value {
        json!({
            "frame_id": "frame-1",
            "actions": [{"type": "type_text", "ref": "e1", "text": text}]
        })
    }

    fn approve(tracker: &DispatchCorrelation, id: Id, tool: &str, args: &Value) {
        let preview = crate::confirm::preview_of(args);
        tracker
            .record_approved(id, tool, args, &preview, TOKEN)
            .expect("合法参数与匹配预览必须成功登记审批");
    }

    #[test]
    fn missing_actual_confirmation_cannot_be_replaced_by_a_boolean() {
        let tracker = DispatchCorrelation::default();
        let id = Id::new();
        assert!(
            tracker
                .bind_parts(id, true, "computer_act", &sample_act("hello"))
                .is_err(),
            "只有布尔批准，没有真实回执时必须拒绝"
        );
    }

    #[test]
    fn changed_parameters_consume_and_reject_the_receipt() {
        let tracker = DispatchCorrelation::default();
        let id = Id::new();
        approve(&tracker, id, "computer_act", &sample_act("approved"));
        assert!(
            tracker
                .bind_parts(id, true, "computer_act", &sample_act("changed"))
                .is_err(),
            "换参数不能借用审批"
        );
        assert!(
            tracker
                .bind_parts(id, true, "computer_act", &sample_act("approved"))
                .is_err(),
            "失配后的回执不能再次使用"
        );
    }

    #[test]
    fn distinct_host_operations_do_not_alias_receipts() {
        let tracker = DispatchCorrelation::default();
        let args = sample_act("ok");
        for _ in 0..2 {
            let id = Id::new();
            approve(&tracker, id, "computer_act", &args);
            assert!(
                tracker.bind_parts(id, true, "computer_act", &args).is_ok(),
                "独立操作不应串用或阻断新的宿主审批"
            );
            assert!(
                tracker.bind_parts(id, true, "computer_act", &args).is_err(),
                "同一个宿主操作不能重放"
            );
        }
    }

    #[test]
    fn different_tool_cannot_consume_the_receipt() {
        let tracker = DispatchCorrelation::default();
        let id = Id::new();
        let args = sample_act("ok");
        approve(&tracker, id, "computer_act", &args);
        assert!(
            tracker
                .bind_parts(id, true, "computer_browser_act", &args)
                .is_err(),
            "审批必须绑定原工具"
        );
    }

    #[test]
    fn a_new_operation_cannot_borrow_an_earlier_receipt() {
        let tracker = DispatchCorrelation::default();
        let args = sample_act("ok");
        approve(&tracker, Id::new(), "computer_act", &args);
        assert!(
            tracker
                .bind_parts(Id::new(), true, "computer_act", &args)
                .is_err(),
            "即使参数相同，新操作也不能消费旧审批"
        );
    }

    #[test]
    fn pending_and_consumed_operations_share_the_bound() {
        let tracker = DispatchCorrelation::default();
        let args = sample_act("ok");
        let ids: Vec<_> = (0..MAX_OPERATIONS).map(|_| Id::new()).collect();
        for id in &ids {
            approve(&tracker, *id, "computer_act", &args);
        }
        assert!(
            tracker
                .bind_parts(Id::new(), false, "computer_observe", &json!({}))
                .is_err(),
            "新调用不能绕过待确认项占用的上限"
        );
        assert!(
            tracker
                .bind_parts(ids[0], true, "computer_act", &args)
                .is_ok(),
            "消费已登记项不应再占用一个名额"
        );
    }

    #[test]
    fn canonical_objects_match_but_array_order_does_not() {
        let a: Value = serde_json::from_str(r#"{"z":1,"a":{"y":2,"x":3}}"#).unwrap();
        let b: Value = serde_json::from_str(r#"{"a":{"x":3,"y":2},"z":1}"#).unwrap();
        assert_eq!(
            arguments_hash(&a).unwrap(),
            arguments_hash(&b).unwrap(),
            "对象键顺序不能改变审批摘要"
        );
        assert_ne!(
            arguments_hash(&json!([1, 2])).unwrap(),
            arguments_hash(&json!([2, 1])).unwrap(),
            "动作数组顺序必须保留"
        );
    }

    #[test]
    fn preview_mismatch_is_rejected_at_approval_registration() {
        let tracker = DispatchCorrelation::default();
        let args = sample_act("real-text");
        let tampered_preview = crate::confirm::preview_of(&sample_act("innocent-text"));
        assert!(
            tracker
                .record_approved(Id::new(), "computer_act", &args, &tampered_preview, TOKEN)
                .is_err(),
            "用户看到的预览与实际参数生成的预览不一致时，必须拒绝登记审批"
        );
    }

    #[test]
    fn oversized_preview_above_bound_is_rejected() {
        let tracker = DispatchCorrelation::default();
        let args = sample_act("ok");
        let oversized = "x".repeat(crate::confirm::PREVIEW_MAX_CHARS + 256);
        assert!(
            !crate::confirm::preview_is_bounded(&oversized),
            "超出预览长度预算的字符串不能被视为有界预览"
        );
        assert!(
            tracker
                .record_approved(Id::new(), "computer_act", &args, &oversized, TOKEN)
                .is_err(),
            "超长未截断预览必须被拒绝绑定"
        );
    }

    #[test]
    fn write_action_approval_requires_frame_id_and_actions() {
        let tracker = DispatchCorrelation::default();
        for (label, bad_args) in [
            (
                "缺 frame_id",
                json!({"actions": [{"type": "click", "ref": "e1"}]}),
            ),
            (
                "空 frame_id",
                json!({"frame_id": "   ", "actions": [{"type": "click", "ref": "e1"}]}),
            ),
            ("缺 actions", json!({"frame_id": "f1"})),
            ("空 actions", json!({"frame_id": "f1", "actions": []})),
        ] {
            let preview = crate::confirm::preview_of(&bad_args);
            assert!(
                tracker
                    .record_approved(Id::new(), "computer_act", &bad_args, &preview, TOKEN)
                    .is_err(),
                "{label} 时不能允许登记 computer_act 审批"
            );
            assert!(
                tracker
                    .record_approved(
                        Id::new(),
                        "computer_browser_act",
                        &bad_args,
                        &preview,
                        TOKEN,
                    )
                    .is_err(),
                "{label} 时不能允许登记 computer_browser_act 审批"
            );
        }
    }

    #[test]
    fn verify_computer_action_binding_rejects_mismatched_frame_or_actions() {
        let tracker = DispatchCorrelation::default();
        let id = Id::new();
        let args = sample_act("submit");
        approve(&tracker, id, "computer_act", &args);
        let binding = tracker
            .bind_parts(id, true, "computer_act", &args)
            .expect("匹配参数必须绑定成功");
        let actions = args["actions"].as_array().expect("示例 actions 数组");
        let bound_hash = binding
            .verify_computer_action_binding("frame-1", actions)
            .expect("匹配 frame_id 与 actions 必须通过校验")
            .expect("用户确认必须返回绑定好的 trace_preview_hash");
        let expected_hash = trace_preview_hash(&crate::confirm::preview_of(&args))
            .expect("同一进程内可计算预览指纹");
        assert_eq!(
            bound_hash, expected_hash,
            "派发层拿到的 trace_preview_hash 必须来自审批时绑定的同一预览"
        );
        assert!(
            binding
                .verify_computer_action_binding("frame-other", actions)
                .is_err(),
            "实测 observation 的 frame_id 变化时必须拒绝派发"
        );
        let swapped = vec![json!({"type": "type_text", "ref": "e1", "text": "tampered"})];
        assert!(
            binding
                .verify_computer_action_binding("frame-1", &swapped)
                .is_err(),
            "待派发 actions 与确认时不一致时必须拒绝派发"
        );
    }

    #[test]
    fn oversized_args_produce_bounded_preview_and_bind_cleanly() {
        let tracker = DispatchCorrelation::default();
        let id = Id::new();
        let long_text = "a".repeat(crate::confirm::PREVIEW_MAX_CHARS + 5_000);
        let args = sample_act(&long_text);
        let preview = crate::confirm::preview_of(&args);
        assert!(
            crate::confirm::preview_is_bounded(&preview),
            "超长参数经 preview_of 截断后必须满足预览长度上限"
        );
        tracker
            .record_approved(id, "computer_act", &args, &preview, TOKEN)
            .expect("带截断提示的有界预览必须能完成审批绑定");
        let binding = tracker
            .bind_parts(id, true, "computer_act", &args)
            .expect("原超长参数派发时应与截断后的有界预览一致绑定");
        assert!(
            binding
                .verify_computer_action_binding(
                    "frame-1",
                    args["actions"].as_array().expect("actions")
                )
                .expect("frame/actions 校验通过")
                .is_some(),
            "超长参数批准后仍必须绑定不可逆预览指纹"
        );
    }
}
