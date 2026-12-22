//! Shared Visual semantics and observation/reference ownership (S-VIS-001..003).

use crate::{
    AdmittedExecution, ArtifactPort, CapabilityPort, CapabilitySnapshot, ExecutionCancelOutcome,
    ExecutionCompletion, ExecutionFailure, ExecutionOutcome, ExecutionPayload, ExecutionPort,
    ExecutorRecord, FilesystemPreflightPort, HostControlPort, LocalExecutionClaim,
    LocalExecutionClaims, PersistencePort, PortFuture, RuntimeCore, SynchronousAdmission,
    UI_ENVELOPE_LIMIT_BYTES,
    command::{execution_failure, execution_fence, new_uuid},
    resolve_filesystem_executor,
};
use contract::{
    CapabilityState, DisplayGeometry, ErrorCode, FileTarget, FileTargetType, FilesystemCall,
    FilesystemInspectInput, ForegroundFact, HandOverLease, HandOverState, ImageFormat,
    InteractionTarget, NodeBounds, PointTarget, Region, RequestId, RuntimeHost, True, UuidV4,
    VisualCall, VisualInteractFact, VisualInteractInput, VisualInteractResult,
    VisualLabelOperation, VisualLabelStep, VisualLeaseInput, VisualLeaseResult, VisualNode,
    VisualObserveInput, VisualObserveResult, VisualScreen, VisualSequenceInput,
    VisualSequenceResult, VisualSequenceStep, VisualSequenceStop, VisualSource, VisualViewInput,
    VisualViewResult,
};
use domain::{DomainError, ExecutorRequest, VisualRoute};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

mod second_screen;
pub(crate) use second_screen::refusal_guidance as second_screen_guidance;
pub use second_screen::{
    SecondScreenPlace, SecondScreenReply, SecondScreenRequest, SecondScreenStep,
};

pub const VISUAL_OBSERVATION_LIMIT: usize = 32;
const HAND_OVER_MESSAGE_CHARS: usize = 120;
const INTERACT_OBSERVE_NODES: u32 = 500;
/// How long after delivered input an observation waits before it starts. The screen answers a tap
/// or a key a few frames later (a keyboard begins to slide, a page begins to open), so an
/// observation taken at once would describe the screen before the change and be stale when used.
/// The device side then waits for the change it can see to settle.
const INPUT_SETTLE: Duration = Duration::from_millis(200);
/// How long a step of a sequence waits for what it was aimed at, longer when only its label is known
/// because its page may still have to load, and how long a sequence goes on starting steps: a client
/// gives up on a call that takes much longer.
const STEP_PATIENCE: Duration = Duration::from_secs(2);
const LABEL_PATIENCE: Duration = Duration::from_secs(5);
const STEP_RETRY: Duration = Duration::from_millis(200);
const SEQUENCE_BUDGET: Duration = Duration::from_secs(40);
pub const VISUAL_OBSERVATION_TTL_MS: u64 = 300_000;
/// No node refs were wanted; no node refs exist although nodes were wanted.
const NODE_REFS_NOT_REQUESTED: &str = "NODES_NOT_REQUESTED";
const NODE_REFS_UNAVAILABLE: &str = "NODE_REFS_UNAVAILABLE";
pub const VISUAL_MAX_NODES: u32 = 5_000;
pub const VISUAL_MAX_IMAGE_BYTES: usize = 8 * 1_024 * 1_024;
pub const VISUAL_MAX_TEXT_BYTES: usize = 65_536;
pub const VISUAL_MAX_NODE_TEXT_BYTES: usize = 4_096;

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VisualSourceAdmission {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executor: Option<ExecutorRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
}

impl VisualSourceAdmission {
    fn resolve(capability: &CapabilitySnapshot, route: VisualRoute) -> Self {
        match crate::resolve_execution(capability, ExecutorRequest::Visual(route)) {
            Ok(executor) => Self {
                executor: Some(ExecutorRecord::from(&executor)),
                unavailable_reason: None,
            },
            Err(error) => Self {
                executor: None,
                unavailable_reason: Some(error_code_token(error.code)),
            },
        }
    }

