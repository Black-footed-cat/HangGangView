use std::{
    collections::{HashMap, VecDeque},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
};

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

struct Worker {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<Result<()>>>,
}

impl Worker {
    fn start(name: &str, run: impl FnOnce(&AtomicBool) -> Result<()> + Send + 'static) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let thread = thread::Builder::new().name(name.into()).spawn(move || {
            wasapi::initialize_mta().ok()?;
            let result = run(&flag);
            // The audio interfaces have all been released by run.
            unsafe { windows::Win32::System::Com::CoUninitialize() };
            if let Err(error) = &result {
                tracing::warn!(%error, "audio stream stopped");
            }
            result
        })?;
        Ok(Self { stop, thread: Some(thread) })
    }

    fn failed(&self) -> bool {
        self.thread.as_ref().is_some_and(JoinHandle::is_finished)
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn format() -> WaveFormat {
    WaveFormat::new(32, 32, &SampleType::Float, 48_000, 2, None)
}

pub struct GameAudioCapturer(Worker);

impl GameAudioCapturer {
    pub fn start(target_pid: u32, net_tx: mpsc::Sender<NetCommand>) -> Result<Self> {
        Worker::start("game-audio", move |stop| {
            // wasapi 0.22 activates synchronously. Never fall back to desktop audio.
            let mut client = AudioClient::new_application_loopback_client(target_pid, true)?;
            let mode = StreamMode::EventsShared { autoconvert: true, buffer_duration_hns: 100_000 };
            client.initialize_client(&format(), &Direction::Capture, &mode)?;
            let event = client.set_get_eventhandle()?;
            let capture = client.get_audiocaptureclient()?;
            let mut pending = VecDeque::with_capacity(SAMPLES * 8);
            let mut pcm = [0.0; SAMPLES];
            let mut seq = 0u32;
            client.start_stream()?;
            while !stop.load(Ordering::Acquire) {
                if event.wait_for_event(40).is_err() {
                    continue;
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
                        let packet = AudioFramePacket {
                            channels: 2, sample_rate_khz: 48, samples_per_channel: FRAMES as u16, seq,
                            payload: encode_stereo_i16(&f32_to_i16_interleaved(&pcm)).into(),
                        };
                        let _ = net_tx.try_send(NetCommand::SendAudioPacket(packet));
                        seq = seq.wrapping_add(1);
                    }
                }
            }
            client.stop_stream()?;
            Ok(())
        }).map(Self)
    }

    pub fn failed(&self) -> bool {
        self.0.failed()
    }
}

struct PeerAudioTrack {
    queue: VecDeque<f32>,
    muted: bool,
    volume: f32,
}

impl Default for PeerAudioTrack {
    fn default() -> Self {
        Self { queue: VecDeque::with_capacity(CAPACITY), muted: false, volume: 0.8 }
    }
}

impl PeerAudioTrack {
    fn push(&mut self, samples: &[f32]) {
        if self.muted {
            return;
        }
        let excess = (self.queue.len() + samples.len()).saturating_sub(CAPACITY);
        self.queue.drain(..excess);
        self.queue.extend(samples);
    }

    fn mix(&mut self, output: &mut [f32]) {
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
        let worker = Worker::start("squad-mixer", move |stop| render(stop, input))?;
        Ok(Self { tracks, worker })
    }

    pub fn failed(&self) -> bool {
        self.worker.failed()
    }

    pub fn push_packet(&self, peer_id: &PeerId, packet: &AudioFramePacket) {
        if packet.channels != 2 || packet.sample_rate_khz != 48
            || packet.samples_per_channel as usize != FRAMES
        {
            return;
        }
        let samples = i16_to_f32_interleaved(&decode_stereo_i16(&packet.payload, FRAMES));
        if let Ok(mut tracks) = self.tracks.lock() {
            if let Some(track) = tracks.get_mut(peer_id) {
                track.push(&samples);
            } else {
                let mut track = PeerAudioTrack::default();
                track.push(&samples);
                tracks.insert(peer_id.clone(), track);
            }
        }
    }

    pub fn set_peer_gain(&self, peer_id: &PeerId, muted: bool, volume: f32) {
        if let Ok(mut tracks) = self.tracks.lock() {
            let track = tracks.entry(peer_id.clone()).or_default();
            track.volume = volume.clamp(0.0, 1.5);
            track.muted = muted;
            if muted {
                track.queue.clear();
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
