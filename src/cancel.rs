/*
 * Copyright (C) 2024 Open Source Robotics Foundation
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 *
 */

use anyhow::Error as Anyhow;

use bevy_ecs::{
    hierarchy::ChildOf,
    prelude::{Bundle, Component, Entity, Resource, World},
};

use backtrace::Backtrace;

use thiserror::Error as ThisError;

use std::{
    collections::{HashSet, VecDeque},
    fmt::Display,
    sync::Arc,
};

use smallvec::{SmallVec, smallvec};

use crate::{
    CancelFailure, DisplayDebugSlice, Disposal, Filtered, InScope, InSeries, ManageInput,
    OperationError, OperationResult, OperationRoster, OrBroken, ParentSession, RequestId,
    RouteSource, RouteSourceOwned, RouteTarget, Routing, ScopeEndpoints, SequenceInSeries,
    SessionOfScope, SessionStatus, Supplanted, UnhandledErrors, WorkflowStorage,
    collect_scope_parent_sessions, find_parent_session_in_scope, is_scope,
    try_force_finalize_series_cancel,
};

#[cfg(feature = "trace")]
use crate::{SessionEvent, TracedEvent};

/// Information about the cancellation that occurred.
#[derive(ThisError, Debug, Clone)]
#[error("A workflow or a request was cancelled:\n{cause}")]
pub struct Cancellation {
    /// The cause of a cancellation
    pub cause: Arc<CancellationCause>,
    /// Cancellations that occurred while processing this cancellation, such as
    /// within cancellation workflows or broken cancellation handlers.
    pub while_cancelling: Vec<Cancellation>,
}

impl Cancellation {
    pub fn from_cause(cause: CancellationCause) -> Self {
        Self {
            cause: Arc::new(cause),
            while_cancelling: Default::default(),
        }
    }

    pub fn target_dropped(target: Entity) -> Self {
        CancellationCause::TargetDropped(target).into()
    }

    pub fn unreachable(scope: Entity, session: Entity, disposals: Vec<Disposal>) -> Self {
        Unreachability {
            scope,
            session,
            disposals,
        }
        .into()
    }

    pub fn filtered(filtered_at_node: Entity, reason: Option<anyhow::Error>) -> Self {
        Filtered {
            filtered_at_node,
            reason,
        }
        .into()
    }

    pub fn triggered(cancelled_at_node: Entity, value: Option<String>) -> Self {
        TriggeredCancellation {
            cancelled_at_node,
            value,
        }
        .into()
    }

    pub fn supplanted(supplanted_by: RequestId) -> Self {
        Supplanted { supplanted_by }.into()
    }

    pub fn invalid_span(from_point: Entity, to_point: Option<Entity>) -> Self {
        InvalidSpan {
            from_point,
            to_point,
        }
        .into()
    }

    pub fn circular_collect(conflicts: Vec<[Entity; 2]>) -> Self {
        CircularCollect { conflicts }.into()
    }

    pub fn undeliverable() -> Self {
        CancellationCause::Undeliverable.into()
    }
}

impl From<Cancellation> for Arc<dyn std::error::Error + Send + Sync + 'static> {
    fn from(value: Cancellation) -> Self {
        Arc::new(value)
    }
}

impl<T: Into<CancellationCause>> From<T> for Cancellation {
    fn from(value: T) -> Self {
        Cancellation {
            cause: Arc::new(value.into()),
            while_cancelling: Default::default(),
        }
    }
}

/// Get an explanation for why a cancellation occurred.
#[derive(ThisError, Debug)]

pub enum CancellationCause {
    /// A cancellation that was triggered explicitly by the user.
    #[error("cancellation triggered by user: {}", .0)]
    User(Arc<Anyhow>),

    /// The promise taken by the requester was dropped without being detached.
    #[error("the promise taken by the requester was dropped without being detached: {:?}", .0)]
    TargetDropped(Entity),

    /// There are no terminating nodes for the workflow that can be reached
    /// anymore.
    #[error("{}", .0)]
    Unreachable(Unreachability),

    /// A filtering node has triggered a cancellation.
    #[error("{}", .0)]
    Filtered(Filtered),

    /// The workflow triggered its own cancellation.
    #[error("{}", .0)]
    Triggered(TriggeredCancellation),

    /// Some workflows will queue up requests to deliver them one at a time.
    /// Depending on the label of the incoming requests, a new request might
    /// supplant an earlier one, causing the earlier request to be cancelled.
    #[error("{}", .0)]
    Supplanted(Supplanted),

    /// An operation that acts on nodes within a workflow was given an invalid
    /// span to operate on.
    #[error("{}", .0)]
    InvalidSpan(InvalidSpan),

    /// There is a circular dependency between two or more collect operations.
    /// This will lead to problems with calculating reachability within the
    /// workflow and is likely to make the collect operations fail to behave as
    /// intended.
    ///
    /// If you need to have collect operations happen in a cycle, you can avoid
    /// this automatic cancellation by putting one or more of the offending
    /// collect operations into a scope that excludes the other collect
    /// operations while including the branches that it needs to collect from.
    #[error("{}", .0)]
    CircularCollect(CircularCollect),

    /// A request became undeliverable because the sender was dropped. This may
    /// indicate that a critical entity within a workflow was manually despawned.
    /// Check to make sure that you are not manually despawning anything that
    /// you shouldn't.
    #[error("request become undeliverable")]
    Undeliverable,

    /// A promise can never be delivered because the mutex inside of a [`Promise`][1]
    /// was poisoned.
    ///
    /// [1]: crate::Promise
    #[error("mutex poisoned inside of a promise")]
    PoisonedMutexInPromise,

    /// A node in the workflow was broken, for example despawned or missing a
    /// component. This type of cancellation indicates that you are modifying
    /// the entities in a workflow in an unsupported way. If you believe that
    /// you are not doing anything unsupported then this could indicate a bug in
    /// `crossflow` itself, and you encouraged to open an issue with a minimal
    /// reproducible example.
    ///
    /// The entity provided in [`Broken`] is the link where the breakage was
    /// detected.
    #[error("{}", .0)]
    Broken(Broken),
}

