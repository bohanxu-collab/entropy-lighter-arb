//! [A] asyncio-equivalent primitives for a single-threaded tokio runtime (`current_thread` + `LocalSet`).
//!
//! Spec: INDEX.md §2 invariants 2-3; engine-1.md §6 + C1-6; engine-3.md §1.2-1.3 + C3-1.
//! Python: `asyncio.Lock` (3.10+: FIFO, `_waiters` deque, woken-but-not-yet-running waiter keeps the lock
//! "busy"), `engine._lock_free` (engine.py:418-427), `asyncio.Event` (level-triggered, latches until clear).
//!
//! Everything here is `!Send` by design (Rc/Cell). Do not use `tokio::sync::Mutex` for venue locks:
//! `try_lock` on a multi-threaded runtime is not equivalent (engine-1.md §6).

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

/// State of one queued `acquire()` (mirrors the asyncio future in `Lock._waiters`).
#[derive(Debug)]
pub struct WaiterSlot {
    /// Woken by `release()` (future done, not yet resumed). Still counts as a live waiter.
    pub woken: Cell<bool>,
    /// The acquiring future was dropped (= asyncio cancellation).
    pub cancelled: Cell<bool>,
    pub waker: RefCell<Option<Waker>>,
}

/// `asyncio.Lock` with Python 3.10+ semantics.
///
/// * `acquire()` takes the fast path iff `!locked && no non-cancelled waiter`; otherwise it queues FIFO.
/// * `release()` sets `locked = false` and wakes the FIRST non-cancelled waiter; until that waiter runs,
///   `locked()` is false but [`AsyncLock::lock_free`] is false (the C3-1 "another leg is in flight" case).
/// * Dropping a pending [`Acquire`] = cancellation: the slot is marked cancelled and removed; if it had
///   already been woken and the lock is free, the next waiter is woken (asyncio `_wake_up_first`).
///
/// Python 3.12 source reproduced (asyncio/locks.py): fast path `not _locked and all(w.cancelled() for w
/// in _waiters)`; a woken future stays in `_waiters` until its task resumes; `_wake_up_first` only wakes
/// the head if it is not already done. A cancelled waiter is removed at once here (Python removes it
/// when the cancelled task resumes, one loop hop later; cancelled entries never count as live, so the
/// observable `lock_free()` answer is identical).
#[derive(Debug, Default)]
pub struct AsyncLock {
    locked: Cell<bool>,
    waiters: RefCell<VecDeque<Rc<WaiterSlot>>>,
}

impl AsyncLock {
    pub fn new() -> Rc<Self> {
        Rc::new(AsyncLock::default())
    }
    /// `Lock.locked()`.
    pub fn locked(&self) -> bool {
        self.locked.get()
    }
    /// `Engine._lock_free(lk)`: not locked AND no non-cancelled waiter (woken waiters count).
    pub fn lock_free(&self) -> bool {
        !self.locked.get() && self.waiters.borrow().iter().all(|w| w.cancelled.get())
    }
    /// Number of live (non-cancelled) waiters (tests).
    pub fn waiter_count(&self) -> usize {
        self.waiters.borrow().iter().filter(|w| !w.cancelled.get()).count()
    }
    /// The non-suspending fast path used right after a `lock_free()` check with no await in between
    /// (`_evaluate` engine.py:594-595, `_hedge` 1722/1788). Returns `None` if it would have to wait.
    pub fn try_acquire(self: &Rc<Self>) -> Option<LockGuard> {
        if self.lock_free() {
            self.locked.set(true);
            Some(LockGuard { lock: Rc::clone(self) })
        } else {
            None
        }
    }
    /// `await lock.acquire()` (suspending; `_reconcile_venue` `async with`, top-up `async with`).
    pub fn acquire(self: &Rc<Self>) -> Acquire {
        Acquire { lock: Rc::clone(self), slot: None, done: false }
    }
    /// asyncio `Lock._wake_up_first`: wake the head waiter unless it is already done (woken).
    fn wake_up_first(&self) {
        let head = self.waiters.borrow().front().cloned();
        if let Some(w) = head {
            if !w.woken.get() && !w.cancelled.get() {
                w.woken.set(true);
                if let Some(wk) = w.waker.borrow_mut().take() {
                    wk.wake();
                }
            }
        }
    }
    /// `Lock.release()`. Called by `LockGuard::drop`; not public on purpose.
    fn release(&self) {
        debug_assert!(self.locked.get(), "Lock is not acquired.");
        if self.locked.get() {
            self.locked.set(false);
            self.wake_up_first();
        }
    }
    fn remove_slot(&self, slot: &Rc<WaiterSlot>) {
        let mut q = self.waiters.borrow_mut();
        if let Some(i) = q.iter().position(|w| Rc::ptr_eq(w, slot)) {
            q.remove(i);
        }
    }
}

