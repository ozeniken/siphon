//! A value with a change generation and the tasks that wait for it.

use std::cell::Cell;
use std::cell::Ref;
use std::cell::RefCell;
use std::cell::RefMut;
use std::rc::Rc;

use crate::spool::ConsumerWake;
use crate::spool::WakeSet;
use crate::utils::Generation;

/// A value, a change generation and the tasks waiting for changes.
///
/// The generation is the truth a watcher compares; waking it is only an
/// optimization, so a wake that arrives between a check and a park costs a poll
/// rather than a lost change.
pub struct Watch<T> {
    value: RefCell<T>,
    generation: Cell<Generation>,
    wakes: WakeSet,
}

impl<T> Watch<T> {
    pub fn new(value: T) -> Self {
        Self {
            value: RefCell::new(value),
            generation: Cell::new(Generation::default()),
            wakes: WakeSet::default(),
        }
    }

    pub fn borrow(&self) -> Ref<'_, T> {
        self.value.borrow()
    }

    pub fn borrow_mut(&self) -> RefMut<'_, T> {
        self.value.borrow_mut()
    }

    /// Announce that the value changed: bump the generation and wake the
    /// subscribers.
    pub fn changed(&self) {
        let mut generation = self.generation.get();
        generation.bump();
        self.generation.set(generation);
        self.wake();
    }

    /// Wakes the subscribers for something other than a change of the value.
    pub fn wake(&self) {
        self.wakes.wake_all();
    }

    pub const fn generation(&self) -> Generation {
        self.generation.get()
    }

    pub fn subscribe(&self, wake: &Rc<ConsumerWake>) {
        self.wakes.register(wake);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The generation is the truth a watcher compares, and one change latches one
    /// wake for each subscriber.
    #[test]
    fn a_change_bumps_the_generation_and_wakes_every_subscriber() {
        let watch = Watch::new(1);
        let first = ConsumerWake::new();
        let second = ConsumerWake::new();
        watch.subscribe(&first);
        watch.subscribe(&second);

        let before = watch.generation();
        watch.changed();
        assert_ne!(watch.generation(), before);
        assert!(first.take_signal());
        assert!(second.take_signal());
        assert!(!second.take_signal(), "the wake latches once");

        *watch.borrow_mut() = 2;
        assert_eq!(*watch.borrow(), 2);
    }

    /// Dropping a wait future after one poll must not lose a later signal: the
    /// latch is checked before parking and again after.
    #[test]
    fn a_canceled_wait_keeps_the_signal() {
        compio::runtime::Runtime::new().unwrap().block_on(async {
            let wake = ConsumerWake::new();
            assert!(
                futures_util::future::poll_immediate(wake.wait())
                    .await
                    .is_none(),
                "nothing signaled yet"
            );
            wake.wake();
            wake.wait().await;
        });
    }
}
