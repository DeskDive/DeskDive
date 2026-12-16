use std::sync::Mutex;

use super::*;

/// Deterministic, device-free audio. One capture stream is active at a time.
#[derive(Default)]
pub struct MockAudio {
    capture: Mutex<Option<mpsc::Sender<Result<Pcm, AudioError>>>>,
    output: Mutex<Output>,
}

#[derive(Default)]
struct Output {
    pending: Vec<Pcm>,
    flushes: usize,
}

impl MockAudio {
    pub fn new() -> Self {
        Self::default()
    }

    /// Inject a microphone frame into the open capture stream.
    pub fn push_capture(&self, pcm: Pcm) -> Result<(), AudioError> {
        self.capture
            .lock()
            .unwrap()
            .as_ref()
            .ok_or_else(|| AudioError::Capture(std::io::ErrorKind::NotConnected.to_string()))?
            .try_send(Ok(pcm))
            .map_err(|error| AudioError::Capture(error.to_string()))
    }

    pub fn playback(&self) -> Vec<Pcm> {
        self.output.lock().unwrap().pending.clone()
    }

    /// Simulate the device finishing every pending frame.
    pub fn take_playback(&self) -> Vec<Pcm> {
        std::mem::take(&mut self.output.lock().unwrap().pending)
    }

    pub fn flush_count(&self) -> usize {
        self.output.lock().unwrap().flushes
    }
}

impl AudioBackend for MockAudio {
    fn capture_16k(&self) -> BoxStream<'static, Result<Pcm, AudioError>> {
        let (tx, rx) = mpsc::channel(QUEUE_DEPTH);
        *self.capture.lock().unwrap() = Some(tx);
        capture_stream(rx)
    }

    fn play_24k(&self, pcm: Pcm) -> BoxFuture<'_, Result<(), AudioError>> {
        let generation = self.flush_count();
        Box::pin(async move {
            let mut output = self.output.lock().unwrap();
            if !pcm.is_empty() && generation == output.flushes {
                output.pending.push(pcm);
            }
            Ok(())
        })
    }

    fn flush_playback(&self) -> BoxFuture<'_, Result<(), AudioError>> {
        Box::pin(async {
            let mut output = self.output.lock().unwrap();
            output.pending.clear();
            output.flushes += 1;
            Ok(())
        })
    }

    fn is_playing(&self) -> bool {
        !self.output.lock().unwrap().pending.is_empty()
    }
}
