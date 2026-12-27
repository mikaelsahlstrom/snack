use iced::futures::SinkExt;
use iced::stream;
use log::error;
use std::sync::{ Arc, Mutex };
use std::time::Duration;

/// Delay before the first reconnect attempt after a session drops.
const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
/// Upper bound on the exponential backoff between reconnect attempts.
const MAX_BACKOFF: Duration = Duration::from_secs(60);
/// How often to send a keep-alive ping on an established session. This is what
/// surfaces a silently half-open socket, where reads would otherwise block
/// forever and never report the drop.
const PING_INTERVAL: Duration = Duration::from_secs(30);
/// How long to wait for a ping reply before treating the connection as dead.
const PING_TIMEOUT: Duration = Duration::from_secs(10);
/// Upper bound on a single connection-setup attempt (DNS, TCP, TLS, SASL,
/// resource bind). Without this a reconnect fired before the network is back
/// (e.g. right after wake-from-sleep) blocks forever on a dead socket.
const SETUP_TIMEOUT: Duration = Duration::from_secs(30);
/// XEP-0115 caps node advertised in outgoing presence, identifying snack as the
/// software behind the capabilities it reports via XEP-0030 service discovery.
const CAPS_NODE: &str = "https://github.com/mikaelsahlstrom/snack";
/// How many archived messages to request per XEP-0313 history page.
const HISTORY_PAGE_SIZE: u32 = 50;
/// How long to wait for a MAM archive's service discovery reply, its streamed
/// results, and the closing reply of a history page before giving up. Kept in
/// line with the keep-alive timeout.
const HISTORY_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub enum XmppCommand
{
    JoinRoom(String),
    LeaveRoom { room: String, nick: String },
    SendRoomMessage { room: String, body: String },
    SendDirectMessage { to: String, body: String },
    /// Load a page of a room's XEP-0313 archive. Without `before_id` the
    /// newest page is fetched, otherwise the page ending just before the
    /// given archive UID.
    FetchRoomHistory { room: String, before_id: Option<String> },
    /// Load a page of archived one-to-one history with `with` from the user's
    /// own XEP-0313 archive.
    FetchChatHistory { with: String, before_id: Option<String> },
    /// User-triggered: skip the remaining reconnect backoff and retry now.
    ForceReconnect,
}

struct ChannelInner
{
    rx: Option<tokio::sync::mpsc::Receiver<XmppCommand>>,
    jid: String,
    password: String,
}

#[derive(Clone)]
pub struct CommandChannel(Arc<Mutex<ChannelInner>>);

