//! Saving the config, one write at a time.

use super::App;
use super::jobs::JobDone;

/// One in-flight config save, or the want of one.
///
/// `Running { dirty }` means the write is in flight and `dirty` says whether a
/// change arrived after it started; that change starts the next write when this
/// one finishes.
pub(super) enum Save {
    Idle,
    Running { dirty: bool },
}

impl Save {
    /// Ask for a save. True when one must be spawned: none was running, or the
    /// previous one just finished with more changes owed.
    const fn queue(&mut self) -> bool {
        match self {
            Self::Idle => {
                *self = Self::Running { dirty: false };
                true
            }
            Self::Running { dirty } => {
                *dirty = true;
                false
            }
        }
    }

    /// The running save finished. True when changes arrived meanwhile, so a
    /// fresh save is owed.
    pub(super) const fn finished(&mut self) -> bool {
        let dirty = matches!(self, Self::Running { dirty: true });
        *self = Self::Idle;
        dirty
    }
}

impl App {
    pub(crate) fn queue_save(&mut self) {
        if self.save.queue() {
            self.spawn_save();
        }
    }

    /// Whether a save of the config or the credentials is still running or owed.
    pub(crate) fn saving(&self) -> bool {
        matches!(self.save, Save::Running { .. }) || self.login_state.files.busy()
    }

    fn spawn_save(&self) {
        let stored = crate::config::Stored {
            config: self.config.clone(),
            private: self.private.clone(),
        };
        let path = self.config_path.clone();
        self.spawn_job(
            async move { JobDone::SaveFinished(crate::config::save(&path, stored).await) },
        );
    }
}

#[cfg(all(test, not(miri)))]
mod tests {
    use super::*;

    /// A change that arrives mid-write does not start a second write; it marks
    /// the running one dirty and the completion starts exactly one more.
    #[test]
    fn a_save_queued_while_running_is_coalesced() {
        let mut save = Save::Idle;
        assert!(save.queue(), "an idle save starts");
        assert!(matches!(save, Save::Running { dirty: false }));
        assert!(!save.queue(), "a second request only marks dirty");
        assert!(matches!(save, Save::Running { dirty: true }));

        assert!(save.finished(), "the dirty request is still owed");
        assert!(matches!(save, Save::Idle));
        assert!(save.queue(), "so exactly one more save starts");
        assert!(!save.finished(), "a clean finish owes nothing");
        assert!(matches!(save, Save::Idle));
    }
}