/// A variant of [`CancellationCause`]
#[derive(ThisError, Debug)]
pub struct TriggeredCancellation {
    /// The cancellation node that was triggered.
    pub cancelled_at_node: Entity,
    /// The value that triggered the cancellation, if one was provided.
    pub value: Option<String>,
}

impl Display for TriggeredCancellation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "cancellation triggered at node [{:?}]",
            self.cancelled_at_node
        )?;
        if let Some(value) = &self.value {
            write!(f, " with value [{}]", value)?;
        } else {
            write!(f, " [no value mentioned]")?;
        }
        Ok(())
    }
}

impl From<TriggeredCancellation> for CancellationCause {
    fn from(value: TriggeredCancellation) -> Self {
        CancellationCause::Triggered(value)
    }
}

impl From<Filtered> for CancellationCause {
    fn from(value: Filtered) -> Self {
        CancellationCause::Filtered(value)
    }
}

impl From<Supplanted> for CancellationCause {
    fn from(value: Supplanted) -> Self {
        CancellationCause::Supplanted(value)
    }
}

#[derive(ThisError, Debug, Clone)]
pub struct Broken {
    pub node: Entity,
    pub backtrace: Option<Backtrace>,
}

impl From<Broken> for CancellationCause {
    fn from(value: Broken) -> Self {
        CancellationCause::Broken(value)
    }
}

impl Display for Broken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "operation [{:?}] is broken", self.node)?;
        if let Some(backtrace) = &self.backtrace {
            write!(f, " at\n{backtrace:#?}")?;
        } else {
            write!(f, " [backtrace not given]")?;
        }

        Ok(())
    }
}

/// Input argument for asking a sesion or operation to cancel
pub struct Cancel<'a> {
    /// The target of the cancellation
    pub target: Entity,
    /// A specific session which is being cancelled for the target. If left
    /// blank, cancel all activity for the target.
    pub session: Option<Entity>,
    /// Information about why a cancellation is happening
    pub cancellation: Cancellation,
    pub world: &'a mut World,
    pub roster: &'a mut OperationRoster,
}

impl<'a> Cancel<'a> {
    pub fn for_target(self, target: Entity) -> Cancel<'a> {
        Cancel { target, ..self }
    }
}

/// A variant of [`CancellationCause`]
#[derive(ThisError, Debug)]
pub struct Unreachability {
    /// The ID of the scope whose termination became unreachable.
    pub scope: Entity,
    /// The ID of the session whose termination became unreachable.
    pub session: Entity,
    /// A list of the disposals that occurred for this session.
    pub disposals: Vec<Disposal>,
}

impl Unreachability {
    pub fn new(scope: Entity, session: Entity, disposals: Vec<Disposal>) -> Self {
        Self {
            scope,
            session,
            disposals,
        }
    }
}

impl From<Unreachability> for CancellationCause {
    fn from(value: Unreachability) -> Self {
        CancellationCause::Unreachable(value)
    }
}

impl Display for Unreachability {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.disposals.len() == 1 {
            write!(f, "termination node cannot be reached after 1 disposal:")?;
        } else {
            write!(
                f,
                "termination node cannot be reached after {} disposals:",
                self.disposals.len()
            )?;
        }
        for disposal in &self.disposals {
            write!(f, "\n - {}", disposal.cause)?;
        }
        Ok(())
    }
}

/// A variant of [`CancellationCause`]
#[derive(ThisError, Debug)]
#[error("unable to calculate span from [{:?}] to [{:?}]", .from_point, .to_point)]
pub struct InvalidSpan {
    /// The starting point of the span
    pub from_point: Entity,
    /// The ending point of the span
    pub to_point: Option<Entity>,
}

impl From<InvalidSpan> for CancellationCause {
    fn from(value: InvalidSpan) -> Self {
        CancellationCause::InvalidSpan(value)
    }
}

/// A variant of [`CancellationCause`]
#[derive(ThisError, Debug)]
#[error("a circular collect exists for:{}", DisplayDebugSlice(.conflicts))]
pub struct CircularCollect {
    pub conflicts: Vec<[Entity; 2]>,
}

impl From<CircularCollect> for CancellationCause {
    fn from(value: CircularCollect) -> Self {
        CancellationCause::CircularCollect(value)
    }
}

pub trait ManageCancellation {
    /// Have a workflow operation emit a signal to cancel a session of a scope.
    ///
    /// Note: session_to_cancel is intentionally a separate argument from the
    /// session inside the RouteSource. In many cases they will be the same, but
    /// it is possible for an operation from a different session to cancel the
    /// session of a scope, so we must allow these two session values to be
    /// defined separately.
    fn emit_scope_cancel(
        &mut self,
        source: RouteSource,
        session_to_cancel: Entity,
        cancellation: Cancellation,
        roster: &mut OperationRoster,
    );

    /// Notify an operation within a series that the series is being cancelled.
    fn emit_series_cancel(
        &mut self,
        source: RouteSource,
        session_to_cancel: Entity,
        cancellation: Cancellation,
        roster: &mut OperationRoster,
    );

    /// Force a session to cancel. This is for downstream users to externally
    /// impose a cancellation on a session. For example, if a user cancels a
    /// task, this could be used to force the execution of that task to shut
    /// down.
    fn cancel_session(
        &mut self,
        session: Entity,
        cancellation: Cancellation,
        roster: &mut OperationRoster,
    );

    fn emit_broken(
        &mut self,
        broken_id: Entity,
        backtrace: Option<Backtrace>,
        roster: &mut OperationRoster,
    );
}

