use std::collections::HashMap;
use std::error::Error;
use std::fmt::{Display, Formatter};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use headless_chrome::Tab;
use headless_chrome::protocol::cdp::{DOM, Runtime};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{ActionKind, ElementHandle, FrameTree, HandleError, WorldManager};

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct HitTargetPoint {
    pub x: f64,
    pub y: f64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HitTargetResult {
    Done,
    EffectUnknown { description: String },
    Intercepted { description: String },
    NotConnected,
    Skipped,
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub struct InterceptorToken(u64);

#[derive(Clone, Debug, PartialEq)]
pub struct FrameOwnerGeometry {
    pub x: f64,
    pub y: f64,
    pub border_left: f64,
    pub border_top: f64,
    pub transformed: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum FramePointTranslation {
    Supported(HitTargetPoint),
    Unsupported { reason: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HitTargetError {
    Protocol(String),
    InvalidResult(String),
    UnsupportedFrameTransform { frame_id: String, reason: String },
    UnknownToken(InterceptorToken),
}

impl Display for HitTargetError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Protocol(message) | Self::InvalidResult(message) => formatter.write_str(message),
            Self::UnsupportedFrameTransform {
                frame_id,
                reason,
            } => write!(
                formatter,
                "Cannot translate pointer coordinates into frame {frame_id}: {reason}"
            ),
            Self::UnknownToken(token) => {
                write!(formatter, "Unknown hit-target interceptor {}", token.0)
            }
        }
    }
}

impl Error for HitTargetError {}

impl From<HandleError> for HitTargetError {
    fn from(error: HandleError) -> Self {
        Self::Protocol(error.to_string())
    }
}

pub trait FrameHitTargetDriver {
    fn parent_frame(&mut self, frame_id: &str) -> Result<Option<String>, HitTargetError>;

    fn owner_geometry(
        &mut self,
        child_frame_id: &str,
    ) -> Result<FramePointTranslationGeometry, HitTargetError>;

    fn expect_owner_hit(
        &mut self,
        child_frame_id: &str,
        point_in_parent: HitTargetPoint,
    ) -> Result<HitTargetResult, HitTargetError>;
}

pub struct CdpFrameHitTargetDriver<'a> {
    tab: &'a Tab,
    worlds: &'a WorldManager,
    frame_tree: FrameTree,
    owner_objects: HashMap<String, String>,
}

impl<'a> CdpFrameHitTargetDriver<'a> {
    pub fn new(tab: &'a Tab, worlds: &'a WorldManager) -> Result<Self, HitTargetError> {
        worlds
            .ensure_utility_world(tab)
            .map_err(HitTargetError::Protocol)?;
        let frame_tree = worlds.frame_tree(tab.get_target_id()).ok_or_else(|| {
            HitTargetError::Protocol("Browser frame tree is unavailable".to_string())
        })?;
        Ok(Self {
            tab,
            worlds,
            frame_tree,
            owner_objects: HashMap::new(),
        })
    }

    fn resolve_owner_object(
        &mut self,
        child_frame_id: &str,
    ) -> Result<String, FramePointTranslationGeometry> {
        if let Some(object_id) = self.owner_objects.get(child_frame_id) {
            return Ok(object_id.clone());
        }
        let parent_frame_id = self
            .frame_tree
            .frame(child_frame_id)
            .and_then(|frame| frame.parent_id.clone())
            .ok_or_else(|| FramePointTranslationGeometry::Unsupported {
                reason: format!("frame {child_frame_id} has no parent"),
            })?;
        let context_id = self
            .worlds
            .ensure_utility_world_for_frame(self.tab, &parent_frame_id)
            .map_err(|error| FramePointTranslationGeometry::Unsupported {
                reason: format!(
                    "cannot access parent utility world for frame {child_frame_id}: {error}"
                ),
            })?;
        let owner = self
            .tab
            .call_method(DOM::GetFrameOwner {
                frame_id: child_frame_id.to_string(),
            })
            .map_err(|error| FramePointTranslationGeometry::Unsupported {
                reason: format!("cannot resolve iframe owner for {child_frame_id}: {error}"),
            })?;
        let object = self
            .tab
            .call_method(DOM::ResolveNode {
                node_id: None,
                backend_node_id: Some(owner.backend_node_id),
                object_group: None,
                execution_context_id: Some(context_id),
            })
            .map_err(|error| FramePointTranslationGeometry::Unsupported {
                reason: format!("cannot resolve iframe owner for {child_frame_id}: {error}"),
            })?
            .object;
        let object_id =
            object
                .object_id
                .ok_or_else(|| FramePointTranslationGeometry::Unsupported {
                    reason: format!("iframe owner for {child_frame_id} has no remote object"),
                })?;
        self.owner_objects
            .insert(child_frame_id.to_string(), object_id.clone());
        Ok(object_id)
    }
}

impl FrameHitTargetDriver for CdpFrameHitTargetDriver<'_> {
    fn parent_frame(&mut self, frame_id: &str) -> Result<Option<String>, HitTargetError> {
        self.frame_tree
            .frame(frame_id)
            .map(|frame| frame.parent_id.clone())
            .ok_or_else(|| HitTargetError::Protocol(format!("Unknown browser frame {frame_id}")))
    }

    fn owner_geometry(
        &mut self,
        child_frame_id: &str,
    ) -> Result<FramePointTranslationGeometry, HitTargetError> {
        let object_id = match self.resolve_owner_object(child_frame_id) {
            Ok(object_id) => object_id,
            Err(unsupported) => return Ok(unsupported),
        };
        let model = self
            .tab
            .call_method(DOM::GetBoxModel {
                node_id: None,
                backend_node_id: None,
                object_id: Some(object_id.clone()),
            })
            .map_err(|error| {
                HitTargetError::Protocol(format!(
                    "Failed to read iframe owner box for {child_frame_id}: {error}"
                ))
            })?
            .model;
        let style = self.call_owner_function(
            &object_id,
            "function() { if (!this.ownerDocument || !this.ownerDocument.defaultView) return { status: 'not_connected' }; const view = this.ownerDocument.defaultView; for (let element = this; element; element = element.parentElement || (element.parentNode && element.parentNode.host)) { if (view.getComputedStyle(element).transform !== 'none') return { status: 'transformed' }; } const style = view.getComputedStyle(this); return { status: 'done', left: parseInt(style.borderLeftWidth || '', 10) + parseInt(style.paddingLeft || '', 10), top: parseInt(style.borderTopWidth || '', 10) + parseInt(style.paddingTop || '', 10) }; }",
            Vec::new(),
        )?;
        match style.get("status").and_then(Value::as_str) {
            Some("transformed") => Ok(FramePointTranslationGeometry::Supported(
                FrameOwnerGeometry {
                    x: model.border.first().copied().unwrap_or(0.0),
                    y: model.border.get(1).copied().unwrap_or(0.0),
                    border_left: 0.0,
                    border_top: 0.0,
                    transformed: true,
                },
            )),
            Some("not_connected") => Ok(FramePointTranslationGeometry::Unsupported {
                reason: format!("iframe owner for {child_frame_id} is not connected"),
            }),
            Some("done") => Ok(FramePointTranslationGeometry::Supported(
                FrameOwnerGeometry {
                    x: model.border.first().copied().unwrap_or(0.0),
                    y: model.border.get(1).copied().unwrap_or(0.0),
                    border_left: style.get("left").and_then(Value::as_f64).unwrap_or(0.0),
                    border_top: style.get("top").and_then(Value::as_f64).unwrap_or(0.0),
                    transformed: false,
                },
            )),
            _ => Err(HitTargetError::InvalidResult(format!(
                "Unknown iframe owner style result: {style}"
            ))),
        }
    }

    fn expect_owner_hit(
        &mut self,
        child_frame_id: &str,
        point_in_parent: HitTargetPoint,
    ) -> Result<HitTargetResult, HitTargetError> {
        let object_id = match self.resolve_owner_object(child_frame_id) {
            Ok(object_id) => object_id,
            Err(FramePointTranslationGeometry::Unsupported {
                reason,
            }) => {
                return Ok(HitTargetResult::Intercepted {
                    description: reason,
                });
            }
            Err(FramePointTranslationGeometry::Supported(_)) => unreachable!(),
        };
        let value = self.call_owner_function(
            &object_id,
            "function(point) { const instance = globalThis.__refact_injected__; if (!instance) throw new Error('RefactInjected is not installed'); return instance.expectHitTarget(this, point); }",
            vec![json!(point_in_parent)],
        )?;
        parse_result(&value)
    }
}

