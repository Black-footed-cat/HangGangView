use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use crate::worker::Worker;
use anyhow::Result;
use hanggang_core::{
    audio_codec::{decode_stereo_i16, encode_stereo_i16, f32_to_i16_interleaved, i16_to_f32_interleaved},
    domain::PeerId,
    network::NetCommand,
    protocol::AudioFramePacket,
};
use tokio::sync::mpsc;
use wasapi::{AudioClient, DeviceEnumerator, Direction, SampleType, StreamMode, WasapiError, WaveFormat};

const FRAMES: usize = 480;
const SAMPLES: usize = FRAMES * 2;
const CAPACITY: usize = SAMPLES * 8;

fn audio_worker(name: &str, run: impl FnOnce(&AtomicBool) -> Result<()> + Send + 'static) -> Result<Worker> {
    Worker::start(name, move |stop| {
        wasapi::initialize_mta().ok()?;
        let result = run(stop);
        unsafe { windows::Win32::System::Com::CoUninitialize() };
        if let Err(error) = &result {
            tracing::warn!(%error, "audio stream stopped");
        }
        result
    })
}

fn format() -> WaveFormat {
    WaveFormat::new(32, 32, &SampleType::Float, 48_000, 2, None)
}

pub struct GameAudioCapturer(Worker);

impl GameAudioCapturer {
    pub fn start(
        target_pid: u32,
        net_tx: mpsc::Sender<NetCommand>,
        seq: Arc<AtomicU32>,
    ) -> Result<Self> {
        audio_worker("game-audio", move |stop| {
            // wasapi 0.22 activates synchronously. Never fall back to desktop audio.
            let mut client = AudioClient::new_application_loopback_client(target_pid, true)?;
            let mode = StreamMode::EventsShared { autoconvert: true, buffer_duration_hns: 100_000 };
            client.initialize_client(&format(), &Direction::Capture, &mode)?;
            let event = client.set_get_eventhandle()?;
            let capture = client.get_audiocaptureclient()?;
            let mut pending = VecDeque::with_capacity(SAMPLES * 8);
            let mut pcm = [0.0; SAMPLES];
            client.start_stream()?;
            while !stop.load(Ordering::Acquire) {
                match event.wait_for_event(40) {
                    Ok(()) => {}
                    Err(WasapiError::EventTimeout) => continue,
                    Err(error) => return Err(error.into()),
                }
                while capture.get_next_packet_size()?.unwrap_or(0) > 0 && !stop.load(Ordering::Acquire) {
                    let start = pending.len();
                    let info = capture.read_from_device_to_deque(&mut pending)?;
                    if info.flags.silent {
                        // Preserve any partial block left by the preceding packet.
                        pending.make_contiguous()[start..].fill(0);
                    }
                    while pending.len() >= SAMPLES * 4 {
                        let block = &pending.make_contiguous()[..SAMPLES * 4];
                        for (dest, bytes) in pcm.iter_mut().zip(block.as_chunks::<4>().0) {
                            *dest = f32::from_le_bytes(*bytes);
                        }
                        pending.drain(..SAMPLES * 4);
                        if stop.load(Ordering::Acquire) {
                            break;
                        }
                        if let Ok(permit) = net_tx.try_reserve() {
                            let packet = AudioFramePacket {
                                channels: 2, sample_rate_khz: 48, samples_per_channel: FRAMES as u16,
                                seq: seq.fetch_add(1, Ordering::Relaxed),
                                payload: encode_stereo_i16(&f32_to_i16_interleaved(&pcm)).into(),
                            };
                            permit.send(NetCommand::SendAudioPacket(packet));
                        }
                    }
                }
            }
            client.stop_stream()?;
            Ok(())
        }).map(Self)
    }

    pub fn failed(&self) -> bool {
        self.0.finished()
    }
}

struct PeerAudioTrack {
    queue: VecDeque<f32>,
    pending: BTreeMap<u32, Vec<f32>>,
    next: Option<u32>,
    last_packet: Option<Instant>,
    gap_since: Option<Instant>,
    muted: bool,
    volume: f32,
}

