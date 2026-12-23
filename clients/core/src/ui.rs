//! OS-neutral pill / UI bridge. The runner pushes [`UiState`] each loop and
//! applies the actions the UI queued. Windows draws the real pill; tests use
//! a fake.

/// One safety confirmation waiting on the pill.
#[derive(Debug, Clone, PartialEq)]
pub struct UiConfirm {
    pub summary: String,
    pub seconds_left: f64,
}

/// What the pill (or a fake) should show this iteration.
#[derive(Debug, Clone, PartialEq)]
pub struct UiState {
    pub status: String,
    pub in_control: bool,
    pub confirm: Option<UiConfirm>,
}

/// A click (or equivalent) the runner applies to the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiAction {
    TakeControl,
    GiveBack,
    Approve,
    Deny,
    Disconnect,
}

/// Session loop polls this; the Windows pill runs on its own thread.
pub trait UiBridge {
    fn show(&self, state: &UiState);
    fn actions(&self) -> Vec<UiAction>;
}