    fn validate(&self) -> Result<(), DomainError> {
        if self.executor.is_some() == self.unavailable_reason.is_some() {
            return Err(DomainError::new(
                ErrorCode::IoError,
                "visual source admission is invalid",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VisualExecutionEnvelope {
    pub call: VisualCall,
    pub admitted_at: String,
    pub admitted_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_source: Option<VisualSourceAdmission>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hierarchy_source: Option<VisualSourceAdmission>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_source_executor: Option<ExecutorRecord>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub second_screen: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
}

impl VisualExecutionEnvelope {
    fn route(&self) -> VisualRoute {
        visual_executor_request(&self.call, self.second_screen)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct VisualDisplaySnapshot {
    pub display: DisplayGeometry,
    pub display_generation: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub enum VisualSceneProof {
    Privileged {
        hierarchy_sha256: String,
    },
    Accessibility {
        component_generation: u64,
        window_id: i32,
        scene_revision: u64,
        hierarchy_sha256: String,
    },
}

/// The identity of the node a coordinate input reaches: the last node, in the provider's own
/// reported order, whose bounds contain the point. Each provider reports in one fixed order, so
/// the observation and the check before input use the same rule.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct VisualTargetIdentity {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resource_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub class_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub package_name: Option<String>,
    pub bounds: NodeBounds,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clickable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
}

impl VisualTargetIdentity {
    pub fn of(node: &VisualNode) -> Self {
        Self {
            text: node.text.clone(),
            content_description: node.content_description.clone(),
            resource_id: node.resource_id.clone(),
            class_name: node.class_name.clone(),
            package_name: node.package_name.clone(),
            bounds: node.bounds.clone(),
            clickable: node.clickable,
            enabled: node.enabled,
        }
    }
}

/// What a coordinate input was aimed at in the observation the caller used. `max_nodes` is how
/// many leading nodes that observation kept, so the check before input looks at the same ones.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct VisualTarget {
    pub max_nodes: u32,
    pub package: Option<String>,
    /// The node under the point; absent for a swipe, which aims at no single node.
    pub node: Option<VisualTargetIdentity>,
}

pub const STALE_DISPLAY: &str = "visual display changed";
pub const STALE_WINDOW: &str = "visual window changed";
pub const STALE_TARGET: &str = "visual target changed";
pub const STALE_SCENE: &str = "visual scene changed";
pub const STALE_EXPIRED: &str = "visual reference expired";
pub const STALE_NO_WINDOW: &str = "visual observation has no foreground app";
pub const STALE_LEASE: &str = "visual lease ended or was not issued";
const LEASED: &str = "screen input is leased to another caller";

pub fn visual_stale(reason: &'static str) -> DomainError {
    DomainError::new(ErrorCode::StaleReference, reason)
}

/// Checks, immediately before focused text or a key is dispatched, that the app in front is still
/// the one the caller observed. Neither input names a node, so the app is all there is to hold.
pub fn verify_foreground_package(
    fresh: &VisualHierarchySnapshot,
    expected_package: &str,
) -> Result<(), DomainError> {
    let package = fresh
        .foreground
        .as_ref()
        .and_then(|foreground| foreground.package.as_deref());
    if package == Some(expected_package) {
        Ok(())
    } else {
        Err(visual_stale(STALE_WINDOW))
    }
}

pub fn target_at(nodes: &[VisualNode], x: u32, y: u32) -> Option<VisualTargetIdentity> {
    let (x, y) = (i64::from(x), i64::from(y));
    nodes
        .iter()
        .rev()
        .find(|node| {
            i64::from(node.bounds.left) <= x
                && x < i64::from(node.bounds.right)
                && i64::from(node.bounds.top) <= y
                && y < i64::from(node.bounds.bottom)
        })
        .map(VisualTargetIdentity::of)
}

/// Checks, immediately before input is dispatched, that the fresh scene still holds what the
/// caller aimed at. An observation with nodes holds the window's package and the node under the
/// point, so changes elsewhere on the screen leave it usable; one without nodes saw nothing
/// narrower than the whole scene, so the whole scene is held.
pub fn verify_coordinate_scene(
    fresh: &VisualHierarchySnapshot,
    observed: &VisualSceneProof,
    operation: &str,
    x: u32,
    y: u32,
    target: Option<&VisualTarget>,
) -> Result<(), DomainError> {
    let Some(target) = target else {
        return if &fresh.proof == observed {
            Ok(())
        } else {
            Err(visual_stale(STALE_SCENE))
        };
    };
    let package = fresh
        .foreground
        .as_ref()
        .and_then(|foreground| foreground.package.clone());
    if package != target.package {
        return Err(visual_stale(STALE_WINDOW));
    }
    if operation != "swipe" && target_at(&fresh.nodes, x, y) != target.node {
        return Err(visual_stale(STALE_TARGET));
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq)]
pub struct VisualHierarchySnapshot {
    pub display: VisualDisplaySnapshot,
    pub foreground: Option<ForegroundFact>,
    pub nodes: Vec<VisualNode>,
    pub truncated: bool,
    pub proof: VisualSceneProof,
}

#[derive(Clone, Debug, PartialEq)]
pub struct VisualEncodedImage {
    pub bytes: Vec<u8>,
    pub format: ImageFormat,
    pub width: u32,
    pub height: u32,
    pub captured_display: Option<VisualDisplaySnapshot>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum VisualTransformSource {
    ImmutableArtifact(Vec<u8>),
    Path {
        path: String,
        executor: ExecutorRecord,
    },
    ContentUri(String),
}

#[derive(Clone, Debug, PartialEq)]
pub enum VisualInteractionRequest {
    Node {
        observation_id: UuidV4,
        node_ref: String,
        operation: String,
        text: Option<String>,
        display: VisualDisplaySnapshot,
        proof: VisualSceneProof,
    },
    /// A place on the scene and display the caller observed. Both identities are revalidated by
    /// the provider immediately before it dispatches input.
    Coordinate {
        observation_id: UuidV4,
        operation: String,
        from_x: u32,
        from_y: u32,
        to_x: Option<u32>,
        to_y: Option<u32>,
        duration_ms: Option<u64>,
        display: VisualDisplaySnapshot,
        proof: VisualSceneProof,
        target: Option<VisualTarget>,
    },
    /// `expected_package` is the foreground app of the observation the caller used; the provider
    /// refuses the input when another app is in front. Absent when the caller used no observation.
    FocusedText {
        text: String,
        expected_package: Option<String>,
    },
    Key {
        key_code: i32,
        meta_state: i32,
        expected_package: Option<String>,
    },
}

pub trait VisualPrimitivePort: Send + Sync {
    fn display(
        &self,
        execution: &AdmittedExecution,
        claim: &LocalExecutionClaim,
    ) -> Result<VisualDisplaySnapshot, ExecutionFailure>;

    fn capture_image(
        &self,
        execution: &AdmittedExecution,
        display: &VisualDisplaySnapshot,
        claim: &LocalExecutionClaim,
    ) -> Result<VisualEncodedImage, ExecutionFailure>;

    fn observe_hierarchy(
        &self,
        execution: &AdmittedExecution,
        display: &VisualDisplaySnapshot,
        observation_id: &UuidV4,
        max_nodes: u32,
        claim: &LocalExecutionClaim,
    ) -> Result<VisualHierarchySnapshot, ExecutionFailure>;

    fn transform(
        &self,
        execution: &AdmittedExecution,
        source: VisualTransformSource,
        region: Option<Region>,
        claim: &LocalExecutionClaim,
    ) -> Result<VisualEncodedImage, ExecutionFailure>;

    fn interact(
        &self,
        execution: &AdmittedExecution,
        request: VisualInteractionRequest,
        claim: &LocalExecutionClaim,
    ) -> Result<(), ExecutionFailure>;

    /// One step on the second screen. A host without one refuses.
    fn second_screen(
        &self,
        _execution: &AdmittedExecution,
        _step: &SecondScreenStep,
        _claim: &LocalExecutionClaim,
    ) -> Result<SecondScreenReply, ExecutionFailure> {
        Err(unavailable_visual())
    }

    /// Takes what this host shows on the main screen for the user out of the way, or lets it come
    /// back. It returns once that window is neither in a picture nor under a touch.
    fn step_aside(&self, _aside: bool) {}
}

/// The main screen without this host's own window, for as long as it is held.
struct ClearMainScreen<'a, P: VisualPrimitivePort> {
    primitives: &'a P,
    users: Arc<Mutex<usize>>,
}

impl<'a, P: VisualPrimitivePort> ClearMainScreen<'a, P> {
    fn new(
        primitives: &'a P,
        observations: &Arc<Mutex<VisualObservationCache>>,
    ) -> Result<Self, ExecutionFailure> {
        let users = observations
            .lock()
            .map(|cache| Arc::clone(&cache.clear_main_screen))
            .map_err(|_| internal_visual_lock())?;
        {
            let mut count = users.lock().map_err(|_| internal_visual_lock())?;
            if *count == 0 {
                primitives.step_aside(true);
            }
            *count += 1;
        }
        Ok(Self { primitives, users })
    }
}

impl<P: VisualPrimitivePort> Drop for ClearMainScreen<'_, P> {
    fn drop(&mut self) {
        let mut count = self.users.lock().unwrap_or_else(PoisonError::into_inner);
        *count -= 1;
        if *count == 0 {
            self.primitives.step_aside(false);
        }
    }
}

#[derive(Clone, Copy, Default)]
pub struct UnavailableVisualPrimitivePort;

impl VisualPrimitivePort for UnavailableVisualPrimitivePort {
    fn display(
        &self,
        _execution: &AdmittedExecution,
        _claim: &LocalExecutionClaim,
    ) -> Result<VisualDisplaySnapshot, ExecutionFailure> {
        Err(unavailable_visual())
    }

    fn capture_image(
        &self,
        _execution: &AdmittedExecution,
        _display: &VisualDisplaySnapshot,
        _claim: &LocalExecutionClaim,
    ) -> Result<VisualEncodedImage, ExecutionFailure> {
        Err(unavailable_visual())
    }

    fn observe_hierarchy(
        &self,
        _execution: &AdmittedExecution,
        _display: &VisualDisplaySnapshot,
        _observation_id: &UuidV4,
        _max_nodes: u32,
        _claim: &LocalExecutionClaim,
    ) -> Result<VisualHierarchySnapshot, ExecutionFailure> {
        Err(unavailable_visual())
    }

    fn transform(
        &self,
        _execution: &AdmittedExecution,
        _source: VisualTransformSource,
        _region: Option<Region>,
        _claim: &LocalExecutionClaim,
    ) -> Result<VisualEncodedImage, ExecutionFailure> {
        Err(unavailable_visual())
    }

    fn interact(
        &self,
        _execution: &AdmittedExecution,
        _request: VisualInteractionRequest,
        _claim: &LocalExecutionClaim,
    ) -> Result<(), ExecutionFailure> {
        Err(unavailable_visual())
    }
}

fn unavailable_visual() -> ExecutionFailure {
    execution_failure(
        ErrorCode::CapabilityUnavailable,
        "visual primitive adapter is unavailable",
        true,
    )
}

#[derive(Clone)]
pub struct NativeVisualExecutionSurface<A, C, P = UnavailableVisualPrimitivePort> {
    artifacts: A,
    capabilities: C,
    primitives: P,
    observations: Arc<Mutex<VisualObservationCache>>,
    claims: LocalExecutionClaims,
}

impl<A, C> NativeVisualExecutionSurface<A, C, UnavailableVisualPrimitivePort> {
    pub fn new(artifacts: A, capabilities: C) -> Self {
        Self {
            artifacts,
            capabilities,
            primitives: UnavailableVisualPrimitivePort,
            observations: Arc::new(Mutex::new(VisualObservationCache::default())),
            claims: LocalExecutionClaims::default(),
        }
    }
}

impl<A, C, P> NativeVisualExecutionSurface<A, C, P> {
    pub fn with_primitives<N>(self, primitives: N) -> NativeVisualExecutionSurface<A, C, N> {
        NativeVisualExecutionSurface {
            artifacts: self.artifacts,
            capabilities: self.capabilities,
            primitives,
            observations: self.observations,
            claims: self.claims,
        }
    }
}

impl<A, C, P> ExecutionPort for NativeVisualExecutionSurface<A, C, P>
where
    A: ArtifactPort + Clone + 'static,
    C: CapabilityPort + Clone + 'static,
    P: VisualPrimitivePort + Clone + 'static,
{
    fn claim_and_start<'a>(
        &'a self,
        execution: AdmittedExecution,
    ) -> PortFuture<'a, Result<ExecutionCompletion, ExecutionFailure>> {
        let claim = match self.claims.claim(execution.execution_id.clone()) {
            Ok(claim) => claim,
            Err(error) => {
                return Box::pin(async move {
                    Err(ExecutionFailure {
                        error,
                        cleanup_verified: true,
                    })
                });
            }
        };
        let artifacts = self.artifacts.clone();
        let capabilities = self.capabilities.clone();
        let primitives = self.primitives.clone();
        let observations = Arc::clone(&self.observations);
        let claims = self.claims.clone();
        Box::pin(async move {
            let result = execute_visual(
                artifacts,
                capabilities,
                primitives,
                observations,
                &execution,
                &claim,
            )
            .await;
            let cleanup_verified = match &result {
                Ok(completion) => completion.cleanup_verified,
                Err(failure) => failure.cleanup_verified,
            };
            claims.finish(&claim, cleanup_verified);
            result
        })
    }

    fn cancel<'a>(
        &'a self,
        execution_id: &'a UuidV4,
    ) -> PortFuture<'a, Result<ExecutionCancelOutcome, DomainError>> {
        Box::pin(self.claims.cancel(execution_id))
    }

    fn is_for_second_screen(&self, call: &VisualCall, offered: bool) -> bool {
        self.observations
            .lock()
            .is_ok_and(|cache| second_screen::addressed_by(call, offered, &cache))
    }

    fn stop_main_screen(&self) {
        if let Ok(mut cache) = self.observations.lock() {
            cache.main_screen_stops += 1;
        }
    }
}

#[derive(Clone, Debug)]
struct VisualObservationRecord {
    observation_id: UuidV4,
    created_at_ms: u64,
    display: Option<VisualDisplaySnapshot>,
    hierarchy_executor: Option<ExecutorRecord>,
    proof: Option<VisualSceneProof>,
    /// The nodes the caller was shown, kept so a coordinate input knows what it aims at.
    observed: Option<ObservedNodes>,
    /// The app in front when the hierarchy was read, kept even when no nodes were requested.
    foreground_package: Option<String>,
    node_refs: BTreeSet<String>,
    image_ref: Option<String>,
    pins: usize,
    second_screen: bool,
}

#[derive(Clone, Debug)]
struct ObservedNodes {
    max_nodes: u32,
    package: Option<String>,
    nodes: Vec<VisualNode>,
}

impl ObservedNodes {
    fn target(&self, node: Option<VisualTargetIdentity>) -> VisualTarget {
        VisualTarget {
            max_nodes: self.max_nodes,
            package: self.package.clone(),
            node,
        }
    }
}

/// What the agent should do about a refused lease, found by the reason its error carries.
pub(crate) fn lease_guidance(reason: &str) -> Option<&'static str> {
    match reason {
        STALE_LEASE => Some(concat!(
            "That lease has ended and no longer holds the screen. Send the same interaction again ",
            "without lease_id; the observation is still good. Take a new lease only if several ",
            "agents share this phone."
        )),
        LEASED => Some(concat!(
            "A lease holds screen input. If you took it, send its lease_id with every interaction, ",
            "or end it with visual lease, operation release. If another agent took it, wait: it ",
            "ends once that agent stops using it."
        )),
        _ => None,
    }
}

