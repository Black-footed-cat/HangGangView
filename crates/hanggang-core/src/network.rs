//! One endpoint per room. The host owns membership, while media always travels
//! directly over each pair's QUIC connection (including iroh relay fallback).

use std::collections::HashMap;
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use bytes::Bytes;
use iroh::endpoint::{presets, Connection, ConnectionError, Incoming, RecvStream, SendStream, VarInt};
use iroh::{Endpoint, EndpointAddr};
use rand::RngCore;
use tokio::sync::{mpsc, watch};
use tokio::task::{AbortHandle, JoinSet};
use tokio::time::{interval, timeout, MissedTickBehavior};
use tracing::{debug, warn};

use crate::domain::{PeerId, ALPN, MAX_ROOM_PEERS};
use crate::protocol::{
    read_control, write_control, AudioFramePacket, ControlMessage, PeerDirectoryEntry, RoomTicket,
    VideoFramePacket, MAX_VIDEO_PAYLOAD, VIDEO_HEADER_SIZE,
};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
const FRAME_TIMEOUT: Duration = Duration::from_millis(500);
const MAX_PENDING: usize = 8;
const CLOSE_INTENTIONAL: u32 = 0;
const CLOSE_BACKPRESSURE: u32 = 1;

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
    SendTacticalPing { target_peer: PeerId, nx: f32, ny: f32 },
    SetPeerVideoPaused { peer_id: PeerId, paused: bool },
    RequestKeyframe { peer_id: PeerId },
}

#[derive(Debug)]
pub enum NetEvent {
    RoomHosted { self_id: PeerId, ticket: String, squad_name: String },
    RoomJoined { self_id: PeerId, ticket: String, squad_name: String },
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
    PeerRtt { peer_id: PeerId, rtt_ms: u32 },
    VideoFrameReceived { peer_id: PeerId, frame: VideoFramePacket },
    AudioPacketReceived { peer_id: PeerId, packet: AudioFramePacket },
    TacticalPing { from_peer: PeerId, from_name: String, target_peer: PeerId, nx: f32, ny: f32 },
    KeyframeRequested,
    VideoCongested,
    ActiveVideoReceiversChanged(usize),
}

type Events = mpsc::Sender<NetEvent>;
type Commands = mpsc::Receiver<NetCommand>;
type Directory = Vec<PeerDirectoryEntry>;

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
                    RoomLaunch::Join { nickname, ticket }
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
    },
}

