use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, Weak};
use std::time::SystemTime;

use headless_chrome::Tab;
use headless_chrome::protocol::cdp::types::Event;
use headless_chrome::protocol::cdp::{DOM, Page, Runtime, Target};
use serde_json::Value;

use crate::tab_gate::TabGate;
use crate::{ElementHandle, FrameTree, HandleError, HandleRegistry, RefRegistry, wrapped_bootstrap};

pub const UTILITY_WORLD_NAME: &str = "__refact_utility__";
pub const BINDING_NAME: &str = "__refact_binding";
pub const INJECTED_INSTANCE_NAME: &str = "__refact_injected__";

pub type BindingCallback = Arc<dyn Fn(BindingCall) + Send + Sync>;

pub trait HandleReleaser {
    fn release_scoped(&self, handle: &ElementHandle);
}

#[derive(Clone, Copy)]
pub struct TabHandleReleaser<'a> {
    world: &'a WorldManager,
    tab: &'a Tab,
}

impl HandleReleaser for TabHandleReleaser<'_> {
    fn release_scoped(&self, handle: &ElementHandle) {
        let _ = self.world.release_handle(self.tab, handle);
    }
}

pub struct ScopedHandle<R: HandleReleaser> {
    releaser: R,
    handle: Option<ElementHandle>,
}

pub type TabScopedHandle<'a> = ScopedHandle<TabHandleReleaser<'a>>;

impl<R: HandleReleaser> ScopedHandle<R> {
    pub fn new(releaser: R, handle: ElementHandle) -> Self {
        Self {
            releaser,
            handle: Some(handle),
        }
    }
}

impl<R: HandleReleaser> std::ops::Deref for ScopedHandle<R> {
    type Target = ElementHandle;

    fn deref(&self) -> &Self::Target {
        self.handle
            .as_ref()
            .expect("scoped element handle is only cleared while dropping")
    }
}

impl<R: HandleReleaser> Drop for ScopedHandle<R> {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            self.releaser.release_scoped(&handle);
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct BindingCall {
    pub tab_target_id: String,
    pub execution_context_id: Runtime::ExecutionContextId,
    pub payload: Value,
}

#[derive(Default)]
struct TabWorldState {
    installed: bool,
    main_world_created: bool,
    frames: FrameTree,
    project_page: ProjectPage,
    project_gate: Weak<TabGate>,
    frame_contexts: HashMap<Page::FrameId, Runtime::ExecutionContextId>,
    context_frames: HashMap<Runtime::ExecutionContextId, Page::FrameId>,
    utility_contexts: HashSet<Runtime::ExecutionContextId>,
    project_title_contexts: HashMap<Page::FrameId, ProjectTitleContext>,
    initialized_contexts: HashSet<Runtime::ExecutionContextId>,
}

struct ProjectTitleContext {
    numeric_id: Runtime::ExecutionContextId,
    unique_id: String,
    loader: Option<Arc<str>>,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct ProjectPage {
    root: Option<Arc<str>>,
    loader: Option<Arc<str>>,
    same_document: u64,
    pub(crate) url: Arc<str>,
    pub(crate) cutoff: Option<SystemTime>,
}

impl ProjectPage {
    pub(crate) fn has_root(&self) -> bool {
        self.root.is_some() && self.loader.is_some()
    }

    fn seed(&mut self, id: &str, loader: &str, url: &str, fragment: Option<&str>) -> bool {
        if self.root.is_some() || self.cutoff.is_some() {
            return false;
        }
        self.root = Some(Arc::from(id));
        self.loader = Some(Arc::from(loader));
        self.url = bounded_url(url, fragment);
        true
    }

    fn committed(
        &mut self,
        id: &str,
        loader: &str,
        parent: Option<&str>,
        url: &str,
        fragment: Option<&str>,
        received: SystemTime,
    ) -> bool {
        if parent.is_some() || self.cutoff.is_some_and(|cutoff| received < cutoff) {
            return false;
        }
        self.root = Some(Arc::from(id));
        self.loader = Some(Arc::from(loader));
        self.same_document = 0;
        self.url = bounded_url(url, fragment);
        self.cutoff = Some(received);
        true
    }

    fn within_document(&mut self, id: &str, url: &str, received: SystemTime) -> bool {
        if self.root.as_deref() != Some(id) || self.cutoff.is_some_and(|cutoff| received < cutoff) {
            return false;
        }
        self.same_document += 1;
        self.url = bounded_url(url, None);
        self.cutoff = Some(received);
        true
    }

    fn detached(&mut self, id: &str, received: SystemTime) -> bool {
        if self.root.as_deref() != Some(id) || self.cutoff.is_some_and(|cutoff| received < cutoff) {
            return false;
        }
        *self = Self {
            cutoff: Some(received),
            ..Self::default()
        };
        true
    }
}

pub(crate) fn bounded_url(url: &str, fragment: Option<&str>) -> Arc<str> {
    let fragment = fragment.unwrap_or_default();
    if url
        .encode_utf16()
        .chain(fragment.encode_utf16())
        .take(8193)
        .count()
        > 8192
    {
        Arc::from("")
    } else if fragment.is_empty() {
        Arc::from(url)
    } else {
        Arc::from(format!("{url}{fragment}"))
    }
}

#[derive(Default)]
struct WorldState {
    tabs: HashMap<String, TabWorldState>,
    binding_callbacks: HashMap<String, Vec<BindingCallback>>,
}

#[derive(Clone, Default)]
pub struct WorldManager {
    state: Arc<Mutex<WorldState>>,
    handles: HandleRegistry,
    pub(crate) refs: RefRegistry,
}

impl WorldManager {
    pub fn register_binding_callback(&self, name: impl Into<String>, callback: BindingCallback) {
        self.state
            .lock()
            .unwrap()
            .binding_callbacks
            .entry(name.into())
            .or_default()
            .push(callback);
    }

    pub fn wrap_scoped<'a>(&'a self, tab: &'a Tab, handle: ElementHandle) -> TabScopedHandle<'a> {
        ScopedHandle::new(
            TabHandleReleaser {
                world: self,
                tab,
            },
            handle,
        )
    }

    pub fn wrap_scoped_all<'a>(
        &'a self,
        tab: &'a Tab,
        handles: Vec<ElementHandle>,
    ) -> Vec<TabScopedHandle<'a>> {
        handles
            .into_iter()
            .map(|handle| self.wrap_scoped(tab, handle))
            .collect()
    }

    pub fn tab_closed(&self, target_id: &str) {
        self.handles.contexts_cleared(target_id);
        self.refs.tab_closed(target_id);
        self.state.lock().unwrap().tabs.remove(target_id);
    }

    pub fn ensure_utility_world(&self, tab: &Tab) -> Result<Runtime::ExecutionContextId, String> {
        self.install_for_tab(tab)?;
        let frame_tree = tab
            .call_method(Page::GetFrameTree(None))
            .map_err(|error| format!("Failed to read browser frame tree: {error}"))?
            .frame_tree;
        let main_frame_id = frame_tree.frame.id.clone();
        self.record_frame_tree(tab.get_target_id(), &frame_tree);
        let mut frame_ids = Vec::new();
        collect_frame_ids(&frame_tree, &mut frame_ids);
        for frame_id in frame_ids {
            let context_id = match self.context_for_frame(tab.get_target_id(), &frame_id) {
                Some(context_id) => context_id,
                None => {
                    let context_id = tab
                        .call_method(Page::CreateIsolatedWorld {
                            frame_id: frame_id.clone(),
                            world_name: Some(UTILITY_WORLD_NAME.to_string()),
                            grant_univeral_access: Some(true),
                        })
                        .map_err(|error| {
                            format!(
                                "Failed to create browser utility world for frame {frame_id}: {error}"
                            )
                        })?
                        .execution_context_id;
                    if frame_id == main_frame_id
                        && self.note_main_world_created(tab.get_target_id())
                    {
                        self.refs.utility_world_recreated(tab.get_target_id());
                    }
                    context_id
                }
            };
            self.record_context(tab.get_target_id(), frame_id, context_id);
            self.ensure_bootstrap(tab, context_id)?;
        }
        self.context_for_frame(tab.get_target_id(), &main_frame_id)
            .ok_or_else(|| "Browser utility world has no main-frame context".to_string())
    }