impl PartialEq for CommandChannel
{
    fn eq(&self, other: &Self) -> bool
    {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for CommandChannel {}

impl std::hash::Hash for CommandChannel
{
    fn hash<H: std::hash::Hasher>(&self, state: &mut H)
    {
        (Arc::as_ptr(&self.0) as usize).hash(state);
    }
}

pub fn new_command_channel(jid: String, password: String) -> (tokio::sync::mpsc::Sender<XmppCommand>, CommandChannel)
{
    let (tx, rx) = tokio::sync::mpsc::channel(100);
    (tx, CommandChannel(Arc::new(Mutex::new(ChannelInner { rx: Some(rx), jid, password }))))
}

#[derive(Debug, Clone)]
pub enum XmppEvent
{
    Connected,
    /// An established session dropped; the worker is now retrying with backoff.
    Reconnecting,
    /// A dropped session was re-established. The UI re-joins its open rooms.
    Reconnected,
    Disconnected(String),
    RoomJoined { room: String, members: Vec<::xmpp::RoomMember> },
    RoomJoinFailed { room: String, reason: String },
    RoomLeft(String),
    MemberJoined { room: String, member: ::xmpp::RoomMember },
    MemberLeft { room: String, nick: String },
    RoomMessage
    {
        room: String,
        nick: String,
        body: String,
        timestamp: chrono::DateTime<chrono::Utc>,
    },
    RoomSubject
    {
        room: String,
        subject: String,
    },
    PresenceError
    {
        from: String,
        condition: String,
        text: Option<String>,
    },
    DirectMessage
    {
        from: String,
        body: String,
        timestamp: chrono::DateTime<chrono::Utc>,
    },
    /// A page of a room's XEP-0313 archive arrived. `page.messages` is ordered
    /// oldest first and must be prepended to the room's history.
    RoomHistoryPage
    {
        room: String,
        page: HistoryPage,
    },
    /// A page of archived one-to-one history arrived, ordered oldest first.
    ChatHistoryPage
    {
        chat: String,
        page: HistoryPage,
    },
}

/// One archived chat message prepared for the UI (a XEP-0313 archive result).
#[derive(Debug, Clone)]
pub struct HistoryMessage
{
    /// The archive UID this message is stored under.
    pub id: String,
    /// For rooms: the sending occupant's nick. For chats: the bare JID of the
    /// sender (the local account for outgoing messages).
    pub from: String,
    pub body: String,
    pub timestamp: chrono::DateTime<chrono::Utc>,
}

/// A downloaded MAM history page, with its messages ordered oldest first.
#[derive(Debug, Clone)]
pub struct HistoryPage
{
    pub messages: Vec<HistoryMessage>,
    /// The archive UID of the oldest message in the page — the anchor the next
    /// older page is requested before.
    pub oldest_id: Option<String>,
    /// `true` when this page reached the beginning of the archive.
    pub complete: bool,
    /// Why the page failed, when it did. Any collected messages are still
    /// valid and delivered alongside the error.
    pub error: Option<String>,
    /// `true` when the archive does not support XEP-0313; the UI hides the
    /// load control for the rest of the session.
    pub unsupported: bool,
}

/// Why a running session ended, telling the outer loop whether to retry.
enum SessionOutcome
{
    /// The connection dropped (read error, server close, or a failed
    /// keep-alive ping). The outer loop reconnects with backoff.
    Dropped,
    /// The UI logged out: the command sender was dropped. Stop for good.
    LoggedOut,
    /// The UI (and the event stream) went away. Stop for good.
    UiGone,
}

/// True for failures that must never be retried: bad credentials or no
/// usable SASL mechanism. The user has to re-authenticate.
fn is_auth_failure(e: &::xmpp::XmppError) -> bool
{
    matches!(e, ::xmpp::XmppError::Auth(_) | ::xmpp::XmppError::NoSaslMechanism)
}

/// Outcome of waiting out the reconnect backoff while draining commands that
/// can't be delivered.
enum BackoffWait
{
    /// The UI logged out: the command sender was dropped.
    Closed,
    /// The user asked to skip the rest of the backoff and retry now.
    ForceReconnect,
}

/// Drain commands issued while reconnecting (they can't be delivered, so most
/// are discarded). Completes when the channel closes (logout) or the UI asks
/// to skip the backoff.
async fn drain_until_signal(cmd_rx: &mut tokio::sync::mpsc::Receiver<XmppCommand>) -> BackoffWait
{
    while let Some(cmd) = cmd_rx.recv().await
    {
        match cmd
        {
            XmppCommand::ForceReconnect => return BackoffWait::ForceReconnect,
            other => log::debug!("Dropping command issued during reconnect backoff: {:?}", other),
        }
    }

    return BackoffWait::Closed;
}

/// Advertise snack's real XEP-0030 service-discovery identity and features, then
/// re-broadcast presence so the XEP-0115 entity-capabilities hash peers cache
/// reflects snack rather than libxmpp's defaults. Called after every (re)connect,
/// since each fresh client starts from libxmpp's default disco.
async fn advertise_capabilities(client: &::xmpp::XmppClient)
{
    client.set_disco_info(::xmpp::DiscoInfo
    {
        identities: vec![::xmpp::DiscoIdentity
        {
            category: "client".to_string(),
            kind: "pc".to_string(),
            name: Some("snack".to_string()),
        }],
        // The namespaces snack actually implements: the caps/disco/ping features
        // libxmpp answers on our behalf, MUC group chat, and XEP-0203 delayed
        // delivery, which we understand on incoming messages.
        features: vec![
            "http://jabber.org/protocol/caps".to_string(),
            "http://jabber.org/protocol/disco#info".to_string(),
            "http://jabber.org/protocol/disco#items".to_string(),
            "http://jabber.org/protocol/muc".to_string(),
            "urn:xmpp:ping".to_string(),
            "urn:xmpp:delay".to_string(),
        ],
    });
    client.set_caps_node(CAPS_NODE);

    // Re-advertise: changing the feature set changed the caps `ver` hash, so peers
    // need the fresh presence to refresh their cached view of our capabilities.
    if let Err(e) = client.send_presence().await
    {
        error!("Failed to broadcast capabilities presence: {}", e);
    }
}

/// Parse an XEP-0082 timestamp (as carried by the archival `<delay/>`) into a
/// UTC time, or `None` when absent or malformed.
fn parse_xep82_stamp(stamp: &Option<String>) -> Option<chrono::DateTime<chrono::Utc>>
{
    return stamp.as_deref()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&chrono::Utc));
}

