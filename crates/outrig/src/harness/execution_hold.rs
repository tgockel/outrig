//! Host-controlled execution quiescence, independent of Python process-creation wrappers.
use crate::container::ContainerFreezer;
use crate::python::process_view::{FrozenProcess, ProcessView};
use std::sync::Arc;
use tokio::sync::Mutex;

enum Target {
    Container(Box<ContainerFreezer>),
    Host(Arc<ProcessView>),
    #[cfg(test)]
    Controlled(Arc<Controlled>),
}
struct State {
    target: Target,
    process: Option<FrozenProcess>,
    released: Option<Result<(), String>>,
}

pub(super) struct ExecutionHold {
    state: Arc<Mutex<State>>,
}
#[cfg(test)]
#[derive(Default)]
pub(super) struct Controlled {
    pub(super) entered: tokio::sync::Notify,
    pub(super) pause: tokio::sync::Notify,
    pub(super) thawing: tokio::sync::Notify,
    pub(super) thaw: tokio::sync::Notify,
    pub(super) fail_thaw: std::sync::atomic::AtomicBool,
}

impl ExecutionHold {
    #[cfg(test)]
    pub(super) async fn controlled(
        control: Arc<Controlled>,
        acquired: impl FnOnce(Self),
    ) -> Result<(), String> {
        Self::acquire(Target::Controlled(control), None, acquired).await
    }
    pub(super) async fn container(
        control: ContainerFreezer,
        acquired: impl FnOnce(Self),
    ) -> Result<(), String> {
        Self::acquire(Target::Container(Box::new(control)), None, acquired).await
    }
    pub(super) async fn host(
        process: Arc<ProcessView>,
        end: tokio::time::Instant,
        acquired: impl FnOnce(Self),
    ) -> Result<(), String> {
        Self::acquire(Target::Host(process), Some(end), acquired).await
    }
    async fn acquire(
        target: Target,
        end: Option<tokio::time::Instant>,
        acquired: impl FnOnce(Self),
    ) -> Result<(), String> {
        let state = Arc::new(Mutex::new(State {
            target,
            process: None,
            released: None,
        }));
        let mut owned = Arc::clone(&state).lock_owned().await;
        acquired(Self { state });
        let task = tokio::spawn(async move {
            match &owned.target {
                #[cfg(test)]
                Target::Controlled(control) => {
                    control.entered.notify_one();
                    control.pause.notified().await;
                    Ok(())
                }
                Target::Container(control) => control.pause().await.map_err(|e| e.to_string()),
                Target::Host(process) => {
                    owned.process = Some(process.freeze()?);
                    owned
                        .process
                        .as_ref()
                        .unwrap()
                        .stopped(end.expect("host hold deadline"))
                        .await
                }
            }
        });
        task.await.map_err(|e| e.to_string())?
    }
    pub(super) async fn release(&self) -> Result<(), String> {
        let mut owned = Arc::clone(&self.state).lock_owned().await;
        if let Some(result) = &owned.released {
            return result.clone();
        }
        let task = tokio::spawn(async move {
            let result = match &mut owned.target {
                #[cfg(test)]
                Target::Controlled(control) => {
                    control.thawing.notify_one();
                    control.thaw.notified().await;
                    if control.fail_thaw.load(std::sync::atomic::Ordering::SeqCst) {
                        Err("test unpause is unproven".into())
                    } else {
                        Ok(())
                    }
                }
                Target::Container(control) => control.resume().await.map_err(|e| e.to_string()),
                Target::Host(_) => match owned.process.as_mut() {
                    Some(process) => process.resume(),
                    None => Ok(()),
                },
            };
            owned.released = Some(result.clone());
            result
        });
        task.await.map_err(|e| e.to_string())?
    }
}