/// Exclusive use of screen input, held by whoever presents `id`. It lives only in this cache, so a
/// restart of the Runtime that owns the surface ends it. Past its expiry anyone may take the
/// screen, and until somebody does its holder simply carries on.
struct VisualLease {
    id: UuidV4,
    ttl_ms: u64,
    expires_at_ms: u64,
}

#[derive(Default)]
struct VisualObservationCache {
    lease: Option<VisualLease>,
    /// The lease that was held when the user was given the second screen's app.
    paused_lease: Option<UuidV4>,
    /// How long calls have waited for the user since they were given the app.
    waited_for_user: Duration,
    records: BTreeMap<String, VisualObservationRecord>,
    node_owners: BTreeMap<String, String>,
    image_owners: BTreeMap<String, String>,
    last_input_at: Option<Instant>,
    /// This phone answered that it cannot have a second screen, so calls that name none use the
    /// main one.
    second_screen_unsupported: bool,
    /// The second screen, by generation, whose agent was told that the user cannot see the window.
    told_unwatched: Option<u64>,
    /// How often the user has stopped an agent on the main screen.
    main_screen_stops: u64,
    /// How many steps need the main screen without this host's own window.
    clear_main_screen: Arc<Mutex<usize>>,
}

impl VisualObservationCache {
    fn leased_to_another(&self, presented: Option<&UuidV4>, now_ms: u64) -> bool {
        self.lease
            .as_ref()
            .is_some_and(|lease| lease.expires_at_ms > now_ms && Some(&lease.id) != presented)
    }