/// Future returned by [`AsyncLock::acquire`]. Cancellation-safe (see type docs).
#[derive(Debug)]
pub struct Acquire {
    lock: Rc<AsyncLock>,
    slot: Option<Rc<WaiterSlot>>,
    done: bool,
}

impl Future for Acquire {
    type Output = LockGuard;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<LockGuard> {
        let this = &mut *self;
        assert!(!this.done, "Acquire polled after completion");
        match &this.slot {
            None => {
                // First poll = the synchronous start of the coroutine: fast path or queue.
                if this.lock.lock_free() {
                    this.lock.locked.set(true);
                    this.done = true;
                    return Poll::Ready(LockGuard { lock: Rc::clone(&this.lock) });
                }
                let slot = Rc::new(WaiterSlot {
                    woken: Cell::new(false),
                    cancelled: Cell::new(false),
                    waker: RefCell::new(Some(cx.waker().clone())),
                });
                this.lock.waiters.borrow_mut().push_back(Rc::clone(&slot));
                this.slot = Some(slot);
                Poll::Pending
            }
            Some(slot) => {
                if slot.woken.get() {
                    // `finally: self._waiters.remove(fut)`, then `self._locked = True`.
                    let slot = Rc::clone(slot);
                    this.lock.remove_slot(&slot);
                    this.slot = None;
                    debug_assert!(!this.lock.locked.get());
                    this.lock.locked.set(true);
                    this.done = true;
                    Poll::Ready(LockGuard { lock: Rc::clone(&this.lock) })
                } else {
                    *slot.waker.borrow_mut() = Some(cx.waker().clone());
                    Poll::Pending
                }
            }
        }
    }
}

impl Drop for Acquire {
    fn drop(&mut self) {
        // Cancellation of a queued acquire: remove the slot; `if not self._locked: self._wake_up_first()`.
        if self.done {
            return;
        }
        if let Some(slot) = self.slot.take() {
            slot.cancelled.set(true);
            self.lock.remove_slot(&slot);
            if !self.lock.locked.get() {
                self.lock.wake_up_first();
            }
        }
    }
}

/// Held lock. Dropping it releases (Python `finally: lk.release()`); it is `'static` so it can move from
/// the strategy task into the execution task (`_evaluate` -> `_execute_locked`, engine.py:594-617).
#[derive(Debug)]
pub struct LockGuard {
    lock: Rc<AsyncLock>,
}

impl LockGuard {
    pub fn lock(&self) -> &Rc<AsyncLock> {
        &self.lock
    }
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        self.lock.release();
    }
}

/// One `Event.wait()` future (asyncio `Event._waiters` entry).
#[derive(Debug)]
struct EventSlot {
    done: Cell<bool>,
    waker: RefCell<Option<Waker>>,
}

/// `asyncio.Event`: `set()` latches until `clear()`; many sets coalesce; `wait()` returns at once when set.
/// A waiter woken by `set()` returns even if `clear()` runs before it resumes (asyncio resolves each
/// waiter's future in `set()`).
#[derive(Debug, Default)]
pub struct Event {
    flag: Cell<bool>,
    waiters: RefCell<Vec<Rc<EventSlot>>>,
}

/// Future of [`Event::wait`]; dropping it removes the waiter (cancellation).
struct EventWait<'a> {
    ev: &'a Event,
    slot: Option<Rc<EventSlot>>,
}

impl Future for EventWait<'_> {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let this = &mut *self;
        match &this.slot {
            None => {
                if this.ev.flag.get() {
                    return Poll::Ready(());
                }
                let slot = Rc::new(EventSlot { done: Cell::new(false), waker: RefCell::new(Some(cx.waker().clone())) });
                this.ev.waiters.borrow_mut().push(Rc::clone(&slot));
                this.slot = Some(slot);
                Poll::Pending
            }
            Some(slot) => {
                if slot.done.get() {
                    this.slot = None;
                    Poll::Ready(())
                } else {
                    *slot.waker.borrow_mut() = Some(cx.waker().clone());
                    Poll::Pending
                }
            }
        }
    }
}

