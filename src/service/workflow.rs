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

use crate::{
    Blocker, Cancellation, Deliver, Delivery, DeliveryOrder, DeliveryUpdate, Disposal, ExitTarget,
    ExitTargetStorage, Input, ManageCancellation, ManageDisposal, ManageInput, ManageSession,
    OperationCleanup, OperationError, OperationReachability, OperationRequest, OperationResult,
    OperationRoster, OrBroken, ProviderStorage, ReachabilityResult, RequestId, RouteSource, Seq,
    Service, ServiceRequest, ServiceTrait, SingleTargetStorage, StreamPack, begin_scope,
    dispose_for_despawned_service, insert_new_order, output_port, pop_next_delivery,
};

use bevy_ecs::prelude::{Component, Entity, World};

pub(crate) struct WorkflowHooks {}

impl WorkflowHooks {
    pub(crate) fn cleanup(clean: &mut OperationCleanup) -> Result<bool, OperationError> {
        let source = clean.source;
        let provider = clean
            .world
            .get::<ProviderStorage>(source)
            .or_broken()?
            .get();
        let Some(workflow) = clean.world.get::<WorkflowStorage>(provider) else {
            // The provider is not a workflow, so we have nothing to do here
            return Ok(true);
        };
        let scope = workflow.scope;

        let is_cleaning = OperationCleanup {
            source: scope,
            cleanup: clean.cleanup,
            world: clean.world,
            roster: clean.roster,
        }
        .clean();
        Ok(!is_cleaning)
    }

    pub(crate) fn is_reachable(reachability: &mut OperationReachability) -> ReachabilityResult {
        let source = reachability.source();
        let provider = reachability
            .world()
            .get::<ProviderStorage>(source)
            .or_broken()?
            .get();
        let Some(workflow) = reachability.world().get::<WorkflowStorage>(provider) else {
            // The provider is not a workflow, so we have nothing to do here
            return Ok(false);
        };
        let scope = workflow.scope;
        reachability.check_upstream(scope)
    }
}

#[derive(Component, Clone, Copy)]
pub(crate) struct WorkflowStorage {
    /// The entity that stores the scope operation that encapsulates the entire
    /// workflow.
    scope: Entity,
}

impl WorkflowStorage {
    pub(crate) fn new(scope: Entity) -> Self {
        Self { scope }
    }
}

pub(crate) struct WorkflowService<Request, Response, Streams> {
    _ignore: std::marker::PhantomData<fn(Request, Response, Streams)>,
}

impl<Request, Response, Streams> WorkflowService<Request, Response, Streams> {
    pub(crate) fn cast(scope_id: Entity) -> Service<Request, Response, Streams> {
        Service::new(scope_id)
    }
}

impl<Request, Response, Streams> ServiceTrait for WorkflowService<Request, Response, Streams>
where
    Request: 'static + Send + Sync,
    Response: 'static + Send + Sync,
    Streams: StreamPack,
{
    type Request = Request;
    type Response = Response;
    fn serve(
        ServiceRequest {
            provider,
            target,
            instructions,
            operation:
                OperationRequest {
                    source,
                    world,
                    roster,
                },
        }: ServiceRequest,
    ) -> OperationResult {
        let Input {
            session,
            data: request,
            seq,
        } = world.take_input::<Request>(source)?;

        let scope = world.get::<WorkflowStorage>(provider).or_broken()?.scope;
        let scoped_session = world.spawn_scoped_session(session, scope, seq);

        let result = serve_workflow_impl::<Request, Response, Streams>(
            request,
            session,
            scoped_session,
            scope,
            seq,
            ServiceRequest {
                provider,
                target,
                instructions,
                operation: OperationRequest {
                    source,
                    world,
                    roster,
                },
            },
        );

        if result.is_err() {
            world.despawn_session(scoped_session);
        }

        result
    }
}