    /// Admits an interaction against the lease: while one is held only its holder may interact, and
    /// each admitted interaction renews it.
    fn admit_interaction(
        &mut self,
        presented: Option<&UuidV4>,
        now_ms: u64,
    ) -> Result<(), DomainError> {
        if self.leased_to_another(presented, now_ms) {
            return Err(DomainError::new(ErrorCode::PermissionDenied, LEASED));
        }
        match (&mut self.lease, presented) {
            (Some(lease), Some(presented)) if lease.id == *presented => {
                lease.expires_at_ms = now_ms.saturating_add(lease.ttl_ms);
                Ok(())
            }
            (_, Some(_)) => Err(visual_stale(STALE_LEASE)),
            (lease, None) => {
                *lease = None;
                Ok(())
            }
        }
    }

    fn acquire_lease(
        &mut self,
        ttl_ms: u64,
        now_ms: u64,
    ) -> Result<VisualLeaseResult, DomainError> {
        if self.leased_to_another(None, now_ms) {
            return Err(DomainError::new(
                ErrorCode::AlreadyExists,
                "screen input is already leased",
            ));
        }
        let id = new_uuid()?;
        self.lease = Some(VisualLease {
            id: id.clone(),
            ttl_ms,
            expires_at_ms: now_ms.saturating_add(ttl_ms),
        });
        Ok(VisualLeaseResult {
            lease_id: id,
            expires_in_ms: ttl_ms,
        })
    }

