//! One endpoint per room. The host owns membership, while media always travels
//! directly over each pair's QUIC connection (including iroh relay fallback).

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use bytes::Bytes;
use iroh::endpoint::{presets, Connection, ConnectionError, Incoming, RecvStream, SendStream, VarInt};
use iroh::{Endpoint, EndpointAddr};
use rand::RngCore;
use tokio::sync::{mpsc, watch, Notify};
use tokio::task::{AbortHandle, Id as TaskId, JoinSet};
use tokio::time::{interval, timeout, MissedTickBehavior};
use tracing::{debug, warn};

use crate::domain::{PeerId, ALPN, MAX_ROOM_PEERS};
use crate::protocol::{
    read_control, write_control, AudioFramePacket, ControlMessage, PeerDirectoryEntry, RoomTicket,
    VideoFramePacket, MAX_VIDEO_PAYLOAD, VIDEO_HEADER_SIZE,
};

const HOST_PROBE_TIMEOUT: Duration = Duration::from_millis(2500);
const MEMBERSHIP_GRACE: Duration = Duration::from_secs(3);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
const FRAME_TIMEOUT: Duration = Duration::from_millis(500);
const KEYFRAME_TIMEOUT: Duration = Duration::from_millis(2500);
const MAX_PENDING_HANDSHAKES: usize = 8;
// Per peer, including the frame currently being written.
const MAX_PENDING: usize = 3;
const CLOSE_INTENTIONAL: u32 = 0;
const CLOSE_BACKPRESSURE: u32 = 1;
const CLOSE_TRANSPORT_ERROR: u32 = 2;

#[derive(Debug)]
pub enum NetCommand {
    HostRoom {
        nickname: String,
        squad_name: String,
        secret_key: Option<[u8; 32]>,
        room_secret: Option<[u8; 16]>,
    },
    JoinRoom { nickname: String, ticket: String },
    LeaveRoom,
    UpdateLocalStreamMeta {
        video_live: bool,
        audio_live: bool,
        width: u32,
        height: u32,
        fps: u32,
    },
    SendVideoFrame(VideoFramePacket),
    SendAudioPacket(AudioFramePacket),
    SetPeerVideoPaused { peer_id: PeerId, paused: bool },
    SetPeerAudioPaused { peer_id: PeerId, paused: bool },
    RequestKeyframe { peer_id: PeerId },
}

#[derive(Debug)]
pub enum NetEvent {
    RoomHosted { self_id: PeerId, ticket: String, squad_name: String },
    RoomJoined { self_id: PeerId, ticket: String, squad_name: String },
    HostMigrated {
        host_id: PeerId,
        host_name: String,
        ticket: String,
        is_self: bool,
    },
    Reconnecting,
    RoomError(String),
    PeerConnected { peer_id: PeerId, name: String },
    PeerDisconnected { peer_id: PeerId },
    PeerStreamMeta {
        peer_id: PeerId,
        video_live: bool,
        audio_live: bool,
        width: u32,
        height: u32,
        fps: u32,
    },
    PeerRtt { peer_id: PeerId, rtt_ms: u32, direct_p2p: Option<bool> },
    VideoFrameReceived { peer_id: PeerId, frame: VideoFramePacket },
    AudioPacketReceived { peer_id: PeerId, packet: AudioFramePacket },
    VideoFrameDropped { peer_id: PeerId },
    KeyframeRequested,
    VideoCongested,
    ActiveVideoReceiversChanged(usize),
    ActiveAudioReceiversChanged(usize),
    VideoUploadMbps(f32),
}

type Events = mpsc::Sender<NetEvent>;
type Commands = mpsc::Receiver<NetCommand>;
type Directory = Vec<PeerDirectoryEntry>;

fn elect_host<'a>(self_id: &'a PeerId, others: impl IntoIterator<Item = &'a PeerId>) -> PeerId {
    others.into_iter().fold(self_id, std::cmp::min).clone()
}

/// Call inside a Tokio runtime. Use `try_send` for real-time media.
pub fn spawn_network() -> (mpsc::Sender<NetCommand>, mpsc::Receiver<NetEvent>) {
    let (cmd_tx, mut commands) = mpsc::channel(16);
    let (events, event_rx) = mpsc::channel(64);
    tokio::spawn(async move {
        let mut next = commands.recv().await;
        while let Some(command) = next {
            let launch = match command {
                NetCommand::HostRoom { nickname, squad_name, secret_key, room_secret } => {
                    RoomLaunch::Host { nickname, squad_name, secret_key, room_secret }
                }
                NetCommand::JoinRoom { nickname, ticket } => {
                    RoomLaunch::Join {
                        nickname,
                        ticket,
                        guest_key: [0; 32],
                    }
                }
                _ => {
                    next = commands.recv().await;
                    continue;
                }
            };
            let result = tokio::select! {
                _ = events.closed() => break,
                result = session(launch, &mut commands, &events) => result,
            };
            next = match result {
                Ok(command) => command,
                Err(error) => {
                    warn!(%error, "room ended");
                    if events.send(NetEvent::RoomError(error.to_string())).await.is_err() {
                        break;
                    }
                    commands.recv().await
                }
            };
        }
    });
    (cmd_tx, event_rx)
}

fn stream_meta(command: NetCommand) -> Option<ControlMessage> {
    match command {
        NetCommand::UpdateLocalStreamMeta { video_live, audio_live, width, height, fps } => {
            Some(ControlMessage::StreamMeta { video_live, audio_live, width, height, fps })
        }
        _ => None,
    }
}

#[derive(Debug, thiserror::Error)]
enum SessionError {
    #[error("host disconnected")]
    HostLost,
    #[error("room rejected: {0}")]
    Rejected(String),
}

#[derive(Clone)]
enum RoomLaunch {
    Host {
        nickname: String,
        squad_name: String,
        secret_key: Option<[u8; 32]>,
        room_secret: Option<[u8; 16]>,
    },
    Join {
        nickname: String,
        ticket: String,
        guest_key: [u8; 32],
    },
}

async fn session(
    mut launch: RoomLaunch,
    commands: &mut Commands,
    events: &Events,
) -> Result<Option<NetCommand>> {
    // rand 0.8 supplies a single seed for every bind in this guest session.
    if let RoomLaunch::Join { guest_key, .. } = &mut launch {
        rand::rngs::OsRng.try_fill_bytes(guest_key)?;
    }
    let mut delays = [1, 2, 4].into_iter();
    let mut delay = None;
    loop {
        let result = session_once(&mut launch, commands, events, &mut delay).await;
        let error = match result {
            Ok(next) => return Ok(next),
            Err(error) => error,
        };
        match error.downcast_ref::<SessionError>() {
            Some(SessionError::HostLost) if delay.is_none() => {
                delays = [1, 2, 4].into_iter();
                events.send(NetEvent::Reconnecting).await?;
            }
            Some(SessionError::Rejected(_)) => return Err(error),
            _ if delay.is_none() => return Err(error),
            _ => {}
        }
        let Some(seconds) = delays.next() else { return Err(error) };
        warn!(%error, seconds, "retrying host connection");
        delay = Some(Duration::from_secs(seconds));
    }
}