impl Default for PeerAudioTrack {
    fn default() -> Self {
        Self {
            queue: VecDeque::with_capacity(CAPACITY),
            pending: BTreeMap::new(),
            next: None,
            last_packet: None,
            gap_since: None,
            muted: false,
            volume: 0.8,
        }
    }
}

impl PeerAudioTrack {
    fn reset(&mut self) {
        self.queue.clear();
        self.pending.clear();
        self.next = None;
        self.last_packet = None;
        self.gap_since = None;
    }

    fn receive(&mut self, seq: u32, samples: Vec<f32>) {
        if self.muted || samples.len() != SAMPLES {
            return;
        }
        let now = Instant::now();
        let delta = seq.wrapping_sub(self.next.unwrap_or(seq)) as i32;
        if self.last_packet.is_some_and(|t| now.duration_since(t) > Duration::from_millis(250))
            || delta > 50 || (seq == 0 && delta < -50)
        {
            self.reset();
        } else if delta < 0 {
            return;
        }
        self.next.get_or_insert(seq);
        self.last_packet = Some(now);
        self.pending.entry(seq).or_insert(samples);
        self.flush(now);
    }

    fn flush(&mut self, now: Instant) {
        while let Some(seq) = self.next {
            if let Some(samples) = self.pending.remove(&seq) {
                self.push(&samples);
                self.next = Some(seq.wrapping_add(1));
                self.gap_since = None;
            } else if let Some(&first) = self.pending.keys().min_by_key(|n| n.wrapping_sub(seq)) {
                let since = *self.gap_since.get_or_insert(now);
                if self.pending.len() < 3 && now.duration_since(since) < Duration::from_millis(25) {
                    break;
                }
                // Conceal one gap, without growing latency for a burst of losses.
                self.push(&[0.0; SAMPLES]);
                self.next = Some(first);
            } else {
                break;
            }
        }
    }

    fn push(&mut self, samples: &[f32]) {
        if self.muted {
            return;
        }
        let excess = (self.queue.len() + samples.len()).saturating_sub(CAPACITY);
        self.queue.drain(..excess);
        self.queue.extend(samples);
    }

    fn mix(&mut self, output: &mut [f32]) {
        if self.gap_since.is_some() {
            self.flush(Instant::now());
        }
        let n = self.queue.len().min(output.len());
        for (out, value) in output.iter_mut().zip(self.queue.drain(..n)) {
            *out += value * self.volume;
        }
    }
}

type Tracks = Arc<Mutex<HashMap<PeerId, PeerAudioTrack>>>;

pub struct SquadAudioMixer {
    tracks: Tracks,
    worker: Worker,
}

impl SquadAudioMixer {
    pub fn start() -> Result<Self> {
        let tracks = Tracks::default();
        let input = tracks.clone();
        let worker = audio_worker("squad-mixer", move |stop| render(stop, input))?;
        Ok(Self { tracks, worker })
    }

    pub fn failed(&self) -> bool {
        self.worker.finished()
    }

    pub fn push_packet(&self, peer_id: &PeerId, packet: &AudioFramePacket) {
        if packet.channels != 2 || packet.sample_rate_khz != 48
            || packet.samples_per_channel as usize != FRAMES
        {
            return;
        }
        let samples = i16_to_f32_interleaved(&decode_stereo_i16(&packet.payload, FRAMES));
        if let Ok(mut tracks) = self.tracks.lock() {
            tracks.entry(peer_id.clone()).or_default().receive(packet.seq, samples);
        }
    }

    pub fn set_peer_gain(&self, peer_id: &PeerId, muted: bool, volume: f32) {
        if let Ok(mut tracks) = self.tracks.lock() {
            let track = tracks.entry(peer_id.clone()).or_default();
            track.volume = volume.clamp(0.0, 1.5);
            track.muted = muted;
            if muted {
                track.reset();
            }
        }
    }

    pub fn remove_peer(&self, peer_id: &PeerId) {
        if let Ok(mut tracks) = self.tracks.lock() {
            tracks.remove(peer_id);
        }
    }
}