    fn release_lease(
        &mut self,
        presented: &UuidV4,
        now_ms: u64,
    ) -> Result<VisualLeaseResult, DomainError> {
        if self.leased_to_another(Some(presented), now_ms) {
            return Err(DomainError::new(ErrorCode::PermissionDenied, LEASED));
        }
        self.lease
            .take_if(|lease| lease.id == *presented)
            .map(|lease| VisualLeaseResult {
                lease_id: lease.id,
                expires_in_ms: 0,
            })
            .ok_or_else(|| visual_stale(STALE_LEASE))
    }

    /// A lease never holds back the user, so while they have the app it is only remembered, and its
    /// holder gets its full time again once the app is back.
    fn lease_after_hand_over(&mut self, state: HandOverState, now_ms: u64) -> HandOverLease {
        match state {
            HandOverState::WithUser => {
                if self.paused_lease.is_none() {
                    self.paused_lease = self.lease.as_ref().map(|lease| lease.id.clone());
                }
                match self.paused_lease {
                    Some(_) => HandOverLease::Paused,
                    None => HandOverLease::NotHeld,
                }
            }
            HandOverState::Returned => {
                let paused = self.paused_lease.take();
                match (&mut self.lease, paused) {
                    (Some(lease), Some(paused)) if lease.id == paused => {
                        lease.expires_at_ms = now_ms.saturating_add(lease.ttl_ms);
                        HandOverLease::Resumed
                    }
                    (_, Some(_)) => HandOverLease::Ended,
                    (Some(_), None) => HandOverLease::Resumed,
                    (None, None) => HandOverLease::NotHeld,
                }
            }
            HandOverState::Closed | HandOverState::Kept => {
                let paused = self.paused_lease.take().is_some();
                if self.lease.take().is_some() || paused {
                    HandOverLease::Ended
                } else {
                    HandOverLease::NotHeld
                }
            }
        }
    }

