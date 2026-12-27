use crate::room::HistoryState;
use crate::room::message;

pub struct Chat
{
    pub jid: String,
    pub title: String,
    pub messages: Vec<message::Message>,
    pub unread: bool,
    // Index of the first message that arrived while this chat was not being watched.
    // Mirrors `Room::read_marker` semantics.
    pub read_marker: Option<usize>,
    /// XEP-0313 archive paging state for this chat's history, served from the
    /// user's own archive filtered by the peer's JID.
    pub history: HistoryState,
}