async fn session_once(
    launch: &mut RoomLaunch,
    commands: &mut Commands,
    events: &Events,
    retry: &mut Option<Duration>,
) -> Result<Option<NetCommand>> {
    let delay = *retry;
    let attempt = launch.clone();
    // LeaveRoom or a new launch cancels both the backoff and the handshake.
    let setup = async {
        let limit = if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
            HANDSHAKE_TIMEOUT
        } else {
            Duration::from_secs(45)
        };
        timeout(limit, Room::open(attempt, events.clone())).await
    };
    tokio::pin!(setup);
    let mut meta = None;
    let mut room = loop {
        tokio::select! {
            result = &mut setup => break result.context("room setup timed out")??,
            command = commands.recv() => match command {
                Some(cmd @ NetCommand::UpdateLocalStreamMeta { .. }) => meta = stream_meta(cmd),
                Some(NetCommand::SendVideoFrame(_) | NetCommand::SendAudioPacket(_)
                    | NetCommand::SetPeerVideoPaused { .. } | NetCommand::SetPeerAudioPaused { .. }
                    | NetCommand::RequestKeyframe { .. }) => {}
                other => return Ok(other),
            }
        }
    };
    *retry = None;
    if let Some(meta) = meta {
        room.broadcast(&meta);
        room.meta = Some(meta);
    }
    let result = room.run(commands).await;
    // Reuse the guest identity, but retry the latest host after a later 1:1 loss.
    if let (RoomLaunch::Join { ticket, .. }, Some(current)) = (launch, room.current_ticket.take()) {
        *ticket = current;
    }
    let had_receivers = room.peers.values().any(|peer| !peer.paused);
    let had_audio_receivers = room.peers.values().any(|peer| !peer.audio_paused);
    if result.is_ok() {
        room.close_intentionally();
    }
    drop(room);
    if had_receivers {
        events.send(NetEvent::ActiveVideoReceiversChanged(0)).await?;
    }
    if had_audio_receivers {
        events.send(NetEvent::ActiveAudioReceiversChanged(0)).await?;
    }
    result
}

struct Link {
    audio_subscriptions: bool,
    conn: Connection,
    send: SendStream,
    recv: RecvStream,
}

impl Link {
    async fn dial(
        endpoint: &Endpoint,
        addr: EndpointAddr,
        hello: &ControlMessage,
    ) -> Result<(Self, Directory, String, String)> {
        let conn = endpoint.connect(addr, ALPN).await?;
        let (mut send, mut recv) = conn.open_bi().await?;
        write_control(&mut send, hello).await?;
        match read_control(&mut recv).await? {
            ControlMessage::Welcome { peers, host_name, squad_name, audio_subscriptions } => {
                Ok((Self { conn, send, recv, audio_subscriptions }, peers, host_name, squad_name))
            }
            ControlMessage::Reject { reason } => Err(SessionError::Rejected(reason).into()),
            _ => bail!("expected Welcome"),
        }
    }

    async fn reject(mut self, reason: &str) -> Result<()> {
        write_control(&mut self.send, &ControlMessage::Reject { reason: reason.into() }).await?;
        self.send.finish()?;
        // Keep the connection alive until the rejection is acknowledged.
        let _ = timeout(Duration::from_secs(2), self.send.stopped()).await;
        Ok(())
    }
}

struct Handshake {
    link: Link,
    entry: PeerDirectoryEntry,
    inbound: bool,
    welcome_peers: Directory,
}

async fn dial_peer(
    endpoint: Endpoint,
    entry: PeerDirectoryEntry,
    hello: ControlMessage,
    limit: Duration,
) -> Result<Option<Handshake>> {
    let dial = Link::dial(&endpoint, entry.addr.clone(), &hello);
    let (link, welcome_peers, ..) = timeout(limit, dial).await??;
    Ok(Some(Handshake { link, entry, inbound: false, welcome_peers }))
}

async fn accept_peer(
    incoming: Incoming,
    secret: [u8; 16],
    self_id: PeerId,
    directory: Option<watch::Receiver<Directory>>,
) -> Result<Option<Handshake>> {
    let conn = incoming.await?;
    let id = PeerId(conn.remote_id().to_string());
    let (send, recv) = conn.accept_bi().await?;
    let mut link = Link { conn, send, recv, audio_subscriptions: false };
    let ControlMessage::Hello { room_secret, peer_name, addr, audio_subscriptions } =
        read_control(&mut link.recv).await?
    else {
        bail!("expected Hello");
    };
    link.audio_subscriptions = audio_subscriptions;
    if room_secret != secret || addr.id != link.conn.remote_id() || id == self_id {
        link.reject("invalid invitation or identity").await?;
        return Ok(None);
    }

    let entry = if let Some(mut directory) = directory {
        ensure!(id < self_id, "wrong mesh dial direction");
        // A direct connection can overtake the host's PeerJoined message.
        let peers = directory.wait_for(|peers| peers.iter().any(|p| p.id == id)).await?;
        peers.iter().find(|p| p.id == id).cloned().context("unknown peer")?
    } else {
        PeerDirectoryEntry { id, name: peer_name, addr }
    };
    Ok(Some(Handshake { link, entry, inbound: true, welcome_peers: Vec::new() }))
}

// Track each recipient independently. Once a reference is lost, sending more
// dependent frames only fills the link and delays the next recovery frame.
#[derive(Default)]
struct VideoDelivery {
    waiting_for_idr: bool,
    dropped: u64,
    last_request: Option<Instant>,
    pressure_since: Option<Instant>,
}

impl VideoDelivery {
    fn accepts(&self, keyframe: bool) -> bool {
        keyframe || !self.waiting_for_idr
    }

    fn dropped(&mut self, now: Instant, events: &Events) {
        self.waiting_for_idr = true;
        self.dropped = self.dropped.saturating_add(1);
        if let Some(last) = self.last_request {
            let elapsed = now.duration_since(last);
            if elapsed < Duration::from_millis(750) {
                return;
            }
            if elapsed > Duration::from_secs(2) {
                self.pressure_since = None;
            }
        }
        let since = self.pressure_since.get_or_insert(now);
        if now.duration_since(*since) >= Duration::from_secs(5) {
            let _ = events.try_send(NetEvent::VideoCongested);
            *since = now;
        }
        if events.try_send(NetEvent::KeyframeRequested).is_ok() {
            self.last_request = Some(now);
        }
    }
}

// Single producer and single consumer. The producer must be able to replace
// the queued dependency chain atomically when a newer keyframe arrives.
#[derive(Default)]
struct VideoQueue {
    pending: Mutex<VecDeque<(bool, Bytes)>>,
    ready: Notify,
    sent_bytes: AtomicU64,
}

impl VideoQueue {
    fn queue(&self) -> std::sync::MutexGuard<'_, VecDeque<(bool, Bytes)>> {
        self.pending.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn push(&self, keyframe: bool, bytes: Bytes) -> bool {
        let mut queue = self.queue();
        if keyframe {
            queue.clear();
        } else if queue.len() >= MAX_PENDING - 1 {
            // Losing this delta breaks the chain. Don't spend uplink on a
            // backlog that's about to be superseded by the recovery IDR.
            queue.retain(|(idr, _)| *idr);
            return false;
        }
        queue.push_back((keyframe, bytes));
        drop(queue);
        self.ready.notify_one();
        true
    }

    async fn next(&self) -> (bool, Bytes) {
        loop {
            if let Some(frame) = self.queue().pop_front() {
                return frame;
            }
            self.ready.notified().await;
        }
    }
}

struct Peer {
    entry: PeerDirectoryEntry,
    conn: Connection,
    control: mpsc::Sender<ControlMessage>,
    video: Arc<VideoQueue>,
    delivery: VideoDelivery,
    paused: bool,
    audio_paused: bool,
    audio_subscriptions: bool,
}

impl Peer {
    fn send(&self, message: ControlMessage) {
        if self.control.try_send(message).is_err() {
            // Never silently discard a directory or pause change.
            self.conn.close(CLOSE_BACKPRESSURE.into(), b"control backlog");
        }
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        if self.conn.close_reason().is_none() {
            self.conn.close(CLOSE_TRANSPORT_ERROR.into(), b"peer link failed");
        }
    }
}

struct Update {
    id: PeerId,
    connection: usize,
    message: Option<ControlMessage>,
}