    fn reserve(&mut self, observation_id: UuidV4, now_ms: u64) -> Result<(), DomainError> {
        self.remove_expired(now_ms);
        if self.records.len() >= VISUAL_OBSERVATION_LIMIT {
            let oldest = self
                .records
                .values()
                .filter(|record| record.pins == 0)
                .min_by(|left, right| {
                    (left.created_at_ms, left.observation_id.as_str())
                        .cmp(&(right.created_at_ms, right.observation_id.as_str()))
                })
                .map(|record| record.observation_id.as_str().to_owned())
                .ok_or_else(|| {
                    DomainError::new(
                        ErrorCode::ResourceLimit,
                        "all visual observations are pinned",
                    )
                })?;
            self.remove(&oldest);
        }
        let key = observation_id.as_str().to_owned();
        if self.records.contains_key(&key) {
            return Err(DomainError::new(
                ErrorCode::InternalError,
                "visual observation identity is duplicated",
            ));
        }
        self.records.insert(
            key,
            VisualObservationRecord {
                observation_id,
                created_at_ms: now_ms,
                display: None,
                hierarchy_executor: None,
                proof: None,
                observed: None,
                foreground_package: None,
                node_refs: BTreeSet::new(),
                image_ref: None,
                pins: 1,
                second_screen: false,
            },
        );
        Ok(())
    }

    fn complete(&mut self, record: VisualObservationRecord) {
        let key = record.observation_id.as_str().to_owned();
        if let Some(previous) = self.records.get(&key) {
            for node_ref in &previous.node_refs {
                self.node_owners.remove(node_ref);
            }
            if let Some(image_ref) = &previous.image_ref {
                self.image_owners.remove(image_ref);
            }
        }
        for node_ref in &record.node_refs {
            self.node_owners.insert(node_ref.clone(), key.clone());
        }
        if let Some(image_ref) = &record.image_ref {
            self.image_owners.insert(image_ref.clone(), key.clone());
        }
        self.records.insert(key, record);
    }

    fn fail_reservation(&mut self, observation_id: &UuidV4) {
        self.remove(observation_id.as_str());
    }

    fn pin_observation(
        &mut self,
        observation_id: &UuidV4,
        now_ms: u64,
    ) -> Result<VisualObservationRecord, DomainError> {
        self.pin_key(observation_id.as_str(), now_ms)
    }

    fn pin_node(
        &mut self,
        node_ref: &str,
        now_ms: u64,
    ) -> Result<VisualObservationRecord, DomainError> {
        let key = self
            .node_owners
            .get(node_ref)
            .cloned()
            .ok_or_else(stale_reference)?;
        self.pin_key(&key, now_ms)
    }

    fn pin_image(&mut self, image_ref: &str, now_ms: u64) -> Option<VisualObservationRecord> {
        let key = self.image_owners.get(image_ref)?.clone();
        self.pin_key(&key, now_ms).ok()
    }

