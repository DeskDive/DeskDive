//! Translate grounded targets into backend primitives on their source frame.
use crate::desktop::Primitive;
use crate::models::{MotorEvent, MotorGoal, MotorStatus, TimedPointerState};
use futures::{StreamExt, stream};
use std::collections::HashMap;
use tokio::sync::mpsc;
use tokio::time::sleep_until;

use super::{work::Work, *};

pub(super) fn goal(action: Action) -> Result<MotorGoal, ControlError> {
    let goal = match action {
        Action::Move { target } => MotorGoal::Move { query: target },
        Action::Click {
            target,
            button,
            count,
        } if count != 0 => MotorGoal::Click {
            query: target,
            button,
            count,
        },
        Action::Drag { from, to } => MotorGoal::Drag { from, to },
        Action::Scroll { target, delta } => MotorGoal::Scroll { target, delta },
        Action::Inspect {
            target: Some(query),
        } => MotorGoal::Locate { query },
        _ => {
            return Err(ControlError::InvalidRequest(
                "Invalid pointer action".into(),
            ));
        }
    };
    let valid = |target: &Target| match target {
        Target::Point(point) => canvas::point(*point),
        Target::Query(query) => !query.trim().is_empty(),
    };
    if !match &goal {
        MotorGoal::Drag { from, to } => valid(from) && valid(to),
        MotorGoal::Click { query, .. }
        | MotorGoal::Move { query }
        | MotorGoal::Locate { query }
        | MotorGoal::Scroll { target: query, .. } => valid(query),
    } {
        return Err(ControlError::InvalidRequest("Invalid target".into()));
    }
    Ok(goal)
}

impl Work {
    pub async fn drive(
        &mut self,
        before: &Observation,
        goal: MotorGoal,
    ) -> Result<Receipt, ControlError> {
        let started_at = Instant::now();
        let id = before.observation_id;
        let (tx, mut rx) = mpsc::channel(1);
        let initial = stream::iter([before.clone()]);
        let frames = if self.continuous {
            initial
                .chain(stream::poll_fn(move |cx| rx.poll_recv(cx)))
                .boxed()
        } else {
            initial.boxed()
        };
        let mut frames_at = HashMap::from([(id, before.captured_at)]);
        let mut next_frame = before.captured_at + Duration::from_millis(33);
        let mut trajectory = Trajectory::default();
        let mut events = self.motor.run(self.ctx.clone(), goal.clone(), frames);
        let mut targets = Vec::new();
        loop {
            let event = tokio::select! {
                biased;
                event = self.wait(async { events.next().await.transpose() }) => event?,
                // Register a wakeup for capacity. Polling capacity once can stall a
                // worker that consumes two frames before producing its next row.
                Ok(slot) = async { sleep_until(next_frame).await; tx.reserve().await }, if self.continuous => {
                    let frame = self.capture(self.capture_request.clone()).await?;
                    if frame.bounds != before.bounds || frame.monitors != before.monitors {
                        return Err(DesktopError::StaleObservation(id).into());
                    }
                    next_frame = frame.captured_at + Duration::from_millis(33);
                    frames_at.insert(frame.observation_id, frame.captured_at);
                    slot.send(frame);
                    continue;
                }
            };
            let Some(event) = event else {
                break;
            };
            match event {
                MotorEvent::Target {
                    observation_id,
                    point,
                    bounds,
                } => {
                    if observation_id != id {
                        return Err(DesktopError::StaleObservation(observation_id).into());
                    }
                    if !canvas::point(point) {
                        return Err(ModelError::Protocol("Invalid motor point".into()).into());
                    }
                    targets.push((point, bounds));
                }
                MotorEvent::Finished {
                    status: MotorStatus::Completed,
                } => break,
                MotorEvent::Finished {
                    status: MotorStatus::TargetNotFound,
                } => return Err(ModelError::Protocol("Target not found".into()).into()),
                MotorEvent::Finished {
                    status: MotorStatus::Cancelled,
                } => return Err(ModelError::Cancelled.into()),
                MotorEvent::Samples {
                    observation_id,
                    timed_pointer_states,
                } => {
                    if matches!(goal, MotorGoal::Locate { .. }) {
                        return Err(
                            ModelError::Protocol("Locate cannot inject input".into()).into()
                        );
                    }
                    let at = *frames_at
                        .get(&observation_id)
                        .ok_or(DesktopError::StaleObservation(observation_id))?;
                    trajectory
                        .apply(self, observation_id, at, timed_pointer_states)
                        .await?;
                    frames_at.retain(|_, time| *time >= at);
                }
            }
        }
        if let Some(receipt) = trajectory.receipt {
            if trajectory.buttons.iter().any(|down| *down) {
                self.wait(self.desktop.release_all_inputs()).await?;
            }
            return Ok(receipt);
        }
        let Some(&(point, bounds)) = targets.first() else {
            return Err(ModelError::Protocol("Missing motor target".into()).into());
        };
        let primitive = match goal {
            MotorGoal::Locate { .. } => {
                self.marker = Some(match bounds {
                    Some(bounds) => OverlayShape::Box { bounds },
                    None => OverlayShape::Circle {
                        center: point,
                        radius_px: 12.,
                    },
                });
                return Ok(Receipt {
                    observation_id: id,
                    started_at,
                    completed_at: Instant::now(),
                });
            }
            MotorGoal::Move { .. } => Primitive::Move { point },
            MotorGoal::Click { button, count, .. } => Primitive::Click {
                point,
                button,
                count,
            },
            MotorGoal::Scroll { delta, .. } => Primitive::Scroll {
                target: point,
                delta,
            },
            MotorGoal::Drag { from, .. } => {
                let (from, to) = match (targets.get(1), from) {
                    (Some((to, _)), _) => (point, *to),
                    (None, Target::Point(from)) => (from, point),
                    _ => {
                        return Err(ModelError::Protocol("Drag needs both endpoints".into()).into());
                    }
                };
                Primitive::Drag {
                    from,
                    to,
                    button: MouseButton::Left,
                }
            }
        };
        self.apply(id, primitive).await
    }
}