impl ManageCancellation for World {
    fn emit_scope_cancel(
        &mut self,
        source: RouteSource,
        session_to_cancel: Entity,
        cancellation: Cancellation,
        roster: &mut OperationRoster,
    ) {
        if let Err(error) = try_emit_scope_cancel(
            source,
            session_to_cancel,
            cancellation.clone(),
            self,
            roster,
        ) {
            match error {
                OperationError::Broken(backtrace) => {
                    let broken = Broken {
                        node: session_to_cancel,
                        backtrace,
                    };
                    record_broken(broken.clone(), self);
                    let mut escalated = cancellation;
                    escalated.while_cancelling.push(broken.into());
                    cancel_operation(
                        Some(source),
                        session_to_cancel,
                        Some(session_to_cancel),
                        escalated,
                        self,
                        roster,
                    );
                }
                OperationError::NotReady => {
                    self.get_resource_or_init::<UnhandledErrors>()
                        .cancellations
                        .push(CancelFailure {
                            error,
                            source: Some(source.request_id()),
                            target_to_cancel: session_to_cancel,
                            session_to_cancel: Some(session_to_cancel),
                            cancellation,
                        });
                }
            }
        }
    }

    fn emit_series_cancel(
        &mut self,
        source: RouteSource,
        session_to_cancel: Entity,
        cancellation: Cancellation,
        roster: &mut OperationRoster,
    ) {
        cancel_operation(
            Some(source),
            session_to_cancel,
            Some(session_to_cancel),
            cancellation,
            self,
            roster,
        );
    }

    fn cancel_session(
        &mut self,
        session: Entity,
        cancellation: Cancellation,
        roster: &mut OperationRoster,
    ) {
        cancel_operation(None, session, Some(session), cancellation, self, roster);
    }

    fn emit_broken(
        &mut self,
        broken_id: Entity,
        backtrace: Option<Backtrace>,
        roster: &mut OperationRoster,
    ) {
        let broken = Broken {
            node: broken_id,
            backtrace,
        };

        record_broken(broken.clone(), self);

        // A broken operation could leave an Outcome hanging indefinitely, waiting
        // for a response that will never come. To mitigate this risk, we will try
        // to issue cancellation signals to any scope or series associated with the
        // broken operation. Unfortunately we cannot necessarily isolate a specific
        // session to cancel because we don't know what sessions are affected by
        // the brokenness.
        let initial = resolve_broken_target(broken_id, self);
        let is_reentrant_on_current = self
            .get_resource::<CancelQueue>()
            .is_some_and(|q| q.is_cancelling && q.is_current(initial));
        if is_reentrant_on_current {
            // An `OnCancel` handler reported its own target as broken while
            // executing. Escalate past it instead of re-entering it.
            let error = OperationError::Broken(broken.backtrace.clone());
            escalate_cancel_failure(None, initial, error, broken.into(), false, self, roster);
            return;
        }

        cancel_operation(
            None,
            initial.target,
            initial.session,
            broken.into(),
            self,
            roster,
        );
    }
}