impl CdpFrameHitTargetDriver<'_> {
    fn call_owner_function(
        &self,
        object_id: &str,
        function_declaration: &str,
        arguments: Vec<Value>,
    ) -> Result<Value, HitTargetError> {
        let result = self
            .tab
            .call_method(Runtime::CallFunctionOn {
                function_declaration: function_declaration.to_string(),
                object_id: Some(object_id.to_string()),
                arguments: Some(
                    arguments
                        .into_iter()
                        .map(|value| Runtime::CallArgument {
                            value: Some(value),
                            unserializable_value: None,
                            object_id: None,
                        })
                        .collect(),
                ),
                silent: None,
                return_by_value: Some(true),
                generate_preview: None,
                user_gesture: Some(true),
                await_promise: Some(true),
                execution_context_id: None,
                object_group: None,
                throw_on_side_effect: None,
                unique_context_id: None,
                serialization_options: None,
            })
            .map_err(|error| {
                HitTargetError::Protocol(format!("Failed to call browser iframe owner: {error}"))
            })?;
        if let Some(exception) = result.exception_details {
            return Err(HitTargetError::Protocol(
                exception
                    .exception
                    .and_then(|exception| exception.description)
                    .unwrap_or(exception.text),
            ));
        }
        Ok(result.result.value.unwrap_or(Value::Null))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum FramePointTranslationGeometry {
    Supported(FrameOwnerGeometry),
    Unsupported { reason: String },
}

struct InterceptorEntry {
    handle: ElementHandle,
    remote_id: Option<u64>,
    immediate: Option<HitTargetResult>,
    receipt: Option<crate::world::ArmedPointerReceipt>,
    tap: bool,
}

#[derive(Clone, Default)]
pub struct HitTargetController {
    entries: Arc<Mutex<HashMap<InterceptorToken, InterceptorEntry>>>,
    next_token: Arc<AtomicU64>,
}

impl HitTargetController {
    pub fn expect_hit_target(
        &self,
        tab: &Tab,
        worlds: &WorldManager,
        handle: &ElementHandle,
        point: HitTargetPoint,
    ) -> Result<HitTargetResult, HitTargetError> {
        let point = translated_handle_point(tab, worlds, handle, point)?;
        let value = worlds.call_function_on(
            tab,
            handle,
            "function(point) { const instance = globalThis.__refact_injected__; if (!instance) throw new Error('RefactInjected is not installed'); return instance.expectHitTarget(this, point); }",
            vec![json!(point)],
        )?;
        parse_result(&value)
    }

    pub fn install_interceptor(
        &self,
        tab: &Tab,
        worlds: &WorldManager,
        handle: &ElementHandle,
        action_kind: ActionKind,
        point: Option<HitTargetPoint>,
    ) -> Result<InterceptorToken, HitTargetError> {
        if matches!(action_kind, ActionKind::DragSource | ActionKind::DragTarget) {
            return Ok(self.insert_entry(handle.clone(), None, Some(HitTargetResult::Skipped)));
        }
        let Some(action) = interceptor_action(action_kind) else {
            return Ok(self.insert_entry(handle.clone(), None, Some(HitTargetResult::Skipped)));
        };
        let point = point
            .map(|point| translated_handle_point(tab, worlds, handle, point))
            .transpose()?;
        let receipt = worlds.arm_pointer_receipt(tab.get_target_id(), handle.context_id);
        let value = worlds.call_function_on(
            tab,
            handle,
            "function(action, point, token) { const instance = globalThis.__refact_injected__; if (!instance) throw new Error('RefactInjected is not installed'); const binding = globalThis.__refact_binding; return instance.installHitTargetInterceptor(this, action, point === null ? undefined : point, false, typeof binding === 'function' ? () => binding(JSON.stringify({name: 'pointer-receipt', token})) : undefined); }",
            vec![json!(action), point.map_or(Value::Null, |point| json!(point)), json!(receipt.token())],
        )?;
        if value.get("status").and_then(Value::as_str) == Some("installed") {
            let remote_id = value.get("id").and_then(Value::as_u64).ok_or_else(|| {
                HitTargetError::InvalidResult(
                    "Hit-target interceptor install returned no numeric id".to_string(),
                )
            })?;
            let token = self.insert_entry(handle.clone(), Some(remote_id), None);
            if let Some(entry) = self.entries.lock().unwrap().get_mut(&token) {
                entry.receipt = Some(receipt);
                entry.tap = action_kind == ActionKind::Tap;
            }
            return Ok(token);
        }
        let result = parse_result(&value)?;
        Ok(self.insert_entry(handle.clone(), None, Some(result)))
    }

    pub fn skip_interceptor(&self, handle: &ElementHandle) -> InterceptorToken {
        self.insert_entry(handle.clone(), None, Some(HitTargetResult::Skipped))
    }

    pub fn take_result(
        &self,
        tab: &Tab,
        worlds: &WorldManager,
        token: InterceptorToken,
    ) -> Result<HitTargetResult, HitTargetError> {
        let deadline = default_pointer_receipt_deadline(
            std::time::Instant::now(),
            headless_chrome::browser::transport::CommandDeadlineGuard::current_deadline(),
        );
        self.take_result_before(tab, worlds, token, deadline)
    }

    pub fn take_result_before(
        &self,
        tab: &Tab,
        worlds: &WorldManager,
        token: InterceptorToken,
        deadline: std::time::Instant,
    ) -> Result<HitTargetResult, HitTargetError> {
        use crate::world::HandleCallError;
        use headless_chrome::browser::transport::CommandDeadlineGuard;
        let deadline =
            CommandDeadlineGuard::current_deadline().map_or(deadline, |outer| outer.min(deadline));
        let entry = self
            .entries
            .lock()
            .unwrap()
            .remove(&token)
            .ok_or(HitTargetError::UnknownToken(token))?;
        if let Some(result) = entry.immediate {
            return Ok(result);
        }
        let remote_id = entry.remote_id.ok_or_else(|| {
            HitTargetError::InvalidResult("Hit-target interceptor has no result source".to_string())
        })?;
        let timeout_ms =
            headless_chrome::browser::transport::CommandDeadlineGuard::current_deadline()
                .map(|deadline| {
                    deadline
                        .saturating_duration_since(std::time::Instant::now())
                        .as_millis()
                        .min(100) as u64
                })
                .unwrap_or(100);
        let readback = {
            let _deadline = CommandDeadlineGuard::local(
                deadline.min(std::time::Instant::now() + std::time::Duration::from_millis(150)),
            );
            worlds.call_function_on_typed(
                tab,
                &entry.handle,
                "function(id, timeoutMs) { const instance = globalThis.__refact_injected__; if (!instance) throw new Error('RefactInjected is not installed'); return instance.takeHitTargetInterceptor(id, timeoutMs); }",
                vec![json!(remote_id), json!(timeout_ms)],
            )
        };
        match readback {
            Ok(value) => {
                let result = parse_result(&value)?;
                Ok(reconcile_tap_readback(result, || {
                    entry.tap
                        && entry.receipt.as_ref().is_some_and(|receipt| {
                            receipt.delivered(
                                deadline
                                    .saturating_duration_since(std::time::Instant::now())
                                    .min(std::time::Duration::from_millis(100)),
                            )
                        })
                }))
            }
            Err(HandleCallError::LocalTimeout) => {
                let receipt = entry.receipt.as_ref().is_some_and(|receipt| {
                    receipt.delivered(deadline.saturating_duration_since(std::time::Instant::now()))
                });
                Ok(settle_local_pointer_readback_timeout(receipt))
            }
            Err(HandleCallError::Handle(error)) => {
                let receipt = pointer_context_gone(&error)
                    && entry.receipt.as_ref().is_some_and(|receipt| {
                        receipt.delivered(
                            deadline
                                .saturating_duration_since(std::time::Instant::now())
                                .min(std::time::Duration::from_millis(100)),
                        )
                    });
                resolve_pointer_readback(error, receipt)
            }
        }
    }

    fn insert_entry(
        &self,
        handle: ElementHandle,
        remote_id: Option<u64>,
        immediate: Option<HitTargetResult>,
    ) -> InterceptorToken {
        let token = InterceptorToken(self.next_token.fetch_add(1, Ordering::Relaxed) + 1);
        self.entries.lock().unwrap().insert(
            token,
            InterceptorEntry {
                handle,
                remote_id,
                immediate,
                receipt: None,
                tap: false,
            },
        );
        token
    }
}

fn pointer_context_gone(error: &HandleError) -> bool {
    match error {
        HandleError::Invalidated {
            ..
        } => true,
        HandleError::Protocol(error) => [
            "Cannot find context with specified id",
            "Execution context was destroyed",
            "Inspected target navigated or closed",
            "Could not find object with given id",
        ]
        .iter()
        .any(|message| error.contains(message) && error.contains("-32000")),
        _ => false,
    }
}

fn default_pointer_receipt_deadline(
    now: std::time::Instant,
    request: Option<std::time::Instant>,
) -> std::time::Instant {
    let cap = now + std::time::Duration::from_millis(250);
    request.map_or(cap, |deadline| cap.min(deadline))
}

fn reconcile_tap_readback(
    result: HitTargetResult,
    delivered: impl FnOnce() -> bool,
) -> HitTargetResult {
    if matches!(result, HitTargetResult::EffectUnknown { .. }) && delivered() {
        HitTargetResult::Done
    } else {
        result
    }
}

fn settle_local_pointer_readback_timeout(receipt: bool) -> HitTargetResult {
    if receipt {
        HitTargetResult::Done
    } else {
        HitTargetResult::EffectUnknown {
            description: "Pointer readback timed out and no trusted terminal receipt was observed; effect unknown".into(),
        }
    }
}

fn resolve_pointer_readback(
    error: HandleError,
    receipt: bool,
) -> Result<HitTargetResult, HitTargetError> {
    if receipt && pointer_context_gone(&error) {
        Ok(HitTargetResult::Done)
    } else {
        Err(error.into())
    }
}

pub fn complete_pointer_dispatch<E: Display>(
    dispatch: Result<(), E>,
    delivery: Result<HitTargetResult, HitTargetError>,
) -> Result<HitTargetResult, HitTargetError> {
    dispatch
        .map_err(|error| HitTargetError::Protocol(format!("Pointer dispatch failed: {error}")))?;
    delivery
}

fn translated_handle_point(
    tab: &Tab,
    worlds: &WorldManager,
    handle: &ElementHandle,
    point: HitTargetPoint,
) -> Result<HitTargetPoint, HitTargetError> {
    match translate_point_to_frame_cdp(tab, worlds, &handle.frame_id, point)? {
        FramePointTranslation::Supported(point) => Ok(point),
        FramePointTranslation::Unsupported {
            reason,
        } => Err(HitTargetError::UnsupportedFrameTransform {
            frame_id: handle.frame_id.clone(),
            reason,
        }),
    }
}

pub fn install_interceptor(
    controller: &HitTargetController,
    tab: &Tab,
    worlds: &WorldManager,
    handle: &ElementHandle,
    action_kind: ActionKind,
    point: Option<HitTargetPoint>,
) -> Result<InterceptorToken, HitTargetError> {
    controller.install_interceptor(tab, worlds, handle, action_kind, point)
}

pub fn take_result(
    controller: &HitTargetController,
    tab: &Tab,
    worlds: &WorldManager,
    token: InterceptorToken,
) -> Result<HitTargetResult, HitTargetError> {
    controller.take_result(tab, worlds, token)
}

pub fn translate_point_to_frame(
    driver: &mut impl FrameHitTargetDriver,
    target_frame_id: &str,
    main_frame_point: HitTargetPoint,
) -> Result<FramePointTranslation, HitTargetError> {
    let mut child_frames = Vec::new();
    let mut frame_id = target_frame_id.to_string();
    while let Some(parent_frame_id) = driver.parent_frame(&frame_id)? {
        child_frames.push(frame_id);
        frame_id = parent_frame_id;
    }
    child_frames.reverse();

    let mut point = main_frame_point;
    for child_frame_id in child_frames {
        let geometry = match driver.owner_geometry(&child_frame_id)? {
            FramePointTranslationGeometry::Supported(geometry) => geometry,
            FramePointTranslationGeometry::Unsupported {
                reason,
            } => {
                return Ok(FramePointTranslation::Unsupported {
                    reason,
                });
            }
        };
        if geometry.transformed {
            return Ok(FramePointTranslation::Unsupported {
                reason: format!("iframe owner for {child_frame_id} is transformed"),
            });
        }
        match driver.expect_owner_hit(&child_frame_id, point)? {
            HitTargetResult::Done => {}
            HitTargetResult::Intercepted {
                description,
            }
            | HitTargetResult::EffectUnknown {
                description,
            } => {
                return Ok(FramePointTranslation::Unsupported {
                    reason: description,
                });
            }
            HitTargetResult::NotConnected => {
                return Ok(FramePointTranslation::Unsupported {
                    reason: format!("iframe owner for {child_frame_id} is not connected"),
                });
            }
            HitTargetResult::Skipped => {
                return Ok(FramePointTranslation::Unsupported {
                    reason: format!("iframe owner hit test for {child_frame_id} was skipped"),
                });
            }
        }
        point = HitTargetPoint {
            x: point.x - geometry.x - geometry.border_left,
            y: point.y - geometry.y - geometry.border_top,
        };
    }
    Ok(FramePointTranslation::Supported(point))
}

pub fn translate_point_to_frame_cdp(
    tab: &Tab,
    worlds: &WorldManager,
    target_frame_id: &str,
    main_frame_point: HitTargetPoint,
) -> Result<FramePointTranslation, HitTargetError> {
    let mut driver = CdpFrameHitTargetDriver::new(tab, worlds)?;
    translate_point_to_frame(&mut driver, target_frame_id, main_frame_point)
}

fn interceptor_action(action_kind: ActionKind) -> Option<&'static str> {
    match action_kind {
        ActionKind::Click | ActionKind::Check | ActionKind::Uncheck => Some("mouse"),
        ActionKind::DblClick => Some("dblclick"),
        ActionKind::Hover => Some("hover"),
        ActionKind::Tap => Some("tap"),
        ActionKind::DragSource | ActionKind::DragTarget => Some("drag"),
        ActionKind::Fill
        | ActionKind::Type
        | ActionKind::Press
        | ActionKind::SelectOption
        | ActionKind::SetInputFiles
        | ActionKind::Focus
        | ActionKind::ScrollIntoViewIfNeeded => None,
    }
}