fn serve_workflow_impl<Request, Response, Streams>(
    request: Request,
    parent_session: Entity,
    scoped_session: Entity,
    scope: Entity,
    seq: Seq,
    ServiceRequest {
        provider,
        target,
        instructions,
        operation:
            OperationRequest {
                source,
                world,
                roster,
            },
    }: ServiceRequest,
) -> OperationResult
where
    Request: 'static + Send + Sync,
    Response: 'static + Send + Sync,
    Streams: StreamPack,
{
    let Some(mut delivery) = world.get_mut::<Delivery<Request>>(provider) else {
        // The workflow has been despawned, so we should treat the request
        // as cancelled.
        dispose_for_despawned_service(provider, world, roster);
        return Err(OperationError::NotReady);
    };

    let update = insert_new_order::<Request>(
        delivery.as_mut(),
        DeliveryOrder {
            request_id: RequestId {
                session: parent_session,
                source,
                seq,
            },
            task_id: scoped_session,
            request,
            instructions,
        },
    );

    let (request, blocker, seq) = match update {
        DeliveryUpdate::Immediate {
            blocking,
            request,
            seq,
        } => {
            let serve_next = serve_next_workflow_request::<Request, Response, Streams>;
            let blocker = blocking.map(|label| Blocker {
                provider,
                request_id: RequestId {
                    session: parent_session,
                    source,
                    seq,
                },
                label,
                serve_next,
            });
            (request, blocker, seq)
        }
        DeliveryUpdate::Queued {
            cancelled, stop, ..
        } => {
            for cancelled in cancelled {
                let disposal = Disposal::supplanted(RequestId {
                    session: parent_session,
                    source,
                    seq,
                });
                let port = output_port::next();
                let route = cancelled.request_id.to_route_source(&port);
                world.emit_disposal(route, disposal, roster);
            }
            if let Some(stop) = stop {
                // This workflow is already running and we need to stop it at the
                // scope level
                world.emit_scope_cancel(
                    RouteSource {
                        session: parent_session,
                        source,
                        seq,
                        port: &output_port::name_str("supplant"),
                    },
                    stop.task_id,
                    Cancellation::supplanted(RequestId {
                        session: parent_session,
                        source,
                        seq,
                    }),
                    roster,
                );
            }

            // The request has been queued up and should be delivered later.
            return Ok(());
        }
    };

    let input = Input {
        session: parent_session,
        data: request,
        seq,
    };
    begin_workflow::<Request, Response, Streams>(
        input,
        source,
        target,
        scoped_session,
        scope,
        blocker,
        world,
        roster,
    )
}

#[allow(clippy::too_many_arguments)]
fn begin_workflow<Request, Response, Streams>(
    input: Input<Request>,
    source: Entity,
    target: Entity,
    scoped_session: Entity,
    scope: Entity,
    blocker: Option<Blocker>,
    world: &mut World,
    roster: &mut OperationRoster,
) -> OperationResult
where
    Request: 'static + Send + Sync,
    Response: 'static + Send + Sync,
    Streams: StreamPack,
{
    let mut exit_target = world.get_mut::<ExitTargetStorage>(scope).or_broken()?;
    let parent_session = input.session;
    exit_target.map.insert(
        scoped_session,
        ExitTarget {
            target,
            request_id: RequestId {
                source,
                session: input.session,
                seq: input.seq,
            },
            parent_session,
            blocker,
        },
    );
    begin_scope::<Request>(
        input,
        scoped_session,
        OperationRequest {
            source: scope,
            world,
            roster,
        },
    )
}

fn serve_next_workflow_request<Request, Response, Streams>(
    unblock: Blocker,
    world: &mut World,
    roster: &mut OperationRoster,
) where
    Request: 'static + Send + Sync,
    Response: 'static + Send + Sync,
    Streams: StreamPack,
{
    let Blocker {
        provider, label, ..
    } = unblock;
    let Some(workflow) = world.get::<WorkflowStorage>(provider) else {
        return;
    };
    let workflow = *workflow;

    loop {
        let Some(Deliver {
            request,
            task_id: scoped_session,
            blocker,
        }) = pop_next_delivery::<Request>(
            provider,
            label.clone(),
            serve_next_workflow_request::<Request, Response, Streams>,
            world,
        )
        else {
            // No more deliveries to pop, so we should return
            return;
        };

        let RequestId {
            session: parent_session,
            source,
            seq,
        } = blocker.request_id;
        let Some(target) = world.get::<SingleTargetStorage>(source) else {
            // This will not be able to run, so we should move onto the next
            // item in the queue.
            continue;
        };
        let target = target.get();

        if begin_workflow::<Request, Response, Streams>(
            Input {
                session: parent_session,
                data: request,
                seq,
            },
            source,
            target,
            scoped_session,
            workflow.scope,
            Some(blocker),
            world,
            roster,
        )
        .is_err()
        {
            // The workflow will not run, so we should despawn the scoped session
            if let Ok(scoped_session_mut) = world.get_entity_mut(scoped_session) {
                scoped_session_mut.despawn();
            }

            // The service did not launch so we should move onto the next item
            // in the queue.
            continue;
        }

        // The next deivery has begun so we can return
        return;
    }
}