    fn pin_key(&mut self, key: &str, now_ms: u64) -> Result<VisualObservationRecord, DomainError> {
        let expired = self.records.get(key).is_none_or(|record| {
            now_ms.saturating_sub(record.created_at_ms) >= VISUAL_OBSERVATION_TTL_MS
        });
        if expired {
            self.remove(key);
            return Err(stale_reference());
        }
        let record = self.records.get_mut(key).ok_or_else(stale_reference)?;
        record.pins = record.pins.checked_add(1).ok_or_else(|| {
            DomainError::new(ErrorCode::ResourceLimit, "visual observation pin overflow")
        })?;
        Ok(record.clone())
    }

    fn unpin(&mut self, observation_id: &UuidV4) {
        if let Some(record) = self.records.get_mut(observation_id.as_str()) {
            record.pins = record.pins.saturating_sub(1);
        }
    }

    fn remove_expired(&mut self, now_ms: u64) {
        let expired: Vec<_> = self
            .records
            .values()
            .filter(|record| {
                record.pins == 0
                    && now_ms.saturating_sub(record.created_at_ms) >= VISUAL_OBSERVATION_TTL_MS
            })
            .map(|record| record.observation_id.as_str().to_owned())
            .collect();
        for key in expired {
            self.remove(&key);
        }
    }

    fn remove(&mut self, key: &str) {
        if let Some(record) = self.records.remove(key) {
            for node_ref in record.node_refs {
                self.node_owners.remove(&node_ref);
            }
            if let Some(image_ref) = record.image_ref {
                self.image_owners.remove(&image_ref);
            }
        }
    }
}

async fn execute_visual<A, C, P>(
    artifacts: A,
    capabilities: C,
    primitives: P,
    observations: Arc<Mutex<VisualObservationCache>>,
    execution: &AdmittedExecution,
    claim: &LocalExecutionClaim,
) -> Result<ExecutionCompletion, ExecutionFailure>
where
    A: ArtifactPort,
    C: CapabilityPort,
    P: VisualPrimitivePort,
{
    let envelope = match &execution.payload {
        ExecutionPayload::VisualCall(envelope) => envelope.clone(),
        _ => {
            return Err(execution_failure(
                ErrorCode::Unsupported,
                "visual surface received a non-visual request",
                true,
            ));
        }
    };
    validate_visual_input(&envelope.call).map_err(verified_failure)?;
    let current = capabilities.current().map_err(verified_failure)?;
    if !executor_is_current(&current, execution, envelope.route()) {
        return Err(execution_failure(
            ErrorCode::StaleAuthority,
            "visual executor fence or generation is stale",
            true,
        ));
    }
    claim.checkpoint().map_err(verified_failure)?;
    if matches!(envelope.call, VisualCall::Observe(_)) {
        let since_input = observations
            .lock()
            .map_err(|_| internal_visual_lock())?
            .last_input_at
            .map(|at| at.elapsed());
        if let Some(remaining) = since_input.and_then(|since| INPUT_SETTLE.checked_sub(since)) {
            tokio::time::sleep(remaining).await;
            claim.checkpoint().map_err(verified_failure)?;
        }
    }
    if let VisualCall::Interact(input) = &envelope.call {
        observations
            .lock()
            .map_err(|_| internal_visual_lock())?
            .admit_interaction(input.lease_id(), envelope.admitted_at_ms)
            .map_err(verified_failure)?;
    }
    let mut result = match &envelope.call {
        VisualCall::Sequence(input) => {
            execute_sequence(
                &capabilities,
                &primitives,
                &observations,
                execution,
                claim,
                &envelope,
                input,
            )
            .await?
        }
        _ if envelope.second_screen => {
            second_screen::execute_second_screen(
                &artifacts,
                &primitives,
                &observations,
                execution,
                claim,
                &envelope,
            )
            .await?
        }
        VisualCall::SecondScreen(_) => return Err(verified_failure(stale_reference())),
        VisualCall::Observe(input) => execute_observe(
            &artifacts,
            &primitives,
            &observations,
            execution,
            claim,
            &current,
            &envelope,
            input,
        )?,
        VisualCall::View(input) => execute_view(
            &artifacts,
            &primitives,
            &observations,
            execution,
            claim,
            &envelope,
            input,
        )?,
        VisualCall::Interact(input) => execute_interact(
            &primitives,
            &observations,
            execution,
            claim,
            &envelope,
            input,
        )?,
        VisualCall::Lease(input) => {
            let mut cache = observations.lock().map_err(|_| internal_visual_lock())?;
            let leased = match input {
                VisualLeaseInput::Acquire { ttl_ms } => {
                    cache.acquire_lease(*ttl_ms, envelope.admitted_at_ms)
                }
                VisualLeaseInput::Release { lease_id } => {
                    cache.release_lease(lease_id, envelope.admitted_at_ms)
                }
            }
            .map_err(verified_failure)?;
            serde_json::to_value(leased).map_err(|_| {
                verified_failure(DomainError::new(
                    ErrorCode::InternalError,
                    "visual lease encoding failed",
                ))
            })?
        }
    };
    if wants_screen_back(&envelope.call) {
        tokio::time::sleep(INPUT_SETTLE).await;
        let wanted = VisualObserveInput {
            include_image: false,
            include_nodes: true,
            include_layout: false,
            max_nodes: INTERACT_OBSERVE_NODES,
            screen: Some(if envelope.second_screen {
                VisualScreen::Second
            } else {
                VisualScreen::Main
            }),
        };
        let seen = if envelope.second_screen {
            second_screen::observe(
                &artifacts,
                &primitives,
                &observations,
                execution,
                claim,
                &envelope,
                &wanted,
            )
        } else {
            execute_observe(
                &artifacts,
                &primitives,
                &observations,
                execution,
                claim,
                &current,
                &envelope,
                &wanted,
            )
        };
        // The step happened whatever became of the look at it, so it is never reported as failed.
        match seen {
            Ok(observation) => result["observation"] = observation,
            Err(failure) if failure.cleanup_verified => {
                result["observation_unavailable_reason"] =
                    error_code_token(failure.error.code).into();
            }
            Err(failure) => return Err(failure),
        }
    }
    let encoded_bytes = serde_json::to_vec(&result)
        .map_err(|_| {
            verified_failure(DomainError::new(
                ErrorCode::InternalError,
                "visual result encoding failed",
            ))
        })?
        .len() as u64;
    if encoded_bytes > UI_ENVELOPE_LIMIT_BYTES as u64 {
        return Err(execution_failure(
            ErrorCode::ResourceLimit,
            "visual result exceeds the protocol frame limit",
            true,
        ));
    }
    Ok(ExecutionCompletion {
        fence: execution_fence(execution),
        capability_generation: execution.executor.capability_generation,
        outcome: ExecutionOutcome::SynchronousCompleted {
            result,
            encoded_bytes,
        },
        cleanup_verified: claim.cleanup_is_verified(),
    })
}

