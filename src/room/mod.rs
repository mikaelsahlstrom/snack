pub mod user;
pub mod message;
pub mod chat;

/// XEP-0313 MAM history paging state, shared by rooms and one-to-one chats. It
/// tracks which archive page to request next and whether older history
/// remains, so the "load older messages" control knows what to do.
#[derive(Debug, Clone, Default)]
pub struct HistoryState
{
    /// Whether the conversation's archive is known to answer XEP-0313 queries:
    /// `None` until probed, `Some(false)` after the server said it does not
    /// support MAM (hides the load control for the rest of the session).
    pub supported: Option<bool>,
    /// The archive UID of the oldest message fetched so far; the next older
    /// page is requested before this id.
    pub oldest_id: Option<String>,
    /// A fetched page reached the beginning of the archive.
    pub complete: bool,
    /// A page request is in flight.
    pub loading: bool,
    /// The last attempt failed (a transient error); offer a retry.
    pub failed: bool,
}

pub struct Room
{
    pub jid: String,
    pub title: String,
    pub topic: String,
    pub users: Vec<user::User>,
    pub messages: Vec<message::Message>,
    pub unread: bool,
    // Index of the first message that arrived while this room was not being watched.
    pub read_marker: Option<usize>,
    // Index of the first message in each backlog the server replays after a
    // reconnect re-join, one entry per reconnect. These messages can repeat
    // ones already in `messages`, so a divider is shown at each index to
    // separate the old chat from that replayed "new history".
    pub history_markers: Vec<usize>,
    /// XEP-0313 archive paging state for this room's history.
    pub history: HistoryState,
}
