#[derive(Debug, thiserror::Error)]
pub enum PlanError {
    #[error("expected {want} replies, got {got}")]
    Replies { want: usize, got: usize },

    #[error("reply for {address:#x}: expected {want} units, got {got}")]
    ReplyLength {
        address: u64,
        want: usize,
        got: usize,
    },
}