/// Fetch one page from a XEP-0313 message archive and report it to the UI as a
/// chronologically ordered [`HistoryPage`].
///
/// `to` selects the archive (`None` = the user's own archive on their bare
/// JID), `with` filters it by another party's JID, and `before_id` anchors an
/// older page (no anchor asks for the newest page). `map_from` surfaces each
/// result's sender for the UI, returning `None` to drop an unattributable
/// message, and `mk_event` wraps the page in the right event for the
/// conversation kind.
async fn fetch_history_page(
    client: &mut ::xmpp::XmppClient,
    bridge_tx: &tokio::sync::mpsc::Sender<XmppEvent>,
    to: Option<&str>,
    with: Option<&str>,
    before_id: Option<String>,
    map_from: impl Fn(&Option<String>) -> Option<String>,
    mk_event: impl Fn(HistoryPage) -> XmppEvent,
)
{
    let target = to.unwrap_or("own archive");

    // Which archive features we may rely on. A failing service discovery is
    // transient — not the same as "this archive has no MAM at all".
    let support = match client.mam_supported(to, HISTORY_TIMEOUT).await
    {
        Ok(s) => s,
        Err(e) =>
        {
            log::warn!("MAM support discovery failed for {}: {}", target, e);

            let _ = bridge_tx.send(mk_event(HistoryPage
            {
                messages: Vec::new(),
                oldest_id: None,
                complete: false,
                error: Some(e.to_string()),
                unsupported: false,
            })).await;

            return;
        }
    };

    if !support.basic
    {
        log::info!("Archive {} does not support XEP-0313", target);

        let _ = bridge_tx.send(mk_event(HistoryPage
        {
            messages: Vec::new(),
            oldest_id: None,
            complete: true,
            error: None,
            unsupported: true,
        })).await;

        return;
    }

    let rsm_page = ::xmpp::MamPage
    {
        max: Some(HISTORY_PAGE_SIZE),
        after: None,
        // No anchor asks for the page at the end of the archive; otherwise the
        // page ending just before the oldest message already shown.
        before: Some(match before_id
        {
            Some(id) => ::xmpp::MamPageBefore::Id(id),
            None => ::xmpp::MamPageBefore::LastPage,
        }),
    };

    let params = ::xmpp::MamQueryParams
    {
        with: with.map(|w| w.to_string()),
        page: Some(rsm_page),
        // flip-page (an #extended feature) puts the transmission in reverse
        // chronological order; both orders are normalised below.
        flip_page: support.extended,
        ..Default::default()
    };

    let mut query = match client.mam_query(to, params).await
    {
        Ok(q) => q,
        Err(e) =>
        {
            log::warn!("MAM query to {} failed: {}", target, e);

            let _ = bridge_tx.send(mk_event(HistoryPage
            {
                messages: Vec::new(),
                oldest_id: None,
                complete: false,
                error: Some(e.to_string()),
                unsupported: false,
            })).await;

            return;
        }
    };

    let mut messages: Vec<HistoryMessage> = Vec::new();

    // Results stream in on the query's own channel until the archive closes
    // the page; buffered between the reader task and here, so draining never
    // waits on the wire.
    while let Some(archived) = query.next_message().await
    {
        // Subject changes, chat states, and other bodyless stanzas carry
        // nothing to show in the history.
        let Some(body) = archived.body.filter(|b| !b.trim().is_empty()) else
        {
            continue;
        };

        // Ordering comes from the archival <delay/> stamp. Without it the
        // message has no place in the history, so skip it.
        let Some(timestamp) = parse_xep82_stamp(&archived.delay.as_ref().and_then(|d| d.stamp.clone())) else
        {
            log::debug!("Skipping archived message {} without a timestamp", archived.id);
            continue;
        };

        let Some(from) = map_from(&archived.from) else
        {
            continue;
        };

        messages.push(HistoryMessage
        {
            id: archived.id,
            from,
            body,
            timestamp,
        });
    }

    let fin = query.finish(HISTORY_TIMEOUT).await;
    let (fin_first_id, complete, error) = match &fin
    {
        Ok(f) => (f.first_id.clone(), f.complete, None),
        Err(e) =>
        {
            log::warn!("MAM query to {} did not finish cleanly: {}", target, e);
            (None, false, Some(e.to_string()))
        }
    };

    // flip-page streams newest-first, everything else oldest-first; normalise
    // to chronology so the UI can prepend the page as one block.
    if support.extended
    {
        messages.reverse();
    }

    // Prefer the page's own oldest message as the pagination anchor; a fin's
    // first id backs it up for an empty page.
    let oldest_id = messages.first().map(|m| m.id.clone()).or(fin_first_id);

    let _ = bridge_tx.send(mk_event(HistoryPage
    {
        messages,
        oldest_id,
        complete,
        error,
        unsupported: false,
    })).await;
}