struct Room {
    endpoint: Endpoint,
    self_id: PeerId,
    host_id: PeerId,
    host_probe: Option<TaskId>,
    resync_membership_at: Option<Instant>,
    pending_departures: HashMap<PeerId, Instant>,
    current_ticket: Option<String>,
    nickname: String,
    squad_name: String,
    secret: [u8; 16],
    peers: HashMap<PeerId, Peer>,
    directory: watch::Sender<Directory>,
    dialing: HashMap<PeerId, AbortHandle>,
    meta: Option<ControlMessage>,
    events: Events,
    updates: mpsc::Sender<Update>,
    inbox: mpsc::Receiver<Update>,
    tasks: JoinSet<Result<Option<Handshake>>>,
    started: Instant,
}

impl Drop for Room {
    fn drop(&mut self) {
        // The app also drops its event receiver on leave/shutdown, which can
        // cancel the session before the queued LeaveRoom command is polled.
        if self.events.is_closed() {
            self.close_intentionally();
        }
    }
}

impl Room {
    fn close_intentionally(&self) {
        for peer in self.peers.values() {
            peer.conn.close(CLOSE_INTENTIONAL.into(), b"left room");
        }
    }

    async fn open(launch: RoomLaunch, events: Events) -> Result<Self> {
        let (nickname, invitation, secret_key, fixed_room_secret, host_squad_name) = match launch {
            RoomLaunch::Host { nickname, squad_name, secret_key, room_secret } => {
                (nickname, None, secret_key, room_secret, squad_name)
            }
            RoomLaunch::Join { nickname, ticket, guest_key } => {
                (nickname, Some(RoomTicket::decode(&ticket)?), Some(guest_key), None, String::new())
            }
        };
        let mut builder = Endpoint::builder(presets::N0).alpns(vec![ALPN.to_vec()]);
        if let Some(bytes) = secret_key {
            builder = builder.secret_key(iroh::SecretKey::from_bytes(&bytes));
        }
        let endpoint = builder.bind().await?;
        let _ = timeout(Duration::from_millis(1800), endpoint.online()).await;
        let is_join = invitation.is_some();
        let ticket = match invitation {
            Some(ticket) => ticket,
            None => {
                let room_secret = match fixed_room_secret {
                    Some(secret) => secret,
                    None => {
                        let mut s = [0; 16];
                        rand::rngs::OsRng.try_fill_bytes(&mut s)?;
                        s
                    }
                };
                let squad_name = if host_squad_name.trim().is_empty() {
                    format!("{nickname}의 스쿼드")
                } else {
                    host_squad_name
                };
                RoomTicket {
                    host: endpoint.addr(),
                    room_secret,
                    host_name: nickname.clone(),
                    squad_name,
                }
            }
        };
        Self::open_with_ticket(endpoint, nickname, ticket, is_join, events).await
    }

    async fn open_with_ticket(
        endpoint: Endpoint,
        nickname: String,
        mut ticket: RoomTicket,
        is_join: bool,
        events: Events,
    ) -> Result<Self> {
        let self_id = PeerId(endpoint.id().to_string());
        let squad_name = if ticket.squad_name.trim().is_empty() {
            format!("{}의 스쿼드", ticket.host_name)
        } else {
            ticket.squad_name.clone()
        };
        let host_id = PeerId(ticket.host.id.to_string());
        let (updates, inbox) = mpsc::channel(32);
        let mut room = Self {
            endpoint,
            self_id: self_id.clone(),
            host_id,
            host_probe: None,
            resync_membership_at: None,
            pending_departures: HashMap::new(),
            current_ticket: None,
            nickname,
            squad_name: squad_name.clone(),
            secret: ticket.room_secret,
            peers: HashMap::new(),
            directory: watch::channel(Vec::new()).0,
            dialing: HashMap::new(),
            meta: None,
            events,
            updates,
            inbox,
            tasks: JoinSet::new(),
            started: Instant::now(),
        };
        if is_join {
            ensure!(!room.is_host(), "cannot join self");
            let (link, peers, host_name, new_name) =
                Link::dial(&room.endpoint, ticket.host.clone(), &room.hello()).await?;
            ensure!(peers.len() < MAX_ROOM_PEERS - 1, "invalid room directory");
            if !host_name.trim().is_empty() {
                ticket.host_name = host_name;
            }
            if !new_name.trim().is_empty() {
                room.squad_name = new_name;
                ticket.squad_name.clone_from(&room.squad_name);
            }
            let encoded = ticket.encode()?;
            let host = PeerDirectoryEntry {
                id: room.host_id.clone(),
                name: ticket.host_name,
                addr: ticket.host,
            };
            room.events.send(NetEvent::RoomJoined {
                self_id, ticket: encoded, squad_name: room.squad_name.clone(),
            }).await?;
            room.attach(link, host, None).await?;
            for entry in peers {
                room.learn(entry)?;
            }
        } else {
            room.events.send(NetEvent::RoomHosted { self_id, ticket: ticket.encode()?, squad_name }).await?;
        }
        Ok(room)
    }

    fn is_host(&self) -> bool {
        self.self_id == self.host_id
    }

    fn hello(&self) -> ControlMessage {
        ControlMessage::Hello {
            audio_subscriptions: true,
            room_secret: self.secret,
            peer_name: self.nickname.clone(),
            addr: self.endpoint.addr(),
        }
    }

    fn broadcast(&self, message: &ControlMessage) {
        for peer in self.peers.values() {
            peer.send(message.clone());
        }
    }

    fn learn(&mut self, entry: PeerDirectoryEntry) -> Result<()> {
        ensure!(
            entry.id.0 == entry.addr.id.to_string()
                && entry.id != self.self_id
                && entry.id != self.host_id,
            "invalid peer directory entry"
        );
        if self.peers.contains_key(&entry.id)
            || self.directory.borrow().iter().any(|p| p.id == entry.id)
        {
            return Ok(());
        }
        ensure!(self.directory.borrow().len() < MAX_ROOM_PEERS - 2, "room directory full");
        self.directory.send_modify(|peers| peers.push(entry));
        self.dial_missing();
        Ok(())
    }

    fn dial_missing(&mut self) {
        let directory = self.directory.borrow();
        for entry in directory.iter().filter(|entry| self.self_id < entry.id) {
            if self.peers.contains_key(&entry.id) || self.dialing.contains_key(&entry.id) {
                continue;
            }
            let task = self.tasks.spawn(dial_peer(
                self.endpoint.clone(), entry.clone(), self.hello(), HANDSHAKE_TIMEOUT,
            ));
            self.dialing.insert(entry.id.clone(), task);
        }
    }

