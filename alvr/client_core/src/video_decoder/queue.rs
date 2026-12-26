//! One producer (ImageReader) and one display consumer. Only the consumer can
//! release the image previously borrowed by Vulkan.
use alvr_common::parking_lot::{Condvar, Mutex};
use std::{collections::VecDeque, time::Instant};

#[derive(Default, Debug, Clone, Copy)]
pub struct QueueDrops {
    pub trims: u32,
    pub overflow: u32,
    pub errors: u32,
}

struct State<T> {
    pending: VecDeque<T>,
    borrowed: Option<T>,
    drops: QueueDrops,
    closed: bool,
}

pub(super) struct ImageQueue<T> {
    state: Mutex<State<T>>,
    available: Condvar,
    limit: usize,
}

impl<T> ImageQueue<T> {
    pub(super) fn new(limit: usize) -> Self {
        Self {
            state: Mutex::new(State {
                pending: VecDeque::with_capacity(limit + 1),
                borrowed: None,
                drops: QueueDrops::default(),
                closed: false,
            }),
            available: Condvar::new(),
            limit,
        }
    }

    pub(super) fn push(&self, image: T) {
        let mut state = self.state.lock();
        if state.closed {
            return;
        }
        // Keep the original limit, including the image still in use.
        if state.pending.len() + usize::from(state.borrowed.is_some()) > self.limit
            && state.pending.pop_front().is_some()
        {
            state.drops.overflow += 1;
        }
        let wake = state.pending.is_empty();
        state.pending.push_back(image);
        drop(state);
        if wake {
            self.available.notify_one();
        }
    }

    pub(super) fn discard(&self, all: bool) {
        let mut state = self.state.lock();
        let before = state.pending.len();
        if all {
            state.pending.clear();
        } else {
            state.pending.pop_front();
        }
        state.drops.errors += (before - state.pending.len()) as u32;
    }

    pub(super) fn close(&self) {
        let mut state = self.state.lock();
        state.closed = true;
        state.pending.clear();
        drop(state);
        self.available.notify_one();
    }

    /// Transfer the last consumer borrow to a GPU completion callback.
    pub(super) fn take_borrowed(&self) -> Option<T> {
        self.state.lock().borrowed.take()
    }

    pub(super) fn next<R>(
        &self,
        deadline: Option<Instant>,
        trim: impl FnOnce(&VecDeque<T>) -> Option<usize>,
        read: impl FnOnce(&T) -> R,
    ) -> (Option<R>, QueueDrops) {
        let mut state = self.state.lock();
        state.borrowed = None;
        if let Some(until) = deadline {
            self.available.wait_while_until(
                &mut state,
                |s| s.pending.is_empty() && !s.closed,
                until,
            );
        }
        // Sample the buffering average once per display request. A high
        // average from an earlier burst cannot discard the last ready image.
        if let Some(index) = trim(&state.pending) {
            if state.pending.len() > 1 && state.pending.remove(index).is_some() {
                state.drops.trims += 1;
            }
        }
        state.borrowed = state.pending.pop_front();
        let result = state.borrowed.as_ref().map(read);
        (result, std::mem::take(&mut state.drops))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::Arc, thread, time::Duration};

    #[test]
    fn immediately_ready_even_with_an_expired_deadline_and_no_last_frame_trim() {
        let q = ImageQueue::new(3);
        q.push(42);
        let (value, drops) = q.next(Some(Instant::now()), |_| Some(0), |v| *v);
        assert_eq!(value, Some(42));
        assert_eq!(drops.trims, 0);
        assert_eq!(q.next(None, |_| None, |v| *v).0, None);
    }

    #[test]
    fn notification_timeout_and_close() {
        let q = Arc::new(ImageQueue::new(3));
        let other = q.clone();
        let producer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(10));
            other.push(17);
        });
        let until = Instant::now() + Duration::from_secs(2);
        assert_eq!(q.next(Some(until), |_| None, |v| *v).0, Some(17));
        producer.join().unwrap();
        let short = Instant::now() + Duration::from_millis(2);
        assert_eq!(q.next(Some(short), |_| None, |v| *v).0, None);
        assert!(Instant::now() >= short);
        q.close();
        q.push(99);
        assert_eq!(q.next(Some(until), |_| None, |v| *v).0, None);
        assert!(Instant::now() < until);
    }

    #[test]
    fn submitted_image_survives_dequeue_overflow_and_shutdown() {
        let q = ImageQueue::new(1);
        let held = Arc::new(7);
        q.push(held.clone());
        q.next(None, |_| None, |_| ());
        let submitted = q.take_borrowed().unwrap();
        assert!(q.take_borrowed().is_none());
        for i in 0..6 {
            q.push(Arc::new(i));
        }
        q.next(None, |_| None, |_| ());
        q.close();
        drop(q);
        assert_eq!(Arc::strong_count(&held), 2);
        drop(submitted);
        assert_eq!(Arc::strong_count(&held), 1);
    }

    #[test]
    fn close_preserves_last_borrow_until_consumer_releases_it() {
        let q = ImageQueue::new(1);
        let held = Arc::new(7);
        q.push(held.clone());
        q.next(None, |_| None, |_| ());
        q.close();
        assert_eq!(Arc::strong_count(&held), 2);
        assert_eq!(q.next(None, |_| None, |v| **v).0, None);
        assert_eq!(Arc::strong_count(&held), 1);
    }

    #[test]
    fn producer_cannot_recycle_borrow_and_counts_only_discarded_images() {
        let q = ImageQueue::new(2);
        let held = Arc::new(0);
        q.push(held.clone());
        q.next(None, |_| None, |_| ());
        for i in 1..=3 {
            q.push(Arc::new(i));
        }
        q.discard(false);
        q.discard(true);
        q.discard(true);
        assert_eq!(Arc::strong_count(&held), 2);
        let (value, drops) = q.next(None, |_| None, |v| **v);
        assert_eq!(value, None);
        assert_eq!((drops.overflow, drops.errors), (1, 2));
        assert_eq!(Arc::strong_count(&held), 1);
        for i in 1..=3 {
            q.push(Arc::new(i));
        }
        let (value, drops) = q.next(None, |_| Some(1), |v| **v);
        assert_eq!(value, Some(1));
        assert_eq!((drops.trims, drops.overflow, drops.errors), (1, 0, 0));
        assert_eq!(q.next(None, |_| None, |v| **v).0, Some(3));
    }
}