/// Fetch a page of a MUC room's XEP-0313 archive (the archive hosted by the
/// room itself) and report it to the UI.
async fn fetch_room_history(
    client: &mut ::xmpp::XmppClient,
    bridge_tx: &tokio::sync::mpsc::Sender<XmppEvent>,
    room: &str,
    before_id: Option<String>,
)
{
    // Surface the sending occupant's nick (the resource of the archived
    // message's `from`), matching what live room messages show.
    fetch_history_page(
        client,
        bridge_tx,
        Some(room),
        None,
        before_id,
        |from| Some(from.as_deref()
            .map(|jid| jid.rsplit('/').next().unwrap_or(jid).to_string())
            .unwrap_or_else(|| "room".to_string())),
        |page| XmppEvent::RoomHistoryPage { room: room.to_string(), page },
    ).await;
}

/// Fetch a page of archived one-to-one history with a peer from the user's own
/// XEP-0313 archive and report it to the UI.
async fn fetch_chat_history(
    client: &mut ::xmpp::XmppClient,
    bridge_tx: &tokio::sync::mpsc::Sender<XmppEvent>,
    with: &str,
    before_id: Option<String>,
)
{
    // The peer's bare JID identifies the sender across both directions; the
    // account's own archived outgoing messages carry the account as `from`.
    fetch_history_page(
        client,
        bridge_tx,
        None,
        Some(with),
        before_id,
        |from| from.as_deref()
            .map(|jid| jid.split('/').next().unwrap_or(jid).to_string()),
        |page| XmppEvent::ChatHistoryPage { chat: with.to_string(), page },
    ).await;
}

