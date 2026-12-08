//! 托管观看窗口群组与事件循环分发（兼顾共享 Tab 与拖出分离窗口）。
use super::*;
use crate::application::viewer::ViewerWindowMode;
use crate::application::viewer::presenter::{ConnectingWindowsRunConfig, ConnectingWindowsRunner};

struct ManagedViewer {
    runner: ConnectingWindowsRunner,
    mode: ViewerWindowMode,
    done: Option<tokio::sync::oneshot::Sender<Result<()>>>,
}

impl ManagedViewer {
    fn finish(&mut self, event_loop: &ActiveEventLoop) {
        self.runner.exiting(event_loop);
        if let Some(done) = self.done.take() {
            let _ = done.send(
                self.runner
                    .error()
                    .map_or(Ok(()), |error| Err(anyhow!(error))),
            );
        }
    }
}

#[derive(Default)]
pub(super) struct Viewers {
    entries: HashMap<String, ManagedViewer>,
}

impl Viewers {
    pub fn open(
        &mut self,
        event_loop: &ActiveEventLoop,
        proxy: EventLoopProxy<Event>,
        key: String,
        config: ConnectingWindowsRunConfig,
        done: tokio::sync::oneshot::Sender<Result<()>>,
    ) {
        if done.is_closed() {
            return;
        }
        let mode = config.window_mode;
        if let Some(existing) = self.entries.values_mut().find(|viewer| {
            viewer.runner.accepts_shared_connection() && mode.can_share_with(viewer.mode)
        }) {
            match existing.runner.attach_connection(config, done) {
                Ok(()) => existing.runner.focus(),
                Err(error) => tracing::warn!(%error, "could not attach viewer tab"),
            }
            return;
        }
        let mut viewer = ManagedViewer {
            runner: ConnectingWindowsRunner::new(config, true, proxy, true, Some(done)),
            mode,
            done: None,
        };
        viewer.runner.resumed(event_loop);
        // 一条连接可以拆离共享窗口进入独立/纯音频窗口；用独立后缀避免覆盖旧工作区键名。
        self.entries
            .insert(format!("{key}:{}", uuid::Uuid::new_v4()), viewer);
    }

    pub fn focus(&mut self, key: &str) {
        if let Some(viewer) = self.entries.get_mut(key) {
            viewer.runner.focus();
            return;
        }
        for viewer in self.entries.values_mut() {
            if viewer.runner.focus_connection(key) {
                break;
            }
        }
    }

    pub fn focus_target(&mut self, account: &str, device: &str) -> bool {
        self.entries
            .values_mut()
            .any(|viewer| !viewer.runner.closed() && viewer.runner.focus_target(account, device))
    }

    pub fn owns(&self, id: WindowId) -> bool {
        self.entries.values().any(|v| v.runner.owns(id))
    }

    pub fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        if let Some(viewer) = self.entries.values_mut().find(|v| v.runner.owns(id)) {
            viewer.runner.window_event(event_loop, id, event);
        }
    }

    #[cfg(target_os = "linux")]
    pub fn device_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        device: DeviceId,
        event: DeviceEvent,
    ) {
        // 原始运动事件没有 WindowId，只能派给有焦点的那个观看窗口；广播出去会
        // 让多个远端的指针一起动。
        if let Some(viewer) = self.entries.values_mut().find(|v| v.runner.has_focus()) {
            viewer.runner.device_event(event_loop, device, event);
        }
    }

    pub fn repaint(&mut self, event_loop: &ActiveEventLoop, event: Repaint) {
        if let Some(viewer) = self
            .entries
            .values_mut()
            .find(|v| v.runner.owns(event.window))
        {
            viewer.runner.user_event(event_loop, Event::Repaint(event));
        }
    }

    pub fn adopt_detached(&mut self) -> bool {
        let mut detached = Vec::new();
        for viewer in self.entries.values_mut() {
            detached.extend(viewer.runner.take_detached_viewers());
        }
        let adopted = !detached.is_empty();
        for runner in detached {
            self.entries.insert(
                format!("detached:{}", uuid::Uuid::new_v4()),
                ManagedViewer {
                    runner,
                    mode: ViewerWindowMode::Separate,
                    done: None,
                },
            );
        }
        adopted
    }

    pub fn retire(&mut self, event_loop: &ActiveEventLoop) {
        self.entries.retain(|_, viewer| {
            if viewer.runner.closed() {
                viewer.finish(event_loop);
                false
            } else {
                true
            }
        });
    }

    pub fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) -> Option<Instant> {
        let mut wake = None::<Instant>;
        for viewer in self.entries.values_mut() {
            event_loop.set_control_flow(ControlFlow::Wait);
            viewer.runner.about_to_wait(event_loop);
            if let ControlFlow::WaitUntil(at) = event_loop.control_flow() {
                wake = Some(wake.map_or(at, |old| old.min(at)));
            }
        }
        wake
    }

    pub fn exiting(&mut self, event_loop: &ActiveEventLoop) {
        for viewer in self.entries.values_mut() {
            viewer.finish(event_loop);
        }
        self.entries.clear();
    }
}
