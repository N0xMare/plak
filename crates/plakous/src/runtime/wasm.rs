//! A [`Runtime`] for `wasm32` in a JavaScript host: a Worker or Durable
//! Object, a browser or Node. Tasks run on the host's event loop through
//! `wasm-bindgen-futures`, sleeps are `setTimeout` timers, monotonic time is
//! `performance.now()` and wall time is `Date.now()`.

use std::cell::Cell;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use futures_util::future::{AbortHandle, Abortable};
use plakous_model::{Clock, Runtime, RuntimeSleep, RuntimeTask, SpawnedTask, Timestamp};
use wasm_bindgen::JsCast as _;
use wasm_bindgen::prelude::*;

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = performance, js_name = now)]
    fn monotonic_millis() -> f64;
    #[wasm_bindgen(js_name = setTimeout)]
    fn install_timer(callback: &js_sys::Function, millis: f64) -> JsValue;
    #[wasm_bindgen(js_name = clearTimeout)]
    fn clear_timer(id: &JsValue);
}

/// The host event loop's runtime. Each task it spawns runs in its scope
/// ([`super::scope`]) with a [`WasmUtcClock`], as its spawner did.
pub struct WasmRuntime {
    this: Weak<WasmRuntime>,
    origin: f64,
    last_micros: AtomicU64,
    /// Sleeps this runtime has pending.
    timers: Arc<AtomicUsize>,
}

impl WasmRuntime {
    /// A runtime whose monotonic time starts now.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new_cyclic(|this| Self {
            this: this.clone(),
            origin: monotonic_millis(),
            last_micros: AtomicU64::new(0),
            timers: Arc::new(AtomicUsize::new(0)),
        })
    }

    /// The sleeps pending on this runtime, such as a session's lease
    /// heartbeat. A host can keep its object in memory while any is.
    #[must_use]
    pub fn pending_timers(&self) -> usize {
        self.timers.load(Ordering::Relaxed)
    }
}

/// Counts one pending runtime sleep until it is dropped.
struct Pending(Arc<AtomicUsize>);

impl Pending {
    fn new(count: &Arc<AtomicUsize>) -> Self {
        count.fetch_add(1, Ordering::Relaxed);
        Self(count.clone())
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Runtime for WasmRuntime {
    fn spawn(&self, task: RuntimeTask) -> Box<dyn SpawnedTask> {
        let (abort, registration) = AbortHandle::new_pair();
        let finished = Rc::new(Cell::new(false));
        let flag = finished.clone();
        // A spawned task runs in this runtime's scope, as its spawner did:
        // shared code, such as the MCP client's timeouts, reads it there.
        let this = self.this.upgrade();
        wasm_bindgen_futures::spawn_local(async move {
            let task = Abortable::new(task, registration);
            match this {
                Some(runtime) => {
                    let _ = super::scope(runtime, Arc::new(WasmUtcClock), task).await;
                }
                None => {
                    let _ = task.await;
                }
            }
            flag.set(true);
        });
        Box::new(Task { abort, finished })
    }

    fn sleep(&self, duration: Duration) -> RuntimeSleep {
        let pending = Pending::new(&self.timers);
        let timer = sleep(duration);
        Box::pin(async move {
            timer.await;
            drop(pending);
        })
    }

    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "elapsed milliseconds are finite and non-negative"
    )]
    fn now(&self) -> Duration {
        let micros = ((monotonic_millis() - self.origin) * 1000.0) as u64;
        Duration::from_micros(
            self.last_micros
                .fetch_max(micros, Ordering::Relaxed)
                .max(micros),
        )
    }
}

/// The subscription gate's elapsed time: the runtime's clamped monotonic
/// clock, never `std::time::Instant`, which JavaScript hosts do not provide.
impl plakous_model::subscription_limit::SubscriptionGateClock for WasmRuntime {
    fn now(&self) -> Duration {
        Runtime::now(self)
    }
}

struct Task {
    abort: AbortHandle,
    finished: Rc<Cell<bool>>,
}

impl SpawnedTask for Task {
    fn abort(&self) {
        self.abort.abort();
    }

    fn is_finished(&self) -> bool {
        self.finished.get()
    }
}

struct TimerState {
    ready: Cell<bool>,
    waker: Cell<Option<Waker>>,
}

/// Resolves after `duration` on a host timer, which dropping clears.
pub fn sleep(duration: Duration) -> impl Future<Output = ()> {
    let state = Rc::new(TimerState {
        ready: Cell::new(false),
        waker: Cell::new(None),
    });
    let signal = state.clone();
    let callback = Closure::<dyn FnMut()>::new(move || {
        signal.ready.set(true);
        if let Some(waker) = signal.waker.take() {
            waker.wake();
        }
    });
    let millis = (duration.as_secs_f64() * 1000.0)
        .ceil()
        .min(f64::from(i32::MAX));
    let id = install_timer(callback.as_ref().unchecked_ref(), millis);
    Timer {
        state,
        id,
        _callback: callback,
    }
}

struct Timer {
    state: Rc<TimerState>,
    id: JsValue,
    _callback: Closure<dyn FnMut()>,
}

impl Future for Timer {
    type Output = ();

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<()> {
        if self.state.ready.get() {
            Poll::Ready(())
        } else {
            self.state.waker.set(Some(context.waker().clone()));
            Poll::Pending
        }
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        clear_timer(&self.id);
    }
}

/// Resolves once the host's event loop ran a turn (a zero timer), so the
/// I/O and calls queued behind synchronous work, a stop among them, are
/// delivered. Unlike [`sleep`] it is `Send`: only a shared flag crosses.
pub fn yield_now() -> impl Future<Output = ()> + Send {
    #[derive(Default)]
    struct Turn {
        done: bool,
        waker: Option<Waker>,
    }
    fn lock(turn: &std::sync::Mutex<Turn>) -> std::sync::MutexGuard<'_, Turn> {
        turn.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    let turn = Arc::new(std::sync::Mutex::new(Turn::default()));
    let signal = Arc::clone(&turn);
    wasm_bindgen_futures::spawn_local(async move {
        sleep(Duration::ZERO).await;
        let mut turn = lock(&signal);
        turn.done = true;
        if let Some(waker) = turn.waker.take() {
            waker.wake();
        }
    });
    std::future::poll_fn(move |context| {
        let mut turn = lock(&turn);
        if turn.done {
            Poll::Ready(())
        } else {
            turn.waker = Some(context.waker().clone());
            Poll::Pending
        }
    })
}

/// UTC wall time from the host's `Date.now()`, at millisecond resolution.
#[derive(Clone, Copy, Debug, Default)]
pub struct WasmUtcClock;

impl Clock for WasmUtcClock {
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::expect_used,
        reason = "Date.now() is a non-negative integral millisecond count"
    )]
    fn now(&self) -> Timestamp {
        let millis = js_sys::Date::now() as u64;
        Timestamp::new(millis / 1000, ((millis % 1000) * 1_000_000) as u32)
            .expect("fractional milliseconds fit a timestamp")
    }
}