fn try_emit_scope_cancel(
    source: RouteSource,
    session_to_cancel: Entity,
    cancellation: Cancellation,
    world: &mut World,
    roster: &mut OperationRoster,
) -> Result<(), OperationError> {
    // Workflow scopes are cancelled by sending a `Cancellation` input to the
    // `cancel_scope` endpoint of the scope.
    let scope = world
        .get::<SessionOfScope>(session_to_cancel)
        .or_broken()?
        .scope();
    let cancel_scope = world.get::<ScopeEndpoints>(scope).or_broken()?.cancel_scope;
    let route = Routing {
        outputs: smallvec![source],
        input: RouteTarget {
            session: session_to_cancel,
            target: cancel_scope,
        },
    };
    world.give_input(route, cancellation, roster)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct CancelTarget {
    target: Entity,
    session: Option<Entity>,
}

struct PendingCancel {
    source: Option<RouteSourceOwned>,
    target: CancelTarget,
    was_alive: bool,
    cancellation: Cancellation,
}

/// Tracks an in-progress cancellation pass so that escalations and re-entrant
/// cancellations are drained iteratively and never revisit a failed target.
#[derive(Resource, Default)]
struct CancelQueue {
    is_cancelling: bool,
    current: Option<CancelTarget>,
    queue: VecDeque<PendingCancel>,
    seen: HashSet<CancelTarget>,
    failed: HashSet<CancelTarget>,
}

impl CancelQueue {
    fn is_seen(&self, target: CancelTarget) -> bool {
        self.seen.contains(&target)
            || (target.session.is_some()
                && self.seen.contains(&CancelTarget {
                    target: target.target,
                    session: None,
                }))
    }

    fn is_failed(&self, target: CancelTarget) -> bool {
        self.failed.contains(&target)
            || (target.session.is_some()
                && self.failed.contains(&CancelTarget {
                    target: target.target,
                    session: None,
                }))
    }

    fn is_current(&self, target: CancelTarget) -> bool {
        self.current
            .is_some_and(|c| c == target || (c.target == target.target && c.session.is_none()))
    }

    /// Enqueue `pending` if it has not already been seen in the current pass.
    /// Returns `true` if the target was queued or is already queued/succeeded,
    /// and `false` if it has already failed or is currently executing.
    fn enqueue(&mut self, pending: PendingCancel) -> bool {
        if self.is_failed(pending.target) || self.is_current(pending.target) {
            return false;
        }
        if self.is_seen(pending.target) {
            return true;
        }
        self.seen.insert(pending.target);
        self.queue.push_back(pending);
        true
    }

    fn reset(&mut self) {
        self.is_cancelling = false;
        self.current = None;
        self.queue.clear();
        self.seen.clear();
        self.failed.clear();
    }
}

fn record_broken(broken: Broken, world: &mut World) {
    // Always put cases of broken structure into the unhandled error log.
    world
        .get_resource_or_init::<UnhandledErrors>()
        .broken
        .push(broken.clone());

    #[cfg(feature = "trace")]
    {
        TracedEvent::trace(broken, world);
    }
}

fn is_session(entity: Entity, world: &World) -> bool {
    world.get::<SessionOfScope>(entity).is_some()
        || world.get::<ParentSession>(entity).is_some()
        || world.get::<SequenceInSeries>(entity).is_some()
        || (world.get::<SessionStatus>(entity).is_some()
            && world.get::<InSeries>(entity).is_none()
            && world.get::<InScope>(entity).is_none())
}

fn resolve_broken_target(mut entity: Entity, world: &World) -> CancelTarget {
    let mut visited: SmallVec<[Entity; 16]> = SmallVec::new();
    loop {
        if let Some(scope) = world.get::<InScope>(entity).map(|s| s.scope()) {
            // The broken operation is within a scope, so cancel the whole scope.
            return CancelTarget {
                target: scope,
                session: None,
            };
        }

        if let Some(series) = world.get::<InSeries>(entity).map(|s| s.series()) {
            // The broken operation is within a series, so cancel the whole series.
            return CancelTarget {
                target: series,
                session: Some(series),
            };
        }

        if is_session(entity, world) {
            return CancelTarget {
                target: entity,
                session: Some(entity),
            };
        }

        // If the entity is directly cancellable or is a scope (even if its
        // `OnCancel` was removed), target it with `session: None` so all of its
        // sessions are cancelled or escalated.
        if world.get::<OnCancel>(entity).is_some() || is_scope(entity, world) {
            return CancelTarget {
                target: entity,
                session: None,
            };
        }

        // Walk up `ChildOf` to cover entities such as an `OperateTask` inside a
        // series, a `BeginCleanupWorkflow` under a scope, or an entity whose
        // `InScope`/`InSeries` component was removed or not yet inserted. Do
        // not step from a top-level scope onto its `WorkflowStorage` service
        // entity, since active sessions reference the scope itself.
        if let Some(parent) = world.get::<ChildOf>(entity).map(ChildOf::parent)
            && world.get::<WorkflowStorage>(parent).is_none()
            && !visited.contains(&parent)
        {
            visited.push(entity);
            entity = parent;
            continue;
        }

        return CancelTarget {
            target: entity,
            session: None,
        };
    }
}

fn cancel_operation(
    source: Option<RouteSource>,
    target: Entity,
    session: Option<Entity>,
    cancellation: Cancellation,
    world: &mut World,
    roster: &mut OperationRoster,
) {
    let cancel_target = CancelTarget { target, session };
    let was_alive = world.get_entity(target).is_ok();
    let pending = PendingCancel {
        source: source.map(RouteSource::to_owned),
        target: cancel_target,
        was_alive,
        cancellation,
    };

    let should_drain = {
        let mut queue = world.get_resource_or_init::<CancelQueue>();
        if !queue.enqueue(pending) {
            return;
        }
        if queue.is_cancelling {
            false
        } else {
            queue.is_cancelling = true;
            true
        }
    };

    if should_drain {
        drain_cancel_queue(world, roster);
    }
}

/// Escalate a single scoped session whose cancellation failed inside a scope's
/// `OnCancel` handler directly to its parent session, without re-entering the
/// scope or affecting sibling sessions that cancelled cleanly.
pub(crate) fn escalate_broken_session_cancel(
    scope: Entity,
    scoped_session: Entity,
    parent_session: Entity,
    backtrace: Option<Backtrace>,
    mut cancellation: Cancellation,
    world: &mut World,
    roster: &mut OperationRoster,
) {
    let broken = Broken {
        node: scope,
        backtrace: backtrace.clone(),
    };
    record_broken(broken.clone(), world);
    cancellation.while_cancelling.push(broken.into());
    roster.purge(scoped_session);

    let was_alive = world.get_entity(parent_session).is_ok();
    let pending = PendingCancel {
        source: None,
        target: CancelTarget {
            target: parent_session,
            session: Some(parent_session),
        },
        was_alive,
        cancellation: cancellation.clone(),
    };

    let (enqueued, should_drain) = {
        let mut queue = world.get_resource_or_init::<CancelQueue>();
        queue.failed.insert(CancelTarget {
            target: scoped_session,
            session: Some(scoped_session),
        });
        let enqueued = queue.enqueue(pending);
        let should_drain = enqueued && !queue.is_cancelling;
        if should_drain {
            queue.is_cancelling = true;
        } else if !enqueued && !queue.is_cancelling {
            queue.reset();
        }
        (enqueued, should_drain)
    };

    if !enqueued {
        world
            .get_resource_or_init::<UnhandledErrors>()
            .cancellations
            .push(CancelFailure {
                error: OperationError::Broken(backtrace),
                source: None,
                target_to_cancel: scope,
                session_to_cancel: Some(scoped_session),
                cancellation,
            });
        return;
    }

    if should_drain {
        drain_cancel_queue(world, roster);
    }
}

fn drain_cancel_queue(world: &mut World, roster: &mut OperationRoster) {
    loop {
        let Some(pending) = ({
            let mut queue = world.resource_mut::<CancelQueue>();
            let next = queue.queue.pop_front();
            queue.current = next.as_ref().map(|p| p.target);
            next
        }) else {
            break;
        };

        let PendingCancel {
            source,
            target: cancel_target,
            was_alive,
            cancellation,
        } = pending;
        let CancelTarget { target, session } = cancel_target;

        if was_alive && world.get_entity(target).is_err() {
            // The entity was alive when queued and has since been despawned by
            // an earlier cancellation in this pass (e.g. an ancestor series
            // session was finalized and despawned with its descendants).
            world.resource_mut::<CancelQueue>().current = None;
            continue;
        }

        #[cfg(feature = "trace")]
        {
            if let Some(session) = session {
                SessionEvent::cancelled(
                    source.as_ref().map(RouteSourceOwned::as_borrowed),
                    session,
                    cancellation.clone(),
                    world,
                );
            }
        }

        let result = match world.get::<OnCancel>(target).map(|c| c.0).or_broken() {
            Ok(on_cancel) => match on_cancel(Cancel {
                target,
                session,
                cancellation: cancellation.clone(),
                world,
                roster,
            }) {
                Ok(()) | Err(OperationError::NotReady) => Ok(()),
                Err(OperationError::Broken(backtrace)) => {
                    record_broken(
                        Broken {
                            node: target,
                            backtrace: backtrace.clone(),
                        },
                        world,
                    );
                    Err(OperationError::Broken(backtrace))
                }
            },
            Err(error) => Err(error),
        };

        world.resource_mut::<CancelQueue>().current = None;

        if let Err(error) = result {
            escalate_cancel_failure(
                source.as_ref().map(|s| s.as_borrowed().request_id()),
                cancel_target,
                error,
                cancellation,
                true,
                world,
                roster,
            );
        }
    }

    world.resource_mut::<CancelQueue>().reset();
}

fn escalate_cancel_failure(
    source: Option<RequestId>,
    failed_target: CancelTarget,
    error: OperationError,
    cancellation: Cancellation,
    append_error: bool,
    world: &mut World,
    roster: &mut OperationRoster,
) {
    if !world
        .get_resource_or_init::<CancelQueue>()
        .failed
        .insert(failed_target)
    {
        // Already escalated in this pass (for example, `OnCancel` called
        // `emit_broken` on itself before also returning `Err(Broken)`).
        return;
    }

    let CancelTarget { target, session } = failed_target;

    // Avoid repeatedly tripping the same failure on remaining queued entries
    // during this flush. When only one session of a scope failed, purge only
    // that session so sibling sessions in a healthy scope are unaffected.
    match session {
        Some(session) if session != target => roster.purge(session),
        _ => roster.purge(target),
    }

    let mut escalated_cancellation = cancellation.clone();
    if append_error && let OperationError::Broken(backtrace) = &error {
        escalated_cancellation.while_cancelling.push(
            Broken {
                node: target,
                backtrace: backtrace.clone(),
            }
            .into(),
        );
    }

    // If the target is a series session whose own `OnCancel` was missing or
    // failed (e.g. missing cleanup-tracking components), try delivering the
    // cancellation directly to its terminal outcome operation.
    if world.get::<SequenceInSeries>(target).is_some()
        && try_force_finalize_series_cancel(target, escalated_cancellation.clone(), world, roster)
    {
        return;
    }

    let next_targets = find_escalation_targets(target, session, world);
    let mut escalated = false;
    for next in next_targets {
        let was_alive = world.get_entity(next.target).is_ok();
        let pending = PendingCancel {
            source: None,
            target: next,
            was_alive,
            cancellation: escalated_cancellation.clone(),
        };
        if world.resource_mut::<CancelQueue>().enqueue(pending) {
            escalated = true;
        }
    }

    if !escalated {
        world
            .get_resource_or_init::<UnhandledErrors>()
            .cancellations
            .push(CancelFailure {
                error,
                source,
                target_to_cancel: target,
                session_to_cancel: session,
                cancellation,
            });
    }
}

fn find_escalation_targets(
    target: Entity,
    session: Option<Entity>,
    world: &mut World,
) -> SmallVec<[CancelTarget; 4]> {
    // 1. A scoped or cleanup session whose scope could not be cancelled
    //    escalates straight to its parent session (toward the root series
    //    session and its outcome).
    if let Some(parent) = world.get::<ParentSession>(target).map(ParentSession::get) {
        return smallvec![CancelTarget {
            target: parent,
            session: Some(parent),
        }];
    }

    // 2. When cancelling a specific session on a non-session target (such as a
    //    scope), escalate that specific session rather than unrelated ones.
    if let Some(session) = session
        && session != target
    {
        let belongs_to_target = world
            .get::<SessionOfScope>(session)
            .is_some_and(|s| s.scope() == target);
        if belongs_to_target
            && let Some(parent) = world
                .get::<ParentSession>(session)
                .map(ParentSession::get)
                .or_else(|| world.get::<ChildOf>(session).map(ChildOf::parent))
        {
            return smallvec![CancelTarget {
                target: parent,
                session: Some(parent),
            }];
        }

        if let Some(parent) = find_parent_session_in_scope(target, session, world) {
            return smallvec![CancelTarget {
                target: parent,
                session: Some(parent),
            }];
        }

        if !belongs_to_target && world.get_entity(session).is_ok() {
            return smallvec![CancelTarget {
                target: session,
                session: Some(session),
            }];
        }
    }

    // 3. If the target is a scope (including a despawned scope or a top-level
    //    workflow scope with no `InScope`), escalate to the parent sessions of
    //    any active scoped sessions so their outcomes do not hang.
    let mut targets = SmallVec::new();
    collect_scope_parent_sessions(target, world, |parent| {
        let candidate = CancelTarget {
            target: parent,
            session: Some(parent),
        };
        if !targets.contains(&candidate) {
            targets.push(candidate);
        }
    });
    if !targets.is_empty() {
        return targets;
    }

    // 4. Otherwise escalate to an enclosing scope or series, if any.
    if let Some(scope) = world.get::<InScope>(target).map(|s| s.scope()) {
        return smallvec![CancelTarget {
            target: scope,
            session: None,
        }];
    }

    if let Some(series) = world.get::<InSeries>(target).map(|s| s.series()) {
        return smallvec![CancelTarget {
            target: series,
            session: Some(series),
        }];
    }

    // 5. Fall back to `ChildOf` (e.g. `FinishCleanup` under a scope, or a
    //    session/operation whose `ParentSession`/`InScope`/`InSeries` was
    //    removed), avoiding stepping from a top-level scope to its service.
    if let Some(parent) = world.get::<ChildOf>(target).map(ChildOf::parent)
        && world.get::<WorkflowStorage>(parent).is_none()
    {
        let resolved = resolve_broken_target(parent, world);
        if resolved.target != target {
            targets.push(resolved);
        }
    }

    targets
}

#[derive(Component)]
pub(crate) struct OnCancel(pub(crate) fn(Cancel) -> OperationResult);

#[derive(Bundle)]
pub struct Cancellable {
    cancel: OnCancel,
}

impl Cancellable {
    pub fn new(cancel: fn(Cancel) -> OperationResult) -> Self {
        Cancellable {
            cancel: OnCancel(cancel),
        }
    }
}

impl From<tokio::sync::oneshot::error::RecvError> for Cancellation {
    fn from(_: tokio::sync::oneshot::error::RecvError) -> Self {
        CancellationCause::Undeliverable.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        CleanupContents, DeferredRoster, DisposalCause, RequestExt, Service, output_port,
        testing::*, utils::NeverFinish,
    };
    use std::time::{Duration, Instant};

    const TEST_TIMEOUT: Duration = Duration::from_secs(10);

    async fn never_finish(_: ()) {
        NeverFinish.await;
    }

    fn spawn_pending_workflow(context: &mut TestingContext) -> (Service<(), ()>, Entity) {
        let mut scope_id = None;
        let workflow = context.spawn_io_workflow(|scope, builder| {
            scope_id = Some(builder.scope());
            builder
                .chain(scope.start)
                .map_async(never_finish)
                .connect(scope.terminate);
        });
        (workflow, scope_id.unwrap())
    }

    fn find_scoped_session(world: &mut World, parent_session: Entity, scope: Entity) -> Entity {
        let mut query = world.query::<(Entity, &SessionOfScope, &ParentSession)>();
        query
            .iter(world)
            .find(|(_, s, p)| s.scope() == scope && p.get() == parent_session)
            .map(|(e, _, _)| e)
            .expect("expected an active scoped session")
    }

    fn run_with_deferred_roster(
        context: &mut TestingContext,
        f: impl FnOnce(&mut World, &mut OperationRoster),
    ) {
        let world = context.app.world_mut();
        world.get_resource_or_init::<DeferredRoster>();
        world.resource_scope::<DeferredRoster, _>(|world, mut roster| {
            f(world, &mut roster);
        });
    }

    fn contains_broken(cancellation: &Cancellation) -> bool {
        if matches!(*cancellation.cause, CancellationCause::Broken(_)) {
            return true;
        }
        if let CancellationCause::Unreachable(unreach) = &*cancellation.cause {
            if unreach
                .disposals
                .iter()
                .any(|d| matches!(&*d.cause, DisposalCause::Scope(inner) if contains_broken(inner)))
            {
                return true;
            }
        }
        cancellation.while_cancelling.iter().any(contains_broken)
    }

    fn assert_no_cancel_failures(context: &TestingContext) {
        if let Some(errors) = context.get_unhandled_errors() {
            assert!(
                errors.cancellations.is_empty(),
                "unexpected CancelFailure(s): {:#?}",
                errors.cancellations,
            );
            assert!(
                errors.miscellaneous.is_empty(),
                "unexpected MiscellaneousFailure(s): {:#?}",
                errors.miscellaneous,
            );
        }
    }

    #[test]
    fn test_despawn_active_workflow_provider_cancels_outcome() {
        let mut context = TestingContext::minimal_plugins();
        let mut scope_id = None;
        let workflow = context.spawn_io_workflow(|scope, builder| {
            scope_id = Some(builder.scope());
            // Fork into two pending async tasks so despawning the workflow can
            // produce multiple disposals for the same scoped session.
            let fork = scope.start.fork_clone(builder);
            let a = fork.clone_output(builder);
            let b = fork.clone_output(builder);
            builder
                .chain(a)
                .map_async(never_finish)
                .connect(scope.terminate);
            builder
                .chain(b)
                .map_async(never_finish)
                .connect(scope.terminate);
        });
        let scope_id = scope_id.unwrap();

        let mut capture = context.command(|cmds| cmds.request((), workflow).capture());
        context.run(2);
        let scoped_session =
            find_scoped_session(context.app.world_mut(), capture.session, scope_id);

        context.app.world_mut().despawn(workflow.provider());
        assert!(context.run_with_conditions(&mut capture.outcome, TEST_TIMEOUT));

        let cancellation = capture.outcome.try_recv().unwrap().unwrap_err();
        assert!(
            matches!(*cancellation.cause, CancellationCause::Broken(_)),
            "expected Broken cancellation, got: {cancellation:#?}",
        );
        assert_no_cancel_failures(&context);
        assert!(context.app.world().get_entity(scoped_session).is_err());
        assert!(context.app.world().get_entity(capture.session).is_err());
    }

    #[test]
    fn test_despawn_active_workflow_scope_only_cancels_outcome() {
        let mut context = TestingContext::minimal_plugins();
        let (workflow, scope_id) = spawn_pending_workflow(&mut context);

        let mut capture = context.command(|cmds| cmds.request((), workflow).capture());
        context.run(2);

        // Leave `workflow.provider()` alive and despawn only its scope entity.
        context.app.world_mut().despawn(scope_id);
        assert!(context.run_with_conditions(&mut capture.outcome, TEST_TIMEOUT));

        let cancellation = capture.outcome.try_recv().unwrap().unwrap_err();
        assert!(
            matches!(*cancellation.cause, CancellationCause::Broken(_)),
            "expected Broken cancellation, got: {cancellation:#?}",
        );
        assert_no_cancel_failures(&context);
    }

    #[test]
    fn test_emit_broken_on_top_level_scope_cancels_all_outcomes() {
        let mut context = TestingContext::minimal_plugins();
        let mut scope_id = None;
        let mut extra_node = None;
        let workflow = context.spawn_io_workflow(|scope, builder| {
            scope_id = Some(builder.scope());
            let node = builder.create_map_block(|()| ());
            extra_node = Some(node.input.id());
            builder
                .chain(scope.start)
                .map_async(never_finish)
                .connect(node.input);
            builder.connect(node.output, scope.terminate);
        });
        let scope_id = scope_id.unwrap();
        let extra_node = extra_node.unwrap();

        let mut capture1 = context.command(|cmds| cmds.request((), workflow).capture());
        let mut capture2 = context.command(|cmds| cmds.request((), workflow).capture());
        context.run(2);

        // Despawn an interior node so scope cleanup also has to skip a missing
        // node instead of waiting on it forever.
        context.app.world_mut().despawn(extra_node);
        run_with_deferred_roster(&mut context, |world, roster| {
            world.emit_broken(scope_id, None, roster);
        });

        assert!(context.run_with_conditions(&mut capture1.outcome, TEST_TIMEOUT));
        assert!(context.run_with_conditions(&mut capture2.outcome, TEST_TIMEOUT));

        let c1 = capture1.outcome.try_recv().unwrap().unwrap_err();
        let c2 = capture2.outcome.try_recv().unwrap().unwrap_err();
        assert!(contains_broken(&c1), "expected Broken in {c1:#?}");
        assert!(contains_broken(&c2), "expected Broken in {c2:#?}");
        assert_no_cancel_failures(&context);
    }

    #[test]
    fn test_emit_broken_on_scope_with_despawned_finish_cleanup_cancels_all_outcomes() {
        let mut context = TestingContext::minimal_plugins();
        let (workflow, scope_id) = spawn_pending_workflow(&mut context);

        let mut capture1 = context.command(|cmds| cmds.request((), workflow).capture());
        let mut capture2 = context.command(|cmds| cmds.request((), workflow).capture());
        context.run(2);

        let finish_cleanup = context
            .app
            .world()
            .get::<ScopeEndpoints>(scope_id)
            .unwrap()
            .finish_scope_cleanup;
        context.app.world_mut().despawn(finish_cleanup);

        run_with_deferred_roster(&mut context, |world, roster| {
            world.emit_broken(scope_id, None, roster);
        });

        assert!(context.run_with_conditions(&mut capture1.outcome, TEST_TIMEOUT));
        assert!(context.run_with_conditions(&mut capture2.outcome, TEST_TIMEOUT));

        let c1 = capture1.outcome.try_recv().unwrap().unwrap_err();
        let c2 = capture2.outcome.try_recv().unwrap().unwrap_err();
        assert!(matches!(*c1.cause, CancellationCause::Broken(_)), "{c1:#?}");
        assert!(matches!(*c2.cause, CancellationCause::Broken(_)), "{c2:#?}");
        assert_no_cancel_failures(&context);
    }

    #[test]
    fn test_emit_broken_on_despawned_scope_cancels_outcome_via_session_query() {
        let mut context = TestingContext::minimal_plugins();
        let (workflow, scope_id) = spawn_pending_workflow(&mut context);

        let mut capture = context.command(|cmds| cmds.request((), workflow).capture());
        context.run(2);

        context.app.world_mut().despawn(scope_id);
        run_with_deferred_roster(&mut context, |world, roster| {
            world.emit_broken(scope_id, None, roster);
        });

        assert!(context.run_with_conditions(&mut capture.outcome, TEST_TIMEOUT));
        let cancellation = capture.outcome.try_recv().unwrap().unwrap_err();
        assert!(
            matches!(*cancellation.cause, CancellationCause::Broken(ref b) if b.node == scope_id),
            "expected Broken for despawned scope {scope_id:?}, got: {cancellation:#?}",
        );
        assert_no_cancel_failures(&context);
    }

    #[test]
    fn test_despawn_nested_scope_escalates_to_outer_workflow_outcome() {
        let mut context = TestingContext::minimal_plugins();
        let mut inner_scope_id = None;
        let workflow = context.spawn_io_workflow(|scope, builder| {
            builder
                .chain(scope.start)
                .then_io_scope(|inner, builder| {
                    inner_scope_id = Some(builder.scope());
                    builder
                        .chain(inner.start)
                        .map_async(never_finish)
                        .connect(inner.terminate);
                })
                .connect(scope.terminate);
        });
        let inner_scope_id = inner_scope_id.unwrap();

        let mut capture = context.command(|cmds| cmds.request((), workflow).capture());
        context.run(2);

        context.app.world_mut().despawn(inner_scope_id);
        assert!(context.run_with_conditions(&mut capture.outcome, TEST_TIMEOUT));

        let cancellation = capture.outcome.try_recv().unwrap().unwrap_err();
        assert!(
            contains_broken(&cancellation),
            "expected Broken in {cancellation:#?}",
        );
        assert_no_cancel_failures(&context);
    }

    #[test]
    fn test_despawn_workflow_during_cleanup_cancels_outcome() {
        let mut context = TestingContext::minimal_plugins();
        let workflow = context.spawn_io_workflow(|scope, builder| {
            let buffer = builder.create_buffer::<()>(Default::default());
            builder.connect(scope.start, scope.terminate);
            builder.on_cleanup(buffer, |cleanup_scope, builder| {
                builder
                    .chain(cleanup_scope.start)
                    .map_async(|_| async {
                        NeverFinish.await;
                    })
                    .connect(cleanup_scope.terminate);
            });
        });

        let mut capture = context.command(|cmds| cmds.request((), workflow).capture());
        context.run(2);
        assert!(capture.outcome.is_pending());

        context.app.world_mut().despawn(workflow.provider());
        assert!(context.run_with_conditions(&mut capture.outcome, TEST_TIMEOUT));

        let cancellation = capture.outcome.try_recv().unwrap().unwrap_err();
        assert!(
            matches!(*cancellation.cause, CancellationCause::Broken(_)),
            "expected Broken cancellation, got: {cancellation:#?}",
        );
        assert_no_cancel_failures(&context);
    }

    #[test]
    fn test_emit_scope_cancel_with_despawned_cancel_endpoint_cancels_outcome() {
        let mut context = TestingContext::minimal_plugins();
        let (workflow, scope_id) = spawn_pending_workflow(&mut context);

        let mut capture = context.command(|cmds| cmds.request((), workflow).capture());
        context.run(2);
        let scoped_session =
            find_scoped_session(context.app.world_mut(), capture.session, scope_id);

        let cancel_scope = context
            .app
            .world()
            .get::<ScopeEndpoints>(scope_id)
            .unwrap()
            .cancel_scope;
        context.app.world_mut().despawn(cancel_scope);

        run_with_deferred_roster(&mut context, |world, roster| {
            let port = output_port::cancel();
            let route = RouteSource {
                session: scoped_session,
                source: scope_id,
                seq: 0,
                port: &port,
            };
            world.emit_scope_cancel(
                route,
                scoped_session,
                Cancellation::triggered(scope_id, Some("stop".into())),
                roster,
            );
        });

        assert!(context.run_with_conditions(&mut capture.outcome, TEST_TIMEOUT));
        let cancellation = capture.outcome.try_recv().unwrap().unwrap_err();
        assert!(
            contains_broken(&cancellation),
            "expected Broken recorded while cancelling in {cancellation:#?}",
        );
        if let Some(errors) = context.get_unhandled_errors() {
            assert!(
                errors.cancellations.is_empty(),
                "unexpected CancelFailure(s): {:#?}",
                errors.cancellations,
            );
        }
    }

    #[test]
    fn test_broken_series_session_still_delivers_to_outcome() {
        for remove_on_cancel in [false, true] {
            let mut context = TestingContext::minimal_plugins();
            let (workflow, _) = spawn_pending_workflow(&mut context);

            let mut capture = context.command(|cmds| cmds.request((), workflow).capture());
            context.run(2);

            if remove_on_cancel {
                context
                    .app
                    .world_mut()
                    .entity_mut(capture.session)
                    .remove::<OnCancel>();
            } else {
                context
                    .app
                    .world_mut()
                    .entity_mut(capture.session)
                    .remove::<CleanupContents>();
            }

            run_with_deferred_roster(&mut context, |world, roster| {
                world.emit_broken(capture.session, None, roster);
            });
            context.run(1);

            let cancellation = capture.outcome.try_recv().unwrap().unwrap_err();
            assert!(
                matches!(*cancellation.cause, CancellationCause::Broken(_)),
                "expected Broken cancellation (remove_on_cancel={remove_on_cancel}), got: {cancellation:#?}",
            );
            assert_no_cancel_failures(&context);
        }
    }

    #[test]
    fn test_unroutable_cancel_failure_falls_back_to_unhandled_errors() {
        // 1. Standalone entity whose OnCancel always returns Broken.
        {
            let mut context = TestingContext::minimal_plugins();
            let orphan = context
                .app
                .world_mut()
                .spawn(Cancellable::new(|_| Err(OperationError::Broken(None))))
                .id();
            run_with_deferred_roster(&mut context, |world, roster| {
                world.emit_broken(orphan, None, roster);
            });
            let errors = context.get_unhandled_errors().unwrap();
            assert_eq!(errors.cancellations.len(), 1);
        }

        // 2. Standalone entity whose OnCancel re-entrantly calls emit_broken on itself.
        {
            let mut context = TestingContext::minimal_plugins();
            let orphan = context
                .app
                .world_mut()
                .spawn(Cancellable::new(|cancel| {
                    cancel.world.emit_broken(cancel.target, None, cancel.roster);
                    Ok(())
                }))
                .id();
            run_with_deferred_roster(&mut context, |world, roster| {
                world.emit_broken(orphan, None, roster);
            });
            let errors = context.get_unhandled_errors().unwrap();
            assert_eq!(errors.cancellations.len(), 1);
        }

        // 3. Cycle of ParentSession links with broken OnCancel handlers.
        {
            let mut context = TestingContext::minimal_plugins();
            let world = context.app.world_mut();
            let a = world
                .spawn(Cancellable::new(|_| Err(OperationError::Broken(None))))
                .id();
            let b = world
                .spawn((
                    Cancellable::new(|_| Err(OperationError::Broken(None))),
                    ParentSession::new(a),
                ))
                .id();
            world.entity_mut(a).insert(ParentSession::new(b));
            run_with_deferred_roster(&mut context, |world, roster| {
                world.emit_broken(a, None, roster);
            });
            let errors = context.get_unhandled_errors().unwrap();
            assert_eq!(errors.cancellations.len(), 1);
        }

        // 4. Terminal outcome entity despawned before the workflow is despawned.
        {
            let mut context = TestingContext::minimal_plugins();
            let (workflow, _) = spawn_pending_workflow(&mut context);
            let capture = context.command(|cmds| cmds.request((), workflow).capture());
            context.run(2);

            let last_op = *context
                .app
                .world()
                .get::<SequenceInSeries>(capture.session)
                .unwrap()
                .last()
                .unwrap();
            context.app.world_mut().despawn(last_op);
            context.app.world_mut().despawn(workflow.provider());

            let start = Instant::now();
            while context
                .get_unhandled_errors()
                .is_none_or(|e| e.cancellations.is_empty())
            {
                assert!(
                    start.elapsed() < TEST_TIMEOUT,
                    "timed out waiting for CancelFailure in UnhandledErrors",
                );
                context.run(1);
            }
        }

        // 5. Series session (and its scoped session) already despawned.
        {
            let mut context = TestingContext::minimal_plugins();
            let (workflow, scope_id) = spawn_pending_workflow(&mut context);
            let capture = context.command(|cmds| cmds.request((), workflow).capture());
            context.run(2);
            let scoped_session =
                find_scoped_session(context.app.world_mut(), capture.session, scope_id);

            context.app.world_mut().despawn(capture.session);
            run_with_deferred_roster(&mut context, |world, roster| {
                world.emit_broken(scoped_session, None, roster);
            });
            let errors = context.get_unhandled_errors().unwrap();
            assert_eq!(errors.cancellations.len(), 1);
        }
    }
}