    async fn run(&mut self, commands: &mut Commands) -> Result<Option<NetCommand>> {
        let mut tick = interval(Duration::from_secs(2));
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let period = Duration::from_secs(1);
        let mut upload_tick = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        upload_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut last_sample = Instant::now();
        loop {
            tokio::select! {
                command = commands.recv() => match command {
                    Some(cmd @ (NetCommand::HostRoom { .. } | NetCommand::JoinRoom { .. }
                        | NetCommand::LeaveRoom)) => return Ok(Some(cmd)),
                    Some(cmd) => self.command(cmd),
                    None => return Ok(None),
                },
                incoming = self.endpoint.accept(), if self.tasks.len() < MAX_PENDING_HANDSHAKES + self.peers.len() => {
                    let incoming = incoming.context("endpoint closed")?;
                    let directory = (!self.is_host()).then(|| self.directory.subscribe());
                    let accept = accept_peer(incoming, self.secret, self.self_id.clone(), directory);
                    self.tasks.spawn(async move {
                        timeout(HANDSHAKE_TIMEOUT, accept).await?
                    });
                },
                Some(result) = self.tasks.join_next_with_id() => {
                    let (task_id, outcome) = match result {
                        Ok(completed) => completed,
                        Err(error) if error.is_cancelled() => continue,
                        Err(error) => return Err(error.into()),
                    };
                    self.dialing.retain(|_, task| task.id() != task_id);
                    let probing = self.host_probe == Some(task_id);
                    if probing {
                        self.host_probe = None;
                    }
                    match outcome {
                        Ok(Some(handshake)) => self.admit(handshake).await?,
                        Ok(None) | Err(_) if probing => self.migrate_host(false).await?,
                        Ok(None) => {}
                        Err(error) => debug!(%error, "peer handshake failed"),
                    }
                },
                Some(update) = self.inbox.recv() => self.update(update).await?,
                _ = upload_tick.tick() => {
                    let now = Instant::now();
                    let elapsed = now.duration_since(last_sample).as_secs_f32();
                    last_sample = now;
                    let bytes: u64 = self.peers.values()
                        .map(|p| p.video.sent_bytes.swap(0, Ordering::Relaxed))
                        .sum();
                    if elapsed > 0.0 && matches!(self.meta, Some(ControlMessage::StreamMeta { video_live: true, .. })) {
                        let mbps = bytes as f32 * 8.0 / (elapsed * 1_000_000.0);
                        let _ = self.events.try_send(NetEvent::VideoUploadMbps(mbps));
                    }
                }
                _ = tick.tick() => {
                    self.dial_missing();
                    if self.is_host() {
                        self.maintain_membership(Instant::now());
                    }
                    let sent_ms = self.started.elapsed().as_millis() as u64;
                    self.broadcast(&ControlMessage::Ping { nonce: sent_ms, sent_ms });
                }
            }
        }
    }

    async fn admit(&mut self, handshake: Handshake) -> Result<()> {
        let Handshake { link, entry, inbound, welcome_peers } = handshake;
        let joining_host = !inbound && entry.id == self.host_id;
        if !self.is_host() && !joining_host
            && !self.directory.borrow().iter().any(|p| p.id == entry.id)
        {
            return Ok(());
        }
        // A guest can reconnect with the same authenticated identity before
        // the old connection times out. Retire that link before applying capacity.
        if self.is_host() && inbound && self.peers.contains_key(&entry.id) {
            self.remove(entry.id.clone()).await?;
        }
        if self.peers.len() >= MAX_ROOM_PEERS - 1 || self.peers.contains_key(&entry.id) {
            if inbound {
                self.tasks.spawn(async move {
                    timeout(HANDSHAKE_TIMEOUT, link.reject("room full or duplicate peer")).await??;
                    Ok(None)
                });
            }
            return Ok(());
        }
        let welcome = inbound.then(|| {
            let peers = if self.is_host() {
                self.peers.values().map(|peer| peer.entry.clone()).collect()
            } else {
                Vec::new()
            };
            ControlMessage::Welcome {
                audio_subscriptions: true,
                peers,
                host_name: if self.is_host() { self.nickname.clone() } else { String::new() },
                squad_name: self.squad_name.clone(),
            }
        });
        if self.is_host() {
            self.pending_departures.remove(&entry.id);
            // Free a directory slot before announcing a different replacement.
            if self.peers.len() + self.pending_departures.len() >= MAX_ROOM_PEERS - 1 {
                if let Some((id, _)) = self.pending_departures.iter().min_by_key(|(_, at)| **at) {
                    self.announce_departure(id.clone());
                }
            }
            self.broadcast(&ControlMessage::PeerJoined(entry.clone()));
        }
        let id = entry.id.clone();
        self.attach(link, entry, welcome).await?;
        if joining_host {
            self.prune_directory(|id| welcome_peers.iter().any(|p| p.id == *id));
            for peer in welcome_peers {
                self.learn(peer)?;
            }
        } else if self.is_host() && !inbound {
            // An outbound mesh handshake started before promotion has no host Welcome.
            self.announce_others(&id);
        }
        Ok(())
    }

    async fn attach(
        &mut self,
        link: Link,
        entry: PeerDirectoryEntry,
        welcome: Option<ControlMessage>,
    ) -> Result<()> {
        let peer_id = entry.id.clone();
        self.events.send(NetEvent::PeerConnected {
            peer_id: peer_id.clone(),
            name: entry.name.clone(),
        }).await?;
        let (control, outbound) = mpsc::channel(16);
        let video = Arc::new(VideoQueue::default());
        let frames = video.clone();
        let peer = Peer {
            entry,
            conn: link.conn.clone(),
            control,
            video,
            delivery: VideoDelivery::default(),
            paused: false,
            audio_paused: false,
            audio_subscriptions: link.audio_subscriptions,
        };
        if let Some(msg) = welcome {
            peer.send(msg);
        }
        if let Some(meta) = &self.meta {
            peer.send(meta.clone());
        }
        self.peers.insert(peer_id.clone(), peer);
        let updates = self.updates.clone();
        let events = self.events.clone();
        self.tasks.spawn(async move {
            let connection = link.conn.stable_id();
            let result = run_peer(link, &peer_id, &updates, &events, outbound, frames).await;
            if let Err(error) = result {
                debug!(%error, ?peer_id, "peer link ended");
            }
            let _ = updates.send(Update { id: peer_id, connection, message: None }).await;
            Ok(None)
        });
        self.video_receivers_changed().await?;
        self.audio_receivers_changed().await?;
        self.events.send(NetEvent::KeyframeRequested).await?;
        Ok(())
    }

    async fn audio_receivers_changed(&self) -> Result<()> {
        let count = self.peers.values().filter(|peer| !peer.audio_paused).count();
        self.events.send(NetEvent::ActiveAudioReceiversChanged(count)).await?;
        Ok(())
    }

    async fn video_receivers_changed(&self) -> Result<()> {
        let count = self.peers.values().filter(|peer| !peer.paused).count();
        self.events.send(NetEvent::ActiveVideoReceiversChanged(count)).await?;
        Ok(())
    }

    fn prune_directory(&mut self, keep: impl Fn(&PeerId) -> bool) {
        self.directory.send_modify(|peers| peers.retain(|p| keep(&p.id)));
        self.dialing.retain(|id, task| {
            if keep(id) {
                return true;
            }
            task.abort();
            false
        });
    }

    fn announce_departure(&mut self, peer_id: PeerId) {
        self.pending_departures.remove(&peer_id);
        self.broadcast(&ControlMessage::PeerLeft { peer_id });
    }

    fn maintain_membership(&mut self, now: Instant) {
        while let Some((id, _)) = self.pending_departures.iter().find(|(_, at)| **at <= now) {
            self.announce_departure(id.clone());
        }
        if self.resync_membership_at.is_some_and(|at| now >= at) {
            self.resync_membership_at = None;
            self.announce_membership();
        }
    }

    fn announce_membership(&self) {
        for id in self.peers.keys() {
            self.announce_others(id);
        }
    }

    fn announce_others(&self, recipient: &PeerId) {
        let peer = &self.peers[recipient];
        for other in self.peers.values().filter(|p| &p.entry.id != recipient) {
            // These are redundant mesh hints. Never close a live link over a full queue.
            if peer.control.try_send(ControlMessage::PeerJoined(other.entry.clone())).is_err() {
                debug!(?recipient, "skipped mesh re-announcement on busy link");
            }
        }
    }

