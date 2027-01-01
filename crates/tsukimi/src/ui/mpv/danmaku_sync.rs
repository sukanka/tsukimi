use std::cell::Cell;

/// A cache refill can precede the first frame at the new playback position.
#[derive(Clone, Copy, Default)]
enum SeekState {
    #[default]
    Idle,
    Seeking {
        observed_ms: Option<f64>,
    },
    /// mpv restarted before a usable position was available.
    AwaitingPosition,
}

#[derive(Default)]
pub struct DanmakuSync {
    state: Cell<SeekState>,
}

impl DanmakuSync {
    pub fn reset(&self) {
        self.state.set(SeekState::Idle);
    }

    pub fn begin_seek(&self) {
        self.state.set(SeekState::Seeking { observed_ms: None });
    }

    pub fn is_pending(&self) -> bool {
        !matches!(self.state.get(), SeekState::Idle)
    }

    pub fn observe_position(&self, time_millis: f64) -> Option<f64> {
        match self.state.get() {
            SeekState::Idle => None,
            SeekState::Seeking { .. } => {
                self.state.set(SeekState::Seeking {
                    observed_ms: Some(time_millis),
                });
                None
            }
            SeekState::AwaitingPosition => {
                self.reset();
                Some(time_millis)
            }
        }
    }

    pub fn finish_seek(&self, event_position: f64) -> Option<f64> {
        let SeekState::Seeking { observed_ms } = self.state.get() else {
            return None;
        };
        // The position observed by the seek bar is rounded to whole seconds.
        let position = (event_position.is_finite() && event_position > 0.0)
            .then_some(event_position)
            .or(observed_ms);
        if position.is_some() {
            self.reset();
        } else {
            self.state.set(SeekState::AwaitingPosition);
        }
        position
    }
}