async fn session(
    launch: RoomLaunch,
    commands: &mut Commands,
    events: &Events,
) -> Result<Option<NetCommand>> {
    let mut delays = [1, 2, 4].into_iter();
    let mut delay = None;
    loop {
        let result = session_once(launch.clone(), commands, events, &mut delay).await;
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
    launch: RoomLaunch,
    commands: &mut Commands,
    events: &Events,
    retry: &mut Option<Duration>,
) -> Result<Option<NetCommand>> {
    let delay = *retry;
    // LeaveRoom or a new launch cancels both the backoff and the handshake.
    let setup = async {
        let limit = if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
            HANDSHAKE_TIMEOUT
        } else {
            Duration::from_secs(45)
        };
        timeout(limit, Room::open(launch, events.clone())).await
    };
    tokio::pin!(setup);
    let mut meta = None;
    let mut room = loop {
        tokio::select! {
            result = &mut setup => break result.context("room setup timed out")??,
            command = commands.recv() => match command {
                Some(cmd @ NetCommand::UpdateLocalStreamMeta { .. }) => meta = stream_meta(cmd),
                Some(NetCommand::SendVideoFrame(_) | NetCommand::SendAudioPacket(_)
                    | NetCommand::SendTacticalPing { .. }
                    | NetCommand::SetPeerVideoPaused { .. } | NetCommand::RequestKeyframe { .. }) => {}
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
    let had_receivers = room.peers.values().any(|peer| !peer.paused);
    drop(room);
    if had_receivers {
        events.send(NetEvent::ActiveVideoReceiversChanged(0)).await?;
    }
    result
}

struct Link {
    conn: Connection,
    send: SendStream,
    recv: RecvStream,
}

impl Link {
    async fn dial(
        endpoint: &Endpoint,
        addr: EndpointAddr,
        hello: &ControlMessage,
    ) -> Result<(Self, Directory)> {
        let conn = endpoint.connect(addr, ALPN).await?;
        let (mut send, mut recv) = conn.open_bi().await?;
        write_control(&mut send, hello).await?;
        match read_control(&mut recv).await? {
            ControlMessage::Welcome { peers } => Ok((Self { conn, send, recv }, peers)),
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
    let mut link = Link { conn, send, recv };
    let ControlMessage::Hello { room_secret, peer_name, addr } = read_control(&mut link.recv).await?
    else {
        bail!("expected Hello");
    };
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
    Ok(Some(Handshake { link, entry, inbound: true }))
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

struct Peer {
    entry: PeerDirectoryEntry,
    conn: Connection,
    control: mpsc::Sender<ControlMessage>,
    video: mpsc::Sender<(bool, Bytes)>,
    delivery: VideoDelivery,
    paused: bool,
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
        self.conn.close(CLOSE_INTENTIONAL.into(), b"left room");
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
    nickname: String,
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

impl Room {
    async fn open(launch: RoomLaunch, events: Events) -> Result<Self> {
        let (nickname, invitation, secret_key, fixed_room_secret, host_squad_name) = match launch {
            RoomLaunch::Host { nickname, squad_name, secret_key, room_secret } => {
                (nickname, None, secret_key, room_secret, squad_name)
            }
            RoomLaunch::Join { nickname, ticket } => {
                (nickname, Some(RoomTicket::decode(&ticket)?), None, None, String::new())
            }
        };
        let mut builder = Endpoint::builder(presets::N0).alpns(vec![ALPN.to_vec()]);
        if let Some(bytes) = secret_key {
            builder = builder.secret_key(iroh::SecretKey::from_bytes(&bytes));
        }
        let endpoint = builder.bind().await?;
        endpoint.online().await;
        let self_id = PeerId(endpoint.id().to_string());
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
            nickname,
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
        let encoded = ticket.encode()?;
        if is_join {
            ensure!(!room.is_host(), "cannot join self");
            let (link, peers) = Link::dial(&room.endpoint, ticket.host.clone(), &room.hello()).await?;
            ensure!(peers.len() < MAX_ROOM_PEERS - 1, "invalid room directory");
            let host = PeerDirectoryEntry {
                id: room.host_id.clone(),
                name: ticket.host_name,
                addr: ticket.host,
            };
            room.events.send(NetEvent::RoomJoined { self_id, ticket: encoded, squad_name }).await?;
            room.attach(link, host, None).await?;
            for entry in peers {
                room.learn(entry)?;
            }
        } else {
            room.events.send(NetEvent::RoomHosted { self_id, ticket: encoded, squad_name }).await?;
        }
        Ok(room)
    }

    fn is_host(&self) -> bool {
        self.self_id == self.host_id
    }

    fn hello(&self) -> ControlMessage {
        ControlMessage::Hello {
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
        ensure!(
            !self.directory.borrow().iter().any(|p| p.id == entry.id),
            "duplicate peer directory entry"
        );
        ensure!(self.directory.borrow().len() < MAX_ROOM_PEERS - 2, "room directory full");
        self.directory.send_modify(|peers| peers.push(entry));
        self.dial_missing();
        Ok(())
    }

    fn dial_missing(&mut self) {
        for entry in self.directory.borrow().iter() {
            if self.self_id >= entry.id || self.peers.contains_key(&entry.id)
                || self.dialing.contains_key(&entry.id)
            {
                continue;
            }
            let endpoint = self.endpoint.clone();
            let hello = self.hello();
            let id = entry.id.clone();
            let entry = entry.clone();
            let task = self.tasks.spawn(async move {
                let dial = Link::dial(&endpoint, entry.addr.clone(), &hello);
                let (link, _) = timeout(HANDSHAKE_TIMEOUT, dial).await??;
                Ok(Some(Handshake { link, entry, inbound: false }))
            });
            self.dialing.insert(id, task);
        }
    }

    async fn run(&mut self, commands: &mut Commands) -> Result<Option<NetCommand>> {
        let mut tick = interval(Duration::from_secs(2));
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                command = commands.recv() => match command {
                    Some(cmd @ (NetCommand::HostRoom { .. } | NetCommand::JoinRoom { .. }
                        | NetCommand::LeaveRoom)) => return Ok(Some(cmd)),
                    Some(cmd) => self.command(cmd),
                    None => return Ok(None),
                },
                incoming = self.endpoint.accept(), if self.tasks.len() < MAX_PENDING + self.peers.len() => {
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
                    match outcome {
                        Ok(Some(handshake)) => self.admit(handshake).await?,
                        Ok(None) => {}
                        Err(error) => debug!(%error, "peer handshake failed"),
                    }
                },
                Some(update) = self.inbox.recv() => self.update(update).await?,
                _ = tick.tick() => {
                    self.dial_missing();
                    let sent_ms = self.started.elapsed().as_millis() as u64;
                    self.broadcast(&ControlMessage::Ping { nonce: sent_ms, sent_ms });
                }
            }
        }
    }

    async fn admit(&mut self, handshake: Handshake) -> Result<()> {
        let Handshake { link, entry, inbound } = handshake;
        if !self.is_host() && !self.directory.borrow().iter().any(|p| p.id == entry.id) {
            return Ok(());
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
            ControlMessage::Welcome { peers }
        });
        if self.is_host() {
            self.broadcast(&ControlMessage::PeerJoined(entry.clone()));
        }
        self.attach(link, entry, welcome).await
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
        let (video, frames) = mpsc::channel(2);
        let peer = Peer {
            entry,
            conn: link.conn.clone(),
            control,
            video,
            delivery: VideoDelivery::default(),
            paused: false,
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
        self.receivers_changed().await?;
        self.events.send(NetEvent::KeyframeRequested).await?;
        Ok(())
    }

    async fn receivers_changed(&self) -> Result<()> {
        let count = self.peers.values().filter(|peer| !peer.paused).count();
        self.events.send(NetEvent::ActiveVideoReceiversChanged(count)).await?;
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
        drop(peer);
        if self.is_host() {
            self.broadcast(&ControlMessage::PeerLeft { peer_id: peer_id.clone() });
        }
        let host_left = peer_id == self.host_id;
        self.events.send(NetEvent::PeerDisconnected { peer_id }).await?;
        self.receivers_changed().await?;
        if host_left {
            ensure!(!intentional, "방장이 방을 닫았습니다");
            return Err(SessionError::HostLost.into());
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
                self.directory.send_modify(|peers| peers.retain(|p| p.id != peer_id));
                if let Some(task) = self.dialing.remove(&peer_id) {
                    task.abort();
                }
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
                peer.delivery.waiting_for_idr = true;
                self.receivers_changed().await?;
                if !paused {
                    self.events.send(NetEvent::KeyframeRequested).await?;
                }
            }
            ControlMessage::Ping { nonce, sent_ms } => {
                peer.send(ControlMessage::Pong { nonce, sent_ms });
            }
            ControlMessage::Pong { sent_ms, .. } => {
                let now = self.started.elapsed().as_millis() as u64;
                let rtt_ms = now.saturating_sub(sent_ms).min(u64::from(u32::MAX)) as u32;
                let _ = self.events.try_send(NetEvent::PeerRtt { peer_id: id, rtt_ms });
            }
            ControlMessage::TacticalPing { target_peer, nx, ny }
                if nx.is_finite() && ny.is_finite() =>
            {
                let from_name = peer.entry.name.clone();
                let _ = self.events.try_send(NetEvent::TacticalPing {
                    from_peer: id,
                    from_name,
                    target_peer,
                    nx: nx.clamp(0.0, 1.0),
                    ny: ny.clamp(0.0, 1.0),
                });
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
                    if bytes.is_empty() || peer.video.try_send((keyframe, bytes.clone())).is_err() {
                        peer.delivery.dropped(Instant::now(), &self.events);
                    } else if keyframe {
                        peer.delivery.waiting_for_idr = false;
                    }
                }
            }
            NetCommand::SendAudioPacket(packet) => {
                let bytes = packet.encode_to_bytes();
                if !bytes.is_empty() {
                    for peer in self.peers.values() {
                        let _ = peer.conn.send_datagram(bytes.clone());
                    }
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
            NetCommand::SendTacticalPing { target_peer, nx, ny }
                if nx.is_finite() && ny.is_finite() =>
            {
                self.broadcast(&ControlMessage::TacticalPing {
                    target_peer,
                    nx: nx.clamp(0.0, 1.0),
                    ny: ny.clamp(0.0, 1.0),
                });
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
    frames: mpsc::Receiver<(bool, Bytes)>,
) -> Result<()> {
    let Link { conn, mut send, recv } = link;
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
        updates.send(Update { id: id.clone(), connection, message: Some(message) }).await?;
    }
}

async fn send_video(
    conn: &Connection,
    mut frames: mpsc::Receiver<(bool, Bytes)>,
    events: &Events,
) -> Result<()> {
    let mut delivery = VideoDelivery::default();
    while let Some((keyframe, bytes)) = frames.recv().await {
        if !delivery.accepts(keyframe) {
            delivery.dropped(Instant::now(), events);
            continue;
        }
        let Ok(stream) = timeout(FRAME_TIMEOUT, conn.open_uni()).await else {
            delivery.dropped(Instant::now(), events);
            continue;
        };
        let mut stream = stream?;
        match timeout(FRAME_TIMEOUT, stream.write_chunk(bytes)).await {
            Ok(Ok(())) if stream.finish().is_ok() => delivery.waiting_for_idr = false,
            _ => {
                let _ = stream.reset(0u32.into());
                delivery.dropped(Instant::now(), events);
            }
        }
    }
    Ok(())
}

async fn receive_video(conn: &Connection, id: &PeerId, events: &Events) -> Result<()> {
    loop {
        let mut stream = conn.accept_uni().await?;
        let read = stream.read_to_end(VIDEO_HEADER_SIZE + MAX_VIDEO_PAYLOAD);
        let Ok(Ok(bytes)) = timeout(FRAME_TIMEOUT, read).await else {
            continue;
        };
        if events.capacity() <= 8 {
            continue;
        }
        if let Ok(frame) = VideoFramePacket::decode_bytes(bytes.into()) {
            let _ = events.try_send(NetEvent::VideoFrameReceived { peer_id: id.clone(), frame });
        }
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
        let launch = RoomLaunch::Join { nickname: "p".into(), ticket: "unused".into() };
        let mut delay = Some(Duration::from_secs(4));
        let next = timeout(Duration::from_secs(1), session_once(launch, &mut rx, &events, &mut delay))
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