    async fn migrate_host(&mut self, intentional: bool) -> Result<()> {
        if self.peers.is_empty() {
            ensure!(!intentional, "방장이 방을 닫았습니다");
            return Err(SessionError::HostLost.into());
        }
        let new_host = elect_host(&self.self_id, self.peers.keys());
        self.host_id = new_host.clone();
        let (host_name, host_addr) = if self.is_host() {
            self.prune_directory(|_| false);
            self.announce_membership();
            self.resync_membership_at = Some(Instant::now() + MEMBERSHIP_GRACE);
            (self.nickname.clone(), self.endpoint.addr())
        } else {
            let connected: Vec<_> = self.peers.keys().cloned().collect();
            self.prune_directory(|id| id != &new_host && connected.contains(id));
            let entry = &self.peers[&new_host].entry;
            (entry.name.clone(), entry.addr.clone())
        };
        let ticket = RoomTicket {
            host: host_addr,
            room_secret: self.secret,
            host_name: host_name.clone(),
            squad_name: self.squad_name.clone(),
        }.encode()?;
        self.current_ticket = Some(ticket.clone());
        self.events.send(NetEvent::HostMigrated {
            host_id: new_host,
            host_name,
            ticket,
            is_self: self.is_host(),
        }).await?;
        Ok(())
    }

    async fn remove(&mut self, peer_id: PeerId) -> Result<()> {
        let Some(peer) = self.peers.remove(&peer_id) else { return Ok(()) };
        let intentional = matches!(
            peer.conn.close_reason(),
            Some(ConnectionError::ApplicationClosed(close))
                if close.error_code == VarInt::from(CLOSE_INTENTIONAL)
        );
        debug!(?peer_id, dropped = peer.delivery.dropped, "peer video queue closed");
        let host_left = peer_id == self.host_id;
        let probe = (host_left && !intentional && !self.peers.is_empty())
            .then(|| peer.entry.clone());
        drop(peer);
        if self.is_host() {
            if intentional {
                self.announce_departure(peer_id.clone());
            } else {
                // A transient host link failure must not tear down this guest's mesh links.
                self.pending_departures.insert(peer_id.clone(), Instant::now() + MEMBERSHIP_GRACE);
            }
        }
        if host_left {
            self.prune_directory(|id| id != &peer_id);
        }
        self.events.send(NetEvent::PeerDisconnected { peer_id }).await?;
        self.video_receivers_changed().await?;
        self.audio_receivers_changed().await?;
        if let Some(entry) = probe {
            let task = self.tasks.spawn(dial_peer(
                self.endpoint.clone(), entry, self.hello(), HOST_PROBE_TIMEOUT,
            ));
            self.host_probe = Some(task.id());
        } else if host_left {
            self.migrate_host(intentional).await?;
        }
        Ok(())
    }

    async fn update(&mut self, update: Update) -> Result<()> {
        let Update { id, connection, message } = update;
        let Some(peer) = self.peers.get_mut(&id) else {
            return Ok(());
        };
        // A delayed close from an old connection must not evict its replacement.
        if peer.conn.stable_id() != connection {
            return Ok(());
        }
        let Some(message) = message else {
            return self.remove(id).await;
        };
        match message {
            ControlMessage::PeerJoined(entry) if id == self.host_id => self.learn(entry)?,
            ControlMessage::PeerLeft { peer_id } if id == self.host_id && peer_id != id => {
                self.prune_directory(|id| id != &peer_id);
                self.remove(peer_id).await?;
            }
            ControlMessage::StreamMeta { video_live, audio_live, width, height, fps } => {
                self.events.send(NetEvent::PeerStreamMeta {
                    peer_id: id, video_live, audio_live, width, height, fps,
                }).await?;
            }
            ControlMessage::RequestKeyframe => {
                self.events.send(NetEvent::KeyframeRequested).await?;
            }
            ControlMessage::SetVideoPaused { paused } if paused != peer.paused => {
                peer.paused = paused;
                peer.video.queue().clear();
                peer.delivery.waiting_for_idr = true;
                self.video_receivers_changed().await?;
                if !paused {
                    self.events.send(NetEvent::KeyframeRequested).await?;
                }
            }
            ControlMessage::SetAudioPaused { paused } => {
                peer.audio_paused = paused;
                self.audio_receivers_changed().await?;
            }
            ControlMessage::Ping { nonce, sent_ms } => {
                peer.send(ControlMessage::Pong { nonce, sent_ms });
            }
            ControlMessage::Pong { sent_ms, .. } => {
                let now = self.started.elapsed().as_millis() as u64;
                let rtt_ms = now.saturating_sub(sent_ms).min(u64::from(u32::MAX)) as u32;
                // A relay can stay open as a backup even while media uses IP.
                let direct_p2p = peer.conn.paths().iter().find(|path| path.is_selected())
                    .and_then(|path| {
                        if path.is_ip() { Some(true) } else { path.is_relay().then_some(false) }
                    });
                let _ = self.events.try_send(NetEvent::PeerRtt { peer_id: id, rtt_ms, direct_p2p });
            }
            _ => {}
        }
        Ok(())
    }

    fn command(&mut self, command: NetCommand) {
        match command {
            cmd @ NetCommand::UpdateLocalStreamMeta { .. } => {
                self.meta = stream_meta(cmd);
                if let Some(meta) = &self.meta {
                    self.broadcast(meta);
                }
            }
            NetCommand::SendVideoFrame(frame) => {
                let mut encoded = None;
                let keyframe = frame.is_keyframe();
                for peer in self.peers.values_mut().filter(|peer| !peer.paused) {
                    if !peer.delivery.accepts(keyframe) {
                        peer.delivery.dropped(Instant::now(), &self.events);
                        continue;
                    }
                    let bytes = encoded.get_or_insert_with(|| frame.encode_to_bytes());
                    if bytes.is_empty() || !peer.video.push(keyframe, bytes.clone()) {
                        peer.delivery.dropped(Instant::now(), &self.events);
                    } else if keyframe {
                        peer.delivery.waiting_for_idr = false;
                    }
                }
            }
            NetCommand::SendAudioPacket(packet) => {
                let bytes = packet.encode_to_bytes();
                if !bytes.is_empty() {
                    for peer in self.peers.values().filter(|peer| !peer.audio_paused) {
                        let _ = peer.conn.send_datagram(bytes.clone());
                    }
                }
            }
            NetCommand::SetPeerAudioPaused { peer_id, paused } => {
                // Legacy readers close the link on unrecognized control variants.
                if let Some(peer) = self.peers.get(&peer_id).filter(|p| p.audio_subscriptions) {
                    peer.send(ControlMessage::SetAudioPaused { paused });
                }
            }
            NetCommand::SetPeerVideoPaused { peer_id, paused } => {
                if let Some(peer) = self.peers.get(&peer_id) {
                    peer.send(ControlMessage::SetVideoPaused { paused });
                }
            }
            NetCommand::RequestKeyframe { peer_id } => {
                if let Some(peer) = self.peers.get(&peer_id) {
                    peer.send(ControlMessage::RequestKeyframe);
                }
            }
            _ => {}
        }
    }
}

// Each branch owns an entire loop. In particular, receiving audio or video
// cannot cancel a partially consumed length-prefixed control message.
async fn run_peer(
    link: Link,
    id: &PeerId,
    updates: &mpsc::Sender<Update>,
    events: &Events,
    mut outbound: mpsc::Receiver<ControlMessage>,
    frames: Arc<VideoQueue>,
) -> Result<()> {
    let Link { conn, mut send, recv, .. } = link;
    tokio::select! {
        result = receive_control(recv, conn.stable_id(), id, updates) => result,
        result = async {
            while let Some(msg) = outbound.recv().await {
                timeout(HANDSHAKE_TIMEOUT, write_control(&mut send, &msg)).await??;
            }
            Ok(())
        } => result,
        result = send_video(&conn, frames, events) => result,
        result = receive_video(&conn, id, events) => result,
        result = receive_audio(&conn, id, events) => result,
    }
}