#[derive(Default)]
struct Trajectory {
    buttons: [bool; 2],
    receipt: Option<Receipt>,
}

impl Trajectory {
    async fn apply(
        &mut self,
        work: &Work,
        id: u64,
        captured: Instant,
        rows: Vec<TimedPointerState>,
    ) -> Result<(), ControlError> {
        if rows.windows(2).any(|pair| pair[0].offset > pair[1].offset)
            || rows.iter().any(|row| !canvas::point(row.state.point))
        {
            return Err(ModelError::Protocol("Invalid trajectory samples".into()).into());
        }
        for row in rows {
            let at = captured
                .checked_add(row.offset)
                .ok_or_else(|| ModelError::Protocol("Invalid sample offset".into()))?;
            work.wait(async {
                sleep_until(at).await;
                Ok::<_, ModelError>(())
            })
            .await?;
            let state = row.state;
            let mut receipt = work
                .apply(id, Primitive::Move { point: state.point })
                .await?;
            let started_at = self.receipt.unwrap_or(receipt).started_at;
            for ((held, pressed), button) in self
                .buttons
                .iter_mut()
                .zip([state.left, state.right])
                .zip([MouseButton::Left, MouseButton::Right])
            {
                if *held != pressed {
                    let edge = if pressed {
                        Primitive::Press { button }
                    } else {
                        Primitive::Release { button }
                    };
                    receipt = work.apply(id, edge).await?;
                    *held = pressed;
                }
            }
            if state.scroll != 0 {
                receipt = work
                    .apply(
                        id,
                        Primitive::Scroll {
                            target: state.point,
                            delta: state.scroll,
                        },
                    )
                    .await?;
            }
            self.receipt = Some(Receipt {
                started_at,
                ..receipt
            });
        }
        Ok(())
    }
}
