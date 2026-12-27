crate::ui::state::global_state! {
    /// Hides notifications, nothing else (`privacy::streaming` hides what viewers shouldn't see).
    pub fn silent_mode() -> bool = false;
}