/// Only the App itself can read the display, whatever backend the call runs on.
fn main_display<P: VisualPrimitivePort>(
    primitives: &P,
    current: &CapabilitySnapshot,
    execution: &AdmittedExecution,
    claim: &LocalExecutionClaim,
) -> Result<VisualDisplaySnapshot, ExecutionFailure> {
    let reader = crate::resolve_execution(current, ExecutorRequest::Visual(VisualRoute::Display))
        .map_err(verified_failure)?;
    let reader = execution_for_source(execution, &ExecutorRecord::from(&reader));
    let display = primitives.display(&reader, claim)?;
    validate_display(&display).map_err(verified_failure)?;
    Ok(display)
}

#[allow(clippy::too_many_arguments)]
fn execute_observe<A, P>(
    artifacts: &A,
    primitives: &P,
    observations: &Arc<Mutex<VisualObservationCache>>,
    execution: &AdmittedExecution,
    claim: &LocalExecutionClaim,
    current: &CapabilitySnapshot,
    envelope: &VisualExecutionEnvelope,
    input: &VisualObserveInput,
) -> Result<serde_json::Value, ExecutionFailure>
where
    A: ArtifactPort,
    P: VisualPrimitivePort,
{
    let observation_id = execution.execution_id.clone();
    observations
        .lock()
        .map_err(|_| internal_visual_lock())?
        .reserve(observation_id.clone(), envelope.admitted_at_ms)
        .map_err(verified_failure)?;
    let mut published_image_ref = None;
    let result = (|| {
        let display = main_display(primitives, current, execution, claim)?;
        let mut record = VisualObservationRecord {
            observation_id: observation_id.clone(),
            created_at_ms: envelope.admitted_at_ms,
            display: Some(display.clone()),
            hierarchy_executor: None,
            proof: None,
            observed: None,
            foreground_package: None,
            node_refs: BTreeSet::new(),
            image_ref: None,
            pins: 0,
            second_screen: false,
        };
        let mut result = VisualObserveResult {
            observation_id: observation_id.clone(),
            observed_at: envelope.admitted_at.clone(),
            screen: VisualScreen::Main,
            notice: None,
            display: display.display.clone(),
            // Complete once the hierarchy is known: a node-less observation keeps this value, an
            // observation that requested nodes has it replaced below with what its node list resolved to.
            interact: VisualInteractFact {
                coordinate: false,
                node_unavailable_reason: Some(NODE_REFS_NOT_REQUESTED.to_owned()),
                ttl_ms: VISUAL_OBSERVATION