    pub fn ensure_utility_world_for_frame(
        &self,
        tab: &Tab,
        frame_id: &str,
    ) -> Result<Runtime::ExecutionContextId, String> {
        let context_id = self.utility_world_for_frame(tab, frame_id)?;
        self.ensure_bootstrap(tab, context_id)?;
        Ok(context_id)
    }

    fn utility_world_for_frame(
        &self,
        tab: &Tab,
        frame_id: &str,
    ) -> Result<Runtime::ExecutionContextId, String> {
        self.install_for_tab(tab)?;
        if let Some(context_id) = self.context_for_frame(tab.get_target_id(), &frame_id.to_string())
        {
            return Ok(context_id);
        }
        let context_id = tab
            .call_method(Page::CreateIsolatedWorld {
                frame_id: frame_id.to_string(),
                world_name: Some(UTILITY_WORLD_NAME.to_string()),
                grant_univeral_access: Some(true),
            })
            .map_err(|error| {
                format!("Failed to create browser utility world for frame {frame_id}: {error}")
            })?
            .execution_context_id;
        self.record_context(tab.get_target_id(), frame_id.to_string(), context_id);
        Ok(context_id)
    }

    pub(crate) fn ensure_snapshot_world(&self, tab: &Tab) -> Result<String, String> {
        self.install_for_tab(tab)?;
        let tree = tab
            .call_method(Page::GetFrameTree(None))
            .map_err(|e| format!("Failed to read snapshot frame tree: {e}"))?
            .frame_tree;
        let main = tree.frame.id.clone();
        self.record_frame_tree(tab.get_target_id(), &tree);
        if self.context_for_frame(tab.get_target_id(), &main).is_none()
            && self.note_main_world_created(tab.get_target_id())
        {
            self.refs.utility_world_recreated(tab.get_target_id());
        }
        self.ensure_utility_world_for_frame(tab, &main)?;
        Ok(main)
    }

    pub fn eval_in_utility(&self, tab: &Tab, expression: &str) -> Result<Value, String> {
        let context_id = self.ensure_utility_world(tab)?;
        let result = tab
            .call_method(runtime_evaluate(expression.to_string(), context_id))
            .map_err(|error| format!("Failed to evaluate in browser utility world: {error}"))?;
        if let Some(exception) = result.exception_details {
            return Err(format!(
                "Browser utility-world evaluation failed: {}",
                exception_message(&exception)
            ));
        }
        Ok(result.result.value.unwrap_or(Value::Null))
    }

    /// Explicit operation-time overlay call (picker, annotate). Installs the overlay script into
    /// the isolated utility world of this one tab, on demand, then calls one of its
    /// `window.__refact_overlays` methods there. Never touches the page's main world.
    pub fn call_overlay(&self, tab: &Tab, method: &str, args: Value) -> Result<Value, String> {
        const OVERLAY_METHODS: [&str; 7] = [
            "startPicker",
            "cancelPicker",
            "readPicked",
            "startAnnotate",
            "readAnnotations",
            "clearAnnotations",
            "releaseAll",
        ];
        if !OVERLAY_METHODS.contains(&method) {
            return Err(format!("Unknown overlay method '{method}'"));
        }
        if !args.is_array() {
            return Err("Overlay call arguments must be a JSON array".to_string());
        }
        let context_id = self.ensure_utility_world(tab)?;
        let installed = tab
            .call_method(runtime_evaluate(
                "typeof globalThis.__refact_overlays === 'object' && globalThis.__refact_overlays !== null"
                    .to_string(),
                context_id,
            ))
            .map_err(|error| format!("Failed to inspect overlay world: {error}"))?;
        if installed.result.value != Some(Value::Bool(true)) {
            let result = tab
                .call_method(runtime_evaluate(OVERLAY_SCRIPT.to_string(), context_id))
                .map_err(|error| format!("Failed to install overlay script: {error}"))?;
            if let Some(exception) = result.exception_details {
                return Err(format!(
                    "Overlay script failed: {}",
                    exception_message(&exception)
                ));
            }
        }
        let args = serde_json::to_string(&args)
            .map_err(|error| format!("Failed to serialize overlay arguments: {error}"))?;
        let method = serde_json::to_string(method)
            .map_err(|error| format!("Failed to serialize overlay method: {error}"))?;
        let result = tab
            .call_method(runtime_evaluate(
                format!(
                    "(() => {{ const overlays = globalThis.__refact_overlays; if (!overlays) throw new Error('Overlay is not installed'); const fn = overlays[{method}]; if (typeof fn !== 'function') throw new Error('Overlay method is missing'); return fn.apply(overlays, {args}); }})()"
                ),
                context_id,
            ))
            .map_err(|error| format!("Failed to call overlay '{method}': {error}"))?;
        if let Some(exception) = result.exception_details {
            return Err(format!(
                "Overlay call '{method}' failed: {}",
                exception_message(&exception)
            ));
        }
        Ok(result.result.value.unwrap_or(Value::Null))
    }

    pub fn eval_in_utility_frame(
        &self,
        tab: &Tab,
        frame_id: &str,
        expression: &str,
    ) -> Result<Value, String> {
        let context_id = self.ensure_utility_world_for_frame(tab, frame_id)?;
        let result = tab
            .call_method(runtime_evaluate(expression.to_string(), context_id))
            .map_err(|error| {
                format!("Failed to evaluate in browser utility world for frame {frame_id}: {error}")
            })?;
        if let Some(exception) = result.exception_details {
            return Err(format!(
                "Browser utility-world evaluation failed in frame {frame_id}: {}",
                exception_message(&exception)
            ));
        }
        Ok(result.result.value.unwrap_or(Value::Null))
    }

    pub fn call_injected(&self, tab: &Tab, method: &str, args: Value) -> Result<Value, String> {
        if !args.is_array() {
            return Err("Injected call arguments must be a JSON array".to_string());
        }
        let method = serde_json::to_string(method)
            .map_err(|error| format!("Failed to serialize injected method: {error}"))?;
        let args = serde_json::to_string(&args)
            .map_err(|error| format!("Failed to serialize injected arguments: {error}"))?;
        self.eval_in_utility(
            tab,
            &format!(
                "(() => {{ const instance = globalThis[{instance_name:?}]; if (!instance) throw new Error('RefactInjected is not installed'); const method = instance[{method}]; if (typeof method !== 'function') throw new Error('Unknown RefactInjected method'); return method.apply(instance, {args}); }})()",
                instance_name = INJECTED_INSTANCE_NAME,
            ),
        )
    }