/// Run one established session until it ends. Multiplexes server events, UI
/// commands, and a keep-alive ping that detects a silently half-open socket.
/// `established` distinguishes a fresh login from a reconnect so the server's
/// `Connected` event maps to the right UI event.
async fn run_session(
    mut client: ::xmpp::XmppClient,
    mut event_rx: tokio::sync::mpsc::Receiver<::xmpp::XmppEvent>,
    cmd_rx: &mut tokio::sync::mpsc::Receiver<XmppCommand>,
    bridge_tx: &tokio::sync::mpsc::Sender<XmppEvent>,
    nick: &str,
    established: bool,
) -> SessionOutcome
{
    let mut ping = tokio::time::interval(PING_INTERVAL);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // The first tick fires immediately; skip it so we don't ping right away.
    ping.tick().await;

    let outcome = loop
    {
        tokio::select!
        {
            event = event_rx.recv() =>
            {
                match event
                {
                    Some(ev) =>
                    {
                        let mapped = match ev
                        {
                            ::xmpp::XmppEvent::Connected =>
                            {
                                // A re-established session reuses the server's
                                // Connected event, but the UI handles it differently.
                                Some(if established { XmppEvent::Reconnected } else { XmppEvent::Connected })
                            }
                            ::xmpp::XmppEvent::RoomJoined { room, members } =>
                            {
                                Some(XmppEvent::RoomJoined { room, members })
                            }
                            ::xmpp::XmppEvent::RoomLeft(room) =>
                            {
                                Some(XmppEvent::RoomLeft(room))
                            }
                            ::xmpp::XmppEvent::MemberJoined { room, member } =>
                            {
                                Some(XmppEvent::MemberJoined { room, member })
                            }
                            ::xmpp::XmppEvent::MemberLeft { room, nick } =>
                            {
                                Some(XmppEvent::MemberLeft { room, nick })
                            }
                            ::xmpp::XmppEvent::RoomMessage { room, nick, body, delay } =>
                            {
                                // XEP-0203: a delayed message (replayed MUC history)
                                // carries the original send time in its `<delay/>`;
                                // a live message has no delay, so stamp it now.
                                let ts = delay
                                    .and_then(|d| d.stamp)
                                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(&s).ok())
                                    .map(|dt| dt.with_timezone(&chrono::Utc))
                                    .unwrap_or_else(chrono::Utc::now);
                                Some(XmppEvent::RoomMessage { room, nick, body, timestamp: ts })
                            }
                            ::xmpp::XmppEvent::RoomSubject { room, subject } =>
                            {
                                Some(XmppEvent::RoomSubject { room, subject })
                            }
                            ::xmpp::XmppEvent::PresenceError { from, error_type: _, condition, text } =>
                            {
                                Some(XmppEvent::PresenceError { from, condition, text })
                            }
                            ::xmpp::XmppEvent::DirectMessage { from, body, delay } =>
                            {
                                // XEP-0203: a delayed one-to-one message (e.g. stored
                                // while we were offline) carries its original send time
                                // in `<delay/>`; a live message has none, so use now.
                                let ts = delay
                                    .and_then(|d| d.stamp)
                                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(&s).ok())
                                    .map(|dt| dt.with_timezone(&chrono::Utc))
                                    .unwrap_or_else(chrono::Utc::now);
                                Some(XmppEvent::DirectMessage { from, body, timestamp: ts })
                            }
                            _ => None,
                        };

                        if let Some(evt) = mapped
                        {
                            if bridge_tx.send(evt).await.is_err()
                            {
                                break SessionOutcome::UiGone;
                            }
                        }
                    }
                    None => break SessionOutcome::Dropped,
                }
            }
            cmd = cmd_rx.recv() =>
            {
                match cmd
                {
                    Some(XmppCommand::JoinRoom(room_jid)) =>
                    {
                        if let Err(e) = client.join_room(&room_jid, nick).await
                        {
                            let _ = bridge_tx.send(XmppEvent::RoomJoinFailed
                            {
                                room: room_jid,
                                reason: e.to_string(),
                            }).await;
                        }
                    }
                    Some(XmppCommand::SendRoomMessage { room, body }) =>
                    {
                        if let Err(e) = client.send_room_message(&room, &body).await
                        {
                            error!("Failed to send message: {}", e);
                        }
                    }
                    Some(XmppCommand::LeaveRoom { room, nick }) =>
                    {
                        if let Err(e) = client.leave_room(&room, &nick).await
                        {
                            error!("Failed to leave room: {}", e);
                        }
                    }
                    Some(XmppCommand::SendDirectMessage { to, body }) =>
                    {
                        if let Err(e) = client.send_message(&to, &body).await
                        {
                            error!("Failed to send direct message: {}", e);
                        }
                    }
                    Some(XmppCommand::FetchRoomHistory { room, before_id }) =>
                    {
                        fetch_room_history(&mut client, bridge_tx, &room, before_id).await;
                    }
                    Some(XmppCommand::FetchChatHistory { with, before_id }) =>
                    {
                        fetch_chat_history(&mut client, bridge_tx, &with, before_id).await;
                    }
                    Some(XmppCommand::ForceReconnect) =>
                    {
                        // Only meaningful while reconnecting; the session is
                        // already up, so there's nothing to do.
                    }
                    None => break SessionOutcome::LoggedOut,
                }
            }
            _ = ping.tick() =>
            {
                // A half-open socket never surfaces a read error, so probe it.
                // When XEP-0198 stream management is negotiated, request a stream
                // acknowledgement instead of a ping: the returned `<a/>` both proves
                // the link is alive and confirms the server has processed every
                // stanza we've sent — a stronger guarantee than a bare ping.
                let probe = if client.is_stream_management_enabled()
                {
                    client.request_ack(PING_TIMEOUT).await
                }
                else
                {
                    client.ping(None, PING_TIMEOUT).await.map(|_| ())
                };

                if let Err(e) = probe
                {
                    error!("Keep-alive probe failed, treating session as dropped: {}", e);
                    break SessionOutcome::Dropped;
                }
            }
        }
    };

    // Stop the (possibly read-blocked) reader task and close the socket before
    // the outer loop reconnects or exits.
    client.close().await;

    return outcome;
}