async fn receive_control(
    mut recv: RecvStream,
    connection: usize,
    id: &PeerId,
    updates: &mpsc::Sender<Update>,
) -> Result<()> {
    loop {
        let message = read_control(&mut recv).await?;
        if matches!(message, ControlMessage::LegacyIgnored { .. }) {
            continue;
        }
        updates.send(Update { id: id.clone(), connection, message: Some(message) }).await?;
    }
}

fn frame_timeout(keyframe: bool) -> Duration {
    if keyframe { KEYFRAME_TIMEOUT } else { FRAME_TIMEOUT }
}

async fn send_video(
    conn: &Connection,
    frames: Arc<VideoQueue>,
    events: &Events,
) -> Result<()> {
    let mut delivery = VideoDelivery::default();
    loop {
        let (keyframe, bytes) = frames.next().await;
        if !delivery.accepts(keyframe) {
            delivery.dropped(Instant::now(), events);
            continue;
        }
        let limit = frame_timeout(keyframe);
        let Ok(stream) = timeout(limit, conn.open_uni()).await else {
            delivery.dropped(Instant::now(), events);
            continue;
        };
        let mut stream = stream?;
        // Count each completed payload once per recipient, excluding framing and dropped deltas.
        let payload_len = bytes.len().saturating_sub(VIDEO_HEADER_SIZE) as u64;
        match timeout(limit, stream.write_chunk(bytes)).await {
            Ok(Ok(())) if stream.finish().is_ok() => {
                frames.sent_bytes.fetch_add(payload_len, Ordering::Relaxed);
                delivery.waiting_for_idr = false;
            }
            _ => {
                let _ = stream.reset(0u32.into());
                delivery.dropped(Instant::now(), events);
            }
        }
    }
}

async fn read_video(stream: &mut RecvStream) -> Result<VideoFramePacket> {
    let mut header = [0; VIDEO_HEADER_SIZE];
    timeout(FRAME_TIMEOUT, stream.read_exact(&mut header)).await??;
    let limit = frame_timeout(header[1] & VideoFramePacket::KEYFRAME != 0);
    let payload = timeout(limit, stream.read_to_end(MAX_VIDEO_PAYLOAD)).await??;
    VideoFramePacket::decode_parts(&header, payload.into())
}

async fn receive_video(conn: &Connection, id: &PeerId, events: &Events) -> Result<()> {
    loop {
        let mut stream = conn.accept_uni().await?;
        let frame = read_video(&mut stream).await;
        drop(stream);
        if let Ok(frame) = frame {
            if events.capacity() > 8 && events.try_send(NetEvent::VideoFrameReceived {
                peer_id: id.clone(), frame,
            }).is_ok() {
                continue;
            }
        }
        // Even a static desktop needs another IDR after its last update is lost.
        events.send(NetEvent::VideoFrameDropped { peer_id: id.clone() }).await?;
    }
}