fn render(stop: &AtomicBool, tracks: Tracks) -> Result<()> {
    let device = DeviceEnumerator::new()?.get_default_device(&Direction::Render)?;
    let mut client = device.get_iaudioclient()?;
    let mode = StreamMode::EventsShared { autoconvert: true, buffer_duration_hns: 200_000 };
    client.initialize_client(&format(), &Direction::Render, &mode)?;
    let event = client.set_get_eventhandle()?;
    let output = client.get_audiorenderclient()?;
    let mut mixed = Vec::new();
    let initial = client.get_available_space_in_frames()? as usize;
    let mut bytes = vec![0; initial * 8];
    output.write_to_device(initial, &bytes, None)?;
    client.start_stream()?;
    while !stop.load(Ordering::Acquire) {
        match event.wait_for_event(100) {
            Ok(()) => {}
            Err(WasapiError::EventTimeout) => continue,
            Err(error) => return Err(error.into()),
        }
        let frames = client.get_available_space_in_frames()? as usize;
        if frames == 0 {
            continue;
        }
        mixed.clear();
        mixed.resize(frames * 2, 0.0);
        if let Ok(mut tracks) = tracks.lock() {
            for track in tracks.values_mut() {
                track.mix(&mut mixed);
            }
        }
        bytes.clear();
        for &value in &mixed {
            bytes.extend_from_slice(&value.clamp(-1.0, 1.0).to_le_bytes());
        }
        output.write_to_device(frames, &bytes, None)?;
    }
    client.stop_stream()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reorders_and_drops_duplicates() {
        let mut track = PeerAudioTrack { volume: 1.0, ..Default::default() };
        for seq in [100, 102, 102, 101, 101, 103] {
            track.receive(seq, vec![seq as f32; SAMPLES]);
        }
        for seq in 100..=103 {
            let mut mixed = [0.0; SAMPLES];
            track.mix(&mut mixed);
            assert_eq!(mixed, [seq as f32; SAMPLES]);
        }
        assert!(track.queue.is_empty() && track.pending.is_empty());
    }

    #[test]
    fn wraps_conceals_gap_and_restarts() {
        let mut track = PeerAudioTrack::default();
        for seq in [u32::MAX, 1, 2, 3] {
            track.receive(seq, vec![1.0; SAMPLES]);
        }
        assert_eq!(track.queue.len(), SAMPLES * 5);
        assert_eq!(track.queue[SAMPLES], 0.0);
        assert_eq!(track.next, Some(4));
        track.receive(100, vec![1.0; SAMPLES]);
        assert_eq!(track.queue.len(), SAMPLES);
        assert_eq!(track.next, Some(101));
    }

    #[test]
    fn quiet_gap_expires_without_another_packet() {
        let mut track = PeerAudioTrack::default();
        track.receive(10, vec![1.0; SAMPLES]);
        track.receive(12, vec![2.0; SAMPLES]);
        track.flush(Instant::now() + Duration::from_millis(26));
        assert_eq!(track.queue.len(), SAMPLES * 3);
        assert_eq!(track.queue[SAMPLES], 0.0);
        assert_eq!(track.queue[2 * SAMPLES], 2.0);
        track.last_packet = Some(Instant::now() - Duration::from_secs(1));
        track.receive(0, vec![3.0; SAMPLES]);
        assert_eq!(track.queue.len(), SAMPLES);
        assert_eq!(track.next, Some(1));
    }

    #[test]
    fn drops_oldest_blocks_and_drains_at_gain() {
        let mut track = PeerAudioTrack::default();
        for i in 0..9 {
            track.push(&[i as f32; SAMPLES]);
        }
        assert_eq!(track.queue.len(), CAPACITY);
        let mut mixed = [0.0; SAMPLES];
        track.mix(&mut mixed);
        assert_eq!(mixed, [0.8; SAMPLES]);
        assert_eq!(track.queue.len(), CAPACITY - SAMPLES);
    }
}