    /// Counts locator matches by value without materializing element handles, returning up to
    /// `preview_limit` outerHTML previews. Strict-mode callers use this so an ambiguous locator
    /// over hundreds of elements costs one CDP round trip instead of one handle release each.
    pub fn count_injected_matches(
        &self,
        tab: &Tab,
        locator: Value,
        preview_limit: usize,
    ) -> Result<(usize, Vec<String>), String> {
        let locator = serde_json::to_string(&locator)
            .map_err(|error| format!("Failed to serialize browser locator: {error}"))?;
        let value = self.eval_in_utility(
            tab,
            &format!(
                "(() => {{ const instance = globalThis[{instance_name:?}]; if (!instance) throw new Error('RefactInjected is not installed'); const elements = instance.resolveAll({locator}); return {{count: elements.length, previews: elements.slice(0, {preview_limit}).map((el) => String(el.outerHTML ?? el).substring(0, 200))}}; }})()",
                instance_name = INJECTED_INSTANCE_NAME,
            ),
        )?;
        let count = value
            .get("count")
            .and_then(Value::as_u64)
            .ok_or_else(|| "Locator match count did not return a number".to_string())?
            as usize;
        let previews = value
            .get("previews")
            .and_then(Value::as_array)
            .map(|previews| {
                previews
                    .iter()
                    .filter_map(|preview| preview.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        Ok((count, previews))
    }

    pub fn call_injected_handle(
        &self,
        tab: &Tab,
        method: &str,
        args: Value,
    ) -> Result<ElementHandle, HandleError> {
        if !args.is_array() {
            return Err(HandleError::Resolution(
                "Injected call arguments must be a JSON array".to_string(),
            ));
        }
        let context_id = self
            .ensure_utility_world(tab)
            .map_err(HandleError::Resolution)?;
        let frame_id = self
            .frame_for_context(tab.get_target_id(), context_id)
            .ok_or_else(|| {
                HandleError::Resolution(
                    "Browser utility world has no frame for its context".to_string(),
                )
            })?;
        let method = serde_json::to_string(method).map_err(|error| {
            HandleError::Resolution(format!("Failed to serialize injected method: {error}"))
        })?;
        let args = serde_json::to_string(&args).map_err(|error| {
            HandleError::Resolution(format!("Failed to serialize injected arguments: {error}"))
        })?;
        let expression = format!(
            "(() => {{ const instance = globalThis[{instance_name:?}]; if (!instance) throw new Error('RefactInjected is not installed'); const method = instance[{method}]; if (typeof method !== 'function') throw new Error('Unknown RefactInjected method'); return method.apply(instance, {args}); }})()",
            instance_name = INJECTED_INSTANCE_NAME,
        );
        let result = tab
            .call_method(runtime_evaluate_handle(expression, context_id))
            .map_err(|error| {
                HandleError::Protocol(format!("Failed to resolve browser element: {error}"))
            })?;
        if let Some(exception) = result.exception_details {
            return Err(HandleError::Resolution(exception_message(&exception)));
        }
        let object_id = result.result.object_id.ok_or_else(|| {
            HandleError::Resolution(
                result
                    .result
                    .description
                    .unwrap_or_else(|| "Element resolution returned no handle".to_string()),
            )
        })?;
        self.register_handle(tab, object_id, context_id, frame_id)
    }

    pub(crate) fn resolve_frame_ref_handle(
        &self,
        tab: &Tab,
        frame_id: &str,
        context_id: i64,
        reference: &crate::Ref,
    ) -> Result<ElementHandle, HandleError> {
        let expression = format!(
            "globalThis.__refact_injected__.resolveAriaRef({})",
            serde_json::to_string(reference).map_err(|e| HandleError::Protocol(e.to_string()))?
        );
        let result = tab
            .call_method(runtime_evaluate_handle(
                expression,
                context_id as Runtime::ExecutionContextId,
            ))
            .map_err(|e| HandleError::Protocol(e.to_string()))?;
        if let Some(exception) = result.exception_details {
            return Err(HandleError::Resolution(exception_message(&exception)));
        }
        let object_id = result
            .result
            .object_id
            .ok_or_else(|| HandleError::Resolution("Ref returned no element handle".into()))?;
        self.register_handle(
            tab,
            object_id,
            context_id as Runtime::ExecutionContextId,
            frame_id.to_string(),
        )
    }

    pub fn call_injected_handles(
        &self,
        tab: &Tab,
        method: &str,
        args: Value,
    ) -> Result<Vec<ElementHandle>, HandleError> {
        if !args.is_array() {
            return Err(HandleError::Resolution(
                "Injected call arguments must be a JSON array".to_string(),
            ));
        }
        let context_id = self
            .ensure_utility_world(tab)
            .map_err(HandleError::Resolution)?;
        let frame_id = self
            .frame_for_context(tab.get_target_id(), context_id)
            .ok_or_else(|| {
                HandleError::Resolution(
                    "Browser utility world has no frame for its context".to_string(),
                )
            })?;
        self.call_injected_handles_in_context(tab, method, args, context_id, frame_id)
    }

    pub fn call_injected_handles_in_frame(
        &self,
        tab: &Tab,
        frame_id: &str,
        method: &str,
        args: Value,
    ) -> Result<Vec<ElementHandle>, HandleError> {
        let context_id = self
            .ensure_utility_world_for_frame(tab, frame_id)
            .map_err(HandleError::Resolution)?;
        self.call_injected_handles_in_context(tab, method, args, context_id, frame_id.to_string())
    }

    fn call_injected_handles_in_context(
        &self,
        tab: &Tab,
        method: &str,
        args: Value,
        context_id: Runtime::ExecutionContextId,
        frame_id: Page::FrameId,
    ) -> Result<Vec<ElementHandle>, HandleError> {
        if !args.is_array() {
            return Err(HandleError::Resolution(
                "Injected call arguments must be a JSON array".to_string(),
            ));
        }
        let method = serde_json::to_string(method).map_err(|error| {
            HandleError::Resolution(format!("Failed to serialize injected method: {error}"))
        })?;
        let args = serde_json::to_string(&args).map_err(|error| {
            HandleError::Resolution(format!("Failed to serialize injected arguments: {error}"))
        })?;
        let expression = format!(
            "(() => {{ const instance = globalThis[{instance_name:?}]; if (!instance) throw new Error('RefactInjected is not installed'); const method = instance[{method}]; if (typeof method !== 'function') throw new Error('Unknown RefactInjected method'); return method.apply(instance, {args}); }})()",
            instance_name = INJECTED_INSTANCE_NAME,
        );
        let result = tab
            .call_method(runtime_evaluate_handle(expression, context_id))
            .map_err(|error| {
                HandleError::Protocol(format!("Failed to resolve browser elements: {error}"))
            })?;
        if let Some(exception) = result.exception_details {
            return Err(HandleError::Resolution(exception_message(&exception)));
        }
        let array_object_id = result.result.object_id.ok_or_else(|| {
            HandleError::Resolution("Element resolution returned no handle array".to_string())
        })?;
        let properties = tab
            .call_method(Runtime::GetProperties {
                object_id: array_object_id.clone(),
                own_properties: Some(true),
                accessor_properties_only: None,
                generate_preview: None,
                non_indexed_properties_only: Some(false),
            })
            .map_err(|error| {
                HandleError::Protocol(format!(
                    "Failed to inspect browser element handles: {error}"
                ))
            });
        let _ = tab.call_method(Runtime::ReleaseObject {
            object_id: array_object_id,
        });
        let mut properties = properties?.result;
        properties.sort_by_key(|property| property.name.parse::<usize>().ok());
        let mut handles = Vec::new();
        for property in properties {
            let Some(index) = property.name.parse::<usize>().ok() else {
                continue;
            };
            let Some(object_id) = property.value.and_then(|value| value.object_id) else {
                continue;
            };
            let handle = self.register_handle(tab, object_id, context_id, frame_id.clone())?;
            handles.push((index, handle));
        }
        handles.sort_by_key(|(index, _)| *index);
        Ok(handles.into_iter().map(|(_, handle)| handle).collect())
    }

    pub fn content_frame_for_handle(
        &self,
        tab: &Tab,
        handle: &ElementHandle,
    ) -> Result<Option<Page::FrameId>, HandleError> {
        self.handles.validate(tab.get_target_id(), handle)?;
        tab.call_method(DOM::DescribeNode {
            node_id: None,
            backend_node_id: None,
            object_id: Some(handle.object_id.clone()),
            depth: Some(0),
            pierce: None,
        })
        .map(|response| response.node.frame_id)
        .map_err(|error| {
            HandleError::Protocol(format!("Failed to resolve iframe content frame: {error}"))
        })
    }

    pub fn call_function_on(
        &self,
        tab: &Tab,
        handle: &ElementHandle,
        function_declaration: &str,
        arguments: Vec<Value>,
    ) -> Result<Value, HandleError> {
        self.handles.validate(tab.get_target_id(), handle)?;
        let arguments = arguments
            .into_iter()
            .map(|value| Runtime::CallArgument {
                value: Some(value),
                unserializable_value: None,
                object_id: None,
            })
            .collect();
        let result = tab
            .call_method(Runtime::CallFunctionOn {
                function_declaration: function_declaration.to_string(),
                object_id: Some(handle.object_id.clone()),
                arguments: Some(arguments),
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
                HandleError::Protocol(format!("Failed to call browser element handle: {error}"))
            })?;
        if let Some(exception) = result.exception_details {
            return Err(HandleError::Protocol(exception_message(&exception)));
        }
        Ok(result.result.value.unwrap_or(Value::Null))
    }

    pub fn call_function_handle_on(
        &self,
        tab: &Tab,
        handle: &ElementHandle,
        function_declaration: &str,
    ) -> Result<ElementHandle, HandleError> {
        self.handles.validate(tab.get_target_id(), handle)?;
        let result = tab
            .call_method(Runtime::CallFunctionOn {
                function_declaration: function_declaration.to_string(),
                object_id: Some(handle.object_id.clone()),
                arguments: None,
                silent: None,
                return_by_value: Some(false),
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
                HandleError::Protocol(format!("Failed to retarget browser element: {error}"))
            })?;
        if let Some(exception) = result.exception_details {
            return Err(HandleError::Protocol(exception_message(&exception)));
        }
        let object_id = result.result.object_id.ok_or_else(|| {
            HandleError::Resolution("Element retargeting returned no handle".to_string())
        })?;
        self.register_handle(
            tab,
            object_id,
            handle.context_id as Runtime::ExecutionContextId,
            handle.frame_id.clone(),
        )
    }

    pub fn resolve_expression_handle(
        &self,
        tab: &Tab,
        expression: &str,
    ) -> Result<ElementHandle, HandleError> {
        let context_id = self
            .ensure_utility_world(tab)
            .map_err(HandleError::Resolution)?;
        let frame_id = self
            .frame_for_context(tab.get_target_id(), context_id)
            .ok_or_else(|| {
                HandleError::Resolution(
                    "Browser utility world has no frame for its context".to_string(),
                )
            })?;
        let result = tab
            .call_method(runtime_evaluate_handle(expression.to_string(), context_id))
            .map_err(|error| {
                HandleError::Protocol(format!("Failed to resolve browser element: {error}"))
            })?;
        if let Some(exception) = result.exception_details {
            return Err(HandleError::Resolution(exception_message(&exception)));
        }
        let object_id = result.result.object_id.ok_or_else(|| {
            HandleError::Resolution(
                result
                    .result
                    .description
                    .unwrap_or_else(|| "Element resolution returned no handle".to_string()),
            )
        })?;
        self.register_handle(tab, object_id, context_id, frame_id)
    }

    pub fn release_handle(&self, tab: &Tab, handle: &ElementHandle) -> Result<(), HandleError> {
        self.handles.validate(tab.get_target_id(), handle)?;
        let result = tab.call_method(Runtime::ReleaseObject {
            object_id: handle.object_id.clone(),
        });
        self.handles.dispose(tab.get_target_id(), handle);
        result.map_err(|error| {
            HandleError::Protocol(format!("Failed to release browser element handle: {error}"))
        })?;
        Ok(())
    }

    pub fn release_all(&self, tab: &Tab) -> Result<(), HandleError> {
        let handles = self.handles.contexts_cleared(tab.get_target_id());
        let mut first_error = None;
        for handle in handles {
            if let Err(error) = tab.call_method(Runtime::ReleaseObject {
                object_id: handle.object_id,
            }) {
                first_error.get_or_insert_with(|| {
                    HandleError::Protocol(format!(
                        "Failed to release browser element handle: {error}"
                    ))
                });
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn register_handle(
        &self,
        tab: &Tab,
        object_id: String,
        context_id: Runtime::ExecutionContextId,
        frame_id: Page::FrameId,
    ) -> Result<ElementHandle, HandleError> {
        let backend_node_id = tab
            .call_method(DOM::DescribeNode {
                node_id: None,
                backend_node_id: None,
                object_id: Some(object_id.clone()),
                depth: Some(0),
                pierce: None,
            })
            .ok()
            .map(|response| response.node.backend_node_id);
        let handle = ElementHandle {
            object_id,
            backend_node_id: backend_node_id.map(i64::from),
            context_id: i64::from(context_id),
            frame_id,
        };
        self.handles.register(tab.get_target_id(), handle.clone());
        Ok(handle)
    }

    fn install_for_tab(&self, tab: &Tab) -> Result<(), String> {
        let target_id = tab.get_target_id().to_string();
        if self.is_installed(&target_id) {
            return Ok(());
        }

        let listener_manager = self.clone();
        let listener_target_id = target_id.clone();
        tab.add_event_listener(Arc::new(move |event: &Event| {
            listener_manager.handle_event(&listener_target_id, event);
        }))
        .map_err(|error| format!("Failed to add browser utility-world event listener: {error}"))?;

        tab.call_method(oopif_auto_attach()).map_err(|error| {
            format!("Failed to enable recursive browser target auto-attach: {error}")
        })?;

        tab.expose_function(BINDING_NAME, Arc::new(|_| {}))
            .map_err(|error| format!("Failed to register browser binding callback: {error}"))?;
        tab.call_method(Runtime::RemoveBinding {
            name: BINDING_NAME.to_string(),
        })
        .map_err(|error| format!("Failed to scope browser binding: {error}"))?;
        tab.call_method(Runtime::AddBinding {
            name: BINDING_NAME.to_string(),
            execution_context_id: None,
            execution_context_name: Some(UTILITY_WORLD_NAME.to_string()),
        })
        .map_err(|error| format!("Failed to add browser utility-world binding: {error}"))?;
        tab.call_method(clear_main_world_binding_script())
            .map_err(|error| format!("Failed to isolate browser binding: {error}"))?;
        tab.call_method(Runtime::Enable(None))
            .map_err(|error| format!("Failed to enable browser Runtime domain: {error}"))?;
        tab.call_method(utility_init_script()).map_err(|error| {
            format!("Failed to install browser utility-world bootstrap: {error}")
        })?;

        self.state
            .lock()
            .unwrap()
            .tabs
            .entry(target_id)
            .or_default()
            .installed = true;
        Ok(())
    }

    fn ensure_bootstrap(
        &self,
        tab: &Tab,
        context_id: Runtime::ExecutionContextId,
    ) -> Result<(), String> {
        if self.is_initialized(tab.get_target_id(), context_id) {
            return Ok(());
        }
        let probe = format!(
            "typeof globalThis[{instance_name:?}] === 'object'",
            instance_name = INJECTED_INSTANCE_NAME,
        );
        let installed = tab
            .call_method(runtime_evaluate(probe, context_id))
            .map_err(|error| format!("Failed to inspect browser utility world: {error}"))?;
        if installed.exception_details.is_none()
            && installed.result.value == Some(Value::Bool(true))
        {
            self.mark_initialized(tab.get_target_id(), context_id);
            return Ok(());
        }
        let result = tab
            .call_method(runtime_evaluate(wrapped_bootstrap(), context_id))
            .map_err(|error| format!("Failed to bootstrap browser utility world: {error}"))?;
        if let Some(exception) = result.exception_details {
            return Err(format!(
                "Browser utility-world bootstrap failed: {}",
                exception_message(&exception)
            ));
        }
        let installed = tab
            .call_method(runtime_evaluate(
                format!(
                    "typeof globalThis[{instance_name:?}] === 'object'",
                    instance_name = INJECTED_INSTANCE_NAME,
                ),
                context_id,
            ))
            .map_err(|error| format!("Failed to confirm browser utility world: {error}"))?;
        if installed.result.value != Some(Value::Bool(true)) {
            return Err("Browser utility-world bootstrap did not install its instance".to_string());
        }
        self.mark_initialized(tab.get_target_id(), context_id);
        Ok(())
    }

    pub(crate) fn observe_project_page(&self, target_id: &str, gate: &Arc<TabGate>) {
        self.state
            .lock()
            .unwrap()
            .tabs
            .entry(target_id.to_string())
            .or_default()
            .project_gate = Arc::downgrade(gate);
    }

    pub(crate) fn project_page(&self, target_id: &str) -> ProjectPage {
        self.state
            .lock()
            .unwrap()
            .tabs
            .get(target_id)
            .map(|tab| tab.project_page.clone())
            .unwrap_or_default()
    }

    pub(crate) fn cached_project_title_context(
        &self,
        target_id: &str,
        page: &ProjectPage,
    ) -> Option<String> {
        let state = self.state.lock().unwrap();
        let tab = state.tabs.get(target_id)?;
        if &tab.project_page != page {
            return None;
        }
        let context = tab.project_title_contexts.get(page.root.as_deref()?)?;
        (Some(page.loader.as_ref()?) == context.loader.as_ref()).then(|| context.unique_id.clone())
    }

    fn project_navigation(&self, target_id: &str, event: &Event, received: SystemTime) {
        let mut state = self.state.lock().unwrap();
        let tab = state.tabs.entry(target_id.to_string()).or_default();
        let transition = match event {
            Event::PageFrameNavigated(event) => {
                let frame = &event.params.frame;
                let committed = tab.project_page.committed(
                    &frame.id,
                    &frame.loader_id,
                    frame.parent_id.as_deref(),
                    &frame.url,
                    frame.url_fragment.as_deref(),
                    received,
                );
                if committed {
                    // Frame ids can be reused on reload. Require a fresh isolated context event.
                    tab.project_title_contexts.clear();
                }
                committed
            }
            Event::PageNavigatedWithinDocument(event) => tab.project_page.within_document(
                &event.params.frame_id,
                &event.params.url,
                received,
            ),
            Event::PageFrameDetached(event) => {
                let detached = tab.project_page.detached(&event.params.frame_id, received);
                if detached {
                    tab.project_title_contexts.clear();
                }
                detached
            }
            _ => false,
        };
        if transition {
            if let Some(gate) = tab.project_gate.upgrade() {
                gate.invalidate_spatial_at(received);
            }
        }
    }

    fn handle_event(&self, target_id: &str, event: &Event) {
        match event {
            Event::RuntimeExecutionContextCreated(event) => self.context_created(
                target_id,
                event.params.context.id,
                &event.params.context.name,
                &event.params.context.unique_id,
                event.params.context.aux_data.as_ref(),
            ),
            Event::RuntimeExecutionContextDestroyed(event) => self.context_destroyed(
                target_id,
                event.params.execution_context_id,
                &event.params.execution_context_unique_id,
            ),
            Event::RuntimeExecutionContextsCleared(_) => self.contexts_cleared(target_id),
            Event::PageFrameAttached(event) => self.frame_attached(
                target_id,
                &event.params.frame_id,
                &event.params.parent_frame_id,
            ),
            Event::PageFrameDetached(detachment) => {
                self.project_navigation(target_id, event, SystemTime::now());
                self.frame_detached(target_id, &detachment.params.frame_id);
            }
            Event::PageFrameNavigated(navigation) => {
                self.project_navigation(target_id, event, SystemTime::now());
                self.frame_navigated(
                    target_id,
                    &navigation.params.frame.id,
                    navigation.params.frame.parent_id.is_none(),
                );
            }
            Event::PageNavigatedWithinDocument(_) => {
                self.project_navigation(target_id, event, SystemTime::now());
            }
            Event::RuntimeBindingCalled(event) if event.params.name == BINDING_NAME => self
                .dispatch_binding(
                    target_id,
                    event.params.execution_context_id,
                    &event.params.payload,
                ),
            Event::AttachedToTarget(event) if event.params.target_info.Type == "iframe" => self
                .frame_process_swapped(
                    target_id,
                    &event.params.target_info.target_id,
                    event.params.target_info.parent_frame_id.as_ref(),
                    &event.params.session_id,
                ),
            Event::DetachedFromTarget(event) => {
                self.frame_session_detached(target_id, &event.params.session_id)
            }
            _ => {}
        }
    }

    fn dispatch_binding(
        &self,
        target_id: &str,
        execution_context_id: Runtime::ExecutionContextId,
        payload: &str,
    ) {
        let is_utility_context = self
            .state
            .lock()
            .unwrap()
            .tabs
            .get(target_id)
            .map(|tab| tab.utility_contexts.contains(&execution_context_id))
            .unwrap_or(false);
        if !is_utility_context {
            return;
        }
        let Ok(payload) = serde_json::from_str::<Value>(payload) else {
            return;
        };
        let Some(name) = payload.get("name").and_then(Value::as_str) else {
            return;
        };
        let callbacks = self
            .state
            .lock()
            .unwrap()
            .binding_callbacks
            .get(name)
            .cloned()
            .unwrap_or_default();
        let call = BindingCall {
            tab_target_id: target_id.to_string(),
            execution_context_id,
            payload,
        };
        for callback in callbacks {
            callback(call.clone());
        }
    }

    fn is_installed(&self, target_id: &str) -> bool {
        self.state
            .lock()
            .unwrap()
            .tabs
            .get(target_id)
            .map(|tab| tab.installed)
            .unwrap_or(false)
    }

    fn context_for_frame(
        &self,
        target_id: &str,
        frame_id: &Page::FrameId,
    ) -> Option<Runtime::ExecutionContextId> {
        self.state
            .lock()
            .unwrap()
            .tabs
            .get(target_id)?
            .frame_contexts
            .get(frame_id)
            .copied()
    }

    pub fn frame_tree(&self, target_id: &str) -> Option<FrameTree> {
        self.state
            .lock()
            .unwrap()
            .tabs
            .get(target_id)
            .map(|tab| tab.frames.clone())
    }

    fn frame_for_context(
        &self,
        target_id: &str,
        context_id: Runtime::ExecutionContextId,
    ) -> Option<Page::FrameId> {
        self.state
            .lock()
            .unwrap()
            .tabs
            .get(target_id)?
            .context_frames
            .get(&context_id)
            .cloned()
    }

    fn note_main_world_created(&self, target_id: &str) -> bool {
        let mut state = self.state.lock().unwrap();
        let tab = state.tabs.entry(target_id.to_string()).or_default();
        std::mem::replace(&mut tab.main_world_created, true)
    }

    fn is_initialized(&self, target_id: &str, context_id: Runtime::ExecutionContextId) -> bool {
        self.state
            .lock()
            .unwrap()
            .tabs
            .get(target_id)
            .map(|tab| tab.initialized_contexts.contains(&context_id))
            .unwrap_or(false)
    }

    fn mark_initialized(&self, target_id: &str, context_id: Runtime::ExecutionContextId) {
        self.state
            .lock()
            .unwrap()
            .tabs
            .entry(target_id.to_string())
            .or_default()
            .initialized_contexts
            .insert(context_id);
    }

    fn context_created(
        &self,
        target_id: &str,
        context_id: Runtime::ExecutionContextId,
        context_name: &str,
        unique_id: &str,
        aux_data: Option<&Value>,
    ) {
        let mut state = self.state.lock().unwrap();
        let tab = state.tabs.entry(target_id.to_string()).or_default();
        // A renderer may recycle its numeric ids; the title cache is safe only with a unique id.
        tab.project_title_contexts.retain(|_, context| {
            context.numeric_id != context_id || context.unique_id == unique_id
        });
        if context_name == UTILITY_WORLD_NAME {
            tab.utility_contexts.insert(context_id);
            let frame_id = aux_data
                .filter(|data| data.get("type").and_then(Value::as_str) == Some("isolated"))
                .and_then(|data| data.get("frameId").and_then(Value::as_str));
            if let Some(frame_id) = frame_id.filter(|id| !id.is_empty() && !unique_id.is_empty()) {
                let page = &tab.project_page;
                // During adoption Runtime events can precede the initial frame-tree seed. Once
                // a root is known, track only its world; a detached root waits for a new commit.
                if page.root.as_deref() == Some(frame_id)
                    || (page.root.is_none() && page.cutoff.is_none())
                {
                    tab.project_title_contexts.insert(
                        frame_id.to_string(),
                        ProjectTitleContext {
                            numeric_id: context_id,
                            unique_id: unique_id.to_string(),
                            loader: page.loader.clone(),
                        },
                    );
                }
            }
        }
    }

    fn record_context(
        &self,
        target_id: &str,
        frame_id: Page::FrameId,
        context_id: Runtime::ExecutionContextId,
    ) {
        let mut state = self.state.lock().unwrap();
        let tab = state.tabs.entry(target_id.to_string()).or_default();
        if let Some(previous_context) = tab.frame_contexts.insert(frame_id.clone(), context_id) {
            tab.context_frames.remove(&previous_context);
            tab.utility_contexts.remove(&previous_context);
            tab.initialized_contexts.remove(&previous_context);
        }
        tab.context_frames.insert(context_id, frame_id.clone());
        tab.utility_contexts.insert(context_id);
        if tab.frames.frame(&frame_id).is_none() {
            tab.frames.attach(frame_id.clone(), None);
        }
        tab.frames
            .set_utility_context(&frame_id, None, i64::from(context_id));
    }

    fn context_destroyed(
        &self,
        target_id: &str,
        context_id: Runtime::ExecutionContextId,
        unique_id: &str,
    ) {
        let _ = self
            .handles
            .context_destroyed(target_id, i64::from(context_id));
        let mut state = self.state.lock().unwrap();
        let Some(tab) = state.tabs.get_mut(target_id) else {
            return;
        };
        tab.project_title_contexts.retain(|_, context| {
            context.numeric_id != context_id
                || (!unique_id.is_empty() && context.unique_id != unique_id)
        });
        tab.frames.destroy_context(None, i64::from(context_id));
        tab.utility_contexts.remove(&context_id);
        tab.initialized_contexts.remove(&context_id);
        if let Some(frame_id) = tab.context_frames.remove(&context_id) {
            if tab.frame_contexts.get(&frame_id) == Some(&context_id) {
                tab.frame_contexts.remove(&frame_id);
            }
        }
    }

    fn frame_navigated(&self, target_id: &str, frame_id: &Page::FrameId, top_level: bool) {
        if top_level {
            self.refs.top_level_navigation(target_id);
        }
        let mut state = self.state.lock().unwrap();
        let Some(tab) = state.tabs.get_mut(target_id) else {
            return;
        };
        let invalidation = tab.frames.navigate(frame_id);
        Self::remove_invalidated_contexts(tab, &invalidation);
        drop(state);
        for frame_id in invalidation.frame_ids {
            let _ = self.handles.frame_navigated(target_id, &frame_id);
        }
    }

    fn contexts_cleared(&self, target_id: &str) {
        let _ = self.handles.contexts_cleared(target_id);
        let mut state = self.state.lock().unwrap();
        let Some(tab) = state.tabs.get_mut(target_id) else {
            return;
        };
        tab.frames.clear_contexts();
        tab.frame_contexts.clear();
        tab.context_frames.clear();
        tab.utility_contexts.clear();
        tab.project_title_contexts.clear();
        tab.initialized_contexts.clear();
    }

    fn record_frame_tree(&self, target_id: &str, frame_tree: &Page::FrameTree) {
        let mut state = self.state.lock().unwrap();
        let tab = state.tabs.entry(target_id.to_string()).or_default();
        let frame = &frame_tree.frame;
        if tab.project_page.seed(
            &frame.id,
            &frame.loader_id,
            &frame.url,
            frame.url_fragment.as_deref(),
        ) {
            tab.project_title_contexts.retain(|id, context| {
                let root = id == &frame.id;
                if root {
                    context.loader = tab.project_page.loader.clone();
                }
                root
            });
        }
        tab.frames.record_cdp_tree(frame_tree);
    }

    fn frame_attached(&self, target_id: &str, frame_id: &str, parent_frame_id: &str) {
        self.state
            .lock()
            .unwrap()
            .tabs
            .entry(target_id.to_string())
            .or_default()
            .frames
            .attach(frame_id.to_string(), Some(parent_frame_id.to_string()));
    }

    pub(crate) fn frame_detached(&self, target_id: &str, frame_id: &str) {
        let mut state = self.state.lock().unwrap();
        let invalidation = state
            .tabs
            .get_mut(target_id)
            .map(|tab| {
                tab.project_title_contexts.remove(frame_id);
                let invalidation = tab.frames.detach(frame_id);
                Self::remove_invalidated_contexts(tab, &invalidation);
                invalidation
            })
            .unwrap_or_default();
        drop(state);
        for frame_id in invalidation.frame_ids {
            let _ = self.handles.frame_navigated(target_id, &frame_id);
        }
    }

    fn frame_process_swapped(
        &self,
        target_id: &str,
        frame_id: &str,
        parent_frame_id: Option<&String>,
        session_id: &str,
    ) {
        let mut state = self.state.lock().unwrap();
        let tab = state.tabs.entry(target_id.to_string()).or_default();
        let invalidation = tab.frames.process_swap(
            frame_id.to_string(),
            parent_frame_id.cloned(),
            session_id.to_string(),
        );
        Self::remove_invalidated_contexts(tab, &invalidation);
        drop(state);
        for frame_id in invalidation.frame_ids {
            let _ = self.handles.frame_navigated(target_id, &frame_id);
        }
    }

    fn frame_session_detached(&self, target_id: &str, session_id: &str) {
        let mut state = self.state.lock().unwrap();
        let invalidation = state
            .tabs
            .get_mut(target_id)
            .map(|tab| {
                let invalidation = tab.frames.detach_session(session_id);
                Self::remove_invalidated_contexts(tab, &invalidation);
                invalidation
            })
            .unwrap_or_default();
        drop(state);
        for frame_id in invalidation.frame_ids {
            let _ = self.handles.frame_navigated(target_id, &frame_id);
        }
    }

    fn remove_invalidated_contexts(
        tab: &mut TabWorldState,
        invalidation: &crate::FrameInvalidation,
    ) {
        for context in &invalidation.contexts {
            let context_id = context.context_id as Runtime::ExecutionContextId;
            tab.utility_contexts.remove(&context_id);
            tab.initialized_contexts.remove(&context_id);
            if let Some(frame_id) = tab.context_frames.remove(&context_id) {
                if tab.frame_contexts.get(&frame_id) == Some(&context_id) {
                    tab.frame_contexts.remove(&frame_id);
                }
            }
        }
    }
}

fn collect_frame_ids(frame_tree: &Page::FrameTree, output: &mut Vec<Page::FrameId>) {
    output.push(frame_tree.frame.id.clone());
    if let Some(children) = &frame_tree.child_frames {
        for child in children {
            collect_frame_ids(child, output);
        }
    }
}

fn runtime_evaluate(
    expression: String,
    context_id: Runtime::ExecutionContextId,
) -> Runtime::Evaluate {
    Runtime::Evaluate {
        expression,
        object_group: None,
        include_command_line_api: None,
        silent: None,
        context_id: Some(context_id),
        return_by_value: Some(true),
        generate_preview: None,
        user_gesture: None,
        await_promise: Some(true),
        throw_on_side_effect: None,
        timeout: None,
        disable_breaks: None,
        repl_mode: None,
        allow_unsafe_eval_blocked_by_csp: None,
        unique_context_id: None,
        serialization_options: None,
    }
}

fn runtime_evaluate_handle(
    expression: String,
    context_id: Runtime::ExecutionContextId,
) -> Runtime::Evaluate {
    let mut evaluate = runtime_evaluate(expression, context_id);
    evaluate.return_by_value = Some(false);
    evaluate
}

fn exception_message(exception: &Runtime::ExceptionDetails) -> String {
    exception
        .exception
        .as_ref()
        .and_then(|value| value.description.as_deref())
        .unwrap_or(&exception.text)
        .to_string()
}

const OVERLAY_SCRIPT: &str = include_str!("browser_overlays.js");

pub(crate) fn utility_init_script() -> Page::AddScriptToEvaluateOnNewDocument {
    Page::AddScriptToEvaluateOnNewDocument {
        source: wrapped_bootstrap(),
        world_name: Some(UTILITY_WORLD_NAME.to_string()),
        include_command_line_api: None,
        run_immediately: Some(true),
    }
}

pub(crate) fn oopif_auto_attach() -> Target::SetAutoAttach {
    Target::SetAutoAttach {
        auto_attach: true,
        wait_for_debugger_on_start: false,
        flatten: Some(true),
        filter: None,
    }
}

fn clear_main_world_binding_script() -> Page::AddScriptToEvaluateOnNewDocument {
    Page::AddScriptToEvaluateOnNewDocument {
        source: format!("delete globalThis[{BINDING_NAME:?}]"),
        world_name: None,
        include_command_line_api: None,
        run_immediately: Some(true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TAB: &str = "tab";
    const FRAME: &str = "frame";
    const URL: &str = "https://example.test/";

    fn project_frame(id: &str, loader: &str) -> Value {
        serde_json::json!({
            "id": id,
            "loaderId": loader,
            "url": URL,
            "secureContextType": "Secure",
            "crossOriginIsolatedContextType": "NotIsolated",
            "gatedAPIFeatures": [],
        })
    }

    fn dispatch_event(manager: &WorldManager, method: &str, params: Value) {
        let event = serde_json::from_value(serde_json::json!({"method": method, "params": params}))
            .unwrap();
        manager.handle_event(TAB, &event);
    }

    fn commit_project_frame(manager: &WorldManager, id: &str, loader: &str) {
        dispatch_event(
            manager,
            "Page.frameNavigated",
            serde_json::json!({"frame": project_frame(id, loader), "type": "Navigation"}),
        );
    }

    fn project_context_created(
        manager: &WorldManager,
        name: &str,
        unique_id: &str,
        aux_data: Option<Value>,
    ) {
        let mut context = serde_json::json!({"id": 7, "name": name, "uniqueId": unique_id});
        if let Some(aux_data) = aux_data {
            context["auxData"] = aux_data;
        }
        dispatch_event(
            manager,
            "Runtime.executionContextCreated",
            serde_json::json!({"context": context}),
        );
    }

    fn isolated_frame(frame: &str) -> Value {
        serde_json::json!({"frameId": frame, "type": "isolated", "isDefault": false})
    }

    #[derive(Clone, Default)]
    struct RecordingReleaser {
        released: Arc<Mutex<Vec<String>>>,
    }

    impl HandleReleaser for RecordingReleaser {
        fn release_scoped(&self, handle: &ElementHandle) {
            self.released.lock().unwrap().push(handle.object_id.clone());
        }
    }

    fn element(object_id: &str) -> ElementHandle {
        ElementHandle {
            object_id: object_id.to_string(),
            backend_node_id: Some(1),
            context_id: 7,
            frame_id: FRAME.to_string(),
        }
    }

    #[test]
    fn scoped_handle_releases_once_when_it_leaves_scope() {
        let releaser = RecordingReleaser::default();
        {
            let scoped = ScopedHandle::new(releaser.clone(), element("object-1"));
            assert_eq!(scoped.object_id, "object-1");
            assert!(releaser.released.lock().unwrap().is_empty());
        }
        assert_eq!(*releaser.released.lock().unwrap(), vec!["object-1"]);
    }

    #[test]
    fn scoped_handle_releases_while_unwinding_a_panic() {
        let releaser = RecordingReleaser::default();
        let panicking = releaser.clone();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _scoped = ScopedHandle::new(panicking, element("object-panic"));
            panic!("step failed before an explicit release");
        }));
        assert!(outcome.is_err());
        assert_eq!(*releaser.released.lock().unwrap(), vec!["object-panic"]);
    }

    #[test]
    fn closing_a_tab_forgets_its_world_and_ref_state() {
        let manager = WorldManager::default();
        manager.context_created(TAB, 7, UTILITY_WORLD_NAME, "", None);
        manager.record_context(TAB, FRAME.to_string(), 7);
        manager.refs.top_level_navigation(TAB);
        assert_eq!(manager.refs.ref_prefix(TAB).as_deref(), Some("f1"));
        manager.tab_closed(TAB);
        assert_eq!(manager.context_for_frame(TAB, &FRAME.to_string()), None);
        assert!(manager.frame_tree(TAB).is_none());
        assert_eq!(manager.refs.ref_prefix(TAB), None);
    }

    #[test]
    fn project_page_reduces_root_commits_and_same_document_changes_only() {
        let start = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(10);
        let step = |seconds| start + std::time::Duration::from_secs(seconds);
        let mut page = ProjectPage::default();
        assert!(!page.has_root());
        assert!(!page.within_document("target-id", "https://example.test/#unknown", start));
        assert!(!page.committed("child", "child-loader", Some("root"), "child", None, start));
        assert!(page.committed(
            "root",
            "loader-one",
            None,
            "https://example.test/",
            Some("#old"),
            step(1)
        ));
        assert_eq!(page.url.as_ref(), "https://example.test/#old");
        assert!(page.has_root());
        assert!(!page.within_document("child", "child#fragment", step(2)));
        assert_eq!(page.cutoff, Some(step(1)));
        assert!(page.within_document("root", "https://example.test/?spa", step(3)));
        assert_eq!(page.loader.as_deref(), Some("loader-one"));
        assert_eq!(page.same_document, 1);
        assert!(!page.committed("root", "out-of-order", None, "old", None, step(2)));
        assert_eq!(page.url.as_ref(), "https://example.test/?spa");
        assert!(page.committed(
            "root",
            "loader-two",
            None,
            "https://example.test/?spa",
            None,
            step(4)
        ));
        assert_eq!(page.cutoff, Some(step(4)));
        assert_eq!(page.loader.as_deref(), Some("loader-two"));
        assert_eq!(page.same_document, 0);
        assert!(page.committed("new-root", "loader-three", None, "new", None, step(5)));
        assert!(!page.within_document("root", "stale", step(6)));
        assert_eq!(page.url.as_ref(), "new");
    }

    #[test]
    fn root_detach_invalidates_project_page_until_a_new_commit() {
        let manager = WorldManager::default();
        let gate = Arc::new(TabGate::default());
        manager.observe_project_page(TAB, &gate);
        commit_project_frame(&manager, FRAME, "loader-one");
        project_context_created(
            &manager,
            UTILITY_WORLD_NAME,
            "world",
            Some(isolated_frame(FRAME)),
        );
        let page = manager.project_page(TAB);
        let revision = gate.display_revision();
        assert_eq!(
            manager.cached_project_title_context(TAB, &page).as_deref(),
            Some("world")
        );

        dispatch_event(
            &manager,
            "Page.frameDetached",
            serde_json::json!({"frameId": "child", "reason": "remove"}),
        );
        assert!(manager.project_page(TAB) == page);
        assert_eq!(gate.display_revision(), revision);

        dispatch_event(
            &manager,
            "Page.frameDetached",
            serde_json::json!({"frameId": FRAME, "reason": "swap"}),
        );
        let detached = manager.project_page(TAB);
        assert!(!detached.has_root());
        assert!(detached.url.is_empty());
        assert!(detached.cutoff >= page.cutoff);
        assert_ne!(gate.display_revision(), revision);
        assert!(manager.cached_project_title_context(TAB, &page).is_none());
        assert!(manager
            .cached_project_title_context(TAB, &detached)
            .is_none());

        let stale_tree = serde_json::from_value(
            serde_json::json!({"frame": project_frame(FRAME, "loader-one")}),
        )
        .unwrap();
        manager.record_frame_tree(TAB, &stale_tree);
        assert!(!manager.project_page(TAB).has_root());
        commit_project_frame(&manager, "new-root", "loader-two");
        assert!(manager.project_page(TAB).has_root());
    }

    #[test]
    fn project_title_cache_requires_named_isolated_root_context_and_current_loader() {
        let manager = WorldManager::default();
        commit_project_frame(&manager, FRAME, "loader-one");
        let first = manager.project_page(TAB);
        for (name, unique, aux) in [
            ("", "main", Some(isolated_frame(FRAME))),
            (UTILITY_WORLD_NAME, "no-aux", None),
            (UTILITY_WORLD_NAME, "child", Some(isolated_frame("child"))),
            (
                UTILITY_WORLD_NAME,
                "not-isolated",
                Some(serde_json::json!({"frameId": FRAME, "type": "default"})),
            ),
            (UTILITY_WORLD_NAME, "", Some(isolated_frame(FRAME))),
        ] {
            project_context_created(&manager, name, unique, aux);
            assert!(manager.cached_project_title_context(TAB, &first).is_none());
        }
        project_context_created(
            &manager,
            UTILITY_WORLD_NAME,
            "first-world",
            Some(isolated_frame(FRAME)),
        );
        assert_eq!(
            manager.cached_project_title_context(TAB, &first).as_deref(),
            Some("first-world")
        );

        commit_project_frame(&manager, FRAME, "loader-two");
        let second = manager.project_page(TAB);
        assert_eq!(first.url, second.url);
        assert!(manager.cached_project_title_context(TAB, &first).is_none());
        assert!(manager.cached_project_title_context(TAB, &second).is_none());
        project_context_created(
            &manager,
            UTILITY_WORLD_NAME,
            "second-world",
            Some(isolated_frame(FRAME)),
        );
        manager.context_destroyed(TAB, 7, "first-world");
        assert!(manager.cached_project_title_context(TAB, &first).is_none());
        assert_eq!(
            manager
                .cached_project_title_context(TAB, &second)
                .as_deref(),
            Some("second-world")
        );
        manager.context_destroyed(TAB, 7, "second-world");
        assert!(manager.cached_project_title_context(TAB, &second).is_none());

        project_context_created(
            &manager,
            UTILITY_WORLD_NAME,
            "fresh-world",
            Some(isolated_frame(FRAME)),
        );
        manager.contexts_cleared(TAB);
        assert!(manager.cached_project_title_context(TAB, &second).is_none());
    }

    #[test]
    fn destroyed_context_removes_frame_mapping() {
        let manager = WorldManager::default();
        manager.record_context(TAB, FRAME.to_string(), 7);
        manager.context_destroyed(TAB, 7, "");
        assert_eq!(manager.context_for_frame(TAB, &FRAME.to_string()), None);
    }

    #[test]
    fn replacement_context_ignores_late_old_destruction() {
        let manager = WorldManager::default();
        manager.record_context(TAB, FRAME.to_string(), 7);
        manager.record_context(TAB, FRAME.to_string(), 8);
        manager.context_destroyed(TAB, 7, "");
        assert_eq!(manager.context_for_frame(TAB, &FRAME.to_string()), Some(8));
    }

    #[test]
    fn cleared_event_removes_every_context() {
        let manager = WorldManager::default();
        manager.record_context(TAB, FRAME.to_string(), 7);
        manager.record_context(TAB, "child".to_string(), 8);
        manager.contexts_cleared(TAB);
        assert_eq!(manager.context_for_frame(TAB, &FRAME.to_string()), None);
        assert_eq!(manager.context_for_frame(TAB, &"child".to_string()), None);
    }

    #[test]
    fn utility_bootstrap_targets_named_world() {
        let script = utility_init_script();
        assert_eq!(script.world_name.as_deref(), Some(UTILITY_WORLD_NAME));
        assert_eq!(script.run_immediately, Some(true));
        assert!(script.source.contains(INJECTED_INSTANCE_NAME));
    }

    #[test]
    fn binding_cleanup_targets_main_world() {
        let script = clear_main_world_binding_script();
        assert_eq!(script.world_name, None);
        assert!(script.source.contains(BINDING_NAME));
    }

    #[test]
    fn oopif_auto_attach_is_recursive_and_flattened() {
        let attach = oopif_auto_attach();
        assert!(attach.auto_attach);
        assert_eq!(attach.flatten, Some(true));
    }

    #[test]
    fn stale_frame_errors_are_classified_case_insensitively() {
        for stale in [
            "Failed to create browser utility world for frame 42: No frame for given id",
            "Cannot find context with specified id",
            "Execution context was destroyed.",
            "cannot find object with given id",
        ] {
            assert!(
                crate::is_stale_frame_error(stale),
                "missed stale frame error: {stale}"
            );
        }

        for alive in [
            "",
            "Element not found",
            "Timed out after 5000ms",
            "Element handle object-1 is no longer valid",
            "Strict mode violation: frame locator resolved to 2 iframe elements",
            "Unable to make method calls because underlying connection is closed",
        ] {
            assert!(
                !crate::is_stale_frame_error(alive),
                "false positive stale frame error: {alive}"
            );
        }
    }

    #[test]
    fn detaching_a_frame_drops_its_utility_world_context() {
        let manager = WorldManager::default();
        manager.context_created(TAB, 7, UTILITY_WORLD_NAME, "", None);
        manager.record_context(TAB, FRAME.to_string(), 7);

        manager.frame_detached(TAB, FRAME);

        assert_eq!(manager.context_for_frame(TAB, &FRAME.to_string()), None);
    }

    #[test]
    fn binding_callbacks_receive_named_payloads_once() {
        let manager = WorldManager::default();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let callback_calls = calls.clone();
        manager.register_binding_callback(
            "record",
            Arc::new(move |call| callback_calls.lock().unwrap().push(call)),
        );
        manager.context_created(TAB, 9, UTILITY_WORLD_NAME, "", None);
        manager.dispatch_binding(TAB, 9, r#"{"name":"record","payload":{"ok":true}}"#);
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].execution_context_id, 9);
        assert_eq!(calls[0].payload["payload"]["ok"], true);
    }
}