fn parse_result(value: &Value) -> Result<HitTargetResult, HitTargetError> {
    match value.get("status").and_then(Value::as_str) {
        Some("done") => Ok(HitTargetResult::Done),
        Some("not_connected") => Ok(HitTargetResult::NotConnected),
        Some("skipped") => Ok(HitTargetResult::Skipped),
        Some("intercepted" | "effect_unknown") => value
            .get("description")
            .and_then(Value::as_str)
            .map(|description| {
                let description = description.to_string();
                if value["status"] == "effect_unknown" {
                    HitTargetResult::EffectUnknown {
                        description,
                    }
                } else {
                    HitTargetResult::Intercepted {
                        description,
                    }
                }
            })
            .ok_or_else(|| {
                HitTargetError::InvalidResult(
                    "Hit-target intercepted result has no description".to_string(),
                )
            }),
        _ => Err(HitTargetError::InvalidResult(format!(
            "Unknown hit-target result: {value}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pointer_receipt_is_one_shot_and_authenticated_by_tab_context_and_action() {
        let world = WorldManager::default();
        let receipt = world.arm_pointer_receipt("tab-a", 42);
        let other = world.arm_pointer_receipt("tab-a", 42);
        world.deliver_pointer_receipt(receipt.token(), "tab-b", 42);
        world.deliver_pointer_receipt(receipt.token(), "tab-a", 43);
        world.deliver_pointer_receipt(other.token(), "tab-a", 42);
        assert!(!receipt.delivered(std::time::Duration::ZERO));
        assert!(other.delivered(std::time::Duration::ZERO));
        world.deliver_pointer_receipt(receipt.token(), "tab-a", 42);
        assert!(receipt.delivered(std::time::Duration::ZERO));
        world.deliver_pointer_receipt(receipt.token(), "tab-a", 42);
        assert!(!receipt.delivered(std::time::Duration::ZERO));
        assert_ne!(receipt.token(), other.token());
    }

    #[test]
    fn default_receipt_deadline_never_inherits_the_full_request_budget() {
        use std::time::{Duration, Instant};
        let now = Instant::now();
        let cap = now + Duration::from_millis(250);
        let sooner = now + Duration::from_millis(30);
        assert_eq!(default_pointer_receipt_deadline(now, None), cap);
        assert_eq!(
            default_pointer_receipt_deadline(now, Some(now + Duration::from_secs(60))),
            cap
        );
        assert_eq!(default_pointer_receipt_deadline(now, Some(sooner)), sooner);
    }

    #[test]
    fn tap_receipt_resolves_unknown_but_never_overrides_explicit_interception() {
        let unknown = HitTargetResult::EffectUnknown {
            description: "trailing touchend intercepted".into(),
        };
        assert_eq!(
            reconcile_tap_readback(unknown.clone(), || true),
            HitTargetResult::Done
        );
        assert_eq!(reconcile_tap_readback(unknown.clone(), || false), unknown);
        let intercepted = HitTargetResult::Intercepted {
            description: "pointerdown intercepted".into(),
        };
        assert_eq!(
            reconcile_tap_readback(intercepted.clone(), || panic!(
                "must not read a receipt for an intercepted action"
            )),
            intercepted
        );
    }

    #[test]
    fn local_readback_timeout_requires_delivery_receipt_and_contains_no_transport_marker() {
        assert_eq!(
            settle_local_pointer_readback_timeout(true),
            HitTargetResult::Done
        );
        let HitTargetResult::EffectUnknown {
            description,
        } = settle_local_pointer_readback_timeout(false)
        else {
            panic!("missing receipt must fail")
        };
        assert!(!crate::is_transport_dead_error(&description));
    }

    #[test]
    fn stale_pointer_readback_requires_receipt_and_dispatch_success() {
        let stale = || {
            HandleError::Protocol(
                "Method call error -32000: Cannot find context with specified id".into(),
            )
        };
        let receipt_with_commit = resolve_pointer_readback(stale(), true);
        assert_eq!(receipt_with_commit, Ok(HitTargetResult::Done));
        assert_eq!(
            complete_pointer_dispatch(Err("press rejected"), receipt_with_commit),
            Err(HitTargetError::Protocol(
                "Pointer dispatch failed: press rejected".into()
            )),
        );
        assert!(complete_pointer_dispatch(
            Ok::<_, &str>(()),
            resolve_pointer_readback(stale(), false)
        )
        .is_err());
        assert!(resolve_pointer_readback(
            HandleError::Protocol("Method call error -32000: unexpected renderer error".into()),
            true
        )
        .is_err());
    }

    #[test]
    fn delivery_uncertainty_is_typed_and_requires_description() {
        assert_eq!(
            parse_result(&json!({"status": "effect_unknown", "description": "no terminal"}))
                .unwrap(),
            HitTargetResult::EffectUnknown {
                description: "no terminal".into()
            }
        );
        assert!(parse_result(&json!({"status": "effect_unknown"})).is_err());
        assert_eq!(interceptor_action(ActionKind::DblClick), Some("dblclick"));
        assert_eq!(interceptor_action(ActionKind::Check), Some("mouse"));
    }

    #[derive(Default)]
    struct RecordingFrameDriver {
        parents: HashMap<String, String>,
        geometry: HashMap<String, FramePointTranslationGeometry>,
        hits: Vec<(String, HitTargetPoint)>,
        hit_result: Option<HitTargetResult>,
    }

    impl FrameHitTargetDriver for RecordingFrameDriver {
        fn parent_frame(&mut self, frame_id: &str) -> Result<Option<String>, HitTargetError> {
            Ok(self.parents.get(frame_id).cloned())
        }

        fn owner_geometry(
            &mut self,
            child_frame_id: &str,
        ) -> Result<FramePointTranslationGeometry, HitTargetError> {
            Ok(self.geometry.get(child_frame_id).cloned().unwrap())
        }

        fn expect_owner_hit(
            &mut self,
            child_frame_id: &str,
            point_in_parent: HitTargetPoint,
        ) -> Result<HitTargetResult, HitTargetError> {
            self.hits
                .push((child_frame_id.to_string(), point_in_parent));
            Ok(self.hit_result.clone().unwrap_or(HitTargetResult::Done))
        }
    }

    #[test]
    fn frame_translation_checks_each_owner_and_accumulates_offsets() {
        let mut driver = RecordingFrameDriver::default();
        driver
            .parents
            .insert("inner".to_string(), "outer".to_string());
        driver
            .parents
            .insert("outer".to_string(), "main".to_string());
        driver.geometry.insert(
            "outer".to_string(),
            FramePointTranslationGeometry::Supported(FrameOwnerGeometry {
                x: 20.0,
                y: 30.0,
                border_left: 2.0,
                border_top: 3.0,
                transformed: false,
            }),
        );
        driver.geometry.insert(
            "inner".to_string(),
            FramePointTranslationGeometry::Supported(FrameOwnerGeometry {
                x: 5.0,
                y: 7.0,
                border_left: 1.0,
                border_top: 1.0,
                transformed: false,
            }),
        );
        assert_eq!(
            translate_point_to_frame(
                &mut driver,
                "inner",
                HitTargetPoint {
                    x: 100.0,
                    y: 90.0
                }
            )
            .unwrap(),
            FramePointTranslation::Supported(HitTargetPoint {
                x: 72.0,
                y: 49.0
            })
        );
        assert_eq!(
            driver.hits,
            vec![
                (
                    "outer".to_string(),
                    HitTargetPoint {
                        x: 100.0,
                        y: 90.0
                    }
                ),
                (
                    "inner".to_string(),
                    HitTargetPoint {
                        x: 78.0,
                        y: 57.0
                    }
                ),
            ]
        );
    }

    #[test]
    fn unavailable_geometry_and_transformed_owners_are_unsupported() {
        let mut unavailable = RecordingFrameDriver::default();
        unavailable
            .parents
            .insert("child".to_string(), "main".to_string());
        unavailable.geometry.insert(
            "child".to_string(),
            FramePointTranslationGeometry::Unsupported {
                reason: "iframe owner geometry is unavailable".to_string(),
            },
        );
        assert_eq!(
            translate_point_to_frame(
                &mut unavailable,
                "child",
                HitTargetPoint {
                    x: 10.0,
                    y: 20.0
                }
            )
            .unwrap(),
            FramePointTranslation::Unsupported {
                reason: "iframe owner geometry is unavailable".to_string()
            }
        );

        let mut transformed = RecordingFrameDriver::default();
        transformed
            .parents
            .insert("child".to_string(), "main".to_string());
        transformed.geometry.insert(
            "child".to_string(),
            FramePointTranslationGeometry::Supported(FrameOwnerGeometry {
                x: 0.0,
                y: 0.0,
                border_left: 0.0,
                border_top: 0.0,
                transformed: true,
            }),
        );
        assert!(matches!(
            translate_point_to_frame(
                &mut transformed,
                "child",
                HitTargetPoint {
                    x: 10.0,
                    y: 20.0
                }
            )
            .unwrap(),
            FramePointTranslation::Unsupported { .. }
        ));
    }
}