impl Drop for EventWait<'_> {
    fn drop(&mut self) {
        if let Some(slot) = self.slot.take() {
            self.ev.waiters.borrow_mut().retain(|w| !Rc::ptr_eq(w, &slot));
        }
    }
}

impl Event {
    pub fn new() -> Rc<Self> {
        Rc::new(Event::default())
    }
    pub fn set(&self) {
        if !self.flag.get() {
            self.flag.set(true);
            let ws: Vec<Rc<EventSlot>> = std::mem::take(&mut *self.waiters.borrow_mut());
            for w in ws {
                w.done.set(true);
                if let Some(wk) = w.waker.borrow_mut().take() {
                    wk.wake();
                }
            }
        }
    }
    pub fn clear(&self) {
        self.flag.set(false);
    }
    pub fn is_set(&self) -> bool {
        self.flag.get()
    }
    /// Number of pending `wait()` futures (tests).
    pub fn waiter_count(&self) -> usize {
        self.waiters.borrow().len()
    }
    /// `await event.wait()`.
    pub async fn wait(&self) {
        EventWait { ev: self, slot: None }.await
    }
    /// `asyncio.wait_for(event.wait(), timeout=secs)`: true if the event was (or became) set, false on timeout.
    // PY-QUIRK: Python 3.12 `wait_for` with `timeout <= 0` wraps the coroutine in a task and cancels it
    // before it ever runs, so it raises TimeoutError even when the event is already set -> false here.
    pub async fn wait_timeout(&self, secs: f64) -> bool {
        if secs.is_nan() || secs <= 0.0 {
            return false;
        }
        if self.flag.get() {
            return true;
        }
        let dur = if secs.is_finite() && secs < 1e12 {
            std::time::Duration::from_secs_f64(secs)
        } else {
            std::time::Duration::from_secs(1_000_000_000)
        };
        tokio::time::timeout(dur, self.wait()).await.is_ok()
    }
}

/// `await asyncio.sleep(secs)` (negative -> 0). Uses tokio time (pausable in tests).
pub async fn sleep(secs: f64) {
    let s = if secs.is_finite() { secs.clamp(0.0, 1e12) } else if secs > 0.0 { 1e12 } else { 0.0 };
    tokio::time::sleep(std::time::Duration::from_secs_f64(s)).await
}

/// A spawned local task with its asyncio task name (`book-entropy`, `strategy`, ...; engine-1.md §5.4).
#[derive(Debug)]
pub struct NamedTask {
    pub name: String,
    pub handle: tokio::task::JoinHandle<()>,
}

/// `asyncio.create_task(coro, name=name)` on the current `LocalSet`.
pub fn spawn_named<F>(name: &str, fut: F) -> NamedTask
where
    F: Future<Output = ()> + 'static,
{
    NamedTask { name: name.to_string(), handle: tokio::task::spawn_local(fut) }
}

/// Future that is ready once every handle `is_finished()`. It never consumes a handle's output
/// (on the current-thread runtime a handle cannot finish between the check and the poll), so the
/// handles can still be awaited or aborted afterwards.
struct AllFinished<'a> {
    handles: &'a mut [tokio::task::JoinHandle<()>],
}

impl Future for AllFinished<'_> {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let mut all = true;
        for h in self.handles.iter_mut() {
            if h.is_finished() {
                continue;
            }
            all = false;
            // Registers our waker as the join waker. Ready here would mean the task finished between
            // `is_finished()` and this poll, impossible on one thread; the output (unit) is then lost,
            // which only matters to a later await of the same handle.
            let _ = Pin::new(h).poll(cx);
        }
        if all {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

/// `asyncio.wait(handles, timeout=secs)` without cancelling anything (shutdown step 2, engine.py:349-352).
/// Returns true if all finished in time. Handles stay awaitable (their output is not consumed).
pub async fn wait_all_timeout(handles: &mut [tokio::task::JoinHandle<()>], secs: f64) -> bool {
    if handles.iter().all(|h| h.is_finished()) {
        return true;
    }
    let s = if secs.is_finite() { secs.clamp(0.0, 1e12) } else { 1e12 };
    tokio::time::timeout(std::time::Duration::from_secs_f64(s), AllFinished { handles }).await.is_ok()
}
