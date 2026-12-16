//! Cancellation-safe RAII guard for held mouse buttons and keyboard keys.

use std::sync::Arc;

use crate::traits::InputInjector;
use crate::types::{ClickButton, HeldInput};

/// RAII guard that tracks held mouse buttons and keyboard keys and releases them
/// in reverse press order (LIFO) when [`Self::release_now`] is awaited or when
/// the guard is dropped (e.g. on future cancellation).
pub struct OwnedInputGuard<B: InputInjector + ?Sized + 'static> {
    backend: Arc<B>,
    order: Vec<HeldInput>,
    disarmed: bool,
}

impl<B: InputInjector + ?Sized + 'static> OwnedInputGuard<B> {
    /// Creates a new armed guard bound to `backend`.
    #[must_use]
    pub fn new(backend: Arc<B>) -> Self {
        Self {
            backend,
            order: Vec::new(),
            disarmed: false,
        }
    }

    /// Records `button` as held for LIFO cleanup.
    pub fn track_button(&mut self, button: ClickButton) {
        self.order.push(HeldInput::Button(button));
    }

    /// Records `key` as held for LIFO cleanup.
    pub fn track_key(&mut self, key: impl Into<String>) {
        self.order.push(HeldInput::Key(key.into()));
    }

    /// Disarms the guard so [`Drop`] performs no cleanup.
    pub fn disarm(&mut self) {
        self.disarmed = true;
        self.order.clear();
    }

    /// Releases all tracked inputs in reverse press order (LIFO) and disarms the guard.
    pub async fn release_now(mut self) {
        self.disarmed = true;
        let items: Vec<HeldInput> = self.order.drain(..).rev().collect();
        let backend = Arc::clone(&self.backend);
        release_items(&*backend, &items).await;
    }
}

impl<B: InputInjector + ?Sized + 'static> Drop for OwnedInputGuard<B> {
    fn drop(&mut self) {
        if self.disarmed || self.order.is_empty() {
            return;
        }
        let items: Vec<HeldInput> = self.order.drain(..).rev().collect();
        let backend = Arc::clone(&self.backend);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                release_items(&*backend, &items).await;
            });
        }
    }
}

async fn release_items<B: InputInjector + ?Sized>(backend: &B, items: &[HeldInput]) {
    for item in items {
        match item {
            HeldInput::Button(btn) => {
                let _ = backend.mouse_up_current(*btn).await;
            }
            HeldInput::Key(key) => {
                let _ = backend.key_up(key).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::error::{CuError, CuResult};
    use crate::traits::BoxFuture;
    use crate::types::{ExecResult, InputState};

    fn ok_result() -> ExecResult {
        ExecResult {
            status: "ok".into(),
            output: String::new(),
            error: String::new(),
            returncode: 0,
        }
    }

    #[derive(Default)]
    struct MockInjector {
        releases: Mutex<Vec<String>>,
    }

    impl MockInjector {
        fn releases(&self) -> Vec<String> {
            self.releases
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }
    }

    impl InputInjector for MockInjector {
        fn click(
            &self,
            _x: i32,
            _y: i32,
            _button: ClickButton,
            _double: bool,
        ) -> BoxFuture<'_, CuResult<ExecResult>> {
            Box::pin(async { Ok(ok_result()) })
        }

        fn mouse_move(&self, _x: i32, _y: i32) -> BoxFuture<'_, CuResult<ExecResult>> {
            Box::pin(async { Ok(ok_result()) })
        }

        fn mouse_down(
            &self,
            _x: i32,
            _y: i32,
            _button: ClickButton,
        ) -> BoxFuture<'_, CuResult<ExecResult>> {
            Box::pin(async { Ok(ok_result()) })
        }

        fn mouse_up(
            &self,
            _x: i32,
            _y: i32,
            button: ClickButton,
        ) -> BoxFuture<'_, CuResult<ExecResult>> {
            Box::pin(async move {
                self.releases
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(format!("button:{button:?}"));
                Ok(ok_result())
            })
        }

        fn mouse_up_current(&self, button: ClickButton) -> BoxFuture<'_, CuResult<ExecResult>> {
            Box::pin(async move {
                self.releases
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(format!("button:{button:?}"));
                Ok(ok_result())
            })
        }

        fn scroll(&self, _x: i32, _y: i32, _clicks: i32) -> BoxFuture<'_, CuResult<ExecResult>> {
            Box::pin(async { Ok(ok_result()) })
        }

        fn type_text(
            &self,
            _text: &str,
            _press_enter: bool,
        ) -> BoxFuture<'_, CuResult<ExecResult>> {
            Box::pin(async { Ok(ok_result()) })
        }

        fn key_press(&self, _key: &str, _hold_ms: u32) -> BoxFuture<'_, CuResult<ExecResult>> {
            Box::pin(async { Ok(ok_result()) })
        }

        fn key_down(&self, _key: &str) -> BoxFuture<'_, CuResult<ExecResult>> {
            Box::pin(async { Ok(ok_result()) })
        }

        fn key_up(&self, key: &str) -> BoxFuture<'_, CuResult<ExecResult>> {
            let owned = key.to_string();
            Box::pin(async move {
                self.releases
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(format!("key:{owned}"));
                Ok(ok_result())
            })
        }

        fn hotkey(&self, _keys: &[String]) -> BoxFuture<'_, CuResult<ExecResult>> {
            Box::pin(async { Err(CuError::Unsupported("unused".into())) })
        }
    }

    #[tokio::test]
    async fn release_now_releases_in_reverse_lifo_order() {
        let backend = Arc::new(MockInjector::default());
        let mut guard = OwnedInputGuard::new(Arc::clone(&backend));
        guard.track_key("ctrl");
        guard.track_button(ClickButton::Left);
        guard.track_key("shift");

        guard.release_now().await;

        assert_eq!(
            backend.releases(),
            vec!["key:shift", "button:Left", "key:ctrl"]
        );
    }

    #[tokio::test]
    async fn drop_on_cancelled_future_spawns_lifo_cleanup() {
        let backend = Arc::new(MockInjector::default());
        let mut guard = OwnedInputGuard::new(Arc::clone(&backend));
        guard.track_button(ClickButton::Right);
        guard.track_key("alt");

        drop(guard);
        tokio::task::yield_now().await;
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        assert_eq!(backend.releases(), vec!["key:alt", "button:Right"]);
    }

    #[tokio::test]
    async fn disarm_skips_drop_cleanup() {
        let backend = Arc::new(MockInjector::default());
        let mut guard = OwnedInputGuard::new(Arc::clone(&backend));
        guard.track_key("ctrl");
        guard.disarm();
        drop(guard);
        tokio::task::yield_now().await;
        assert!(backend.releases().is_empty());
    }

    #[test]
    fn input_state_drain_lifo_clears_and_reverses() {
        let mut state = InputState::default();
        state.set_key_down("ctrl");
        state.set_button_down(ClickButton::Left);
        state.set_key_down("shift");

        let drained = state.drain_lifo();
        assert_eq!(
            drained,
            vec![
                HeldInput::Key("shift".to_string()),
                HeldInput::Button(ClickButton::Left),
                HeldInput::Key("ctrl".to_string()),
            ]
        );
        assert!(state.held_buttons().is_empty());
        assert!(state.held_keys().is_empty());
    }
}