async fn receive_audio(conn: &Connection, id: &PeerId, events: &Events) -> Result<()> {
    loop {
        let bytes = conn.read_datagram().await?;
        if events.capacity() <= 8 {
            continue;
        }
        if let Ok(packet) = AudioFramePacket::decode_from_slice(&bytes) {
            let _ = events.try_send(NetEvent::AudioPacketReceived { peer_id: id.clone(), packet });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_survivor_elects_the_same_host_in_every_order() {
        let [a, b, c] = ["10", "2", "30"].map(|id| PeerId(id.into()));
        for [me, x, y] in [
            [&a, &b, &c], [&a, &c, &b], [&b, &a, &c],
            [&b, &c, &a], [&c, &a, &b], [&c, &b, &a],
        ] {
            assert_eq!(elect_host(me, [x, y]), a);
        }
        assert_eq!(elect_host(&b, []), b);
        assert_eq!(elect_host(&c, [&a, &a, &b]), a);
    }

    // Loopback only: exercise real QUIC links without relying on discovery or relays.
    async fn local_room(
        seed: u8,
        invite: Option<RoomTicket>,
    ) -> Result<(Room, mpsc::Receiver<NetEvent>)> {
        let endpoint = Endpoint::builder(presets::Minimal)
            .secret_key(iroh::SecretKey::from_bytes(&[seed; 32]))
            .alpns(vec![ALPN.to_vec()])
            .clear_ip_transports()
            .bind_addr("127.0.0.1:0")?
            .bind().await?;
        let (events, rx) = mpsc::channel(64);
        let nickname = format!("peer-{seed}");
        let joining = invite.is_some();
        let ticket = invite.unwrap_or_else(|| RoomTicket {
            host: endpoint.addr(),
            host_name: nickname.clone(),
            room_secret: [42; 16],
            squad_name: "team".into(),
        });
        let room = Room::open_with_ticket(endpoint, nickname, ticket, joining, events).await?;
        Ok((room, rx))
    }

    async fn drive<T>(room: &mut Room, until: impl std::future::Future<Output = T>) -> T {
        let (_tx, mut commands) = mpsc::channel(1);
        tokio::select! {
            result = room.run(&mut commands) => panic!("room ended: {result:?}"),
            result = timeout(HANDSHAKE_TIMEOUT, until) => result.expect("room timed out"),
        }
    }

    fn invitation(rx: &mut mpsc::Receiver<NetEvent>) -> RoomTicket {
        let Ok(NetEvent::RoomHosted { ticket, .. }) = rx.try_recv() else {
            panic!("missing host ticket");
        };
        RoomTicket::decode(&ticket).unwrap()
    }

    async fn connected(rx: &mut mpsc::Receiver<NetEvent>, expected: &PeerId) {
        while let Some(event) = rx.recv().await {
            if matches!(event, NetEvent::PeerConnected { peer_id, .. } if &peer_id == expected) {
                return;
            }
        }
        panic!("missing connection");
    }

    async fn migrated(
        rx: &mut mpsc::Receiver<NetEvent>,
        expected: &PeerId,
        promoted: bool,
    ) -> RoomTicket {
        while let Some(event) = rx.recv().await {
            if let NetEvent::HostMigrated { host_id, host_name, ticket, is_self } = event {
                let ticket = RoomTicket::decode(&ticket).unwrap();
                assert_eq!(&host_id, expected);
                assert_eq!(host_id.0, ticket.host.id.to_string());
                assert_eq!(host_name, ticket.host_name);
                assert_eq!(is_self, promoted);
                assert_eq!(ticket.room_secret, [42; 16]);
                assert_eq!(ticket.squad_name, "team");
                return ticket;
            }
        }
        panic!("missing migration");
    }

    #[tokio::test]
    async fn learn_is_idempotent_even_at_capacity_but_still_checks_identity() -> Result<()> {
        let (mut room, _events) = local_room(1, None).await?;
        let [first, second, host] = [2, 3, 4].map(|seed| {
            let key = iroh::SecretKey::from_bytes(&[seed; 32]).public();
            PeerDirectoryEntry {
                id: PeerId(key.to_string()),
                name: format!("peer-{seed}"),
                addr: EndpointAddr::new(key),
            }
        });
        room.host_id = host.id;
        room.learn(first.clone())?;
        room.learn(second.clone())?;
        room.learn(first.clone())?;
        assert_eq!(room.directory.borrow().len(), MAX_ROOM_PEERS - 2);
        assert!(room.learn(PeerDirectoryEntry { addr: second.addr, ..first }).is_err());
        Ok(())
    }

    fn ordered_seeds() -> [u8; 4] {
        let mut seeds = [2, 3, 4, 5];
        seeds.sort_by_key(|s| iroh::SecretKey::from_bytes(&[*s; 32]).public().to_string());
        seeds
    }

    async fn local_mesh() -> Result<[(Room, mpsc::Receiver<NetEvent>); 3]> {
        let (mut host, mut events) = local_room(1, None).await?;
        let ticket = invitation(&mut events);
        let [_, winner, other, _] = ordered_seeds();
        let (mut a, mut a_rx) = drive(&mut host, local_room(winner, Some(ticket.clone()))).await?;
        let (mut b, mut b_rx) = drive(&mut host, local_room(other, Some(ticket))).await?;
        let (a_id, b_id) = (a.self_id.clone(), b.self_id.clone());
        drive(&mut a, drive(&mut b, async {
            tokio::join!(connected(&mut a_rx, &b_id), connected(&mut b_rx, &a_id));
        })).await;
        Ok([(host, events), (a, a_rx), (b, b_rx)])
    }

    #[tokio::test]
    async fn audio_subscriptions_gate_each_datagram_and_count_listeners() -> Result<()> {
        async fn audio_count(events: &mut mpsc::Receiver<NetEvent>) -> usize {
            loop {
                if let NetEvent::ActiveAudioReceiversChanged(count) = events.recv().await.unwrap() {
                    return count;
                }
            }
        }
        async fn audio_seq(events: &mut mpsc::Receiver<NetEvent>) -> u32 {
            loop {
                if let NetEvent::AudioPacketReceived { packet, .. } = events.recv().await.unwrap() {
                    return packet.seq;
                }
            }
        }
        let [(mut host, mut events), (mut a, mut a_rx), (mut b, mut b_rx)] = local_mesh().await?;
        let host_id = host.self_id.clone();
        let pause = |paused| NetCommand::SetPeerAudioPaused { peer_id: host_id.clone(), paused };
        let packet = |seq| NetCommand::SendAudioPacket(AudioFramePacket {
            channels: 2, sample_rate_khz: 48, seq, samples_per_channel: 1,
            payload: Bytes::from_static(b"audio"),
        });
        assert_eq!(timeout(HANDSHAKE_TIMEOUT, audio_count(&mut events)).await?, 1);
        assert_eq!(timeout(HANDSHAKE_TIMEOUT, audio_count(&mut events)).await?, 2);
        a.command(pause(true));
        assert_eq!(drive(&mut host, audio_count(&mut events)).await, 1);
        assert!(!host.peers[&a.self_id].paused);
        host.command(packet(1));
        assert_eq!(timeout(HANDSHAKE_TIMEOUT, audio_seq(&mut b_rx)).await?, 1);
        b.command(pause(true));
        assert_eq!(drive(&mut host, audio_count(&mut events)).await, 0);
        host.command(packet(2));
        a.command(pause(false));
        assert_eq!(drive(&mut host, audio_count(&mut events)).await, 1);
        host.command(packet(3));
        assert_eq!(timeout(HANDSHAKE_TIMEOUT, audio_seq(&mut a_rx)).await?, 3);
        host.remove(a.self_id.clone()).await?;
        assert_eq!(timeout(HANDSHAKE_TIMEOUT, audio_count(&mut events)).await?, 0);
        assert!(timeout(Duration::from_millis(100), audio_seq(&mut b_rx)).await.is_err());
        Ok(())
    }

    // Stop at the disconnect update, before Room::run can process any probe result.
    async fn process_host_loss(room: &mut Room) -> Result<()> {
        let old = room.host_id.clone();
        while room.peers.contains_key(&old) {
            let update = timeout(HANDSHAKE_TIMEOUT, room.inbox.recv()).await?.unwrap();
            room.update(update).await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn intentional_close_migrates_immediately_and_admits_new_guests() -> Result<()> {
        let [(host, _events), (mut a, mut a_rx), (mut b, mut b_rx)] = local_mesh().await?;
        let [lower, _, _, higher] = ordered_seeds();
        let (a_id, b_id) = (a.self_id.clone(), b.self_id.clone());
        let link = b.peers[&a_id].conn.stable_id();
        let queue = a.peers[&b_id].video.clone();
        b.learn(b.peers[&a_id].entry.clone())?;
        host.close_intentionally();
        process_host_loss(&mut a).await?;
        process_host_loss(&mut b).await?;
        assert!(a.host_probe.is_none() && b.host_probe.is_none());
        assert_eq!(a.host_id, a_id);
        assert_eq!(b.host_id, a_id);
        let (promoted, remote) = tokio::join!(
            migrated(&mut a_rx, &a_id, true), migrated(&mut b_rx, &a_id, false)
        );
        assert_eq!(remote.host_name, a.nickname);
        let retry = RoomTicket::decode(b.current_ticket.as_deref().unwrap())?;
        assert_eq!(retry.host.id, remote.host.id);
        assert!(a.is_host() && b.directory.borrow().is_empty());
        assert_eq!(b.peers[&a_id].conn.stable_id(), link);
        assert!(Arc::ptr_eq(&queue, &a.peers[&b_id].video));
        assert!(a.peers[&b_id].conn.close_reason().is_none());

        a.command(NetCommand::SendAudioPacket(AudioFramePacket {
            channels: 2, sample_rate_khz: 48, seq: 7, samples_per_channel: 1,
            payload: Bytes::from_static(b"audio"),
        }));
        a.command(NetCommand::SendVideoFrame(VideoFramePacket {
            flags: VideoFramePacket::KEYFRAME, width: 1280, height: 720, seq: 8, timestamp_us: 0,
            payload: Bytes::from_static(b"video"),
        }));
        timeout(HANDSHAKE_TIMEOUT, async {
            let (mut audio, mut video) = (false, false);
            while !audio || !video {
                match b_rx.recv().await.unwrap() {
                    NetEvent::AudioPacketReceived { peer_id, packet } if peer_id == a_id => {
                        audio = packet.seq == 7;
                    }
                    NetEvent::VideoFrameReceived { peer_id, frame } if peer_id == a_id => {
                        video = frame.seq == 8;
                    }
                    _ => {}
                }
            }
        }).await?;

        // Invites work on either side of the host ID. The fourth member sees both teammates.
        let (c, _c_rx) = drive(&mut a, local_room(lower, Some(remote))).await?;
        let (d, _d_rx) = drive(&mut a, local_room(higher, Some(promoted.clone()))).await?;
        assert!(c.self_id < a_id && d.self_id > a_id);
        assert_eq!(d.directory.borrow().len(), MAX_ROOM_PEERS - 2);
        assert_eq!(a.peers.len(), MAX_ROOM_PEERS - 1);
        // The original guest must now trust the new host's PeerJoined messages.
        timeout(HANDSHAKE_TIMEOUT, async {
            while b.directory.borrow().len() < MAX_ROOM_PEERS - 2 {
                let update = b.inbox.recv().await.unwrap();
                b.update(update).await.unwrap();
            }
        }).await?;
        assert_eq!(b.peers[&a_id].conn.stable_id(), link);
        let Err(rejected) = drive(&mut a, local_room(6, Some(promoted))).await else {
            panic!("accepted a fifth member");
        };
        assert!(matches!(rejected.downcast_ref(), Some(SessionError::Rejected(_))));
        Ok(())
    }

    #[tokio::test]
    async fn isolated_drop_restores_original_host_without_replacing_mesh() -> Result<()> {
        let [(mut host, _events), (mut a, _a_rx), (mut b, mut b_rx)] = local_mesh().await?;
        let old = b.peers[&host.self_id].conn.clone();
        let mesh = a.peers[&b.self_id].conn.stable_id();
        let queue = b.peers[&a.self_id].video.clone();
        host.peers[&b.self_id].conn.close(CLOSE_TRANSPORT_ERROR.into(), b"lost");
        process_host_loss(&mut b).await?;
        assert!(b.host_probe.is_some());
        let id = host.self_id.clone();
        drive(&mut host, drive(&mut a, drive(&mut b, connected(&mut b_rx, &id)))).await;
        assert!(b.host_probe.is_none() && b.current_ticket.is_none());
        assert_eq!(b.host_id, id);
        assert_ne!(b.peers[&id].conn.stable_id(), old.stable_id());
        assert!(host.pending_departures.is_empty());
        assert_eq!(a.peers[&b.self_id].conn.stable_id(), mesh);
        assert!(Arc::ptr_eq(&queue, &b.peers[&a.self_id].video));
        Ok(())
    }

    #[tokio::test]
    async fn failed_probe_elects_connected_survivor_over_lower_offline_id() -> Result<()> {
        let [(host, _events), (a, _a_rx), (mut b, mut b_rx)] = local_mesh().await?;
        let key = iroh::SecretKey::from_bytes(&[ordered_seeds()[0]; 32]).public();
        let offline = PeerId(key.to_string());
        assert!(offline < a.self_id && a.self_id < b.self_id);
        b.learn(PeerDirectoryEntry {
            id: offline, name: "offline".into(), addr: EndpointAddr::new(key),
        })?;
        // No host accept loop is running, so the bounded probe cannot receive Welcome.
        host.peers[&b.self_id].conn.close(CLOSE_TRANSPORT_ERROR.into(), b"lost");
        process_host_loss(&mut b).await?;
        assert!(b.host_probe.is_some());
        assert_eq!(b.host_id, host.self_id);
        drive(&mut b, migrated(&mut b_rx, &a.self_id, false)).await;
        assert!(b.host_probe.is_none());
        assert_eq!(b.host_id, a.self_id);
        assert!(b.directory.borrow().is_empty() && b.dialing.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn promotion_resends_membership_once_after_grace_period() -> Result<()> {
        let [(host, _events), (mut a, _a_rx), (mut b, _b_rx)] = local_mesh().await?;
        host.close_intentionally();
        process_host_loss(&mut a).await?;
        process_host_loss(&mut b).await?;
        let at = a.resync_membership_at.unwrap();
        let invite = RoomTicket::decode(a.current_ticket.as_deref().unwrap())?;
        let (c, _c_rx) = drive(&mut a, local_room(6, Some(invite))).await?;
        // Discard the first announcement, as if B had not yet recognized A.
        loop {
            let update = timeout(HANDSHAKE_TIMEOUT, b.inbox.recv()).await?.unwrap();
            if matches!(&update.message, Some(ControlMessage::PeerJoined(p)) if p.id == c.self_id) {
                break;
            }
            b.update(update).await?;
        }
        assert!(b.directory.borrow().is_empty());
        a.maintain_membership(at);
        assert!(a.resync_membership_at.is_none());
        while !b.directory.borrow().iter().any(|p| p.id == c.self_id) {
            let update = timeout(HANDSHAKE_TIMEOUT, b.inbox.recv()).await?.unwrap();
            b.update(update).await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn failed_probe_after_last_teammate_leaves_returns_host_lost() -> Result<()> {
        let [(host, _events), (a, _a_rx), (mut b, _b_rx)] = local_mesh().await?;
        host.peers[&b.self_id].conn.close(CLOSE_TRANSPORT_ERROR.into(), b"lost");
        process_host_loss(&mut b).await?;
        assert!(b.host_probe.is_some());
        a.close_intentionally();
        let (_tx, mut commands) = mpsc::channel(1);
        let err = timeout(HANDSHAKE_TIMEOUT, b.run(&mut commands)).await?.unwrap_err();
        assert!(matches!(err.downcast_ref(), Some(SessionError::HostLost)));
        assert!(b.peers.is_empty() && b.host_probe.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn one_to_one_retains_intentional_close_and_host_lost() -> Result<()> {
        for (seed, code) in [(2, CLOSE_INTENTIONAL), (3, CLOSE_TRANSPORT_ERROR)] {
            let (mut host, mut events) = local_room(1, None).await?;
            let invite = invitation(&mut events);
            let (mut guest, _rx) = drive(&mut host, local_room(seed, Some(invite))).await?;
            host.peers[&guest.self_id].conn.close(code.into(), b"left");
            let (_tx, mut commands) = mpsc::channel(1);
            let err = timeout(HANDSHAKE_TIMEOUT, guest.run(&mut commands)).await?.unwrap_err();
            if code == CLOSE_INTENTIONAL {
                assert_eq!(err.to_string(), "방장이 방을 닫았습니다");
            } else {
                assert!(matches!(err.downcast_ref(), Some(SessionError::HostLost)));
            }
        }
        Ok(())
    }

    #[test]
    fn close_codes_preserve_legacy_leave_and_backpressure() {
        assert_eq!((CLOSE_INTENTIONAL, CLOSE_BACKPRESSURE, CLOSE_TRANSPORT_ERROR), (0, 1, 2));
    }

    #[test]
    fn queued_deltas_never_block_a_new_keyframe() {
        let frames = VideoQueue::default();
        for _ in 1..MAX_PENDING {
            assert!(frames.push(false, Bytes::from_static(b"delta")));
        }
        assert!(frames.push(true, Bytes::from_static(b"first idr")));
        assert!(frames.push(false, Bytes::from_static(b"delta")));
        assert!(!frames.push(false, Bytes::from_static(b"overflow")));
        assert_eq!(frames.queue().len(), 1);
        assert!(frames.push(true, Bytes::from_static(b"idr")));
        assert!(frames.push(false, Bytes::from_static(b"next")));
        let mut queue = frames.queue();
        assert_eq!(queue.pop_front(), Some((true, Bytes::from_static(b"idr"))));
        assert_eq!(queue.pop_front(), Some((false, Bytes::from_static(b"next"))));
        assert!(queue.is_empty());
    }

    #[test]
    fn keyframes_have_a_longer_transfer_deadline() {
        assert_eq!(frame_timeout(true), Duration::from_millis(2500));
        assert_eq!(frame_timeout(false), Duration::from_millis(500));
    }

    #[test]
    fn congestion_suppresses_dependent_frames_and_limits_requests() {
        let (events, mut rx) = mpsc::channel(16);
        let start = Instant::now();
        let mut delivery = VideoDelivery::default();
        assert!(delivery.accepts(false));
        delivery.dropped(start, &events);
        assert!(!delivery.accepts(false));
        assert!(delivery.accepts(true));
        delivery.dropped(start + Duration::from_millis(499), &events);
        assert!(matches!(rx.try_recv(), Ok(NetEvent::KeyframeRequested)));
        assert!(rx.try_recv().is_err());
        for seconds in 1..=5 {
            delivery.dropped(start + Duration::from_secs(seconds), &events);
        }
        assert!((0..rx.len()).any(|_| matches!(rx.try_recv(), Ok(NetEvent::VideoCongested))));
    }

    #[tokio::test]
    async fn leave_cancels_reconnection_during_backoff() {
        let (commands, mut rx) = mpsc::channel(1);
        let (events, _events_rx) = mpsc::channel(1);
        commands.send(NetCommand::LeaveRoom).await.unwrap();
        let mut launch = RoomLaunch::Join { nickname: "p".into(), ticket: "unused".into(), guest_key: [0; 32] };
        let mut delay = Some(Duration::from_secs(4));
        let next = timeout(Duration::from_secs(1), session_once(&mut launch, &mut rx, &events, &mut delay))
            .await.unwrap().unwrap();
        assert!(matches!(next, Some(NetCommand::LeaveRoom)));
    }

    #[tokio::test]
    async fn invalid_invite_returns_to_lobby_before_binding() {
        let (commands, mut events) = spawn_network();
        for ticket in ["bad-prefix", "HGV1-?"] {
            commands
                .send(NetCommand::JoinRoom {
                    nickname: "guest".into(),
                    ticket: ticket.into(),
                })
                .await
                .unwrap();
            let event = timeout(Duration::from_secs(2), events.recv()).await.unwrap();
            assert!(matches!(event, Some(NetEvent::RoomError(reason)) if !reason.is_empty()));
        }
    }
}
