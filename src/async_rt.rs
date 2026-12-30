//! Part of every patch with an edited `async fn`.
//!
//! Callers were compiled for the future of the old version, whose size and
//! layout they rely on. That future therefore stays where it is and becomes a
//! handle: the first poll moves the arguments out of it into a future of the
//! new version, which later polls run and a drop cancels. A future does not
//! move once polled, so its address identifies it.
extern crate std;
use std::boxed::Box;
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};

/// (function, address of the old future) -> the new future
type Running = BTreeMap<(usize, usize), usize>;
static RUNNING: Mutex<Running> = Mutex::new(BTreeMap::new());

fn running() -> MutexGuard<'static, Running> {
    RUNNING.lock().unwrap_or_else(PoisonError::into_inner)
}

// State numbers that rustc gives every future.
const UNRESUMED: u32 = 0;
const RETURNED: u32 = 1;
const PANICKED: u32 = 2;

unsafe fn state((at, size): (usize, usize), old: *mut u8) -> u32 {
    let mut v = 0u32;
    unsafe { std::ptr::copy_nonoverlapping(old.add(at), (&raw mut v).cast(), size) };
    v
}

unsafe fn set_state((at, size): (usize, usize), old: *mut u8, v: u32) {
    unsafe { std::ptr::copy_nonoverlapping((&raw const v).cast(), old.add(at), size) };
}

pub unsafe fn poll<F: Future>(
    id: usize,
    tag: (usize, usize),
    old: *mut u8,
    cx: *mut u8,
    make: impl FnOnce(*mut u8) -> F,
) -> Poll<F::Output> {
    let key = (id, old as usize);
    let known = running().get(&key).copied();
    let new = match known {
        Some(p) => p as *mut F,
        None => match unsafe { state(tag, old) } {
            UNRESUMED => {
                // From here on the arguments belong to the new future.
                unsafe { set_state(tag, old, RETURNED) };
                let p = Box::into_raw(Box::new(make(old)));
                running().insert(key, p as usize);
                p
            }
            RETURNED => panic!("`async fn` resumed after completion"),
            _ => panic!("`async fn` resumed after panicking"),
        },
    };
    /// Ends the future when it completes or panics.
    struct End<F>((usize, usize), *mut F, (usize, usize), *mut u8, u32);
    impl<F> Drop for End<F> {
        fn drop(&mut self) {
            running().remove(&self.0);
            unsafe {
                set_state(self.2, self.3, self.4);
                drop(Box::from_raw(self.1));
            }
        }
    }
    let mut end = End(key, new, tag, old, PANICKED);
    let r = unsafe { Pin::new_unchecked(&mut *new).poll(&mut *cx.cast::<Context<'_>>()) };
    if r.is_ready() {
        end.4 = RETURNED;
    } else {
        std::mem::forget(end);
    }
    r
}

/// The old future could be sent to other threads, so the new one must be too.
pub unsafe fn poll_send<F: Future + Send>(
    id: usize,
    tag: (usize, usize),
    old: *mut u8,
    cx: *mut u8,
    make: impl FnOnce(*mut u8) -> F,
) -> Poll<F::Output> {
    unsafe { poll(id, tag, old, cx, make) }
}

pub unsafe fn cancel<F: Future>(id: usize, tag: (usize, usize), old: *mut u8, make: impl FnOnce(*mut u8) -> F) {
    let known = running().remove(&(id, old as usize));
    unsafe {
        if let Some(p) = known {
            drop(Box::from_raw(p as *mut F));
        } else if state(tag, old) == UNRESUMED {
            drop(make(old));
        }
    }
}
