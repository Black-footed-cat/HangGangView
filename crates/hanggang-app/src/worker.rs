//! Cooperative cancellation for media threads. The event loop only joins finished threads.
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread::{self, JoinHandle},
    time::Instant,
};

use anyhow::Result;
use windows::Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED};

use crate::video_codec::MediaFoundation;

pub struct Worker {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<Result<()>>>,
}

impl Worker {
    pub fn start(name: &str, run: impl FnOnce(&AtomicBool) -> Result<()> + Send + 'static) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let thread = thread::Builder::new().name(name.into()).spawn(move || run(&flag))?;
        Ok(Self { stop, thread: Some(thread) })
    }

    pub fn video(name: &str, run: impl FnOnce(&AtomicBool) -> Result<()> + Send + 'static) -> Result<Self> {
        Self::start(name, move |stop| {
            unsafe { RoInitialize(RO_INIT_MULTITHREADED)? };
            // Keep MF alive until this thread releases its last transform, even during shutdown.
            let result = MediaFoundation::start().and_then(|_media| run(stop));
            unsafe { RoUninitialize() };
            result
        })
    }

    pub fn wake(&self) {
        if let Some(handle) = &self.thread {
            handle.thread().unpark();
        }
    }

    pub fn finished(&self) -> bool {
        self.thread.as_ref().is_some_and(JoinHandle::is_finished)
    }

    pub fn try_finish(&mut self) -> Option<Result<()>> {
        if !self.finished() {
            return None;
        }
        Some(self.thread.take()?.join().unwrap_or_else(|_| Err(anyhow::anyhow!("미디어 스레드 오류"))))
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            handle.thread().unpark();
            let start = Instant::now();
            drop(tokio::task::spawn_blocking(move || {
                let _ = handle.join();
                tracing::debug!(elapsed = ?start.elapsed(), "media worker stopped");
            }));
        }
    }
}