pub fn connect(cmd: CommandChannel) -> impl iced::futures::Stream<Item = XmppEvent>
{
    stream::channel(100, async move |mut output|
    {
        let (cmd_rx, jid, password) =
        {
            let mut inner = cmd.0.lock().unwrap();
            let rx = inner.rx.take();
            let jid = std::mem::take(&mut inner.jid);
            let password = std::mem::take(&mut inner.password);
            (rx, jid, password)
        };

        let mut cmd_rx = match cmd_rx
        {
            Some(rx) => rx,
            None =>
            {
                error!("Command channel receiver already consumed");
                let _ = output.send(XmppEvent::Disconnected("Internal error: command channel already consumed.".to_string())).await;

                return;
            }
        };

        let nick = jid.split('@').next().unwrap_or("user").to_string();

        // Bridge between iced's async executor and tokio: libxmpp requires a
        // tokio runtime for TCP, TLS, and spawned tasks.
        let (bridge_tx, mut bridge_rx) = tokio::sync::mpsc::channel::<XmppEvent>(100);

        std::thread::Builder::new().name("snack-xmpp".into()).spawn(move ||
        {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()
                .expect("Failed to create tokio runtime");

            rt.block_on(async move
            {
                // Outer reconnect loop. It owns cmd_rx and bridge_tx and keeps
                // re-establishing the underlying client without tearing down the
                // iced subscription, so the UI's rooms/chats/selection survive a
                // transient drop untouched.
                let mut backoff = INITIAL_BACKOFF;
                let mut established = false;

                loop
                {
                    // Bound the setup path with a timeout. On expiry the in-flight
                    // future is dropped, cancelling the stalled connect, and we
                    // synthesize a transient error so the existing Err arm handles
                    // it (retry when reconnecting, drop to login on first connect).
                    let result = match tokio::time::timeout(
                        SETUP_TIMEOUT,
                        ::xmpp::XmppClient::new(&jid, &password),
                    ).await
                    {
                        Ok(result) => result,
                        Err(_) => Err(::xmpp::XmppError::Timeout(
                            "connection setup timed out".to_string(),
                        )),
                    };

                    match result
                    {
                        Ok((client, event_rx)) =>
                        {
                            backoff = INITIAL_BACKOFF;

                            // XEP-0030/0115: replace libxmpp's default disco with
                            // snack's own identity and features before the session
                            // starts handling traffic.
                            advertise_capabilities(&client).await;

                            let outcome = run_session(client, event_rx, &mut cmd_rx, &bridge_tx, &nick, established).await;
                            established = true;

                            match outcome
                            {
                                // Logout or the UI going away: stop for good.
                                SessionOutcome::LoggedOut | SessionOutcome::UiGone => return,
                                // The session dropped: fall through to backoff and retry.
                                SessionOutcome::Dropped => {}
                            }
                        }
                        Err(e) =>
                        {
                            // The initial connect failing (auth or transient) keeps the
                            // old behavior of dropping to the login screen. Auth failures
                            // are never retried, even mid-session.
                            if !established || is_auth_failure(&e)
                            {
                                let _ = bridge_tx.send(XmppEvent::Disconnected(e.to_string())).await;
                                return;
                            }
                            // A transient connect failure while reconnecting: keep retrying.
                        }
                    }

                    let _ = bridge_tx.send(XmppEvent::Reconnecting).await;

                    // Wait out the backoff, but retry immediately if the user
                    // hits "Reconnect now", or stop if the UI logs out (which
                    // drops the command sender and closes cmd_rx).
                    tokio::select!
                    {
                        _ = tokio::time::sleep(backoff) =>
                        {
                            backoff = (backoff * 2).min(MAX_BACKOFF);
                        }
                        wait = drain_until_signal(&mut cmd_rx) =>
                        {
                            match wait
                            {
                                BackoffWait::Closed => return,
                                BackoffWait::ForceReconnect => backoff = INITIAL_BACKOFF,
                            }
                        }
                    }
                }
            });
        }).expect("Failed to spawn XMPP worker thread");

        while let Some(event) = bridge_rx.recv().await
        {
            let is_disconnect = matches!(&event, XmppEvent::Disconnected(_));
            let _ = output.send(event).await;

            if is_disconnect
            {
                return;
            }
        }
    })
}
